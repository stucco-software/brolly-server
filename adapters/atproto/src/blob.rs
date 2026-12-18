//! A blob is a pod file; its CID is its digest (stage 4d, P2).
//!
//! The only blob CID shape is CIDv1, raw, sha2-256, base32
//! (`data_model::blob`), so a blob's CID and the pod's `brolly:blobDigest`
//! are one 32-byte value spelled two ways: [`cid_of`] and [`digest_of`]
//! convert, and nothing else is a blob CID.

use std::collections::HashSet;

use brolly_domain::syntax::media_type_of;
use brolly_store::StoreError;
use brolly_store::media;
use brolly_store::resources::{Kind, PodRead};
use ipld_core::cid::{Cid, Version, multihash::Multihash};
use serde_json::Value;

use crate::repo::RepoError;

const RAW: u64 = 0x55;
const SHA2_256: u64 = 0x12;

/// One blob a record names: `{"$type":"blob","ref":{"$link"},"mimeType","size"}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRef {
    pub cid: String,
    pub digest: String,
    pub mime_type: String,
    pub size: u64,
}

impl BlobRef {
    /// The ref as a record carries it.
    pub fn to_value(&self) -> Value {
        serde_json::json!({
            "$type": "blob",
            "ref": {"$link": self.cid},
            "mimeType": self.mime_type,
            "size": self.size,
        })
    }
}

/// Why a write's blob ref was refused (P7): the three errors the reference
/// PDS names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobRefused {
    NotFound { cid: String },
    MimeType { stored: String, got: String },
    Size { stored: u64, got: u64 },
}

impl BlobRefused {
    /// The XRPC error name.
    pub fn error(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "BlobNotFound",
            Self::MimeType { .. } => "InvalidMimeType",
            Self::Size { .. } => "InvalidSize",
        }
    }
}

impl std::fmt::Display for BlobRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound { cid } => write!(f, "Could not find blob: {cid}"),
            Self::MimeType { stored, got } => write!(
                f,
                "Referenced Mimetype does not match stored blob. Expected: {stored}, Got: {got}"
            ),
            Self::Size { stored, got } => write!(
                f,
                "Referenced Size does not match stored blob. Expected: {stored}, Got: {got}"
            ),
        }
    }
}

impl std::error::Error for BlobRefused {}

