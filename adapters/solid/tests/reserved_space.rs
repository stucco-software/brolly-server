//! The reserved-space guard at the LDP edge (stage 4c, H0), with a guard of
//! the test's own making (`brolly-solid` knows no protocol): `{root}ns/` the
//! namespace, `ns/c…/` its collections, `ns/c…/{name}` their records.
//!
//! WAC first, so a caller who may not write learns nothing; then the guard,
//! before a binary's bytes reach the blob store, so a refusal leaves no
//! orphan.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use brolly_identity::{Scope, Subject, Via};
use brolly_solid::conditional::Preconditions;
use brolly_solid::ldp::{self, LdpError, PatchBody, RequestedKind};
use brolly_solid::patch::PatchError;
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, Pod, PodRead, PodWrite};
use brolly_store::{BlobStore, StoreError, StoreManager};
use oxigraph::model::{GraphName, NamedNode, NamedOrBlankNode, Quad, Term};
use uuid::Uuid;

const BASE: &str = "https://alice.brolly.test";
const ROOT: &str = "https://alice.brolly.test/~/";
const ACL: &str = "http://www.w3.org/ns/auth/acl#";
const WEBID: &str = "https://alice.brolly.test/profile#me";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR pretend this is an image";
const TURTLE: &[u8] = b"<> <https://example.org/p> \"x\" .";

struct Shaped;

impl ReservedSpace for Shaped {
    fn classify(&self, root: &str, resource: &str) -> Class {
        let Some(rest) = resource
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix("ns/"))
        else {
            return Class::Open;
        };
        if rest.is_empty() || rest.ends_with(".acl") || rest.ends_with(".meta") {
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

fn t(g: &str, s: &str, p: &str, o: &str) -> Quad {
    let n = NamedNode::new_unchecked;
    Quad::new(
        NamedOrBlankNode::NamedNode(n(s)),
        n(p),
        Term::NamedNode(n(o)),
        GraphName::NamedNode(n(g)),
    )
}

struct Fixture {
    pod: Arc<Pod>,
    blobs: BlobStore,
    _stores: StoreManager,
    _dir: tempfile::TempDir,
}

/// A guarded pod whose root ACL grants Alice read and write everywhere.
fn fixture_in(dir: tempfile::TempDir, user: Uuid) -> Fixture {
    let stores = StoreManager::open(dir.path(), 4, 60)
        .unwrap()
        .with_reserved(Arc::new(Shaped));
    let pod = stores.pod(user).unwrap();
    let blobs = stores.blobs(user).unwrap();
    let g = format!("{ROOT}.acl");
    let a = format!("{g}#owner");
    pod.write(|w| {
        w.create_root(ROOT)?;
        w.put(
            &g,
            Content::Auxiliary(&[
                t(&g, &a, &format!("{ACL}default"), ROOT),
                t(&g, &a, &format!("{ACL}accessTo"), ROOT),
                t(&g, &a, &format!("{ACL}mode"), &format!("{ACL}Read")),
                t(&g, &a, &format!("{ACL}mode"), &format!("{ACL}Write")),
                t(&g, &a, &format!("{ACL}agent"), WEBID),
            ]),
        )?;
        Ok(())
    })
    .unwrap();
    Fixture {
        pod,
        blobs,
        _stores: stores,
        _dir: dir,
    }
}

fn fixture() -> Fixture {
    fixture_in(tempfile::tempdir().unwrap(), Uuid::new_v4())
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

/// No blob in the store: a refused binary left nothing behind.
fn no_bytes(f: &Fixture) -> bool {
    f.blobs.orphans(&[]).unwrap().is_empty()
}

fn put(
    f: &Fixture,
    path: &str,
    who: &Subject,
    body: &[u8],
    content_type: &str,
) -> Result<ldp::Written, LdpError> {
    ldp::put(
        &f.pod,
        Some(&f.blobs),
        BASE,
        path,
        who,
        body,
        content_type,
        ROOT,
    )
}

#[test]
fn a_put_to_a_records_position_is_refused_and_leaves_no_bytes() {
    let f = fixture();
    for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
        assert!(
            matches!(
                put(&f, "/~/ns/c1/r", &alice(), body, content_type),
                Err(LdpError::Reserved)
            ),
            "{content_type}"
        );
    }
    assert!(no_bytes(&f));
    assert!(
        f.pod
            .read_store()
            .meta(&format!("{ROOT}ns/c1/r"))
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_put_to_a_malformed_position_names_it_and_leaves_no_bytes() {
    let f = fixture();
    for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
        match put(&f, "/~/ns/x", &alice(), body, content_type) {
            Err(LdpError::Malformed(resource)) => assert_eq!(resource, format!("{ROOT}ns/x")),
            other => panic!("{content_type}: {other:?}"),
        }
    }
    assert!(no_bytes(&f));
}

#[test]
fn a_caller_who_may_not_write_is_denied_before_the_guard_speaks() {
    let f = fixture();
    for path in ["/~/ns/c1/r", "/~/ns/x"] {
        for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
            assert!(
                matches!(
                    put(&f, path, &a_stranger(), body, content_type),
                    Err(LdpError::Denied)
                ),
                "{path} {content_type}"
            );
        }
    }
    assert!(no_bytes(&f));
}

#[test]
fn a_post_into_a_collection_is_refused_and_one_into_the_namespace_makes_only_collections() {
    let f = fixture();
    let post = |path: &str, body: &[u8], content_type: &str, slug: &str, requested| {
        ldp::append(
            &f.pod,
            Some(&f.blobs),
            BASE,
            path,
            &alice(),
            body,
            content_type,
            ROOT,
            Some(slug),
            requested,
        )
    };
    // A collection, made by POST into the namespace.
    let minted = post("/~/ns/", b"", "text/turtle", "c2", RequestedKind::Container).unwrap();
    assert_eq!(minted.member, format!("{ROOT}ns/c2/"));
    // A POST into it would mint a record.
    for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
        assert!(
            matches!(
                post("/~/ns/c2/", body, content_type, "r", RequestedKind::Auto),
                Err(LdpError::Reserved)
            ),
            "{content_type}"
        );
    }
    // Into the namespace, anything but a collection is malformed, and a
    // binary's bytes are given back.
    for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
        assert!(
            matches!(
                post("/~/ns/", body, content_type, "x", RequestedKind::Auto),
                Err(LdpError::Malformed(_))
            ),
            "{content_type}"
        );
    }
    assert!(no_bytes(&f));
}

