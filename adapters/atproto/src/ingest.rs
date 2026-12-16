//! Records into the pod: each record **is** a resource, faithful always,
//! canonical where the type is mapped.
//!
//! This is D7's two layers at the ATProtocol edge, and the reason **any**
//! lexicon can be ingested without anyone writing a mapping first.
//!
//! * **Faithful** quads use predicates derived from the record's own `$type`
//!   (`at://app.bsky.feed.post#text`), so every lexicon gets its own term
//!   space. The predecessor flattened all of them into
//!   `urn:atproto:field:text`, which silently merged `app.bsky.feed.post#text`
//!   with `site.standard.doc#text` — two unrelated lexicons writing over each
//!   other in one pod. They are the content of the resource
//!   `{root}at/{collection}/{rkey}` (ADR 0022; stage 4b, H1; stage 4c, H0):
//!   `at://{did}/{c}/{r}` maps to it by the identity function on `{c}/{r}`,
//!   so a Solid app reads, lists and governs records like any other
//!   document. Only this module writes them, through the store guard's
//!   record writers (`PodWrite::put_record`, `PodWrite::remove_record`).
//! * **Canonical** triples are asserted onto the member's WebID for the handful
//!   of types in the mapping table (D8), so a profile written through
//!   ATProtocol lands on the same node the Solid and ActivityPub writers use.
//!
//! Unmapped is the normal case, not an error. Most of the network is lexicons
//! we have never seen, and the point of the faithful layer is that they cost
//! nothing to accept.

use atrium_api::types::string::Nsid;
use brolly_domain::{canonical, faithful, vocab};
use brolly_store::StoreError;
use brolly_store::resources::{Content, Pod, PodRead, PodWrite};
use oxigraph::model::{
    GraphName, GraphNameRef, Literal, NamedNode, NamedNodeRef, NamedOrBlankNodeRef, Quad, Term,
};
use serde_json::Value;

use crate::layout;
use crate::profile::{self, Field};

#[derive(Debug)]
pub enum IngestError {
    /// A record with no `$type` cannot name its own term space, so its fields
    /// have nowhere to land that would not collide with another lexicon's.
    NoType,
    /// The IRI is not `{root}at/{collection}/{rkey}`: nothing above it to be
    /// its collection container.
    NotARecordResource(String),
    Encode(faithful::FaithfulError),
    Store(StoreError),
}

impl std::fmt::Display for IngestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IngestError::NoType => write!(f, "record has no $type"),
            IngestError::NotARecordResource(r) => write!(f, "{r} is not a record's resource"),
            IngestError::Encode(e) => write!(f, "encode: {e}"),
            IngestError::Store(e) => write!(f, "store: {e}"),
        }
    }
}

impl std::error::Error for IngestError {}

impl From<faithful::FaithfulError> for IngestError {
    fn from(e: faithful::FaithfulError) -> Self {
        IngestError::Encode(e)
    }
}

impl From<StoreError> for IngestError {
    fn from(e: StoreError) -> Self {
        IngestError::Store(e)
    }
}

/// Run `f` in one pod write that commits **only if `f` succeeds**, and give
/// back `f`'s own error.
///
/// `Pod::write` commits whenever its closure returns `Ok`, so a closure that
/// returned `Ok(ingest(…))` committed whatever `ingest` had done before it
/// failed — a record put without its new container's ACL, after which the ACL
/// is never created (the container exists). Every ingest goes through here:
/// the error aborts the transaction, and the caller still sees which
/// `IngestError` it was.
pub fn in_one_write<T>(
    pod: &Pod,
    f: impl FnOnce(&mut PodWrite<'_>) -> Result<T, IngestError>,
) -> Result<T, IngestError> {
    let mut refused = None;
    let written = pod.write(|w| {
        f(w).map_err(|e| {
            let abort = StoreError::Invalid(e.to_string());
            refused = Some(e);
            abort
        })
    });
    match (written, refused) {
        (Ok(value), _) => Ok(value),
        (Err(_), Some(e)) => Err(e),
        (Err(e), None) => Err(IngestError::Store(e)),
    }
}

/// The AT-URI naming a record on the wire: `at://<did>/<collection>/<rkey>`.
///
/// **The DID, not the handle** (D11): handles are rented and change, and an
/// AT-URI built on one stops resolving the moment its owner renames. Every wire
/// format gets `did:plc:` from the first commit so there is no migration later.
/// Nothing in the pod is named by it any more (stage 4b, H1).
pub fn at_uri(did: &str, collection: &str, rkey: &str) -> String {
    format!("at://{did}/{collection}/{rkey}")
}

/// The resource a record is: `{root}at/{collection}/{rkey}` (ADR 0022;
/// stage 4b, H1; stage 4c, H0). `root` is the member's storage root, ending
/// in `/`.
pub fn resource_iri(root: &str, collection: &str, rkey: &str) -> String {
    format!("{}{rkey}", layout::collection_container(root, collection))
}

/// The record type, which is also its term space.
pub fn record_type(record: &Value) -> Option<&str> {
    record.get("$type")?.as_str()
}

/// The collection container holding `resource`: everything up to its last `/`.
fn container_of(resource: &str) -> Result<&str, IngestError> {
    resource
        .rfind('/')
        .map(|cut| resource.split_at(cut + 1).0)
        .filter(|container| container.len() < resource.len())
        .ok_or_else(|| IngestError::NotARecordResource(resource.to_string()))
}

/// Write a record into the pod as its resource, with the canonical triples.
///
/// Returns the number of quads stored.
///
/// The two layers land in **different graphs**, and that separation is the
/// whole of D8 working:
///
/// * Faithful quads are the resource `resource`'s content ([`write_resource`]),
///   so a delete removes exactly one record and a Solid app can GET it.
/// * Canonical quads go in the member's **profile document** graph, asserted
///   onto their WebID — because that is where `profile::read` looks, and
///   `profile::read` is what the ActivityPub actor builder and the Mastodon
///   account projection both call.
pub fn ingest(
    w: &mut PodWrite<'_>,
    record: &Value,
    resource: &str,
    webid: &str,
    profile_document: &str,
    media: bool,
) -> Result<usize, IngestError> {
    let lexicon = record_type(record).ok_or(IngestError::NoType)?;
    let stored = put_resource(w, record, lexicon, resource, webid, media)?;
    // Canonical: only for mapped types, onto the WebID, in the profile
    // document — a *shared* node in the graph every protocol already reads,
    // outside the storage root.
    let canonical = canonical::assert_onto(
        record,
        lexicon,
        &NamedNode::new_unchecked(webid),
        &NamedNode::new_unchecked(profile_document),
    );
    w.insert(&canonical)?;
    Ok(stored + canonical.len())
}

/// The owner's profile fields and the WebID predicates they land on
/// (one-profile spec, P3): `canonical`'s profile mapping, from the same
/// `brolly_domain::vocab` constants the Solid adapter's `profile::write`
/// replaces, so neither adapter depends on the other.
pub(crate) const PROFILE_FIELDS: [(Field, &str); 2] = [
    (Field::DisplayName, vocab::FOAF_NAME),
    (Field::Description, vocab::VCARD_NOTE),
];

/// The WebID's literal values for `predicate` in the profile document, in
/// index order (the order `profile::read` sees), whatever their datatype or
/// language. A drifted profile may hold several. A non-literal object is no
/// name or bio, and is left alone.
pub fn profile_literals(
    r: &impl PodRead,
    webid: &str,
    predicate: &str,
    document: &str,
) -> Result<Vec<Quad>, StoreError> {
    r.quads_for_pattern(
        Some(NamedOrBlankNodeRef::NamedNode(NamedNodeRef::new_unchecked(
            webid,
        ))),
        Some(NamedNodeRef::new_unchecked(predicate)),
        None,
        Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
            document,
        ))),
    )
    .filter_map(|found| match found {
        Ok(quad) if matches!(quad.object, Term::Literal(_)) => Some(Ok(quad)),
        Ok(_) => None,
        Err(e) => Some(Err(StoreError::Backend(e.to_string()))),
    })
    .collect()
}

