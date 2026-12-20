//! A pod's size on disk tracks what it holds, not how often it was written.
//!
//! RocksDB journals every write to a write-ahead log and only lets a log go
//! once the memtables it covers are flushed. Oxigraph sizes those memtables
//! for one big database (a 512 MB budget), so a small pod never fills one on
//! its own and its log grows with every write it has ever taken. On
//! 2026-12-20 a member's pod measured 594 MB for 16 MB of data: an analytics
//! app appending to a monthly document had left 581 MB of log behind it,
//! and the quota counts the log.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;

use brolly_store::{Content, PodRead, StoreManager};
use oxigraph::model::{GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, Term};
use uuid::Uuid;

const DOC: &str = "https://alice.brolly.test/analytics/2026-12.ttl";

fn rows(round: usize, count: usize) -> Vec<Quad> {
    (0..count)
        .map(|row| {
            Quad::new(
                NamedOrBlankNode::NamedNode(NamedNode::new_unchecked(format!("{DOC}#view{row}"))),
                NamedNode::new_unchecked("https://example.test/createdAt"),
                Term::Literal(Literal::new_simple_literal(format!(
                    "round {round}, row {row}: 2026-12-20T06:10:00.000Z"
                ))),
                GraphName::NamedNode(NamedNode::new_unchecked(DOC)),
            )
        })
        .collect()
}

/// Bytes in the write-ahead log files under a pod's `rdf/`.
fn wal_bytes(pod_dir: &Path) -> u64 {
    std::fs::read_dir(pod_dir.join("rdf"))
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".log"))
        .map(|entry| entry.metadata().unwrap().len())
        .sum()
}

#[test]
fn rewriting_one_document_does_not_grow_the_pod_without_bound() {
    let dir = tempfile::tempdir().unwrap();
    let stores = StoreManager::open(dir.path(), 8, 60).unwrap();
    let alice = Uuid::new_v4();
    let pod = stores.pod(alice).unwrap();

    // 200 whole-document rewrites of 300 rows: ~60 MB of log before the fix.
    for round in 0..200 {
        let quads = rows(round, 300);
        pod.write(|w| w.replace_graph(DOC, &quads)).unwrap();
    }

    let used = stores.pod_bytes(alice).unwrap();
    let log = wal_bytes(&dir.path().join("users").join(alice.to_string()));
    assert!(
        used < 24 * 1024 * 1024,
        "a pod holding one 300-row document measures {used} bytes ({log} of them log)"
    );
}

/// A `PUT` of a document that differs from the stored one by a row writes
/// that row, not the document: what a Solid `PATCH` does underneath, since a
/// patch is solved against a copy and stored back whole. Appending a row an
/// event to a 1000-row document 100 times costs ~1100 rows of log this way,
/// and a full rewrite each time — 100,000 rows in, as many out — before.
#[test]
fn a_put_writes_what_changed_not_the_whole_document() {
    const ROOT: &str = "https://alice.brolly.test/";
    let dir = tempfile::tempdir().unwrap();
    let stores = StoreManager::open(dir.path(), 8, 60).unwrap();
    let alice = Uuid::new_v4();
    let pod = stores.pod(alice).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();

    let mut doc = rows(0, 1000);
    for event in 0..100 {
        doc.push(rows(event + 1, 1).remove(0));
        pod.write(|w| w.put(DOC, Content::Rdf(&doc))).unwrap();
    }

    let held = pod
        .read_store()
        .quads_for_pattern(None, None, None, None)
        .filter_map(Result::ok)
        .filter(|q| q.graph_name == GraphName::NamedNode(NamedNode::new_unchecked(DOC)))
        .count();
    // `rows(n, 1)` is row 0 of round n: a distinct value each event.
    assert_eq!(held, 1100);
    let used = stores.pod_bytes(alice).unwrap();
    let log = wal_bytes(&dir.path().join("users").join(alice.to_string()));
    assert!(
        log < 4 * 1024 * 1024,
        "100 one-row appends left {log} bytes of log (pod: {used})"
    );
}
