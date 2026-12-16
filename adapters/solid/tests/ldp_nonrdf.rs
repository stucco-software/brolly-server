//! LDP-NR: binary resources.
//!
//! A pod holds images and PDFs as well as triples. The bytes live in the blob
//! store; the graph holds a digest, a media type and a size, so WAC, containment
//! and deletion all work on a binary exactly as they do on an RDF source —
//! there is no second authorization path for media.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_identity::{Scope, Subject, Via};
use brolly_solid::ldp::{self, LdpError, PatchBody};
use brolly_solid::patch::PatchError;
use brolly_store::BlobStore;
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, Kind, Pod, PodRead, ResourceMeta};
use oxigraph::model::{GraphName, GraphNameRef, NamedNode, NamedOrBlankNode, Quad, Term};
use uuid::Uuid;

const BASE: &str = "https://alice.brolly.test";
const ROOT: &str = "https://alice.brolly.test/~/";
const ACL: &str = "http://www.w3.org/ns/auth/acl#";
const WEBID: &str = "https://alice.brolly.test/profile#me";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR pretend this is an image";

fn n(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn t(g: &str, s: &str, p: &str, o: &str) -> Quad {
    Quad::new(
        NamedOrBlankNode::NamedNode(n(s)),
        n(p),
        Term::NamedNode(n(o)),
        GraphName::NamedNode(n(g)),
    )
}

/// Add `quads` to the ACL at `acl`, recording it as an auxiliary resource if
/// it's new. Metadata is what makes an ACL exist, so a raw seed isn't enough.
fn grant(pod: &Pod, acl: &str, quads: &[Quad]) {
    pod.write(|w| {
        let mut all = w
            .quads_for_pattern(
                None,
                None,
                None,
                Some(GraphNameRef::NamedNode(n(acl).as_ref())),
            )
            .collect::<Result<Vec<_>, _>>()?;
        all.extend_from_slice(quads);
        w.put(acl, Content::Auxiliary(&all))?;
        Ok(())
    })
    .unwrap();
}

/// What the metadata records about `resource`: `Some` is existence.
fn meta(pod: &Pod, resource: &str) -> Option<ResourceMeta> {
    pod.read(|r| r.meta(resource)).unwrap()
}

/// A container's members, sorted, from metadata.
fn members(pod: &Pod, container: &str) -> Vec<String> {
    let mut members = pod.write(|w| w.members(container)).unwrap();
    members.sort();
    members
}

struct Fixture {
    store: std::sync::Arc<Pod>,
    blobs: BlobStore,
    _stores: brolly_store::StoreManager,
    _dir: tempfile::TempDir,
}

/// A pod whose root ACL grants Alice read and write.
fn pod() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let stores = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
    fixture(dir, stores)
}

/// A reserved-space guard of the test's own making (stage 4c, H0): `ns/` is
/// the namespace, `ns/c…/` its collections, `ns/c…/{name}` their records, and
/// anything else under `ns/` is malformed.
struct Shaped;

impl ReservedSpace for Shaped {
    fn classify(&self, root: &str, resource: &str) -> Class {
        let Some(rest) = resource
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix("ns/"))
        else {
            return Class::Open;
        };
        if rest.is_empty() {
            return Class::Open;
        }
        match rest.split_once('/') {
            Some((collection, "")) if collection.starts_with('c') => Class::Collection,
            Some((collection, name)) if collection.starts_with('c') && !name.contains('/') => {
                Class::Reserved
            }
            _ => Class::Malformed,
        }
    }
}

/// [`pod`], behind [`Shaped`].
fn guarded_pod() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let stores = brolly_store::StoreManager::open(dir.path(), 4, 60)
        .unwrap()
        .with_reserved(std::sync::Arc::new(Shaped));
    fixture(dir, stores)
}

fn fixture(dir: tempfile::TempDir, stores: brolly_store::StoreManager) -> Fixture {
    let user = Uuid::new_v4();
    let store = stores.pod(user).unwrap();
    let blobs = stores.blobs(user).unwrap();

    store.write(|w| w.create_root(ROOT)).unwrap();
    let g = format!("{ROOT}.acl");
    let a = format!("{g}#owner");
    grant(
        &store,
        &g,
        &[
            t(&g, &a, &format!("{ACL}default"), ROOT),
            t(&g, &a, &format!("{ACL}accessTo"), ROOT),
            t(&g, &a, &format!("{ACL}mode"), &format!("{ACL}Read")),
            t(&g, &a, &format!("{ACL}mode"), &format!("{ACL}Write")),
            t(&g, &a, &format!("{ACL}agent"), WEBID),
        ],
    );

    Fixture {
        store,
        blobs,
        _stores: stores,
        _dir: dir,
    }
}