/// A literal's lexical form; `""` for any other object.
pub fn lexical(quad: &Quad) -> &str {
    match &quad.object {
        Term::Literal(literal) => literal.value(),
        _ => "",
    }
}

/// A profile record's text for `field`; `""` when absent or not a string.
fn field_text(record: &Value, field: Field) -> &str {
    record
        .get(field.key())
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// The owner's `profile/self` reaching the WebID (one-profile spec, P3):
/// replace, unless the incoming value is not news. For each mapped field,
/// inside the caller's `PodWrite`, before the record's resource is put:
///
/// 1. read the WebID's current literals for the predicate;
/// 2. leave them alone when (a) the incoming field equals that field in
///    `prior`, the resource this write replaces (a Bluesky app writing back
///    what it read), or (b) it is what the projection makes of a current
///    value (Brolly's shortened copy, which keeps a long bio whole);
/// 3. otherwise remove every literal for the predicate and assert the
///    incoming value, trimmed. Absent or blank leaves no value: the member
///    cleared it in Bluesky.
///
/// A record of another type is no profile: nothing happens.
///
/// With `media` (stage 4d, P8; `Some(storage root)` when `MEDIA_SYNC` is
/// on), the record's `avatar` and `banner` land on `foaf:depiction` and
/// `as:image` by the same rules: not news when they repeat `prior`'s ref or
/// our own projection of the current target; otherwise the predicate points
/// at the upload holding the ref's bytes (newest marked upload first), or
/// is cleared when the field is absent. A ref whose bytes the pod doesn't
/// hold leaves the WebID alone.
pub fn land_profile(
    w: &mut PodWrite<'_>,
    record: &Value,
    prior: Option<&Value>,
    webid: &str,
    document: &str,
    media: Option<&str>,
) -> Result<(), IngestError> {
    if record_type(record) != Some(profile::COLLECTION) {
        return Ok(());
    }
    for (field, predicate) in PROFILE_FIELDS {
        let incoming = field_text(record, field);
        if prior.is_some_and(|prior| field_text(prior, field) == incoming) {
            continue;
        }
        let current = profile_literals(&*w, webid, predicate, document)?;
        if current
            .iter()
            .any(|quad| profile::is_projection_of(incoming, lexical(quad), field))
        {
            continue;
        }
        w.remove_quads(&current)?;
        let value = incoming.trim();
        if !value.is_empty() {
            w.insert(&[Quad::new(
                NamedNode::new_unchecked(webid),
                NamedNode::new_unchecked(predicate),
                Literal::new_simple_literal(value),
                GraphName::NamedNode(NamedNode::new_unchecked(document)),
            )])?;
        }
    }
    let Some(root) = media else {
        return Ok(());
    };
    for (key, predicate) in [
        ("avatar", vocab::FOAF_DEPICTION),
        ("banner", vocab::AS2_IMAGE),
    ] {
        let cid_in = |v: Option<&Value>| v.and_then(|r| r.get(key)).and_then(blob_cid);
        let incoming = cid_in(Some(record));
        // 2a. Not news: what the prior record already said.
        if prior.is_some() && incoming == cid_in(prior) {
            continue;
        }
        // 2b. Our own projection (absent equals absent).
        let current = iri_objects(&*w, webid, predicate, document)?;
        let projected = current
            .first()
            .and_then(|t| profile::media_ref(&*w, t, root).ok())
            .map(|r| r.cid);
        if incoming == projected {
            continue;
        }
        // 3. Replace, or clear.
        let target = match &incoming {
            None => None,
            Some(cid) => {
                let Some(digest) = crate::blob::digest_of(cid) else {
                    continue;
                };
                match upload_for(&*w, root, &digest)? {
                    Some(iri) => Some(iri),
                    None => {
                        tracing::warn!(webid, cid = %cid, "a Bluesky profile names a blob the pod doesn't hold; the WebID is left alone");
                        continue;
                    }
                }
            }
        };
        w.remove_quads(&all_quads(&*w, webid, predicate, document)?)?;
        if let Some(iri) = target {
            w.insert(&[Quad::new(
                NamedNode::new_unchecked(webid),
                NamedNode::new_unchecked(predicate),
                NamedNode::new_unchecked(iri),
                GraphName::NamedNode(NamedNode::new_unchecked(document)),
            )])?;
        }
    }
    Ok(())
}

/// A blob field's CID: `v["ref"]["$link"]` when `v["$type"] == "blob"`.
fn blob_cid(v: &Value) -> Option<String> {
    if v.get("$type").and_then(Value::as_str) != Some("blob") {
        return None;
    }
    v.get("ref")?.get("$link")?.as_str().map(str::to_string)
}

/// Every `<webid> predicate ?o` quad in the profile document.
fn all_quads(
    r: &impl PodRead,
    webid: &str,
    predicate: &str,
    document: &str,
) -> Result<Vec<Quad>, StoreError> {
    r.quads_for_pattern(
        Some(NamedOrBlankNodeRef::NamedNode(NamedNodeRef::new_unchecked(
            webid,
        ))),
        Some(NamedNodeRef::new_unchecked(predicate)),
        None,
        Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
            document,
        ))),
    )
    .map(|found| found.map_err(|e| StoreError::Backend(e.to_string())))
    .collect()
}