fn hex_decode(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(64), |mut s, b| {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// CIDv1, raw, sha2-256, base32: the only blob CID shape. `None` for
/// anything that isn't exactly 64 hex characters.
pub fn cid_of(digest_hex: &str) -> Option<String> {
    let bytes = hex_decode(digest_hex)?;
    let hash = Multihash::<64>::wrap(SHA2_256, &bytes).ok()?;
    Some(Cid::new_v1(RAW, hash).to_string())
}

/// The digest a blob CID names, lowercase hex. `None` for any other CID
/// shape: another version, codec or hash, or another base's spelling.
pub fn digest_of(cid: &str) -> Option<String> {
    let parsed = Cid::try_from(cid).ok()?;
    let ok = parsed.version() == Version::V1
        && parsed.codec() == RAW
        && parsed.hash().code() == SHA2_256
        && parsed.hash().size() == 32
        && parsed.to_string() == cid;
    ok.then(|| hex_encode(parsed.hash().digest()))
}

/// Every `{"$type":"blob", "ref":{"$link"}, "mimeType", "size"}` in
/// `record`, depth-first, deduplicated by CID (the first wins). Legacy refs
/// (`{"cid","mimeType"}`) and refs whose CID isn't a blob CID are skipped.
pub fn refs(record: &Value) -> Vec<BlobRef> {
    let mut found: Vec<BlobRef> = Vec::new();
    walk(record, &mut found);
    found
}

fn walk(value: &Value, found: &mut Vec<BlobRef>) {
    match value {
        Value::Object(map) => {
            if map.get("$type").and_then(Value::as_str) == Some("blob") {
                if let Some(r) = blob_ref(map)
                    && !found.iter().any(|f| f.cid == r.cid)
                {
                    found.push(r);
                }
                return;
            }
            for child in map.values() {
                walk(child, found);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk(child, found);
            }
        }
        _ => {}
    }
}

fn blob_ref(map: &serde_json::Map<String, Value>) -> Option<BlobRef> {
    let cid = map.get("ref")?.get("$link")?.as_str()?;
    let digest = digest_of(cid)?;
    Some(BlobRef {
        cid: cid.to_string(),
        digest,
        mime_type: map.get("mimeType")?.as_str()?.to_string(),
        size: map.get("size")?.as_u64()?,
    })
}

/// What [`verify`] checks a write's refs against, besides the pod.
pub struct VerifyCtx<'a> {
    /// The member's storage root.
    pub root: &'a str,
    /// `media_ref` of the WebID's current depiction and `as:image`, eligible only (b).
    pub profile_refs: &'a [BlobRef],
    /// Which of the refs' CIDs `atproto_record_blobs` already holds (c).
    pub referenced: &'a HashSet<String>,
    /// Accept (c) only: a Solid grantee's write (stage 4c-b, R6). The
    /// member's own uploads, published or not, are the member's to attach;
    /// a grantee attaches only blobs the repo already references.
    pub referenced_only: bool,
}

fn store(e: StoreError) -> RepoError {
    RepoError::Repo(e.to_string())
}

/// P7: every ref a write names must be (a) a protocol upload, a marked file
/// directly in `/~/media/`; (b) the WebID's eligible profile picture; or (c)
/// a CID the member's records already name. Its type and size must match
/// what the pod holds. Run over one pod snapshot, under the member lock.
pub fn verify(pod: &impl PodRead, refs: &[BlobRef], ctx: &VerifyCtx<'_>) -> Result<(), RepoError> {
    for r in refs {
        let mut binaries = Vec::new();
        for iri in pod.resources_with_digest(&r.digest).map_err(store)? {
            if let Some(meta) = pod.meta(&iri).map_err(store)?
                && meta.kind == Kind::NonRdfSource
                && let Some(blob) = meta.blob
            {
                binaries.push((iri, blob));
            }
        }
        let not_found = || RepoError::Blob(BlobRefused::NotFound { cid: r.cid.clone() });
        let Some((_, first)) = binaries.first() else {
            return Err(not_found());
        };
        let marked = binaries.iter().find(|(iri, _)| {
            media::in_media(ctx.root, iri) && media::mark(pod, iri).ok().flatten().is_some()
        });
        // (a) a marked upload; (b) the eligible profile target; (c) already referenced.
        let marked = marked.filter(|_| !ctx.referenced_only);
        let profile = (!ctx.referenced_only)
            .then(|| ctx.profile_refs.iter().find(|p| p.cid == r.cid))
            .flatten();
        let (stored_type, stored_size) = if let Some((_, blob)) = marked {
            (media_type_of(&blob.media_type).to_string(), blob.byte_size)
        } else if let Some(p) = profile {
            (p.mime_type.clone(), p.size)
        } else if ctx.referenced.contains(&r.cid) {
            (
                media_type_of(&first.media_type).to_string(),
                first.byte_size,
            )
        } else {
            return Err(not_found());
        };
        if r.mime_type != stored_type {
            return Err(RepoError::Blob(BlobRefused::MimeType {
                stored: stored_type,
                got: r.mime_type.clone(),
            }));
        }
        if r.size != stored_size {
            return Err(RepoError::Blob(BlobRefused::Size {
                stored: stored_size,
                got: r.size,
            }));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn blob(cid: &str) -> Value {
        json!({"$type": "blob", "ref": {"$link": cid}, "mimeType": "image/png", "size": 10})
    }

    #[test]
    fn cid_of_and_digest_of_round_trip() {
        let digest = "ab".repeat(32);
        let cid = cid_of(&digest).unwrap();
        assert_eq!(digest_of(&cid).as_deref(), Some(digest.as_str()));
        // Uppercase hex is a digest too, and reads back lowercase.
        let upper = "AB".repeat(32);
        assert_eq!(digest_of(&cid_of(&upper).unwrap()), Some(digest));
        assert_eq!(cid_of("ab"), None);
        assert_eq!(cid_of(&"zz".repeat(32)), None);
    }

    #[test]
    fn the_empty_blobs_cid_is_the_reference_vector() {
        assert_eq!(
            cid_of(EMPTY).as_deref(),
            Some("bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku")
        );
    }

    #[test]
    fn digest_of_refuses_every_other_shape() {
        let bytes = hex_decode(EMPTY).unwrap();
        // DAG-CBOR, not raw.
        let dag = Cid::new_v1(0x71, Multihash::<64>::wrap(SHA2_256, &bytes).unwrap()).to_string();
        assert_eq!(digest_of(&dag), None);
        // A sha-1 multihash.
        let sha1 = Cid::new_v1(RAW, Multihash::<64>::wrap(0x11, &bytes[..20]).unwrap()).to_string();
        assert_eq!(digest_of(&sha1), None);
        // CIDv0.
        let v0 = Cid::new_v0(Multihash::<64>::wrap(SHA2_256, &bytes).unwrap())
            .unwrap()
            .to_string();
        assert!(v0.starts_with("Qm"));
        assert_eq!(digest_of(&v0), None);
        // A raw v1 spelled in base58.
        let raw = Cid::new_v1(RAW, Multihash::<64>::wrap(SHA2_256, &bytes).unwrap());
        let base58 = raw
            .to_string_of_base(ipld_core::cid::multibase::Base::Base58Btc)
            .unwrap();
        assert_eq!(digest_of(&base58), None);
        assert_eq!(digest_of("garbage"), None);
    }

    #[test]
    fn refs_finds_nested_blobs_and_dedups() {
        let a = cid_of(&"aa".repeat(32)).unwrap();
        let b = cid_of(&"bb".repeat(32)).unwrap();
        let dag = Cid::new_v1(
            0x71,
            Multihash::<64>::wrap(SHA2_256, &hex_decode(EMPTY).unwrap()).unwrap(),
        )
        .to_string();
        let record = json!({
            "$type": "app.bsky.feed.post",
            "embed": {
                "images": [{"image": blob(&a), "alt": ""}, {"image": blob(&a), "alt": ""}],
                "recordWithMedia": {"media": {"images": [{"image": blob(&b)}]}},
            },
            "other": blob(&dag),
        });
        let found: Vec<String> = refs(&record).into_iter().map(|r| r.cid).collect();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.contains(&a) && found.contains(&b));
        assert_eq!(refs(&record)[0].digest.len(), 64);
    }

    #[test]
    fn refs_skips_legacy_refs() {
        let a = cid_of(&"aa".repeat(32)).unwrap();
        let record = json!({"avatar": {"cid": a, "mimeType": "image/png"}});
        assert!(refs(&record).is_empty());
    }

    #[test]
    fn a_ref_round_trips_through_to_value() {
        let a = cid_of(&"aa".repeat(32)).unwrap();
        let found = refs(&blob(&a));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].to_value(), blob(&a));
    }
}