fn alice() -> Subject {
    Subject::local(
        Uuid::new_v4(),
        String::new(),
        WEBID.into(),
        Scope::parse("webid"),
        Via::SolidDpop,
    )
}

fn a_stranger() -> Subject {
    Subject {
        user_id: None,
        did: None,
        webid: Some("https://mallory.example/profile#me".into()),
        scope: Scope::default(),
        via: Via::SolidDpop,
    }
}

#[test]
fn a_binary_round_trips_with_its_media_type() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/avatar.png",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap();

    let outcome = ldp::read(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/avatar.png",
        &alice(),
        // A binary ignores Accept: there is nothing to negotiate, and
        // serializing it as Turtle would hand back the metadata instead of the
        // file the client asked for.
        Some("text/turtle"),
    )
    .unwrap();

    assert_eq!(outcome.body.into_bytes().unwrap(), PNG);
    assert_eq!(outcome.media_type, "image/png");
}

#[test]
fn a_binary_is_typed_as_a_non_rdf_source() {
    // How a generic Solid client knows not to parse it.
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/avatar.png",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap();

    let resource = format!("{BASE}/~/avatar.png");
    let recorded = meta(&pod.store, &resource).expect("the binary exists");
    assert!(matches!(recorded.kind, Kind::NonRdfSource));
    let own: Vec<Quad> = pod
        .store
        .read_store()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(n(&resource).as_ref())),
        )
        .map(Result::unwrap)
        .collect();
    assert!(
        own.is_empty(),
        "the blob pointer is the server's, not in the graph: {own:?}"
    );
}

#[test]
fn a_binary_is_listed_by_its_container() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/media/avatar.png",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap();

    let members = members(&pod.store, &format!("{BASE}/~/media/"));
    assert!(
        members.contains(&format!("{BASE}/~/media/avatar.png")),
        "a binary must appear in its container like any other resource: {members:?}"
    );
}

#[test]
fn wac_governs_a_binary_exactly_as_it_governs_a_graph() {
    // The failure this guards against is a media path that reads bytes off disk
    // without consulting the ACL — private images served to anyone with the URL.
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/private.png",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap();

    let refused = ldp::read(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/private.png",
        &a_stranger(),
        None,
    );
    assert!(
        matches!(refused, Err(LdpError::Denied)),
        "an unauthorized reader must not get the bytes"
    );

    let write = ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/private.png",
        &a_stranger(),
        b"replaced",
        "image/png",
        ROOT,
    );
    // The pre-lock check for a non-RDF body. If this stayed `Forbidden`, the
    // status would depend on the `Content-Type`.
    assert!(matches!(write, Err(LdpError::Denied)));
}

#[test]
fn replacing_a_binary_replaces_the_bytes() {
    let pod = pod();
    let put = |bytes: &[u8]| {
        ldp::put(
            &pod.store,
            Some(&pod.blobs),
            BASE,
            "/~/avatar.png",
            &alice(),
            bytes,
            "image/png",
            ROOT,
        )
        .unwrap()
    };
    put(PNG);
    let old = ldp::blob_digest(&pod.store, &format!("{BASE}/~/avatar.png")).unwrap();
    put(b"a completely different image");

    let outcome = ldp::read(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/avatar.png",
        &alice(),
        None,
    )
    .unwrap();
    assert_eq!(
        outcome.body.into_bytes().unwrap(),
        b"a completely different image"
    );
    assert!(
        !pod.blobs.contains(&old),
        "the replaced bytes are released once nothing names them"
    );
}

#[test]
fn deleting_a_binary_removes_its_bytes() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/avatar.png",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap();
    let digest = brolly_solid::ldp::blob_digest(&pod.store, &format!("{BASE}/~/avatar.png"))
        .expect("a digest was recorded");

    ldp::delete(&pod.store, BASE, "/~/avatar.png", &alice(), ROOT).unwrap();

    assert!(
        !pod.blobs.contains(&digest),
        "an orphaned blob is a member's deleted photo still on disk"
    );
}