/// The IRI objects of `<webid> predicate ?o`, in index order.
fn iri_objects(
    r: &impl PodRead,
    webid: &str,
    predicate: &str,
    document: &str,
) -> Result<Vec<String>, StoreError> {
    Ok(all_quads(r, webid, predicate, document)?
        .into_iter()
        .filter_map(|quad| match quad.object {
            Term::NamedNode(node) => Some(node.into_string()),
            _ => None,
        })
        .collect())
}

/// The file whose bytes are `digest`: the newest marked upload directly in
/// `/~/media/`, else the first holder, else `None`.
fn upload_for(r: &impl PodRead, root: &str, digest: &str) -> Result<Option<String>, StoreError> {
    let holders = r.resources_with_digest(digest)?;
    let mut newest: Option<(Option<time::OffsetDateTime>, String)> = None;
    for iri in &holders {
        if !brolly_store::media::in_media(root, iri) {
            continue;
        }
        let Some(mark) = brolly_store::media::mark(r, iri)? else {
            continue;
        };
        if newest.as_ref().is_none_or(|(at, _)| mark.uploaded_at > *at) {
            newest = Some((mark.uploaded_at, iri.clone()));
        }
    }
    Ok(newest
        .map(|(_, iri)| iri)
        .or_else(|| holders.into_iter().next()))
}

/// [`ingest`] for the owner's `profile/self` with one profile on: the
/// resource's current content is `prior`, the WebID is landed by
/// [`land_profile`], then the record is put, all in `w`.
pub fn ingest_profile(
    w: &mut PodWrite<'_>,
    record: &Value,
    resource: &str,
    webid: &str,
    profile_document: &str,
    media: bool,
) -> Result<usize, IngestError> {
    let lexicon = record_type(record).ok_or(IngestError::NoType)?;
    let prior = read(&*w, resource);
    let root = media.then(|| root_of(resource)).transpose()?;
    land_profile(w, record, prior.as_ref(), webid, profile_document, root)?;
    put_resource(w, record, lexicon, resource, webid, media)
}

/// Put a record's faithful encoding as the resource `resource` — and, when
/// its collection container is new, the container's ACL (stage 4b, H1, H3).
/// No canonical triples: what `brolly-admin atproto resync` writes (H7),
/// which must not re-assert a profile onto a WebID the member has since
/// changed.
///
/// `put_record` replaces the content, records the kind, a new modified time
/// and version, and creates `{root}at/{collection}/` and its containment if
/// missing. A `.acl`/`.meta` the member made for the record is untouched.
///
/// The ACL rule: if neither the container nor its ACL existed before this
/// write, put [`collection_acl`] beside it. An existing container keeps
/// whatever ACL it has, or none, and an ACL the member put before the
/// container existed is theirs; brolly never rewrites an ACL (Decision E).
/// Every record write also makes `/~/at/` if it is missing, and
/// `/~/at/.acl` ([`layout::at_acl`]) if that is, as relocation and genesis
/// do; an existing one is never rewritten.
pub fn write_resource(
    w: &mut PodWrite<'_>,
    record: &Value,
    resource: &str,
    webid: &str,
    media: bool,
) -> Result<usize, IngestError> {
    let lexicon = record_type(record).ok_or(IngestError::NoType)?;
    put_resource(w, record, lexicon, resource, webid, media)
}

/// [`write_resource`] with the record's `$type` already read. The record
/// goes in through `put_record`, the guard's record writer (stage 4c, H0);
/// a new collection gets its ACL, and `/~/at/` its ACL if it has none
/// ([`layout::ensure_namespace`], the rule relocation and genesis keep), in
/// the same write.
///
/// With `media` (stage 4d, `MEDIA_SYNC`), every blob the record names makes
/// its marked uploads in `/~/media/` public ([`grant_public`]).
fn put_resource(
    w: &mut PodWrite<'_>,
    record: &Value,
    lexicon: &str,
    resource: &str,
    webid: &str,
    media: bool,
) -> Result<usize, IngestError> {
    let root = root_of(resource)?;
    let container = container_of(resource)?;
    layout::ensure_namespace(w, root, webid)?;
    let acl = format!("{container}.acl");
    let new_collection = w.meta(container)?.is_none() && w.meta(&acl)?.is_none();
    let quads = encode(record, lexicon, resource)?;
    w.put_record(resource, &quads)?;
    if new_collection {
        w.put(&acl, Content::Auxiliary(&collection_acl(container, webid)))?;
    }
    if media {
        for blob in crate::blob::refs(record) {
            grant_public(w, root, webid, &blob.digest)?;
        }
    }
    Ok(quads.len())
}

/// The storage root a record's resource `{root}at/{collection}/{rkey}` is in.
pub fn root_of(resource: &str) -> Result<&str, IngestError> {
    let container = container_of(resource)?;
    let namespace = container_of(container.strip_suffix('/').unwrap_or(container))?;
    namespace
        .strip_suffix(layout::AT)
        .ok_or_else(|| IngestError::NotARecordResource(resource.to_string()))
}

/// A record naming a blob makes its marked uploads in /~/media/ public,
/// once (spec P7, D12): never an unmarked file, never an existing `.acl`.
fn grant_public(
    w: &mut PodWrite<'_>,
    root: &str,
    webid: &str,
    digest: &str,
) -> Result<(), IngestError> {
    for iri in w.resources_with_digest(digest)? {
        if !brolly_store::media::in_media(root, &iri)
            || brolly_store::media::mark(&*w, &iri)?.is_none()
        {
            continue;
        }
        let acl = format!("{iri}.acl");
        if w.meta(&acl)?.is_none() {
            w.put(
                &acl,
                Content::Auxiliary(&brolly_store::media::public_acl(&iri, webid)),
            )?;
        }
    }
    Ok(())
}

/// A record's faithful encoding as the content of `resource`: what
/// [`write_resource`] puts, for a writer that puts it itself (relocation,
/// stage 4c, H10).
pub fn record_quads(record: &Value, resource: &str) -> Result<Vec<Quad>, IngestError> {
    let lexicon = record_type(record).ok_or(IngestError::NoType)?;
    encode(record, lexicon, resource)
}

/// [`record_quads`] with the record's `$type` already read.
fn encode(record: &Value, lexicon: &str, resource: &str) -> Result<Vec<Quad>, IngestError> {
    let (subject, graph) = faithful::resource_nodes(resource);
    Ok(faithful::encode(record, &subject, &graph, lexicon)?)
}

