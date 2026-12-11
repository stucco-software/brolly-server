//! Where ATProto records live in a pod (stage 4c, H0, H2): `/~/at/`, one
//! container per collection, named by its NSID, one RDF document per
//! record, named by its record key. Nothing else.
//!
//! [`AtLayout`] is the store guard that holds the namespace to that shape
//! (`brolly_store::reserved`): a record's position is `Reserved` (written
//! over XRPC, never by a Solid PUT, PATCH or DELETE), a collection container
//! is a `Collection`, and anything else under `/~/at/` is `Malformed`.
//! `/~/at/` itself is `Open`, and so is an auxiliary (`.acl`, `.meta`) of
//! `/~/at/`, a collection or a record, so the member's grants stay theirs
//! to write; an auxiliary of anything else under `/~/at/` is `Malformed`
//! with it. Everything outside `/~/at/` is `Open`: the rest of the pod is
//! the member's.
//!
//! The mapping is byte-exact: a collection's container is its NSID and a
//! record's document its record key, as the MST keys them, case and all.
//! Nothing is folded or refused for its case; `/~/at/App.Bsky.Feed.Post/`
//! is the collection `App.Bsky.Feed.Post`, whatever a lexicon would say.
//!
//! `/~/at/.acl` ([`at_acl`]) grants the owner everything and the public Read
//! on the namespace alone (`accessTo`, no `default`): the namespace lists
//! publicly, and each collection's own ACL ([`collection_acl`]) governs its
//! records.

use atrium_api::types::string::{Nsid, RecordKey};
use brolly_domain::vocab;
use brolly_identity::db::DbError;
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, Pod, PodRead, PodWrite};
use brolly_store::{StoreError, StoreManager};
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
/// when that is `/~/at/`, a collection or a record's position, so the
/// member's grants and descriptions stay theirs to write; `Malformed` when
/// that is no place in the namespace (`/~/at/com.example.meta` describes
/// `/~/at/com.example`, which can't exist).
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

/// A record's position, relative to a storage root, that any guard keeping
/// this layout reserves: the one probe every "is the guard installed?"
/// check asks about.
const PROBE: &str = "at/app.bsky.feed.post/3kaaaaaaaaaaa";

/// The probe under `root`.
fn probe(root: &str) -> String {
    format!("{root}{PROBE}")
}

/// Whether `pod`, whose storage root is `root`, has a guard that reserves
/// a record's position (H0). No guard reads every position `Open`, and a
/// writer that walked records on such a pod would skip every one:
/// relocation and resync refuse it. False, too, when `root` isn't the
/// pod's root.
pub fn pod_is_guarded(pod: &Pod, root: &str) -> Result<bool, StoreError> {
    Ok(pod.classify(&probe(root))? == Class::Reserved)
}

/// Whether `stores` hands its pods a guard that reserves a record's
/// position (H0), asked before any pod opens: the server refuses to start
/// without one.
pub fn stores_are_guarded(stores: &StoreManager) -> bool {
    let root = "https://probe.invalid/~/";
    stores.classify(root, &probe(root)) == Class::Reserved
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
    owner_and_public_read(at_container, webid, false)
}

/// A collection's ACL, `{container}.acl`: the owner may read, write and
/// control the collection and its records; anyone may read them.
/// `acl:accessTo` and `acl:default`, so every record inherits it. Absolute
/// IRIs, in the graph `{container}.acl`.
pub fn collection_acl(container: &str, webid: &str) -> Vec<Quad> {
    owner_and_public_read(container, webid, true)
}

/// The one shape both ACLs have: `#owner` (the WebID: Read, Write,
/// Control) and `#public` (`foaf:Agent`: Read), each `accessTo` the
/// container and, when `inherit`, its `default`.
fn owner_and_public_read(container: &str, webid: &str, inherit: bool) -> Vec<Quad> {
    let acl = format!("{container}.acl");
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
        add(term("accessTo"), NamedNode::new_unchecked(container));
        if inherit {
            add(term("default"), NamedNode::new_unchecked(container));
        }
        for &mode in modes {
            add(term("mode"), term(mode));
        }
    }
    quads
}

/// Write `grants` as `{container}.acl` unless an ACL is there: one that
/// exists is never rewritten (H0).
fn acl_if_absent(w: &mut PodWrite<'_>, container: &str, grants: &[Quad]) -> Result<(), StoreError> {
    let acl = format!("{container}.acl");
    if w.meta(&acl)?.is_none() {
        w.put(&acl, Content::Auxiliary(grants))?;
    }
    Ok(())
}

/// Make `/~/at/` and its ACL if they are missing, inside the caller's write:
/// genesis's layout, from Rollout 3 (H10), and relocation's. An ACL that
/// exists is never rewritten (H0).
pub fn ensure_namespace(w: &mut PodWrite<'_>, root: &str, webid: &str) -> Result<(), StoreError> {
    let at = at_container(root);
    if w.meta(&at)?.is_none() {
        w.put(&at, Content::Container(&[]))?;
    }
    acl_if_absent(w, &at, &at_acl(&at, webid))
}