#[test]
fn a_patch_to_a_records_position_is_refused() {
    let f = fixture();
    let patched = ldp::patch(
        &f.pod,
        BASE,
        "/~/ns/c1/r",
        &alice(),
        PatchBody::SparqlUpdate("INSERT DATA { <> <https://example.org/p> \"x\" . }"),
        ROOT,
    );
    assert!(
        matches!(patched, Err(PatchError::Ldp(LdpError::Reserved))),
        "{patched:?}"
    );
}

#[test]
fn delete_refuses_a_record_and_takes_a_stray() {
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    {
        // Both written before the guard existed.
        let bare = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = bare.pod(user).unwrap();
        pod.write(|w| {
            w.create_root(ROOT)?;
            w.put(&format!("{ROOT}ns/c1/r"), Content::Rdf(&[]))?;
            w.put(&format!("{ROOT}ns/x"), Content::Rdf(&[]))?;
            Ok(())
        })
        .unwrap();
    }
    let f = fixture_in(dir, user);
    assert!(matches!(
        ldp::delete(&f.pod, BASE, "/~/ns/c1/r", &alice(), ROOT),
        Err(LdpError::Reserved)
    ));
    ldp::delete(&f.pod, BASE, "/~/ns/x", &alice(), ROOT).unwrap();
    assert!(matches!(
        ldp::delete(&f.pod, BASE, "/~/ns/c1/r", &a_stranger(), ROOT),
        Err(LdpError::Denied)
    ));
}

/// The guard speaks before the blob store is touched: with no blob store at
/// all, a binary refused by the guard is still refused by the guard, not by
/// the missing store its bytes would have gone to.
#[test]
fn the_guard_refuses_a_binary_before_its_bytes_go_anywhere() {
    let f = fixture();
    let put = |path: &str| ldp::put(&f.pod, None, BASE, path, &alice(), PNG, "image/png", ROOT);
    assert!(matches!(put("/~/ns/c1/r"), Err(LdpError::Reserved)));
    assert!(matches!(put("/~/ns/x"), Err(LdpError::Malformed(_))));
    let posted = ldp::append(
        &f.pod,
        None,
        BASE,
        "/~/ns/c1/",
        &alice(),
        PNG,
        "image/png",
        ROOT,
        Some("r"),
        RequestedKind::Auto,
    );
    assert!(matches!(posted, Err(LdpError::Reserved)), "{posted:?}");
}

