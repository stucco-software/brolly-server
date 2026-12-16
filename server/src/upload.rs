//! One streamed upload, for every surface (stage 4d, P1): the size limit
//! and the quota as the bytes arrive, an `admit` check on the first bytes,
//! an idle bound, and nothing left behind on any refusal.
//!
//! `pub` items in a `pub mod`: an item with no caller yet would otherwise be
//! `dead_code` (`UploadError::Disallowed` is first built by `uploadBlob`).

use std::fmt::Display;
use std::time::Duration;

use axum::body::Bytes;
use brolly_solid::ldp::LdpError;
use brolly_store::StoreError;
use brolly_store::blobs::{BlobStore, PREFIX_LEN, Staged, Write};
use futures_util::{Stream, StreamExt};

/// No chunk for this long ends the upload (408).
pub const IDLE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub size: u64,
    /// `quota − pod_bytes`, or `None` when the pod could not be measured.
    pub quota_room: Option<u64>,
}

#[derive(Debug)]
pub enum UploadError<E> {
    TooLarge { limit: u64 },
    OverQuota,
    Disallowed(String),
    Interrupted(E),
    Idle,
    Store(StoreError),
}

/// [`stream_blob_within`] with the production idle bound.
pub async fn stream_blob<S, E>(
    chunks: S,
    blobs: &BlobStore,
    limits: Limits,
    content_length: Option<u64>,
    admit: impl FnOnce(&[u8]) -> Result<(), UploadError<E>>,
) -> Result<Staged, UploadError<E>>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Display,
{
    stream_blob_within(chunks, blobs, limits, content_length, admit, IDLE).await
}

/// The helper, with the idle bound a parameter so a unit test can use
/// 50 ms: tokio's `start_paused` needs its `test-util` feature, which the
/// server does not enable.
///
/// A declared length past the size or the room is refused before a byte is
/// read. Otherwise the bytes are written as they come, and the first chunk
/// that would pass `min(size, room)` ends the upload: `TooLarge` when it
/// passes the size, `OverQuota` when only the room. `admit` runs once, on
/// the first [`PREFIX_LEN`] bytes (or on every byte of a shorter body).
pub async fn stream_blob_within<S, E>(
    mut chunks: S,
    blobs: &BlobStore,
    limits: Limits,
    content_length: Option<u64>,
    admit: impl FnOnce(&[u8]) -> Result<(), UploadError<E>>,
    idle: Duration,
) -> Result<Staged, UploadError<E>>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Display,
{
    if let Some(declared) = content_length {
        if declared > limits.size {
            return Err(UploadError::TooLarge { limit: limits.size });
        }
        if limits.quota_room.is_some_and(|room| declared > room) {
            return Err(UploadError::OverQuota);
        }
    }
    let cutoff = limits
        .quota_room
        .map_or(limits.size, |room| room.min(limits.size));
    let mut incoming = blobs.incoming(cutoff).map_err(UploadError::Store)?;
    let mut admit = Some(admit);
    while let Some(chunk) = tokio::time::timeout(idle, chunks.next())
        .await
        .map_err(|_| UploadError::Idle)?
    {
        let chunk = chunk.map_err(UploadError::Interrupted)?;
        match incoming.write(&chunk) {
            Ok(()) => {}
            Err(Write::Cutoff) => {
                let attempted = incoming
                    .written()
                    .saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
                return Err(if attempted > limits.size {
                    UploadError::TooLarge { limit: limits.size }
                } else {
                    UploadError::OverQuota
                });
            }
            Err(Write::Io(e)) => return Err(UploadError::Store(e)),
        }
        if incoming.prefix().len() >= PREFIX_LEN
            && let Some(admit) = admit.take()
        {
            admit(incoming.prefix())?;
        }
    }
    if let Some(admit) = admit.take() {
        admit(incoming.prefix())?;
    }
    tokio::task::spawn_blocking(move || incoming.finish())
        .await
        .map_err(|e| UploadError::Store(StoreError::Io(e.to_string())))?
        .map_err(UploadError::Store)
}

