//! Where ATProto records live in a pod (stage 4c, H0, H2): `/~/at/`, one
//! container per collection, named by its NSID, one RDF document per
//! record, named by its record key. Nothing else.
//!
//! [`AtLayout`] is the store guard that holds the namespace to that shape
//! (`brolly_store::reserved`): a record's position is `Reserved` (written
//! over XRPC, never by a Solid PUT, PATCH or DELETE), a collection container
//! is a `Collection`, and anything else under `/~/at/` is `Malformed`.
//! `/~/at/` itself is `Open`, and everything outside `/~/at/` is `Open`:
//! the rest of the pod is the member's. The store keeps every auxiliary
//! (`.acl`, `.meta`) `Open` whatever a guard says, so the member's grants
//! stay theirs to write; [`classify`] still names an auxiliary by what it
//! governs, for callers that ask it directly (an MST record whose key ends
//! `.acl` is no record's position).
//!
//! `/~/at/.acl` ([`at_acl`]) grants the owner everything and the public Read
//! on the namespace alone (`accessTo`, no `default`): the namespace lists
//! publicly, and each collection's own ACL governs its records.

use std::time::{SystemTime, UNIX_EPOCH};

use atrium_api::types::string::{Nsid, RecordKey};
use brolly_domain::vocab;
use brolly_identity::db::DbError;
use brolly_store::StoreError;
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, PodRead, PodWrite};
use oxigraph::model::{NamedNode, Quad};
use sqlx::PgPool;

/// The namespace, relative to the storage root.
pub const AT: &str = "at/";

/// `{root}at/`.
pub fn at_container(root: &str) -> String {
    format!("{root}{AT}")
}

/// `{root}at/{nsid}/`.
pub fn collection_container(root: &str, nsid: &str) -> String {
    format!("{root}{AT}{nsid}/")
}

/// Where `resource` sits in `root`'s ATProto namespace (H2).
///
/// An auxiliary (`.acl`, `.meta`) is classified by what it governs: `Open`
/// when that is `/~/at/`, a collection or a record's position; `Malformed`
/// when that is no place in the namespace (`/~/at/com.example.meta`
/// describes `/~/at/com.example`, which can't exist). Never `Reserved`, so
/// a record key ending `.acl` or `.meta` names no record's position. The
/// store answers `Open` for every auxiliary before it asks the guard, so
/// this matters only to callers of this function.
pub fn classify(root: &str, resource: &str) -> Class {
    let Some(rest) = resource
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix(AT))
    else {
        return Class::Open;
    };
    if let Some(governed) = rest
        .strip_suffix(".acl")
        .or_else(|| rest.strip_suffix(".meta"))
    {
        return match place(governed) {
            Class::Malformed => Class::Malformed,
            Class::Open | Class::Collection | Class::Reserved => Class::Open,
        };
    }
    place(rest)
}

/// The class of a non-auxiliary path under `/~/at/`, given relative to it.
fn place(rest: &str) -> Class {
    if rest.is_empty() {
        return Class::Open;
    }
    let Some((collection, tail)) = rest.split_once('/') else {
        return Class::Malformed;
    };
    if Nsid::new(collection.to_string()).is_err() {
        return Class::Malformed;
    }
    if tail.is_empty() {
        return Class::Collection;
    }
    if tail.contains('/') || RecordKey::new(tail.to_string()).is_err() {
        return Class::Malformed;
    }
    Class::Reserved
}

/// The ATProto namespace as a store guard (H0).
pub struct AtLayout;

impl ReservedSpace for AtLayout {
    fn classify(&self, root: &str, resource: &str) -> Class {
        classify(root, resource)
    }
}

