//! The reserved-space guard (stage 4c, H0), with a guard of the store's own
//! making: `{root}ns/` is the namespace, `ns/c…/` its collections, and
//! `ns/c…/{name}` their records. Anything else under `ns/` is malformed,
//! except auxiliaries, which stay the member's.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use brolly_domain::vocab;
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, Pod, PodRead};
use brolly_store::{Kind, Store, StoreError, StoreManager};
use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
use uuid::Uuid;

const ROOT: &str = "https://alice.brolly.test/~/";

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

fn iri(path: &str) -> String {
    format!("{ROOT}{path}")
}

/// One statement in `resource`'s own graph.
fn doc(resource: &str) -> Vec<Quad> {
    let node = NamedNode::new_unchecked(resource);
    vec![Quad::new(
        node.clone(),
        NamedNode::new_unchecked("https://example.org/p"),
        Literal::new_simple_literal("x"),
        GraphName::NamedNode(node),
    )]
}

fn guarded(dir: &std::path::Path) -> StoreManager {
    StoreManager::open(dir, 4, 60)
        .unwrap()
        .with_reserved(Arc::new(Shaped))
}

/// A guarded pod with a storage root.
fn pod() -> (tempfile::TempDir, StoreManager, Arc<Pod>) {
    let dir = tempfile::tempdir().unwrap();
    let stores = guarded(dir.path());
    let pod = stores.pod(Uuid::new_v4()).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();
    (dir, stores, pod)
}

fn exists(pod: &Pod, resource: &str) -> bool {
    pod.read(|r| r.meta(resource)).unwrap().is_some()
}

#[test]
fn put_and_append_refuse_reserved_and_malformed_positions_and_record_nothing() {
    let (_dir, _stores, pod) = pod();
    for (path, refusal) in [
        ("ns/c1/r", "reserved"),
        ("ns/x", "malformed"),
        ("ns/c1/a/b", "malformed"),
    ] {
        let resource = iri(path);
        let put = pod.write(|w| w.put(&resource, Content::Rdf(&doc(&resource))).map(|_| ()));
        let append = pod.write(|w| w.append(&resource, &doc(&resource)).map(|_| ()));
        for result in [put, append] {
            match (refusal, result) {
                ("reserved", Err(StoreError::Reserved)) => {}
                ("malformed", Err(StoreError::Malformed(named))) => assert_eq!(named, resource),
                (_, other) => panic!("{path}: {other:?}"),
            }
        }
        assert!(!exists(&pod, &resource), "{path}");
    }
    assert!(
        !exists(&pod, &iri("ns/")),
        "a refused put makes no container on the way"
    );
}

#[test]
fn the_namespace_its_collections_and_every_auxiliary_stay_open() {
    let (_dir, _stores, pod) = pod();
    for (path, class) in [
        ("notes/x", Class::Open),
        ("ns/", Class::Open),
        ("ns/.acl", Class::Open),
        ("ns/c1/", Class::Collection),
        ("ns/c1/.acl", Class::Open),
        ("ns/c1/r.meta", Class::Open),
        ("ns/c1/r", Class::Reserved),
        ("ns/x", Class::Malformed),
    ] {
        assert_eq!(pod.classify(&iri(path)).unwrap(), class, "{path}");
    }
    assert_eq!(
        pod.classify("https://elsewhere.test/~/ns/c1/r").unwrap(),
        Class::Open,
        "outside the root, the guard is not asked"
    );
    pod.write(|w| {
        w.put(&iri("notes/x"), Content::Rdf(&doc(&iri("notes/x"))))?;
        w.put(&iri("ns/c1/"), Content::Container(&[]))?;
        w.put(&iri("ns/c1/.acl"), Content::Auxiliary(&[]))?;
        w.put(&iri("ns/.acl"), Content::Auxiliary(&[]))?;
        // A write asks the same guard, inside its own transaction.
        assert_eq!(w.classify(&iri("ns/c1/"))?, Class::Collection);
        assert_eq!(w.classify(&iri("ns/c1/r"))?, Class::Reserved);
        assert_eq!(w.classify("https://elsewhere.test/~/ns/c1/r")?, Class::Open);
        Ok(())
    })
    .unwrap();
    assert!(
        exists(&pod, &iri("ns/")),
        "made on the way to the collection"
    );
}