/// Remove a deleted record's resource (stage 4b, H2): `true` if one was
/// there. Refuses — [`IngestError::NotARecordResource`] — anything that is
/// not a direct member `{root}at/{collection}/{rkey}` of a collection
/// container (`root` is the storage root; the collection a valid NSID; the
/// rkey neither `.` nor `..`), and any auxiliary (`.acl`, `.meta`), so a
/// delete can never take a container, an ACL, or a resource elsewhere in
/// the pod with it. Through `remove_record` (stage 4c, H0), whose guard
/// refuses the same again; these checks stay so the refusal is this
/// module's own error, and holds on a pod with no guard.
pub fn remove_resource(
    w: &mut PodWrite<'_>,
    root: &str,
    resource: &str,
) -> Result<bool, IngestError> {
    let not_a_record = || IngestError::NotARecordResource(resource.to_string());
    let (collection, rkey) = resource
        .strip_prefix(layout::at_container(root).as_str())
        .and_then(|rest| rest.split_once('/'))
        .ok_or_else(not_a_record)?;
    if Nsid::new(collection.to_string()).is_err()
        || rkey.is_empty()
        || rkey == "."
        || rkey == ".."
        || rkey.contains('/')
        || rkey.ends_with(".acl")
        || rkey.ends_with(".meta")
    {
        return Err(not_a_record());
    }
    Ok(w.remove_record(resource)?)
}

/// A new collection container's ACL (stage 4b, H3): the owner may read, write
/// and control; anyone may read. Both grants carry `acl:accessTo` and
/// `acl:default`, so they reach every record. The owner grant must be here:
/// WAC's closest ACL governs alone (`authz/src/wac.rs`). Absolute IRIs, in
/// the graph `{container}.acl`. Built by [`crate::layout::collection_acl`],
/// the one builder it shares with `/~/at/.acl` (stage 4c).
pub fn collection_acl(container: &str, webid: &str) -> Vec<Quad> {
    crate::layout::collection_acl(container, webid)
}

/// Read a record back out of the pod, as the wire format it arrived in.
pub fn read(store: &impl PodRead, resource: &str) -> Option<Value> {
    brolly_store::collection::read_record(store, resource)
}

#[cfg(test)]
mod tests {
    use super::*;
    use brolly_domain::vocab;
    use brolly_store::resources::Kind;
    use oxigraph::model::{GraphNameRef, NamedNodeRef, NamedOrBlankNodeRef, TermRef};
    use serde_json::json;

    const DID: &str = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";
    const ROOT: &str = "https://alice.brolly.test/~/";
    const AT: &str = "https://alice.brolly.test/~/at/";
    const WEBID: &str = "https://alice.brolly.test/profile#me";
    const PROFILE: &str = "https://alice.brolly.test/profile";