#[cfg(test)]
mod verify_tests {
    use super::*;
    use brolly_store::media::{Mark, Via, description};
    use brolly_store::resources::{BlobMeta, Content, Pod};

    const ROOT: &str = "https://alice.brolly.test/~/";
    const BYTES: &[u8] = b"\x89PNG\r\n\x1a\nnot really a picture";

    fn a_pod() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(std::sync::Arc::new(crate::layout::AtLayout));
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        (dir, pod)
    }

    /// `BYTES` as a PNG at `{ROOT}{path}`, marked if asked; its ref.
    fn binary(pod: &Pod, path: &str, marked: bool) -> BlobRef {
        let digest = pod.blobs().put(BYTES).unwrap();
        let iri = format!("{ROOT}{path}");
        pod.write(|w| {
            w.put(
                &iri,
                Content::Binary(BlobMeta {
                    digest: digest.clone(),
                    media_type: "image/png".into(),
                    byte_size: BYTES.len() as u64,
                }),
            )?;
            if marked {
                let quads = description(&*w, &iri, None, Some(&Mark::now(Via::ATProto)))?;
                w.set_description(&iri, &quads)?;
            }
            Ok(())
        })
        .unwrap();
        BlobRef {
            cid: cid_of(&digest).unwrap(),
            digest,
            mime_type: "image/png".into(),
            size: BYTES.len() as u64,
        }
    }

    fn check(
        pod: &Pod,
        r: &BlobRef,
        profile: &[BlobRef],
        referenced: &[&str],
    ) -> Result<(), RepoError> {
        let referenced: HashSet<String> = referenced.iter().map(|s| s.to_string()).collect();
        pod.read(|p| {
            Ok(verify(
                p,
                std::slice::from_ref(r),
                &VerifyCtx {
                    root: ROOT,
                    profile_refs: profile,
                    referenced: &referenced,
                    referenced_only: false,
                },
            ))
        })
        .unwrap()
    }

    fn refused(result: Result<(), RepoError>) -> BlobRefused {
        match result {
            Err(RepoError::Blob(why)) => why,
            other => panic!("expected a blob refusal, got {other:?}"),
        }
    }

    #[test]
    fn a_marked_upload_verifies() {
        let (_dir, pod) = a_pod();
        let r = binary(&pod, "media/01JAAAAAAAAAAAAAAAAAAAAAAA", true);
        check(&pod, &r, &[], &[]).unwrap();
    }

    #[test]
    fn an_unmarked_file_is_not_found_unless_eligible_or_referenced() {
        let (_dir, pod) = a_pod();
        let r = binary(&pod, "photos/a.png", false);
        assert_eq!(
            refused(check(&pod, &r, &[], &[])),
            BlobRefused::NotFound { cid: r.cid.clone() }
        );
        // Marked but not in /~/media/ is no upload either.
        let (_dir2, other) = a_pod();
        let elsewhere = binary(&other, "photos/b.png", true);
        assert_eq!(
            refused(check(&other, &elsewhere, &[], &[])).error(),
            "BlobNotFound"
        );
        // Nothing at all.
        let (_dir3, empty) = a_pod();
        assert_eq!(refused(check(&empty, &r, &[], &[])).error(), "BlobNotFound");
    }

    #[test]
    fn the_eligible_profile_target_verifies_by_b() {
        let (_dir, pod) = a_pod();
        let r = binary(&pod, "photos/a.png", false);
        check(&pod, &r, std::slice::from_ref(&r), &[]).unwrap();
    }

    #[test]
    fn an_already_referenced_cid_verifies_by_c() {
        let (_dir, pod) = a_pod();
        let r = binary(&pod, "photos/a.png", false);
        check(&pod, &r, &[], &[r.cid.as_str()]).unwrap();
    }

    #[test]
    fn referenced_only_accepts_c_alone() {
        // Stage 4c-b, R6: a grantee attaches only what the repo references.
        let (_dir, pod) = a_pod();
        let marked = binary(&pod, "media/01JAAAAAAAAAAAAAAAAAAAAAAA", true);
        let only = |r: &BlobRef, profile: &[BlobRef], referenced: &[&str]| {
            let referenced: HashSet<String> = referenced.iter().map(|s| s.to_string()).collect();
            pod.read(|p| {
                Ok(verify(
                    p,
                    std::slice::from_ref(r),
                    &VerifyCtx {
                        root: ROOT,
                        profile_refs: profile,
                        referenced: &referenced,
                        referenced_only: true,
                    },
                ))
            })
            .unwrap()
        };
        assert_eq!(refused(only(&marked, &[], &[])).error(), "BlobNotFound");
        assert_eq!(
            refused(only(&marked, std::slice::from_ref(&marked), &[])).error(),
            "BlobNotFound"
        );
        only(&marked, &[], &[marked.cid.as_str()]).unwrap();
    }

    #[test]
    fn a_wrong_mime_type_is_invalid_mime_type_with_the_reference_message() {
        let (_dir, pod) = a_pod();
        let mut r = binary(&pod, "media/01JAAAAAAAAAAAAAAAAAAAAAAA", true);
        r.mime_type = "image/jpeg".into();
        let why = refused(check(&pod, &r, &[], &[]));
        assert_eq!(why.error(), "InvalidMimeType");
        assert_eq!(
            why.to_string(),
            "Referenced Mimetype does not match stored blob. Expected: image/png, Got: image/jpeg"
        );
    }

    #[test]
    fn a_wrong_size_is_invalid_size() {
        let (_dir, pod) = a_pod();
        let mut r = binary(&pod, "media/01JAAAAAAAAAAAAAAAAAAAAAAA", true);
        r.size += 1;
        let why = refused(check(&pod, &r, &[], &[]));
        assert_eq!(why.error(), "InvalidSize");
        assert_eq!(
            why,
            BlobRefused::Size {
                stored: BYTES.len() as u64,
                got: BYTES.len() as u64 + 1
            }
        );
    }
}
