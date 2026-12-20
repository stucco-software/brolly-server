//! The member's export: the whole pod as one zip, streamed.
//!
//! D7's promise is that export is complete. The graph alone wasn't: it
//! names a binary by digest and media type, and the bytes live beside it in
//! the pod's blob store (ADR 0013), so an N-Quads dump left every upload
//! behind. The archive carries both:
//!
//! - `pod.nq` — every graph, as N-Quads: the one syntax that keeps the named
//!   graphs, and the graphs are what make it re-importable. Its metadata
//!   graph says which digest each binary resource holds.
//! - `files/<path>` — each binary resource's bytes at its path in the pod,
//!   percent-decoded where that is safe, so the archive is legible as files.
//! - `blobs/<digest>` — bytes on disk that no resource names (an `uploadBlob`
//!   not yet in a record, say). Still the member's; still in the quota.
//!
//! Streamed, because a pod holds up to its quota (a gigabyte by default): a
//! blocking task writes the zip into a bounded channel the response body
//! drains, as `zip`'s own docs advise for an async server. Entries are
//! stored, not deflated: blobs are mostly media that is compressed already.

use std::collections::BTreeSet;
use std::io::{self, BufWriter, Write};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use brolly_domain::vocab;
use brolly_store::{METADATA_GRAPH, Pod, PodRead};
use oxigraph_model::{GraphNameRef, NamedNodeRef, NamedOrBlankNode, Term};
use tokio::sync::mpsc;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

/// Chunks sent to the body: the size `send_file` streams in.
const CHUNK: usize = 64 * 1024;

/// The pod's archive as a response body. Writing starts at once, on the
/// blocking pool; a failure partway — or a client that goes away — ends the
/// body with an error, so the download fails instead of ending in a
/// truncated zip that looks whole.
pub fn archive(pod: Arc<Pod>) -> Body {
    let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(8);
    tokio::task::spawn_blocking(move || {
        let sink = BufWriter::with_capacity(CHUNK, Channel(tx.clone()));
        if let Err(error) = write(&pod, sink) {
            tracing::error!(%error, "the export failed partway");
            let _ = tx.blocking_send(Err(io::Error::other(error.to_string())));
        }
    });
    Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    }))
}

/// Write the archive into `sink`.
fn write(pod: &Pod, sink: impl Write) -> Result<(), Box<dyn std::error::Error>> {
    let mut zip = ZipWriter::new_stream(sink);
    let stored = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);

    let read = pod.read_store();
    let quads: Vec<_> = read
        .quads_for_pattern(None, None, None, None)
        .collect::<Result<_, _>>()?;
    let graph =
        brolly_domain::syntax::serialize(&quads, brolly_domain::syntax::WriteFormat::NQuads)?;
    drop(quads);
    zip.start_file(
        "pod.nq",
        stored.large_file(graph.len() as u64 > u64::from(u32::MAX)),
    )?;
    zip.write_all(&graph)?;
    drop(graph);

    let mut named = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for (resource, digest) in binaries(&read)? {
        named.insert(digest.clone());
        let path = format!("files/{}", archive_path(&resource));
        // Two IRIs that decode to one path (`a%20b` beside `a b`) keep
        // their raw spelling for the second.
        let path = if paths.insert(path.clone()) {
            path
        } else {
            format!("files/{}", raw_path(&resource))
        };
        copy_blob(pod, &mut zip, stored, &path, &digest)?;
    }
    let named: Vec<String> = named.into_iter().collect();
    for orphan in pod.blobs().orphans(&named)? {
        let path = format!("blobs/{}", orphan.digest);
        copy_blob(pod, &mut zip, stored, &path, &orphan.digest)?;
    }

    zip.finish()?.into_inner().flush()?;
    Ok(())
}