/// `/~/at/.acl`: the owner may read, write and control the namespace; anyone
/// may read it. `acl:accessTo` only, so no collection inherits from it.
/// Absolute IRIs, in the graph `{at_container}.acl`.
pub fn at_acl(at_container: &str, webid: &str) -> Vec<Quad> {
    let acl = format!("{at_container}.acl");
    let graph = NamedNode::new_unchecked(acl.as_str());
    let term = |local: &str| NamedNode::new_unchecked(format!("{}{local}", vocab::ACL));
    let mut quads = Vec::new();
    for (name, who, agent, modes) in [
        ("owner", "agent", webid, &["Read", "Write", "Control"][..]),
        ("public", "agentClass", vocab::FOAF_AGENT, &["Read"][..]),
    ] {
        let auth = NamedNode::new_unchecked(format!("{acl}#{name}"));
        let mut add = |predicate: NamedNode, object: NamedNode| {
            quads.push(Quad::new(auth.clone(), predicate, object, graph.clone()));
        };
        add(
            NamedNode::new_unchecked(vocab::RDF_TYPE),
            term("Authorization"),
        );
        add(term(who), NamedNode::new_unchecked(agent));
        add(term("accessTo"), NamedNode::new_unchecked(at_container));
        for &mode in modes {
            add(term("mode"), term(mode));
        }
    }
    quads
}

/// Make `/~/at/` and its ACL if they are missing, inside the caller's write:
/// genesis's layout, from Rollout 3 (H10). An ACL that exists is never
/// rewritten (H0).
pub fn ensure_namespace(w: &mut PodWrite<'_>, root: &str, webid: &str) -> Result<(), StoreError> {
    let at = at_container(root);
    if w.meta(&at)?.is_none() {
        w.put(&at, Content::Container(&[]))?;
    }
    let acl = format!("{at}.acl");
    if w.meta(&acl)?.is_none() {
        w.put(&acl, Content::Auxiliary(&at_acl(&at, webid)))?;
    }
    Ok(())
}

/// Milliseconds since the epoch on this host's clock: the clock that stamps
/// `modified`, so the cutover compares with it.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
        })
}