#[test]
fn deleting_one_of_two_resources_sharing_bytes_keeps_the_other_readable() {
    // Content addressing means two resources can name one blob. Deleting either
    // must not blank the other — this is the bug that content addressing invites
    // and refcount-free deletion causes.
    let pod = pod();
    for path in ["/~/one.png", "/~/two.png"] {
        ldp::put(
            &pod.store,
            Some(&pod.blobs),
            BASE,
            path,
            &alice(),
            PNG,
            "image/png",
            ROOT,
        )
        .unwrap();
    }

    ldp::delete(&pod.store, BASE, "/~/one.png", &alice(), ROOT).unwrap();

    let survivor = ldp::read(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/two.png",
        &alice(),
        None,
    )
    .unwrap();
    assert_eq!(
        survivor.body.into_bytes().unwrap(),
        PNG,
        "the surviving resource lost its bytes"
    );
}

#[test]
fn rdf_xml_is_still_refused_rather_than_stored_as_a_blob() {
    // ADR 0007. Falling through to blob storage would be the silent acceptance
    // the ADR exists to prevent — two live quick-xml advisories are reachable
    // from parsed RDF/XML, and storing it opaquely just defers the parse.
    let pod = pod();
    let result = ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/doc.rdf",
        &alice(),
        b"<rdf:RDF/>",
        "application/rdf+xml",
        ROOT,
    );

    assert!(
        matches!(result, Err(LdpError::Syntax(_))),
        "RDF/XML must 415, not become an opaque blob: {result:?}"
    );
}

/// A type on neither list (ADR 0018) is refused before its bytes reach the
/// disk, naming both lists; nothing is recorded and no orphan is left for the
/// sweep.
#[test]
fn an_off_list_binary_is_refused_with_the_list_and_leaves_no_bytes_behind() {
    let pod = pod();
    let err = ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/run.sh",
        &alice(),
        b"#!/bin/sh",
        "application/x-sh",
        ROOT,
    )
    .unwrap_err();

    let LdpError::ContentTypeNotAllowed(media_type) = &err else {
        panic!("got {err:?}");
    };
    assert_eq!(media_type, "application/x-sh");
    let said = err.to_string();
    assert!(said.contains("application/x-sh"), "{said}");
    for allowed in [
        "image/png",
        "application/pdf",
        "application/zip",
        "text/html",
    ] {
        assert!(said.contains(allowed), "must list {allowed}: {said}");
    }

    // Nothing was recorded, and — because the check precedes the blob write —
    // nothing was written for the sweep to find.
    assert!(meta(&pod.store, &format!("{ROOT}run.sh")).is_none());
    assert!(pod.blobs.orphans(&[]).unwrap().is_empty());
}

/// ADR 0018 reversed spec 4's one deliberate absence: a pod stores the
/// document types a web site is made of. An SVG and an HTML page land as
/// binaries with their own types — the type the reader will be served, and
/// `nosniff` keeps the browser from second-guessing it.
#[test]
fn a_document_is_stored_with_its_type() {
    let pod = pod();
    for (path, body, media_type) in [
        (
            "/~/icon.svg",
            &b"<svg xmlns='http://www.w3.org/2000/svg'/>"[..],
            "image/svg+xml",
        ),
        (
            "/~/index.html",
            &b"<!doctype html><title>alice</title>"[..],
            "text/html",
        ),
        ("/~/site.css", &b"body{margin:0}"[..], "text/css"),
    ] {
        ldp::put(
            &pod.store,
            Some(&pod.blobs),
            BASE,
            path,
            &alice(),
            body,
            media_type,
            ROOT,
        )
        .unwrap_or_else(|e| panic!("{path}: {e:?}"));
        let recorded = meta(&pod.store, &format!("{ROOT}{}", &path[3..])).expect("recorded");
        assert_eq!(
            recorded.blob.as_ref().map(|b| b.media_type.as_str()),
            Some(media_type),
            "{path}"
        );
    }
}

/// H2 (spec 4): parameters are stripped before the list is consulted, and the
/// recorded type is the bare one. A list that matched on the raw header value
/// would refuse every parameterised upload a real client sends.
#[test]
fn a_parameterised_content_type_is_matched_and_recorded_by_its_bare_type() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/avatar.png",
        &alice(),
        PNG,
        "image/png; charset=utf-8",
        ROOT,
    )
    .unwrap();

    let blob = meta(&pod.store, &format!("{ROOT}avatar.png"))
        .unwrap()
        .blob
        .unwrap();
    assert_eq!(blob.media_type, "image/png");
}