    /// A pod with a storage root: `put` writes nothing under none.
    fn store() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(std::sync::Arc::new(crate::layout::AtLayout));
        let store = manager.pod(uuid::Uuid::new_v4()).unwrap();
        store.write(|w| w.create_root(ROOT)).unwrap();
        (dir, store)
    }

    fn resource(collection: &str, rkey: &str) -> String {
        resource_iri(ROOT, collection, rkey)
    }

    /// Ingest in one write, as `xrpc.rs` does.
    fn put(store: &Pod, record: &Value, resource: &str) -> Result<usize, IngestError> {
        in_one_write(store, |w| {
            ingest(w, record, resource, WEBID, PROFILE, false)
        })
    }

    /// Is this exact IRI-valued triple in `graph`?
    fn holds(store: &Pod, s: &str, p: &str, o: &str, graph: &str) -> bool {
        store
            .read_store()
            .quads_for_pattern(
                Some(NamedOrBlankNodeRef::NamedNode(NamedNodeRef::new_unchecked(
                    s,
                ))),
                Some(NamedNodeRef::new_unchecked(p)),
                Some(TermRef::NamedNode(NamedNodeRef::new_unchecked(o))),
                Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(graph))),
            )
            .next()
            .is_some()
    }

    fn acl(term: &str) -> String {
        format!("{}{term}", vocab::ACL)
    }

    #[test]
    fn an_unmapped_lexicon_ingests_without_a_mapping() {
        // The whole point. Most of the network is lexicons we have never seen,
        // and they must cost nothing to accept.
        let (_dir, store) = store();
        let record = json!({
            "$type": "site.standard.doc",
            "text": "from a lexicon nobody mapped",
            "createdAt": "2026-08-26T12:00:00Z",
        });
        let uri = resource("site.standard.doc", "3kaaa");

        let written = put(&store, &record, &uri).expect("ingest");
        assert!(written > 0);
        assert_eq!(read(&store.read_store(), &uri), Some(record));
    }

    #[test]
    fn two_lexicons_sharing_a_field_name_do_not_collide() {
        // The predecessor's actual bug: both became `urn:atproto:field:text`
        // and one silently overwrote the other.
        let (_dir, store) = store();

        let bsky = resource("app.bsky.feed.post", "3kaaa");
        let doc = resource("site.standard.doc", "3kbbb");

        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "the bsky one"}),
            &bsky,
        )
        .unwrap();
        put(
            &store,
            &json!({"$type": "site.standard.doc", "text": "the other one"}),
            &doc,
        )
        .unwrap();

        assert_eq!(
            read(&store.read_store(), &bsky).unwrap()["text"],
            "the bsky one"
        );
        assert_eq!(
            read(&store.read_store(), &doc).unwrap()["text"],
            "the other one"
        );
    }

    #[test]
    fn the_predicates_carry_their_own_lexicon() {
        // What actually prevents the collision above, asserted directly rather
        // than inferred from the records surviving.
        let bsky = brolly_domain::nsid::predicate("app.bsky.feed.post", "text");
        let doc = brolly_domain::nsid::predicate("site.standard.doc", "text");
        assert_ne!(bsky, doc);
        assert!(bsky.contains("app.bsky.feed.post"));
    }

    #[test]
    fn nested_structure_survives_verbatim() {
        // A faithful layer that flattens is not faithful. This is also what
        // makes `rawJson` unnecessary.
        let (_dir, store) = store();
        let record = json!({
            "$type": "site.standard.doc",
            "nested": {"depth": 2, "list": [1, 2, 3], "inner": {"flag": true}},
            "empty_object": {},
            "empty_list": [],
            "null_field": null,
        });
        let uri = resource("site.standard.doc", "3kaaa");

        put(&store, &record, &uri).unwrap();
        assert_eq!(read(&store.read_store(), &uri), Some(record));
    }

    #[test]
    fn a_record_without_a_type_is_refused() {
        // With no `$type` there is no term space, so its fields would have to
        // land somewhere shared — which is the collision this design exists to
        // prevent.
        let (_dir, store) = store();
        let uri = resource("site.standard.doc", "3kaaa");
        assert!(matches!(
            put(&store, &json!({"text": "orphan"}), &uri),
            Err(IngestError::NoType)
        ));
        assert_eq!(store.read_store().meta(&uri).unwrap(), None);
    }

    #[test]
    fn a_mapped_type_also_asserts_onto_the_webid() {
        // D8: the ATProtocol profile writer lands on the same node the Solid
        // and ActivityPub writers use, so there is nothing to join.
        let (_dir, store) = store();
        let record = json!({
            "$type": "app.bsky.actor.profile",
            "displayName": "Alice Example",
        });
        let uri = resource("app.bsky.actor.profile", "self");

        put(&store, &record, &uri).unwrap();

        // Read the way `profile::read` does — subject WebID, graph profile
        // document — so this asserts the integration and not just that some
        // triple exists somewhere.
        let name = brolly_store::collection::literal_in(
            &store.read_store(),
            WEBID,
            brolly_domain::vocab::FOAF_NAME,
            PROFILE,
        );
        assert_eq!(
            name.as_deref(),
            Some("Alice Example"),
            "a mapped profile must assert onto the shared WebID node"
        );
    }

    #[test]
    fn an_unmapped_type_asserts_nothing_canonical_and_that_is_fine() {
        let (_dir, store) = store();
        let uri = resource("site.standard.doc", "3kaaa");
        put(
            &store,
            &json!({"$type": "site.standard.doc", "displayName": "not a profile"}),
            &uri,
        )
        .expect("unmapped is the normal case, not an error");

        assert_eq!(
            brolly_store::collection::literal_in(
                &store.read_store(),
                WEBID,
                brolly_domain::vocab::FOAF_NAME,
                PROFILE
            ),
            None,
            "an unmapped lexicon must not write onto the WebID"
        );
    }

    #[test]
    fn an_at_uri_names_the_did_not_the_handle() {
        // D11. A handle is rented; an AT-URI built on one stops resolving the
        // moment its owner renames.
        let uri = at_uri(DID, "app.bsky.feed.post", "3kaaa");
        assert_eq!(
            uri,
            "at://did:plc:aaaaaaaaaaaaaaaaaaaaaaaa/app.bsky.feed.post/3kaaa"
        );
        assert!(uri.starts_with("at://did:"));
    }

    #[test]
    fn each_record_lands_in_its_own_graph() {
        // So a delete clears exactly one record — and each is a member of its
        // collection container, which lists both (H1).
        let (_dir, store) = store();
        let first = resource("app.bsky.feed.post", "3kaaa");
        let second = resource("app.bsky.feed.post", "3kbbb");

        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "one"}),
            &first,
        )
        .unwrap();
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "two"}),
            &second,
        )
        .unwrap();

        assert_eq!(read(&store.read_store(), &first).unwrap()["text"], "one");
        assert_eq!(read(&store.read_store(), &second).unwrap()["text"], "two");
        assert_eq!(
            store
                .read_store()
                .members(&format!("{AT}app.bsky.feed.post/"))
                .unwrap(),
            vec![first, second]
        );
    }

    #[test]
    fn a_record_is_a_resource_and_no_at_graph() {
        let (_dir, store) = store();
        let record = json!({"$type": "app.bsky.feed.post", "text": "hi"});
        let uri = resource("app.bsky.feed.post", "3kaaa");
        put(&store, &record, &uri).unwrap();

        let meta = store
            .read_store()
            .meta(&uri)
            .unwrap()
            .expect("recorded as a resource");
        assert_eq!(meta.kind, Kind::RdfSource);
        assert_eq!(
            read(
                &store.read_store(),
                &at_uri(DID, "app.bsky.feed.post", "3kaaa")
            ),
            None
        );
    }

    #[test]
    fn an_update_replaces_the_resource_under_a_new_version() {
        let (_dir, store) = store();
        let uri = resource("app.bsky.feed.post", "3kaaa");
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "old", "gone": true}),
            &uri,
        )
        .unwrap();
        let before = store.read_store().meta(&uri).unwrap().unwrap().version;

        let replacement = json!({"$type": "app.bsky.feed.post", "text": "new"});
        put(&store, &replacement, &uri).unwrap();
        assert_eq!(
            read(&store.read_store(), &uri),
            Some(replacement),
            "replaced, not merged"
        );
        assert_ne!(
            store.read_store().meta(&uri).unwrap().unwrap().version,
            before
        );
    }

    #[test]
    fn a_new_collection_gets_an_owner_grant_and_a_public_read_once() {
        let (_dir, store) = store();
        let container = format!("{AT}app.bsky.feed.post/");
        let acl_iri = format!("{container}.acl");
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "one"}),
            &resource("app.bsky.feed.post", "3kaaa"),
        )
        .unwrap();

        let meta = store
            .read_store()
            .meta(&acl_iri)
            .unwrap()
            .expect("the collection's ACL");
        assert_eq!(meta.kind, Kind::Auxiliary);
        let owner = format!("{acl_iri}#owner");
        let public = format!("{acl_iri}#public");
        assert!(holds(&store, &owner, &acl("agent"), WEBID, &acl_iri));
        for mode in ["Read", "Write", "Control"] {
            assert!(
                holds(&store, &owner, &acl("mode"), &acl(mode), &acl_iri),
                "{mode}"
            );
        }
        assert!(holds(
            &store,
            &public,
            &acl("agentClass"),
            vocab::FOAF_AGENT,
            &acl_iri
        ));
        assert!(holds(&store, &public, &acl("mode"), &acl("Read"), &acl_iri));
        assert!(!holds(
            &store,
            &public,
            &acl("mode"),
            &acl("Write"),
            &acl_iri
        ));
        for auth in [&owner, &public] {
            assert!(holds(&store, auth, &acl("accessTo"), &container, &acl_iri));
            assert!(holds(&store, auth, &acl("default"), &container, &acl_iri));
        }

        // A second record leaves the ACL alone: created once (Decision E).
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "two"}),
            &resource("app.bsky.feed.post", "3kbbb"),
        )
        .unwrap();
        assert_eq!(
            store.read_store().meta(&acl_iri).unwrap().unwrap().version,
            meta.version
        );
    }

    #[test]
    fn a_container_that_already_existed_keeps_its_own_acl_or_none() {
        // The member made the folder first: brolly adds no ACL to it.
        let (_dir, store) = store();
        store
            .write(|w| w.put(&format!("{AT}com.example.notes/"), Content::Container(&[])))
            .unwrap();
        put(
            &store,
            &json!({"$type": "com.example.notes", "x": 1}),
            &resource("com.example.notes", "3kaaa"),
        )
        .unwrap();
        assert_eq!(
            store
                .read_store()
                .meta(&format!("{AT}com.example.notes/.acl"))
                .unwrap(),
            None
        );

        // The member rewrote the ACL brolly made: the next write keeps theirs.
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "one"}),
            &resource("app.bsky.feed.post", "3kaaa"),
        )
        .unwrap();
        let acl_iri = format!("{AT}app.bsky.feed.post/.acl");
        let theirs: Vec<Quad> = collection_acl(&format!("{AT}app.bsky.feed.post/"), WEBID)
            .into_iter()
            .filter(|q| q.subject.to_string().contains("#owner"))
            .collect();
        store
            .write(|w| w.put(&acl_iri, Content::Auxiliary(&theirs)))
            .unwrap();
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "two"}),
            &resource("app.bsky.feed.post", "3kbbb"),
        )
        .unwrap();
        assert!(!holds(
            &store,
            &format!("{acl_iri}#public"),
            &acl("agentClass"),
            vocab::FOAF_AGENT,
            &acl_iri
        ));
    }

    #[test]
    fn an_acl_made_before_its_container_is_kept() {
        // A member can PUT `{collection}/.acl` before the container exists;
        // the first record write must not replace it (Decision E).
        let (_dir, store) = store();
        let container = format!("{AT}com.example.thing/");
        let acl_iri = format!("{container}.acl");
        let theirs: Vec<Quad> = collection_acl(&container, WEBID)
            .into_iter()
            .filter(|q| q.subject.to_string().contains("#owner"))
            .collect();
        store
            .write(|w| w.put(&acl_iri, Content::Auxiliary(&theirs)).map(|_| ()))
            .unwrap();
        let before = store.read_store().meta(&acl_iri).unwrap().unwrap();
        put(
            &store,
            &json!({"$type": "com.example.thing", "x": 1}),
            &resource("com.example.thing", "3kaaa"),
        )
        .unwrap();
        assert_eq!(
            store.read_store().meta(&acl_iri).unwrap().unwrap().version,
            before.version
        );
        assert!(!holds(
            &store,
            &format!("{acl_iri}#public"),
            &acl("agentClass"),
            vocab::FOAF_AGENT,
            &acl_iri
        ));
    }

    #[test]
    fn remove_resource_removes_a_record_and_nothing_else() {
        let (_dir, store) = store();
        let uri = resource("com.example.thing", "3kaaa");
        put(&store, &json!({"$type": "com.example.thing", "x": 1}), &uri).unwrap();
        let acl_iri = format!("{AT}com.example.thing/.acl");
        for refused in [
            acl_iri.clone(),
            format!("{AT}com.example.thing/3kaaa.meta"),
            format!("{AT}com.example.thing/"),
            format!("{AT}com.example.thing"),
            format!("{AT}com.example.thing/sub/3kaaa"),
            format!("{ROOT}3kaaa"),
            format!("{ROOT}settings/3kaaa"),
            format!("{AT}com.example.thing/."),
            format!("{AT}com.example.thing/.."),
            ROOT.to_string(),
            "https://bob.brolly.test/~/com.example.thing/3kaaa".to_string(),
            WEBID.to_string(),
        ] {
            let r = in_one_write(&store, |w| remove_resource(w, ROOT, &refused));
            assert!(
                matches!(r, Err(IngestError::NotARecordResource(_))),
                "{refused}: {r:?}"
            );
        }
        assert!(store.read_store().meta(&acl_iri).unwrap().is_some());
        assert!(in_one_write(&store, |w| remove_resource(w, ROOT, &uri)).unwrap());
        assert_eq!(read(&store.read_store(), &uri), None);
        assert!(
            !in_one_write(&store, |w| remove_resource(w, ROOT, &uri)).unwrap(),
            "a second remove finds nothing"
        );
    }

    #[test]
    fn write_resource_asserts_nothing_canonical() {
        // H7's entry point: the resource and the ACL rule, never the WebID.
        let (_dir, store) = store();
        let record = json!({"$type": "app.bsky.actor.profile", "displayName": "From the repo"});
        let uri = resource("app.bsky.actor.profile", "self");
        in_one_write(&store, |w| write_resource(w, &record, &uri, WEBID, false)).unwrap();
        assert_eq!(read(&store.read_store(), &uri), Some(record));
        assert_eq!(
            brolly_store::collection::literal_in(
                &store.read_store(),
                WEBID,
                vocab::FOAF_NAME,
                PROFILE
            ),
            None
        );
    }

    #[test]
    fn a_failed_ingest_commits_nothing_it_did_before_failing() {
        // H3 depends on it: a record put whose ACL put then failed must not
        // commit, or the container exists without its ACL for good. The ACL
        // put cannot be made to fail through the public API (its IRI, kind
        // and graph are all derived, and valid, by construction), so this
        // pins the mechanism every ingest goes through: a put, then an error.
        let (_dir, store) = store();
        let uri = resource("app.bsky.feed.post", "3kaaa");
        let refused = in_one_write(&store, |w| {
            w.put_record(&uri, &[])?;
            Err::<(), _>(IngestError::NoType)
        });
        assert!(
            matches!(refused, Err(IngestError::NoType)),
            "the caller sees its own error"
        );
        assert_eq!(
            store.read_store().meta(&uri).unwrap(),
            None,
            "the put was rolled back"
        );
        assert_eq!(
            store
                .read_store()
                .meta(&format!("{AT}app.bsky.feed.post/"))
                .unwrap(),
            None
        );
    }

    #[test]
    fn the_first_record_makes_the_namespace_acl_once_and_only_the_record_writer_writes_records() {
        let (_dir, store) = store();
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "one"}),
            &resource("app.bsky.feed.post", "3kaaa"),
        )
        .unwrap();
        let acl = format!("{AT}.acl");
        let first = store
            .read_store()
            .meta(&acl)
            .unwrap()
            .expect("the namespace's ACL")
            .version;
        put(
            &store,
            &json!({"$type": "com.example.notes", "x": 1}),
            &resource("com.example.notes", "3kaaa"),
        )
        .unwrap();
        assert_eq!(
            store.read_store().meta(&acl).unwrap().unwrap().version,
            first
        );
        let uri = resource("app.bsky.feed.post", "3kbbb");
        assert!(matches!(
            store.write(|w| w.put(&uri, Content::Rdf(&[])).map(|_| ())),
            Err(StoreError::Reserved(_))
        ));
    }

    #[test]
    fn a_record_write_gives_a_namespace_without_an_acl_its_acl() {
        // One rule for /~/at/.acl on every server-side write (stage 4c,
        // plan note 4): written when absent, as relocation and genesis do.
        // Only a collection made over Solid keeps the only-if-new rule.
        let (_dir, store) = store();
        store
            .write(|w| w.put(AT, Content::Container(&[])).map(|_| ()))
            .unwrap();
        let acl = format!("{AT}.acl");
        assert!(store.read_store().meta(&acl).unwrap().is_none());
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "one"}),
            &resource("app.bsky.feed.post", "3kaaa"),
        )
        .unwrap();
        assert!(store.read_store().meta(&acl).unwrap().is_some());
    }

    // --- one profile (part e, P3) ----------------------------------------

    fn profile_self() -> String {
        resource(crate::profile::COLLECTION, crate::profile::RKEY)
    }

    /// Land a profile record as every switch-on writer does.
    fn land(store: &Pod, record: &Value) {
        in_one_write(store, |w| {
            ingest_profile(w, record, &profile_self(), WEBID, PROFILE, false)
        })
        .unwrap();
    }

    /// The WebID's values for `predicate`, sorted.
    fn values(store: &Pod, predicate: &str) -> Vec<String> {
        let mut found: Vec<String> =
            profile_literals(&store.read_store(), WEBID, predicate, PROFILE)
                .unwrap()
                .iter()
                .map(|q| lexical(q).to_string())
                .collect();
        found.sort();
        found
    }

    /// Replace the WebID's values for `predicate`, as a Brolly-side edit or
    /// a drift would leave them.
    fn set(store: &Pod, predicate: &str, objects: Vec<oxigraph::model::Literal>) {
        store
            .write(|w| {
                let old = profile_literals(&*w, WEBID, predicate, PROFILE)?;
                w.remove_quads(&old)?;
                let new: Vec<Quad> = objects
                    .into_iter()
                    .map(|o| {
                        Quad::new(
                            NamedNode::new_unchecked(WEBID),
                            NamedNode::new_unchecked(predicate),
                            o,
                            oxigraph::model::GraphName::NamedNode(NamedNode::new_unchecked(
                                PROFILE,
                            )),
                        )
                    })
                    .collect();
                w.insert(&new)?;
                Ok(())
            })
            .unwrap();
    }

    fn plain(value: &str) -> oxigraph::model::Literal {
        oxigraph::model::Literal::new_simple_literal(value)
    }

    fn profile(name: &str, bio: &str) -> Value {
        json!({"$type": "app.bsky.actor.profile", "displayName": name, "description": bio})
    }

    #[test]
    fn a_profile_write_replaces_name_and_bio_leaving_no_duplicates() {
        let (_dir, store) = store();
        land(&store, &profile("Alice", "First"));
        land(&store, &profile("Alicia", "Second"));
        assert_eq!(values(&store, vocab::FOAF_NAME), ["Alicia"]);
        assert_eq!(values(&store, vocab::VCARD_NOTE), ["Second"]);
        assert_eq!(
            read(&store.read_store(), &profile_self()).unwrap()["displayName"],
            "Alicia",
            "the record landed too"
        );
    }

    #[test]
    fn every_drifted_value_goes_whatever_its_datatype_or_language() {
        let (_dir, store) = store();
        set(
            &store,
            vocab::VCARD_NOTE,
            vec![
                plain("Test test test"),
                oxigraph::model::Literal::new_language_tagged_literal("Hallo", "de").unwrap(),
            ],
        );
        land(&store, &profile("Alice", "One bio"));
        assert_eq!(values(&store, vocab::VCARD_NOTE), ["One bio"]);
    }

    #[test]
    fn our_shortened_copy_keeps_the_full_bio() {
        let (_dir, store) = store();
        let full = "a long bio ".repeat(40).trim_end().to_string();
        set(&store, vocab::VCARD_NOTE, vec![plain(&full)]);
        let shortened =
            crate::profile::project_field(&full, crate::profile::Field::Description).unwrap();
        land(&store, &profile("Alice", &shortened));
        assert_eq!(values(&store, vocab::VCARD_NOTE), [full]);
    }

    #[test]
    fn re_sending_the_records_own_value_keeps_a_newer_brolly_edit() {
        let (_dir, store) = store();
        land(&store, &profile("Alice", "Old bio"));
        set(&store, vocab::VCARD_NOTE, vec![plain("Newer bio")]);
        // An avatar-only edit in a Bluesky app writes back what it read.
        let mut rewrite = profile("Alice", "Old bio");
        rewrite["avatar"] = json!({"$type": "blob", "ref": {"$link": "bafkreiccldh766hwcnuxnf2wh6jgzepf2nlu2lvcllt63eww5p6chi4ity"}, "mimeType": "image/jpeg", "size": 10});
        land(&store, &rewrite);
        assert_eq!(values(&store, vocab::VCARD_NOTE), ["Newer bio"]);
    }

    #[test]
    fn a_blank_or_absent_field_clears_the_predicate() {
        let (_dir, store) = store();
        land(&store, &profile("Alice", "Bio"));
        land(
            &store,
            &json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "description": "  "}),
        );
        assert!(values(&store, vocab::VCARD_NOTE).is_empty());
        land(&store, &json!({"$type": "app.bsky.actor.profile"}));
        assert!(values(&store, vocab::FOAF_NAME).is_empty());
    }

    #[test]
    fn with_no_prior_record_a_projection_still_keeps_the_full_value() {
        // Step 2a has nothing to compare against; 2b still applies. Over
        // the limit, so the projection is not the identity.
        let (_dir, store) = store();
        let full = "N".repeat(70);
        set(&store, vocab::FOAF_NAME, vec![plain(&full)]);
        let shortened =
            crate::profile::project_field(&full, crate::profile::Field::DisplayName).unwrap();
        assert_ne!(shortened, full);
        land(&store, &profile(&shortened, ""));
        assert_eq!(values(&store, vocab::FOAF_NAME), [full]);
    }

    #[test]
    fn land_profile_touches_nothing_for_another_type() {
        let (_dir, store) = store();
        set(&store, vocab::FOAF_NAME, vec![plain("Alice")]);
        store
            .write(|w| {
                land_profile(
                    w,
                    &json!({"$type": "app.bsky.feed.post", "displayName": "Mallory"}),
                    None,
                    WEBID,
                    PROFILE,
                    None,
                )
                .map_err(|e| StoreError::Invalid(e.to_string()))
            })
            .unwrap();
        assert_eq!(values(&store, vocab::FOAF_NAME), ["Alice"]);
    }
}