/// What a collection the server lays out gets (relocation, an ATProto
/// write): [`ensure_namespace`], and the collection's ACL if it has none.
/// The collection container itself is the caller's. An ACL that exists is
/// never rewritten (H0).
pub fn ensure_collection(
    w: &mut PodWrite<'_>,
    root: &str,
    collection_container: &str,
    owner_webid: &str,
) -> Result<(), StoreError> {
    ensure_namespace(w, root, owner_webid)?;
    acl_if_absent(
        w,
        collection_container,
        &collection_acl(collection_container, owner_webid),
    )
}

/// What a collection a Solid client just made gets, in the same write (H0,
/// spec step 6): its ACL if it has none, and `/~/at/.acl` only when
/// `namespace_is_new`, that is when this same write made `/~/at/` on the way.
/// An older `/~/at/` with no ACL is the member's choice and stays that way.
/// An ACL that exists is never rewritten.
pub fn finish_new_collection(
    w: &mut PodWrite<'_>,
    root: &str,
    collection_container: &str,
    owner_webid: &str,
    namespace_is_new: bool,
) -> Result<(), StoreError> {
    acl_if_absent(
        w,
        collection_container,
        &collection_acl(collection_container, owner_webid),
    )?;
    if namespace_is_new {
        let at = at_container(root);
        acl_if_absent(w, &at, &at_acl(&at, owner_webid))?;
    }
    Ok(())
}