/// One blob's bytes as one entry. A blob swept between the graph read and
/// here (its resource was replaced meanwhile) is skipped: the export
/// describes the pod as it was a moment ago, not a half-state.
fn copy_blob<W: Write>(
    pod: &Pod,
    zip: &mut ZipWriter<zip::write::StreamWriter<W>>,
    options: SimpleFileOptions,
    path: &str,
    digest: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((mut file, size)) = pod.blobs().open_blob(digest)? else {
        tracing::warn!(%digest, "a blob went missing during an export; skipped");
        return Ok(());
    };
    zip.start_file(path, options.large_file(size > u64::from(u32::MAX)))?;
    io::copy(&mut file, zip)?;
    Ok(())
}

/// Every binary resource and the digest its record names, by IRI.
fn binaries(read: &impl PodRead) -> Result<Vec<(String, String)>, brolly_store::StoreError> {
    let mut found = Vec::new();
    for quad in read.quads_for_pattern(
        None,
        Some(NamedNodeRef::new_unchecked(vocab::BROLLY_BLOB_DIGEST)),
        None,
        Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
            METADATA_GRAPH,
        ))),
    ) {
        let quad = quad?;
        if let (NamedOrBlankNode::NamedNode(resource), Term::Literal(digest)) =
            (quad.subject, quad.object)
        {
            found.push((resource.into_string(), digest.value().to_string()));
        }
    }
    found.sort();
    Ok(found)
}

/// A resource's place in the archive: its IRI's path, each segment
/// percent-decoded unless decoding would change the path's shape — a `/`,
/// a `\`, a NUL, or a `.`/`..` that an unzip would walk — in which case the
/// segment stays encoded.
fn archive_path(resource: &str) -> String {
    segments(resource)
        .map(|segment| {
            let decoded = percent_encoding::percent_decode_str(segment).decode_utf8();
            match decoded {
                Ok(decoded)
                    if !decoded.is_empty()
                        && decoded != "."
                        && decoded != ".."
                        && !decoded.contains(['/', '\\', '\0']) =>
                {
                    decoded.into_owned()
                }
                _ => safe_raw(segment),
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// The path as the IRI spells it, still made safe to unzip.
fn raw_path(resource: &str) -> String {
    segments(resource)
        .map(safe_raw)
        .collect::<Vec<_>>()
        .join("/")
}

fn safe_raw(segment: &str) -> String {
    match segment {
        "." => "%2E".into(),
        ".." => "%2E%2E".into(),
        other => other.replace('\\', "%5C"),
    }
}

/// The non-empty segments of an IRI's path. Query and fragment can't
/// occur on a stored resource; dropped if they ever do.
fn segments(resource: &str) -> impl Iterator<Item = &str> {
    let after_scheme = resource
        .split_once("://")
        .map_or(resource, |(_, rest)| rest);
    let path = after_scheme.find('/').map_or("", |at| &after_scheme[at..]);
    let path = path.split(['?', '#']).next().unwrap_or("");
    path.split('/').filter(|segment| !segment.is_empty())
}

/// `Write` into the response's channel. A dropped receiver — the client
/// went away — is a broken pipe, which ends the export.
struct Channel(mpsc::Sender<io::Result<Bytes>>);

impl Write for Channel {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(buf)))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resource_sits_at_its_decoded_path() {
        assert_eq!(
            archive_path("https://alice.brolly.test/~/photos/at%20the%20beach.png"),
            "~/photos/at the beach.png"
        );
    }

    #[test]
    fn decoding_never_adds_a_segment_or_a_step_up() {
        assert_eq!(
            archive_path("https://alice.brolly.test/~/a%2Fb/%2E%2E/c%5Cd/e%00"),
            "~/a%2Fb/%2E%2E/c%5Cd/e%00"
        );
        assert_eq!(
            archive_path("https://alice.brolly.test/~/../x"),
            "~/%2E%2E/x"
        );
    }

    #[test]
    fn the_raw_path_keeps_the_iri_spelling() {
        assert_eq!(
            raw_path("https://alice.brolly.test/~/at%20the%20beach.png"),
            "~/at%20the%20beach.png"
        );
    }
}