/// The cutover (H10): `now_ms` if none is recorded yet, else the recorded
/// one. The server calls it once at startup, before serving.
pub async fn cutover(pool: &PgPool, now_ms: i64) -> Result<i64, DbError> {
    sqlx::query(
        "INSERT INTO atproto_layout (cutover_ms) VALUES ($1) ON CONFLICT (singleton) DO NOTHING",
    )
    .bind(now_ms)
    .execute(pool)
    .await?;
    let (stored,): (i64,) = sqlx::query_as("SELECT cutover_ms FROM atproto_layout")
        .fetch_one(pool)
        .await?;
    Ok(stored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use brolly_store::resources::{Content, Pod, PodRead};
    use oxigraph::model::{GraphNameRef, NamedNodeRef};
    use std::sync::Arc;

    const ROOT: &str = "https://alice.brolly.test/~/";
    const WEBID: &str = "https://alice.brolly.test/profile#me";

    fn at(path: &str) -> String {
        format!("{ROOT}at/{path}")
    }

    #[test]
    fn classify_names_every_place_in_the_namespace() {
        let open = [
            format!("{ROOT}www.example.com/index.html"),
            format!("{ROOT}app.bsky.feed.post/3kaaaaaaaaaaa"),
            format!("{ROOT}at"),
            format!("{ROOT}ata/x"),
            at(""),
            at(".acl"),
            at("app.bsky.feed.post/.acl"),
            at("app.bsky.feed.post/3kaaaaaaaaaaa.meta"),
            at("app.bsky.feed.post/.meta"),
            "https://elsewhere.test/~/at/x".to_string(),
        ];
        let collections = [at("app.bsky.feed.post/"), at("com.example.meta/")];
        let reserved = [
            at("app.bsky.feed.post/3kaaaaaaaaaaa"),
            at("app.bsky.actor.profile/self"),
            at("com.example.thing/a:b~c"),
        ];
        let malformed = [
            at("readme"),
            at("app.bsky.feed.post"),
            at("foo/"),
            at("foo/x"),
            at("com.example.thing/a/b"),
            at("com.example.thing/sub/"),
            at("com.example.thing/."),
            at("com.example.thing/.."),
            at("com.example.thing/a%20b"),
            // An auxiliary of no place in the namespace is no place either.
            at("com.example.meta"),
            at("com.example.acl"),
            at("readme.meta"),
            at("foo/.acl"),
            at("foo/bar.acl"),
            at("com.example.thing/a/b.meta"),
        ];
        for (class, resources) in [
            (Class::Open, &open[..]),
            (Class::Collection, &collections[..]),
            (Class::Reserved, &reserved[..]),
            (Class::Malformed, &malformed[..]),
        ] {
            for resource in resources {
                assert_eq!(classify(ROOT, resource), class, "{resource}");
                assert_eq!(AtLayout.classify(ROOT, resource), class, "{resource}");
            }
        }
    }

    #[test]
    fn the_containers_are_named_from_the_root() {
        assert_eq!(at_container(ROOT), at(""));
        assert_eq!(
            collection_container(ROOT, "app.bsky.feed.post"),
            at("app.bsky.feed.post/")
        );
    }

    #[test]
    fn the_namespace_acl_grants_the_owner_everything_and_the_public_read_on_it_alone() {
        let container = at("");
        let quads = at_acl(&container, WEBID);
        let graph = format!("{container}.acl");
        assert!(
            quads
                .iter()
                .all(|q| q.graph_name.to_string() == format!("<{graph}>"))
        );
        let text: Vec<String> = quads.iter().map(ToString::to_string).collect();
        let has = |needle: &str| text.iter().any(|q| q.contains(needle));
        assert!(has(&format!("<{WEBID}>")));
        assert!(has(vocab::FOAF_AGENT));
        for mode in ["Read", "Write", "Control"] {
            assert!(has(&format!("{}{mode}>", vocab::ACL)), "{mode}");
        }
        assert!(has(&format!("{}accessTo> <{container}>", vocab::ACL)));
        assert!(
            !has(&format!("{}default>", vocab::ACL)),
            "nothing under /~/at/ inherits from it: each collection has its own"
        );
    }

    fn pod() -> (tempfile::TempDir, Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(Arc::new(AtLayout));
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        (dir, pod)
    }

    #[test]
    fn with_the_layout_installed_only_records_are_written_at_a_records_position() {
        let (_dir, pod) = pod();
        let record = at("app.bsky.feed.post/3kaaaaaaaaaaa");
        assert_eq!(pod.classify(&record).unwrap(), Class::Reserved);
        assert!(matches!(
            pod.write(|w| w.put(&record, Content::Rdf(&[])).map(|_| ())),
            Err(StoreError::Reserved(_))
        ));
        assert!(matches!(
            pod.write(|w| w.put(&at("readme"), Content::Rdf(&[])).map(|_| ())),
            Err(StoreError::Malformed(_))
        ));
        pod.write(|w| {
            w.put(&at("com.example.notes/"), Content::Container(&[]))?;
            w.put_record(&record, &[])?;
            w.put(
                &format!("{ROOT}www.example.com/index.html"),
                Content::Rdf(&[]),
            )?;
            Ok(())
        })
        .unwrap();
        assert!(pod.read_store().meta(&record).unwrap().is_some());
    }

    #[test]
    fn ensure_namespace_makes_at_and_its_acl_once_and_keeps_an_acl_it_finds() {
        let (_dir, pod) = pod();
        pod.write(|w| ensure_namespace(w, ROOT, WEBID)).unwrap();
        let acl = at(".acl");
        let first = pod.read_store().meta(&acl).unwrap().unwrap().version;
        assert!(pod.read_store().meta(&at("")).unwrap().is_some());
        pod.write(|w| ensure_namespace(w, ROOT, WEBID)).unwrap();
        assert_eq!(
            pod.read_store().meta(&acl).unwrap().unwrap().version,
            first,
            "an ACL that exists is never rewritten"
        );
        let graph = NamedNodeRef::new_unchecked(&acl);
        assert_eq!(
            pod.read_store()
                .quads_for_pattern(None, None, None, Some(GraphNameRef::NamedNode(graph)))
                .count(),
            at_acl(&at(""), WEBID).len()
        );
    }
}
