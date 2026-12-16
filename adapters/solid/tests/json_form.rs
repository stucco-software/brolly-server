//! Stage 4b, H4: a faithful resource answers JSON — an AS2 note its AS2, as
//! a record its record; nothing else changes.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_domain::faithful;
use brolly_identity::{Scope, Subject, Via};
use brolly_solid::{conditional, ldp};
use brolly_store::StoreManager;
use brolly_store::resources::{Content, Pod};
use oxigraph::model::{Literal, NamedNode, Quad};
use serde_json::{Value, json};
use uuid::Uuid;

const BASE: &str = "https://alice.brolly.id";
const ROOT: &str = "https://alice.brolly.id/~/";
const WEBID: &str = "https://alice.brolly.id/profile#me";
const NOTE: &str = "https://alice.brolly.id/~/notes/01H";

fn n(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn alice() -> Subject {
    Subject::local(
        Uuid::new_v4(),
        "did:plc:alice".into(),
        WEBID.into(),
        Scope::parse("webid"),
        Via::SolidDpop,
    )
}

/// A pod whose root ACL gives alice everything.
fn pod() -> (StoreManager, tempfile::TempDir, std::sync::Arc<Pod>) {
    let dir = tempfile::tempdir().unwrap();
    let manager = StoreManager::open(dir.path(), 4, 60).unwrap();
    let pod = manager.pod(Uuid::new_v4()).unwrap();
    let acl = format!("{ROOT}.acl");
    let owner = n(&format!("{acl}#owner"));
    let a = |local: &str| format!("http://www.w3.org/ns/auth/acl#{local}");
    let grant: Vec<Quad> = [
        (a("accessTo"), ROOT.into()),
        (a("default"), ROOT.into()),
        (a("agent"), WEBID.into()),
        (a("mode"), a("Read")),
        (a("mode"), a("Write")),
        (a("mode"), a("Control")),
    ]
    .iter()
    .map(|(p, o)| Quad::new(owner.clone(), n(p), n(o), n(&acl)))
    .collect();
    pod.write(|w| {
        w.create_root(ROOT)?;
        w.put(&acl, Content::Auxiliary(&grant))?;
        Ok(())
    })
    .unwrap();
    (manager, dir, pod)
}

fn a_note() -> Value {
    json!({"type": "Note", "content": "<p>hi</p>", "to": ["https://www.w3.org/ns/activitystreams#Public"]})
}

/// An AS2 note, stored as ActivityPub's `inbox::write_record` stores one.
fn put_note(pod: &Pod, extra: &[Quad]) {
    let (subject, graph) = faithful::resource_nodes(NOTE);
    let mut quads = faithful::encode(&a_note(), &subject, &graph, "as2").unwrap();
    quads.extend_from_slice(extra);
    pod.write(|w| w.put(NOTE, Content::Rdf(&quads)).map(|_| ()))
        .unwrap();
}

fn read(pod: &Pod, path: &str, accept: &str) -> ldp::LdpOutcome {
    ldp::read(pod, None, BASE, path, &alice(), Some(accept)).unwrap()
}

#[test]
fn a_faithful_resource_answers_the_json_it_was_written_from() {
    let (_m, _d, pod) = pod();
    put_note(&pod, &[]);
    let out = read(&pod, "/~/notes/01H", "application/json");
    assert_eq!(out.media_type, "application/json");
    assert_eq!(out.syntax, conditional::JSON);
    assert_eq!(
        serde_json::from_slice::<Value>(&out.body.into_bytes().unwrap()).unwrap(),
        a_note()
    );
    for accept in [
        "*/*",
        "application/json, text/plain, */*",
        "application/json;q=0.5, text/turtle",
    ] {
        assert_eq!(
            read(&pod, "/~/notes/01H", accept).media_type,
            "text/turtle",
            "{accept}"
        );
    }
}

#[test]
fn what_has_no_json_form_answers_as_before() {
    // Decision F: a document, a container, an auxiliary answer as before.
    let (_m, _d, pod) = pod();
    let doc = format!("{ROOT}doc");
    let quad = Quad::new(
        n(&doc),
        n("https://example.org/p"),
        Literal::new_simple_literal("v"),
        n(&doc),
    );
    pod.write(|w| w.put(&doc, Content::Rdf(&[quad])).map(|_| ()))
        .unwrap();
    for path in ["/~/doc", "/~/", "/~/.acl"] {
        assert_eq!(
            read(&pod, path, "application/json").media_type,
            "text/turtle",
            "{path}"
        );
    }
}

#[test]
fn a_broken_field_escape_falls_back_to_rdf() {
    let (_m, _d, pod) = pod();
    let (subject, graph) = faithful::resource_nodes(NOTE);
    put_note(
        &pod,
        &[Quad::new(
            subject,
            n("at://as2#%zz"),
            Literal::new_simple_literal("x"),
            graph,
        )],
    );
    assert_eq!(
        read(&pod, "/~/notes/01H", "application/json").media_type,
        "text/turtle"
    );
}