#[cfg(test)]
mod media_tests {
    use super::*;
    use brolly_store::media::{Mark, Via, description, public_acl};
    use brolly_store::resources::BlobMeta;
    use serde_json::json;

    const ROOT: &str = "https://alice.brolly.test/~/";
    const WEBID: &str = "https://alice.brolly.test/profile#me";
    const PROFILE: &str = "https://alice.brolly.test/profile";

    fn store() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(std::sync::Arc::new(crate::layout::AtLayout));
        let store = manager.pod(uuid::Uuid::new_v4()).unwrap();
        store.write(|w| w.create_root(ROOT)).unwrap();
        (dir, store)
    }

    /// A PNG of `bytes` at `{ROOT}{path}`: marked as uploaded `at` if
    /// given, public if asked. Its IRI and blob ref.
    fn file(
        pod: &Pod,
        path: &str,
        bytes: &[u8],
        mark_at: Option<time::OffsetDateTime>,
        public: bool,
    ) -> (String, Value) {
        let digest = pod.blobs().put(bytes).unwrap();
        let iri = format!("{ROOT}{path}");
        pod.write(|w| {
            w.put(
                &iri,
                Content::Binary(BlobMeta {
                    digest: digest.clone(),
                    media_type: "image/png".into(),
                    byte_size: bytes.len() as u64,
                }),
            )?;
            if let Some(at) = mark_at {
                let mark = Mark {
                    via: Via::ATProto,
                    uploaded_at: Some(at),
                };
                let quads = description(&*w, &iri, None, Some(&mark))?;
                w.set_description(&iri, &quads)?;
            }
            if public {
                w.put(
                    &format!("{iri}.acl"),
                    Content::Auxiliary(&public_acl(&iri, WEBID)),
                )?;
            }
            Ok(())
        })
        .unwrap();
        let blob = json!({
            "$type": "blob",
            "ref": {"$link": crate::blob::cid_of(&digest).unwrap()},
            "mimeType": "image/png",
            "size": bytes.len(),
        });
        (iri, blob)
    }

    fn depiction(pod: &Pod) -> Vec<String> {
        iri_objects(&pod.read_store(), WEBID, vocab::FOAF_DEPICTION, PROFILE).unwrap()
    }

    fn set_depiction(pod: &Pod, target: &str) {
        pod.write(|w| {
            w.insert(&[Quad::new(
                NamedNode::new_unchecked(WEBID),
                NamedNode::new_unchecked(vocab::FOAF_DEPICTION),
                NamedNode::new_unchecked(target),
                GraphName::NamedNode(NamedNode::new_unchecked(PROFILE)),
            )])
        })
        .unwrap();
    }

    fn land(pod: &Pod, record: &Value, prior: Option<&Value>, media: bool) {
        pod.write(|w| {
            land_profile(w, record, prior, WEBID, PROFILE, media.then_some(ROOT))
                .map_err(|e| StoreError::Invalid(e.to_string()))
        })
        .unwrap();
    }

    fn profile_with(avatar: Option<&Value>) -> Value {
        let mut record = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice"});
        if let Some(avatar) = avatar {
            record["avatar"] = avatar.clone();
        }
        record
    }

    fn hours_ago(h: i64) -> time::OffsetDateTime {
        time::OffsetDateTime::now_utc() - time::Duration::hours(h)
    }

    #[test]
    fn land_profile_media_off_never_touches_depiction() {
        let (_dir, pod) = store();
        let (_, blob) = file(&pod, "media/a", b"a", Some(hours_ago(1)), false);
        land(&pod, &profile_with(Some(&blob)), None, false);
        assert!(depiction(&pod).is_empty());
    }

    #[test]
    fn a_rewrite_of_the_prior_avatar_cid_is_not_news_2a() {
        let (_dir, pod) = store();
        let (_, a) = file(&pod, "media/a", b"a", Some(hours_ago(2)), false);
        let (b_iri, _) = file(&pod, "media/b", b"b", Some(hours_ago(1)), true);
        set_depiction(&pod, &b_iri);
        let prior = profile_with(Some(&a));
        land(&pod, &profile_with(Some(&a)), Some(&prior), true);
        assert_eq!(depiction(&pod), [b_iri]);
    }

    #[test]
    fn the_cid_of_our_own_eligible_projection_is_not_news_2b() {
        let (_dir, pod) = store();
        let (iri, blob) = file(&pod, "photos/me.png", b"me", None, true);
        set_depiction(&pod, &iri);
        land(&pod, &profile_with(Some(&blob)), None, true);
        assert_eq!(depiction(&pod), [iri]);
    }

    #[test]
    fn an_absent_avatar_with_an_ineligible_depiction_keeps_it_2b() {
        let (_dir, pod) = store();
        // Private: projects to nothing, which is what an absent avatar says.
        let (iri, _) = file(&pod, "photos/me.png", b"me", None, false);
        set_depiction(&pod, &iri);
        land(&pod, &profile_with(None), None, true);
        assert_eq!(depiction(&pod), [iri]);
    }

    #[test]
    fn an_absent_avatar_with_an_eligible_depiction_clears_it() {
        let (_dir, pod) = store();
        let (iri, blob) = file(&pod, "photos/me.png", b"me", None, true);
        set_depiction(&pod, &iri);
        let prior = profile_with(Some(&blob));
        land(&pod, &profile_with(None), Some(&prior), true);
        assert!(depiction(&pod).is_empty());
    }

    #[test]
    fn a_new_avatar_points_depiction_at_the_newest_marked_upload() {
        let (_dir, pod) = store();
        let bytes = b"the same bytes";
        let (_, blob) = file(&pod, "photos/copy.png", bytes, None, false);
        file(&pod, "media/old", bytes, Some(hours_ago(5)), false);
        let (newest, _) = file(&pod, "media/new", bytes, Some(hours_ago(1)), false);
        land(&pod, &profile_with(Some(&blob)), None, true);
        assert_eq!(depiction(&pod), [newest]);
    }

    #[test]
    fn an_avatar_naming_an_unknown_digest_leaves_the_webid_alone() {
        let (_dir, pod) = store();
        let (iri, _) = file(&pod, "photos/me.png", b"me", None, false);
        set_depiction(&pod, &iri);
        let unknown = json!({
            "$type": "blob",
            "ref": {"$link": crate::blob::cid_of(&"cd".repeat(32)).unwrap()},
            "mimeType": "image/png",
            "size": 3,
        });
        land(&pod, &profile_with(Some(&unknown)), None, true);
        assert_eq!(depiction(&pod), [iri]);
    }
}