#[test]
fn turtle_still_goes_to_the_graph_and_not_the_blob_store() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/note",
        &alice(),
        b"<#it> <https://example.org/p> <https://example.org/o> .",
        "text/turtle",
        ROOT,
    )
    .unwrap();

    assert!(
        ldp::blob_digest(&pod.store, &format!("{BASE}/~/note")).is_none(),
        "an RDF source must not acquire a blob"
    );
    let outcome = ldp::read(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/note",
        &alice(),
        None,
    )
    .unwrap();
    assert_eq!(outcome.media_type, "text/turtle");
}

#[test]
fn posting_a_binary_to_a_container_mints_a_member() {
    let pod = pod();
    let created = ldp::append(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/media/",
        &alice(),
        PNG,
        "image/png",
        ROOT,
        None,
        ldp::RequestedKind::Auto,
    )
    .unwrap();

    assert!(created.member.starts_with(&format!("{BASE}/~/media/")));
    assert_eq!(created.kind, Kind::NonRdfSource);
    let members = members(&pod.store, &format!("{BASE}/~/media/"));
    assert!(members.contains(&created.member));
}

#[test]
fn a_binary_cannot_be_patched() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/avatar.png",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap();
    let err = ldp::patch(
        &pod.store,
        BASE,
        "/~/avatar.png",
        &alice(),
        PatchBody::SparqlUpdate("INSERT DATA { <a:b> <a:c> <a:d> }"),
        ROOT,
    )
    .unwrap_err();
    assert!(
        matches!(err, PatchError::Ldp(LdpError::NotRdf)),
        "got {err:?}"
    );
}

/// 5c H3: POST is a container method. A document-shaped target is
/// `NotAPostTarget` — the non-standard append is gone, and the insertion it
/// performed is a `PATCH` with `INSERT` — whatever the body's type would have
/// said about it.
#[test]
fn a_post_to_a_document_is_not_a_post_target_whatever_the_body() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/note",
        &alice(),
        b"<#it> <https://example.org/p> <https://example.org/o> .",
        "text/turtle",
        ROOT,
    )
    .unwrap();
    let err = ldp::append(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/note",
        &alice(),
        PNG,
        "image/png",
        ROOT,
        None,
        ldp::RequestedKind::Auto,
    )
    .unwrap_err();
    assert!(matches!(err, LdpError::NotAPostTarget), "got {err:?}");
}

/// `describe` takes no `BlobStore` — that is the point. `OPTIONS` on a 40 MB
/// video must cost what `OPTIONS` on a note costs, and the signature is what
/// makes reading the bytes impossible rather than merely unlikely. Everything
/// a header needs about a binary is in its recorded `BlobMeta`.
#[test]
fn describing_a_binary_never_asks_for_its_bytes() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/avatar.png",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap();

    let d = ldp::describe(&pod.store, BASE, "/~/avatar.png", &alice()).unwrap();
    assert_eq!(d.kind(), Some(Kind::NonRdfSource));
    let blob = d.meta.expect("it exists").blob.expect("a binary has bytes");
    assert_eq!(blob.media_type, "image/png");
    assert_eq!(blob.byte_size, PNG.len() as u64);
}

/// `prepare` writes a binary's bytes before the lock; a write the guard then
/// refuses (stage 4c, H0) must give them back, or a refused PUT costs quota
/// for ever.
#[test]
fn a_binary_put_the_guard_refuses_leaves_no_bytes_behind() {
    let pod = guarded_pod();
    let err = ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/ns/c1/r",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap_err();
    assert!(matches!(err, LdpError::Reserved), "{err:?}");
    assert!(meta(&pod.store, &format!("{ROOT}ns/c1/r")).is_none());
    assert!(pod.blobs.orphans(&[]).unwrap().is_empty());
}

#[test]
fn a_binary_post_minting_a_malformed_member_leaves_no_bytes_behind() {
    let pod = guarded_pod();
    let err = ldp::append(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/ns/",
        &alice(),
        PNG,
        "image/png",
        ROOT,
        Some("picture"),
        ldp::RequestedKind::Auto,
    )
    .unwrap_err();
    assert!(matches!(err, LdpError::Malformed(_)), "{err:?}");
    assert!(pod.blobs.orphans(&[]).unwrap().is_empty());
}

// --- admit and the prepared writers (stage 4d, P1) -------------------------------

fn admit(
    pod: &Fixture,
    path: &str,
    subject: &Subject,
    rdf_only: bool,
    content_type: &str,
) -> Result<ldp::Admitted, LdpError> {
    ldp::admit(
        &pod.store,
        BASE,
        path,
        subject,
        ROOT,
        brolly_authz::AccessMode::Write,
        rdf_only,
        content_type,
    )
}