/// Milliseconds since the epoch on the store's clock, the one that stamps
/// `modified`, so the cutover compares with it.
pub fn now_ms() -> i64 {
    brolly_store::resources::now_ms()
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
    use brolly_store::resources::{Content, PodRead};
    use oxigraph::model::{GraphNameRef, NamedNodeRef};
    use std::collections::{BTreeMap, BTreeSet};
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
    fn the_guard_check_asks_one_probe_of_a_pod_or_of_the_stores() {
        let (_dir, pod) = pod();
        assert!(pod_is_guarded(&pod, ROOT).unwrap());
        assert!(
            !pod_is_guarded(&pod, "https://bob.brolly.test/~/").unwrap(),
            "another root's probe is outside this pod"
        );
        let dir = tempfile::tempdir().unwrap();
        let bare = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
        assert!(!stores_are_guarded(&bare));
        let unguarded = bare.pod(uuid::Uuid::new_v4()).unwrap();
        unguarded.write(|w| w.create_root(ROOT)).unwrap();
        assert!(!pod_is_guarded(&unguarded, ROOT).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let guarded = brolly_store::StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(Arc::new(AtLayout));
        assert!(stores_are_guarded(&guarded));
    }

    #[test]
    fn the_containers_are_named_from_the_root() {
        assert_eq!(at_container(ROOT), at(""));
        assert_eq!(
            collection_container(ROOT, "app.bsky.feed.post"),
            at("app.bsky.feed.post/")
        );
    }

    /// Each authorization in an ACL, by its fragment: its agent, its modes,
    /// what it is `accessTo`, and what it is `default` for.
    #[derive(Debug, Default, PartialEq, Eq)]
    struct Grant {
        agents: BTreeSet<String>,
        modes: BTreeSet<String>,
        access_to: BTreeSet<String>,
        default: BTreeSet<String>,
    }

    fn grants(quads: &[Quad], acl: &str) -> BTreeMap<String, Grant> {
        let mut by: BTreeMap<String, Grant> = BTreeMap::new();
        for q in quads {
            assert_eq!(q.graph_name.to_string(), format!("<{acl}>"));
            let subject = q.subject.to_string();
            let fragment = subject
                .trim_matches(['<', '>'])
                .strip_prefix(&format!("{acl}#"))
                .unwrap()
                .to_string();
            let grant = by.entry(fragment).or_default();
            let object = q.object.to_string().trim_matches(['<', '>']).to_string();
            let Some(local) = q.predicate.as_str().strip_prefix(vocab::ACL) else {
                assert_eq!(q.predicate.as_str(), vocab::RDF_TYPE);
                assert_eq!(object, format!("{}Authorization", vocab::ACL));
                continue;
            };
            match local {
                "agent" | "agentClass" => grant.agents.insert(object),
                "mode" => grant
                    .modes
                    .insert(object.strip_prefix(vocab::ACL).unwrap().to_string()),
                "accessTo" => grant.access_to.insert(object),
                "default" => grant.default.insert(object),
                other => panic!("unexpected acl:{other}"),
            };
        }
        by
    }

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_namespace_acl_grants_the_owner_everything_and_the_public_read_on_it_alone() {
        let container = at("");
        let by = grants(&at_acl(&container, WEBID), &at(".acl"));
        assert_eq!(by.len(), 2, "{by:?}");
        assert_eq!(
            by["owner"],
            Grant {
                agents: set(&[WEBID]),
                modes: set(&["Read", "Write", "Control"]),
                access_to: set(&[&container]),
                default: BTreeSet::new(),
            }
        );
        assert_eq!(
            by["public"],
            Grant {
                agents: set(&[vocab::FOAF_AGENT]),
                modes: set(&["Read"]),
                access_to: set(&[&container]),
                // Nothing under /~/at/ inherits from it: each collection
                // has its own.
                default: BTreeSet::new(),
            }
        );
    }

    #[test]
    fn a_collection_acl_grants_the_same_and_its_records_inherit_it() {
        let container = at("app.bsky.feed.post/");
        let acl = format!("{container}.acl");
        let quads = collection_acl(&container, WEBID);
        let by = grants(&quads, &acl);
        assert_eq!(by.len(), 2, "{by:?}");
        assert_eq!(
            by["owner"],
            Grant {
                agents: set(&[WEBID]),
                modes: set(&["Read", "Write", "Control"]),
                access_to: set(&[&container]),
                default: set(&[&container]),
            }
        );
        assert_eq!(
            by["public"],
            Grant {
                agents: set(&[vocab::FOAF_AGENT]),
                modes: set(&["Read"]),
                access_to: set(&[&container]),
                default: set(&[&container]),
            }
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

    fn version(pod: &Pod, resource: &str) -> Option<String> {
        pod.read_store()
            .meta(resource)
            .unwrap()
            .map(|meta| meta.version)
    }

    #[test]
    fn under_the_layout_an_auxiliary_is_written_only_beside_a_place_it_names() {
        let (_dir, pod) = pod();
        for path in ["foo/.acl", "readme.meta", "app.bsky.feed.post/a/b.acl"] {
            let resource = at(path);
            match pod.write(|w| w.put(&resource, Content::Auxiliary(&[])).map(|_| ())) {
                Err(StoreError::Malformed(named)) => assert_eq!(named, resource),
                other => panic!("{path}: {other:?}"),
            }
        }
        for path in [
            ".acl",
            "app.bsky.feed.post/.acl",
            "app.bsky.feed.post/3kaaaaaaaaaaa.meta",
        ] {
            let resource = at(path);
            pod.write(|w| w.put(&resource, Content::Auxiliary(&[])).map(|_| ()))
                .unwrap_or_else(|e| panic!("{path}: {e}"));
            assert!(version(&pod, &resource).is_some(), "{path}");
        }
    }

    #[test]
    fn ensure_collection_writes_the_collection_acl_and_the_namespace_once() {
        let (_dir, pod) = pod();
        let container = at("app.bsky.feed.post/");
        let acl = format!("{container}.acl");
        pod.write(|w| ensure_collection(w, ROOT, &container, WEBID))
            .unwrap();
        assert!(version(&pod, &at("")).is_some());
        let namespace = version(&pod, &at(".acl")).unwrap();
        let first = version(&pod, &acl).unwrap();
        let graph = NamedNodeRef::new_unchecked(&acl);
        assert_eq!(
            pod.read_store()
                .quads_for_pattern(None, None, None, Some(GraphNameRef::NamedNode(graph)))
                .count(),
            collection_acl(&container, WEBID).len()
        );
        pod.write(|w| ensure_collection(w, ROOT, &container, WEBID))
            .unwrap();
        assert_eq!(version(&pod, &acl).unwrap(), first, "never rewritten");
        assert_eq!(version(&pod, &at(".acl")).unwrap(), namespace);
    }

    #[test]
    fn a_new_collection_gets_the_namespace_acl_only_with_a_new_namespace() {
        let (_dir, pod) = pod();
        let c1 = at("app.bsky.feed.post/");
        let c2 = at("app.bsky.feed.like/");
        // The namespace is older than this write, and has no ACL: the
        // member's choice, kept.
        pod.write(|w| {
            w.put(&at(""), Content::Container(&[]))?;
            w.put(&c1, Content::Container(&[]))?;
            finish_new_collection(w, ROOT, &c1, WEBID, false)
        })
        .unwrap();
        assert!(version(&pod, &format!("{c1}.acl")).is_some());
        assert!(version(&pod, &at(".acl")).is_none(), "the member's choice");
        // This write made the namespace too: it gets its ACL.
        pod.write(|w| {
            w.remove(&c1)?;
            w.remove(&format!("{c1}.acl"))?;
            w.remove(&at(""))?;
            w.put(&c2, Content::Container(&[]))?;
            finish_new_collection(w, ROOT, &c2, WEBID, true)
        })
        .unwrap();
        assert!(version(&pod, &format!("{c2}.acl")).is_some());
        let namespace = version(&pod, &at(".acl")).unwrap();
        // An ACL that exists is never rewritten.
        pod.write(|w| finish_new_collection(w, ROOT, &c2, WEBID, true))
            .unwrap();
        assert_eq!(version(&pod, &at(".acl")).unwrap(), namespace);
    }

    #[test]
    fn the_cutover_clock_is_the_stores() {
        let before = brolly_store::resources::now_ms();
        let now = now_ms();
        assert!(before <= now && now <= brolly_store::resources::now_ms());
    }
}