/// The hook a pod route would pass: an ACL beside the new collection.
fn an_acl(w: &mut PodWrite<'_>, container: &str) -> Result<(), StoreError> {
    let acl = format!("{container}.acl");
    let grant = t(&acl, &format!("{acl}#owner"), &format!("{ACL}agent"), WEBID);
    w.put(&acl, Content::Auxiliary(&[grant])).map(|_| ())
}

fn refusing(_: &mut PodWrite<'_>, _: &str) -> Result<(), StoreError> {
    Err(StoreError::Invalid("the hook refused".into()))
}

fn exists(f: &Fixture, resource: &str) -> bool {
    f.pod.read_store().meta(resource).unwrap().is_some()
}

#[test]
fn a_new_collection_is_finished_in_the_same_write_by_put_post_and_patch() {
    let f = fixture();
    let put = ldp::put_if(
        &f.pod,
        None,
        BASE,
        "/~/ns/c1/",
        &alice(),
        b"",
        "text/turtle",
        ROOT,
        &Preconditions::NONE,
        &an_acl,
    );
    assert!(matches!(put, Ok(ldp::Written::Created)), "{put:?}");
    let minted = ldp::append_if(
        &f.pod,
        None,
        BASE,
        "/~/ns/",
        &alice(),
        b"",
        "text/turtle",
        ROOT,
        &Preconditions::NONE,
        Some("c2"),
        RequestedKind::Container,
        &an_acl,
    )
    .unwrap();
    assert_eq!(minted.member, format!("{ROOT}ns/c2/"));
    let patched = ldp::patch_if(
        &f.pod,
        BASE,
        "/~/ns/c3/",
        &alice(),
        PatchBody::SparqlUpdate("INSERT DATA { <> <https://example.org/p> \"x\" . }"),
        ROOT,
        &Preconditions::NONE,
        &an_acl,
    );
    assert!(matches!(patched, Ok(ldp::Written::Created)), "{patched:?}");
    for c in ["c1", "c2", "c3"] {
        assert!(exists(&f, &format!("{ROOT}ns/{c}/.acl")), "{c}");
    }

    // Replacing a collection, or making an Open container, calls nothing.
    ldp::put_if(
        &f.pod,
        None,
        BASE,
        "/~/ns/c1/",
        &alice(),
        b"",
        "text/turtle",
        ROOT,
        &Preconditions::NONE,
        &refusing,
    )
    .unwrap();
    ldp::put_if(
        &f.pod,
        None,
        BASE,
        "/~/notes/",
        &alice(),
        b"",
        "text/turtle",
        ROOT,
        &Preconditions::NONE,
        &refusing,
    )
    .unwrap();
}

#[test]
fn a_hook_that_fails_takes_the_new_collection_back_with_it() {
    let f = fixture();
    let put = ldp::put_if(
        &f.pod,
        None,
        BASE,
        "/~/ns/c1/",
        &alice(),
        b"",
        "text/turtle",
        ROOT,
        &Preconditions::NONE,
        &refusing,
    );
    assert!(put.is_err(), "{put:?}");
    let posted = ldp::append_if(
        &f.pod,
        None,
        BASE,
        "/~/ns/",
        &alice(),
        b"",
        "text/turtle",
        ROOT,
        &Preconditions::NONE,
        Some("c2"),
        RequestedKind::Container,
        &refusing,
    );
    assert!(posted.is_err(), "{posted:?}");
    let patched = ldp::patch_if(
        &f.pod,
        BASE,
        "/~/ns/c3/",
        &alice(),
        PatchBody::SparqlUpdate("INSERT DATA { <> <https://example.org/p> \"x\" . }"),
        ROOT,
        &Preconditions::NONE,
        &refusing,
    );
    assert!(patched.is_err(), "{patched:?}");
    for c in ["c1", "c2", "c3"] {
        assert!(
            !exists(&f, &format!("{ROOT}ns/{c}/")),
            "{c}: no collection without its ACL"
        );
    }
    assert!(
        !exists(&f, &format!("{ROOT}ns/")),
        "nor the namespace made on the way"
    );
}