#[test]
fn admit_refuses_in_prepares_order() {
    let pod = pod();
    // Outside the root.
    let err = admit(&pod, "/elsewhere/x.png", &alice(), false, "image/png").unwrap_err();
    assert!(matches!(err, LdpError::OutsideStorage), "{err:?}");
    // RDF/XML, before anything else about the target.
    let err = admit(
        &pod,
        "/~/x.rdf",
        &a_stranger(),
        false,
        "application/rdf+xml",
    )
    .unwrap_err();
    assert!(matches!(err, LdpError::Syntax(_)), "{err:?}");
    // A binary at an RDF-only target (a container).
    let err = admit(&pod, "/~/c/", &alice(), true, "image/png").unwrap_err();
    assert!(matches!(err, LdpError::NotRdf), "{err:?}");
    // WAC, for a stranger.
    let err = admit(&pod, "/~/x.png", &a_stranger(), false, "image/png").unwrap_err();
    assert!(matches!(err, LdpError::Denied), "{err:?}");
    // The reserved-space guard.
    let guarded = guarded_pod();
    let err = admit(&guarded, "/~/ns/c1/x", &alice(), false, "image/png").unwrap_err();
    assert!(matches!(err, LdpError::Reserved), "{err:?}");
    // The allow-lists.
    let err = admit(
        &pod,
        "/~/x.exe",
        &alice(),
        false,
        "application/x-msdownload",
    )
    .unwrap_err();
    assert!(
        matches!(&err, LdpError::ContentTypeNotAllowed(t) if t == "application/x-msdownload"),
        "{err:?}"
    );
}

#[test]
fn admit_lets_a_storable_binary_through_with_its_recorded_type() {
    let pod = pod();
    assert_eq!(
        admit(
            &pod,
            "/~/notes.txt",
            &alice(),
            false,
            "text/plain; charset=utf-8; foo=bar"
        )
        .unwrap(),
        ldp::Admitted::Binary {
            recorded_type: "text/plain; charset=utf-8".into()
        }
    );
    assert_eq!(
        admit(&pod, "/~/doc.ttl", &a_stranger(), false, "text/turtle").unwrap(),
        ldp::Admitted::Rdf
    );
}

fn ready_binary(pod: &Fixture, bytes: &[u8]) -> ldp::Body {
    let digest = pod.blobs.put(bytes).unwrap();
    ldp::Body::Binary(brolly_store::resources::BlobMeta {
        digest,
        media_type: "image/png".into(),
        byte_size: bytes.len() as u64,
    })
}

#[test]
fn put_prepared_if_writes_a_ready_binary() {
    let pod = pod();
    let body = ready_binary(&pod, PNG);
    let written = ldp::put_prepared_if(
        &pod.store,
        BASE,
        "/~/ready.png",
        &alice(),
        &body,
        ROOT,
        &brolly_solid::conditional::Preconditions::NONE,
        &ldp::nothing_more,
    )
    .unwrap();
    assert_eq!(written, ldp::Written::Created);
    let out = ldp::read(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/ready.png",
        &alice(),
        None,
    )
    .unwrap();
    assert_eq!(out.body.into_bytes().unwrap(), PNG);
}

#[test]
fn a_refused_prepared_write_releases_its_unreferenced_bytes() {
    let pod = pod();
    let body = ready_binary(&pod, b"bytes nobody will keep");
    let ldp::Body::Binary(blob) = &body else {
        unreachable!()
    };
    let digest = blob.digest.clone();
    let err = ldp::put_prepared_if(
        &pod.store,
        BASE,
        "/~/conditional.png",
        &alice(),
        &body,
        ROOT,
        &brolly_solid::conditional::Preconditions::from_fields(Some("\"nope.bin\""), None),
        &ldp::nothing_more,
    )
    .unwrap_err();
    assert!(matches!(err, LdpError::PreconditionFailed), "{err:?}");
    assert!(!pod.blobs.contains(&digest));
}

#[test]
fn a_binary_read_is_an_open_file_of_the_recorded_length() {
    let pod = pod();
    ldp::put(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/open.png",
        &alice(),
        PNG,
        "image/png",
        ROOT,
    )
    .unwrap();
    let out = ldp::read(
        &pod.store,
        Some(&pod.blobs),
        BASE,
        "/~/open.png",
        &alice(),
        None,
    )
    .unwrap();
    assert!(matches!(out.body, ldp::Payload::File { len, .. } if len == PNG.len() as u64));
}