/// `place`, then `write`, in **one** blocking closure; once more on
/// `BlobMissing` (a concurrent release removed identical bytes between the
/// two, R12). One closure, not two `spawn_blocking` calls, so a client that
/// disconnects can't drop the future between a `place` and its write and
/// leave a placed, unreferenced digest behind: once started, the closure
/// runs to the end and the write either lands or is refused (and a refused
/// prepared write releases what it placed).
///
/// The `Staged` comes back so its temp lives until the caller is done.
/// `Err` is a join error (the closure panicked; the unwind dropped the
/// `Staged` and its temp): callers answer 500.
pub async fn with_placement<T, F>(
    staged: Staged,
    member: uuid::Uuid,
    write: F,
) -> Result<(Staged, Result<T, LdpError>), String>
where
    T: Send + 'static,
    F: Fn(&Staged) -> Result<T, LdpError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let mut result = Err(LdpError::BlobMissing);
        for attempt in 0..2 {
            if let Err(e) = staged.place() {
                return (staged, Err(LdpError::from(e)));
            }
            // The one window where a concurrent release turns into
            // `BlobMissing`: after `place` found or made the digest path,
            // before the write checks it under the pod lock.
            #[cfg(feature = "test-hooks")]
            if attempt == 0 {
                crate::record_write::seam::run_after_place(member);
            }
            let _ = (attempt, member);
            result = write(&staged);
            if !matches!(result, Err(LdpError::BlobMissing)) {
                break;
            }
        }
        (staged, result)
    })
    .await
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures_util::stream;

    type Chunk = Result<Bytes, std::io::Error>;

    struct Fixture {
        dir: tempfile::TempDir,
        user: uuid::Uuid,
        blobs: BlobStore,
        _stores: brolly_store::StoreManager,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let stores = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
        let user = uuid::Uuid::new_v4();
        let blobs = stores.blobs(user).unwrap();
        Fixture {
            dir,
            user,
            blobs,
            _stores: stores,
        }
    }

    impl Fixture {
        fn temps(&self) -> usize {
            let incoming = self
                .dir
                .path()
                .join("users")
                .join(self.user.to_string())
                .join("blobs")
                .join("incoming");
            std::fs::read_dir(incoming).map_or(0, Iterator::count)
        }
    }

    fn chunks(parts: &[&[u8]]) -> impl Stream<Item = Chunk> + Unpin + use<> {
        let owned: Vec<Chunk> = parts
            .iter()
            .map(|p| Ok(Bytes::copy_from_slice(p)))
            .collect();
        stream::iter(owned)
    }

    /// A stream that fails the test if anything polls it.
    fn untouchable() -> impl Stream<Item = Chunk> + Unpin {
        stream::poll_fn(|_| -> std::task::Poll<Option<Chunk>> { panic!("the body was read") })
    }

    fn limits(size: u64, room: Option<u64>) -> Limits {
        Limits {
            size,
            quota_room: room,
        }
    }

    fn ok(_: &[u8]) -> Result<(), UploadError<std::io::Error>> {
        Ok(())
    }

    #[tokio::test]
    async fn a_declared_length_over_the_size_is_too_large_before_a_byte_is_read() {
        let f = fixture();
        let got = stream_blob(untouchable(), &f.blobs, limits(10, None), Some(11), ok).await;
        assert!(matches!(got, Err(UploadError::TooLarge { limit: 10 })));
        assert_eq!(f.temps(), 0);
    }

    #[tokio::test]
    async fn a_declared_length_over_the_room_is_over_quota_before_a_byte_is_read() {
        let f = fixture();
        let got = stream_blob(untouchable(), &f.blobs, limits(10, Some(5)), Some(6), ok).await;
        assert!(matches!(got, Err(UploadError::OverQuota)));
        assert_eq!(f.temps(), 0);
    }

    #[tokio::test]
    async fn crossing_the_size_is_too_large_and_crossing_the_room_is_over_quota() {
        let f = fixture();
        let got = stream_blob(
            chunks(&[b"abc", b"def"]),
            &f.blobs,
            limits(10, Some(5)),
            None,
            ok,
        )
        .await;
        assert!(matches!(got, Err(UploadError::OverQuota)));
        let got = stream_blob(
            chunks(&[b"abc", b"def"]),
            &f.blobs,
            limits(5, Some(10)),
            None,
            ok,
        )
        .await;
        assert!(matches!(got, Err(UploadError::TooLarge { limit: 5 })));
        assert_eq!(f.temps(), 0);
    }

    #[tokio::test]
    async fn a_failed_quota_measure_bounds_by_size_alone() {
        let f = fixture();
        let staged = stream_blob(chunks(&[&[1u8; 10]]), &f.blobs, limits(10, None), None, ok)
            .await
            .unwrap();
        assert_eq!(staged.byte_size(), 10);
        let got = stream_blob(chunks(&[&[1u8; 11]]), &f.blobs, limits(10, None), None, ok).await;
        assert!(matches!(got, Err(UploadError::TooLarge { .. })));
    }

    #[tokio::test]
    async fn admit_runs_once_on_the_first_64_bytes() {
        let f = fixture();
        let bytes: Vec<u8> = (0..200u8).collect();
        let parts: Vec<&[u8]> = bytes.chunks(1).collect();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (c, s) = (Arc::clone(&calls), Arc::clone(&seen));
        let staged = stream_blob(
            chunks(&parts),
            &f.blobs,
            limits(1000, None),
            None,
            move |prefix: &[u8]| -> Result<(), UploadError<std::io::Error>> {
                c.fetch_add(1, Ordering::SeqCst);
                s.lock().unwrap().extend_from_slice(prefix);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(*seen.lock().unwrap(), bytes[..64]);
        assert_eq!(staged.byte_size(), 200);
    }

    #[tokio::test]
    async fn admit_runs_at_the_end_for_a_short_body() {
        let f = fixture();
        let calls = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        stream_blob(
            chunks(&[b"short"]),
            &f.blobs,
            limits(1000, None),
            None,
            move |prefix: &[u8]| -> Result<(), UploadError<std::io::Error>> {
                assert_eq!(prefix, b"short");
                c.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn admit_refusing_on_the_first_chunk_stops_the_upload_and_leaves_no_temp() {
        let f = fixture();
        let first = [7u8; 64];
        // The second chunk must never be read.
        let body = chunks(&[&first]).chain(untouchable());
        let got = stream_blob(
            Box::pin(body),
            &f.blobs,
            limits(1000, None),
            None,
            |_: &[u8]| -> Result<(), UploadError<std::io::Error>> {
                Err(UploadError::Disallowed("application/x-msdownload".into()))
            },
        )
        .await;
        assert!(matches!(got, Err(UploadError::Disallowed(t)) if t == "application/x-msdownload"));
        assert_eq!(f.temps(), 0);
    }

    #[tokio::test]
    async fn a_stream_error_is_interrupted_and_leaves_no_temp() {
        let f = fixture();
        let parts: Vec<Chunk> = vec![
            Ok(Bytes::from_static(b"0123456789")),
            Err(std::io::Error::other("connection reset")),
        ];
        let got = stream_blob(stream::iter(parts), &f.blobs, limits(1000, None), None, ok).await;
        assert!(matches!(got, Err(UploadError::Interrupted(_))));
        assert_eq!(f.temps(), 0);
    }

    #[tokio::test]
    async fn no_chunk_for_the_idle_bound_is_idle() {
        let f = fixture();
        let body = chunks(&[b"one chunk"]).chain(stream::pending());
        let got = stream_blob_within(
            Box::pin(body),
            &f.blobs,
            limits(1000, None),
            None,
            ok,
            Duration::from_millis(50),
        )
        .await;
        assert!(matches!(got, Err(UploadError::Idle)));
        assert_eq!(f.temps(), 0);
    }
}
