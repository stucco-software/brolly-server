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

use brolly_store::StoreManager;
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