#[test]
fn records_are_written_and_removed_only_at_reserved_positions() {
    let (_dir, _stores, pod) = pod();
    let record = iri("ns/c1/r");
    pod.write(|w| w.put_record(&record, &doc(&record)).map(|_| ()))
        .unwrap();
    let meta = pod.read(|r| r.meta(&record)).unwrap().unwrap();
    assert_eq!(meta.kind, Kind::RdfSource);
    assert!(
        pod.read(|r| r.members(&iri("ns/c1/")))
            .unwrap()
            .contains(&record),
        "contained like any put"
    );

    for elsewhere in ["notes/y", "ns/c1/", "ns/x", "ns/c1/r.acl"] {
        let resource = iri(elsewhere);
        assert!(
            matches!(
                pod.write(|w| w.put_record(&resource, &doc(&resource)).map(|_| ())),
                Err(StoreError::Invalid(_))
            ),
            "{elsewhere}"
        );
    }
    assert!(
        matches!(pod.write(|w| w.remove(&record)), Err(StoreError::Reserved)),
        "remove refuses a record"
    );
    assert!(pod.write(|w| w.remove_record(&record)).unwrap());
    assert!(!exists(&pod, &record));
    assert!(
        matches!(
            pod.write(|w| w.remove_record(&iri("notes/x"))),
            Err(StoreError::Invalid(_))
        ),
        "remove_record removes records only"
    );
}

#[test]
fn without_a_guard_everything_is_open_and_records_have_no_writer() {
    let dir = tempfile::tempdir().unwrap();
    let stores = StoreManager::open(dir.path(), 4, 60).unwrap();
    let pod = stores.pod(Uuid::new_v4()).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();
    let record = iri("ns/c1/r");
    assert_eq!(pod.classify(&record).unwrap(), Class::Open);
    pod.write(|w| w.put(&record, Content::Rdf(&doc(&record))).map(|_| ()))
        .unwrap();
    assert!(matches!(
        pod.write(|w| w.put_record(&record, &doc(&record)).map(|_| ())),
        Err(StoreError::NoGuard)
    ));
    assert!(matches!(
        pod.write(|w| w.remove_record(&record)),
        Err(StoreError::NoGuard)
    ));
    assert!(pod.write(|w| w.remove(&record)).unwrap());
}

#[test]
fn a_resource_left_at_a_malformed_position_can_be_removed_and_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    let stray = iri("ns/stray");
    let mine = iri("ns/c1/mine");
    {
        // Written before the guard existed.
        let bare = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = bare.pod(user).unwrap();
        pod.write(|w| {
            w.create_root(ROOT)?;
            w.put(&stray, Content::Rdf(&doc(&stray)))?;
            w.put(&mine, Content::Rdf(&doc(&mine)))?;
            Ok(())
        })
        .unwrap();
    } // closed: RocksDB admits one open
    let stores = guarded(dir.path());
    let pod = stores.pod(user).unwrap();
    assert!(matches!(
        pod.write(|w| w.put(&stray, Content::Rdf(&doc(&stray))).map(|_| ())),
        Err(StoreError::Malformed(_))
    ));
    assert!(pod.write(|w| w.remove(&stray)).unwrap(), "deletable");
    assert!(
        matches!(pod.write(|w| w.remove(&mine)), Err(StoreError::Reserved)),
        "a non-record at a record's position waits for its protocol"
    );
}

#[test]
fn a_layout_1_pod_upgrades_under_a_guard() {
    // The upgrade records every graph it finds, wherever it sits: it uses
    // the unguarded forms, or a pod with a record would never open.
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    let record = iri("ns/c1/r");
    let stray = iri("ns/x");
    let rdf = dir.path().join("users").join(user.to_string()).join("rdf");
    std::fs::create_dir_all(&rdf).unwrap();
    {
        let node = |s: &str| NamedNode::new_unchecked(s);
        let mut quads: Vec<Quad> = [
            vocab::LDP_BASIC_CONTAINER,
            vocab::LDP_RESOURCE,
            vocab::PIM_STORAGE,
        ]
        .into_iter()
        .map(|class| {
            Quad::new(
                node(ROOT),
                node(vocab::RDF_TYPE),
                node(class),
                GraphName::NamedNode(node(ROOT)),
            )
        })
        .collect();
        quads.extend(doc(&record));
        quads.extend(doc(&stray));
        Store::open(&rdf).unwrap().extend(quads).unwrap();
    }
    let stores = guarded(dir.path());
    let pod = stores.pod(user).unwrap();
    for resource in [&record, &stray] {
        assert_eq!(
            pod.read(|r| r.meta(resource))
                .unwrap()
                .map(|meta| meta.kind),
            Some(Kind::RdfSource),
            "{resource}"
        );
    }
}
