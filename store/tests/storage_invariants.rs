//! Phase 2 invariants, as tests rather than conventions.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_domain::iri::{iris_in, is_canonical};
use brolly_store::index::{self, NotePointer};
use brolly_store::{InstanceStore, METADATA_GRAPH, PodRead, StoreManager};
use oxigraph::model::{GraphName, GraphNameRef, NamedNode, NamedOrBlankNode, Quad, Term};
use serde_json::json;
use uuid::Uuid;

fn node(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn manager() -> (StoreManager, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mgr = StoreManager::open(dir.path(), 8, 60).expect("open manager");
    (mgr, dir)
}

// --- the write path canonicalizes ------------------------------------------

#[test]
fn non_canonical_iris_cannot_survive_the_write_path() {
    let (mgr, _dir) = manager();
    let user = Uuid::new_v4();
    let pod = mgr.pod(user).unwrap();
    let graph = node("https://alice.brolly.id/inbox");

    // Exactly what Mastodon sends: the http spelling of AS2.
    let hostile = vec![Quad::new(
        NamedOrBlankNode::NamedNode(node("https://alice.brolly.id/notes/1")),
        node("http://www.w3.org/ns/activitystreams#content"),
        Term::NamedNode(node("http://www.w3.org/ns/activitystreams#Public")),
        GraphName::NamedNode(graph.clone()),
    )];
    pod.write(|w| w.insert(&hostile)).unwrap();

    let stored: Vec<Quad> = pod
        .read_store()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(graph.as_ref())),
        )
        .filter_map(Result::ok)
        .collect();

    assert!(!stored.is_empty());
    for quad in &stored {
        for iri in iris_in(quad) {
            assert!(is_canonical(iri), "{iri} reached storage non-canonical");
        }
    }
}

#[test]
fn records_round_trip_through_a_real_store() {
    let (mgr, _dir) = manager();
    let pod = mgr.pod(Uuid::new_v4()).unwrap();
    let subject = node("https://alice.brolly.id/records/1");

    let record = json!({
        "$type": "app.bsky.feed.post",
        "text": "stored and read back",
        "langs": ["en"],
        "reply": {"root": {"uri": "at://x/1"}}
    });
    let encoded =
        brolly_domain::faithful::encode(&record, &subject, &subject, "app.bsky.feed.post").unwrap();
    pod.write(|w| w.insert(&encoded)).unwrap();

    let quads: Vec<Quad> = pod
        .read_store()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(subject.as_ref())),
        )
        .filter_map(Result::ok)
        .collect();

    let decoded = brolly_domain::faithful::decode(&quads, &subject).unwrap();
    assert_eq!(decoded, record, "storage must not be lossy");
}

// --- pods are isolated ------------------------------------------------------

#[test]
fn pods_are_isolated_and_delete_is_rm_rf() {
    let (mgr, _dir) = manager();
    let alice = Uuid::new_v4();
    let bob = Uuid::new_v4();
    let subject = node("https://alice.brolly.id/records/1");

    let encoded = brolly_domain::faithful::encode(
        &json!({"text": "alice's"}),
        &subject,
        &subject,
        "test.note",
    )
    .unwrap();
    mgr.pod(alice)
        .unwrap()
        .write(|w| w.insert(&encoded))
        .unwrap();

    let bob_pod = mgr.pod(bob).unwrap();
    assert_eq!(
        bob_pod
            .read_store()
            .quads_for_pattern(None, None, None, None)
            .map(Result::unwrap)
            // A new pod holds only its layout mark, in the metadata graph.
            .filter(|q| !matches!(&q.graph_name, GraphName::NamedNode(g) if g.as_str() == METADATA_GRAPH))
            .count(),
        0,
        "one user's write must not appear in another's pod"
    );

    assert!(mgr.pod_bytes(alice).unwrap() > 0);
    mgr.delete_pod(alice).unwrap();
    assert!(!mgr.pod_exists(alice));
    assert_eq!(mgr.pod_bytes(alice).unwrap(), 0, "delete is rm -rf");
}

// --- the index holds pointers, never content --------------------------------

fn seed_index(store: &InstanceStore) {
    for (n, when) in [("1", "2026-08-18T10:00:00Z"), ("2", "2026-08-18T11:00:00Z")] {
        index::record_note(
            store,
            &NotePointer {
                note: node(&format!("https://alice.brolly.id/notes/{n}")),
                author: node("https://alice.brolly.id/actor"),
                published: when.to_string(),
                audience: node("https://www.w3.org/ns/activitystreams#Public"),
                in_reply_to: None,
                tags: Vec::new(),
            },
        )
        .unwrap();
    }
}

#[test]
fn the_index_uses_only_allowlisted_predicates() {
    let (mgr, _dir) = manager();
    seed_index(mgr.instance());

    let used: Vec<String> = mgr
        .instance()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(
                node(index::PUBLIC_TIMELINE).as_ref(),
            )),
        )
        .filter_map(Result::ok)
        .map(|q| q.predicate.as_str().to_string())
        .collect();

    assert!(!used.is_empty());
    for predicate in &used {
        assert!(
            index::ALLOWED_PREDICATES.contains(&predicate.as_str()),
            "{predicate} is not a pointer or filter key — the index must never hold content"
        );
    }
    assert!(
        !used
            .iter()
            .any(|p| p.contains("content") || p.contains("#text")),
        "content predicate leaked into the index"
    );
}

#[test]
fn public_timeline_is_ordered_and_paginated() {
    let (mgr, _dir) = manager();
    seed_index(mgr.instance());
    let public = node("https://www.w3.org/ns/activitystreams#Public");

    let page = index::public_timeline(mgr.instance(), &public, 10, None).unwrap();
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].published, "2026-08-18T11:00:00Z", "newest first");

    let next =
        index::public_timeline(mgr.instance(), &public, 10, Some("2026-08-18T11:00:00Z")).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].published, "2026-08-18T10:00:00Z");

    let limited = index::public_timeline(mgr.instance(), &public, 1, None).unwrap();
    assert_eq!(limited.len(), 1, "limit is applied in the engine");
}

#[test]
fn dangling_rows_sweep_and_the_index_rebuilds() {
    let (mgr, _dir) = manager();
    seed_index(mgr.instance());
    let public = node("https://www.w3.org/ns/activitystreams#Public");

    // A pod deletes a note; the row is left dangling until dereference sweeps it.
    index::forget_note(mgr.instance(), &node("https://alice.brolly.id/notes/1")).unwrap();
    assert_eq!(
        index::public_timeline(mgr.instance(), &public, 10, None)
            .unwrap()
            .len(),
        1
    );

    index::clear(mgr.instance()).unwrap();
    assert!(
        index::public_timeline(mgr.instance(), &public, 10, None)
            .unwrap()
            .is_empty(),
        "clear is the first half of a rebuild"
    );

    seed_index(mgr.instance());
    assert_eq!(
        index::public_timeline(mgr.instance(), &public, 10, None)
            .unwrap()
            .len(),
        2,
        "replay reproduces the index"
    );
}

#[test]
fn the_index_can_count_its_notes_without_opening_a_pod() {
    // ADR 0005 R8: NodeInfo's post count is a cross-user aggregate, which is
    // precisely what the server agent exists for.
    let dir = tempfile::tempdir().unwrap();
    let manager = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
    let index = manager.instance();

    assert_eq!(brolly_store::index::count_notes(index).unwrap(), 0);

    for n in 1..=3 {
        brolly_store::index::record_note(
            index,
            &brolly_store::index::NotePointer {
                note: oxigraph::model::NamedNode::new_unchecked(format!(
                    "https://alice.brolly.test/~/notes/{n}"
                )),
                author: oxigraph::model::NamedNode::new_unchecked(
                    "https://alice.brolly.test/actor",
                ),
                published: format!("2026-08-26T0{n}:00:00Z"),
                audience: oxigraph::model::NamedNode::new_unchecked(
                    "https://www.w3.org/ns/activitystreams#Public",
                ),
                // A reply carries an extra predicate; the count must not move
                // with the number of triples a row happens to have.
                in_reply_to: (n == 2).then(|| {
                    oxigraph::model::NamedNode::new_unchecked("https://alice.brolly.test/~/notes/1")
                }),
                tags: Vec::new(),
            },
        )
        .unwrap();
    }

    assert_eq!(brolly_store::index::count_notes(index).unwrap(), 3);
}

#[test]
fn a_pointer_keeps_what_it_was_first_recorded_with() {
    // A later record of the same note, such as a replayed Create, must not add
    // a second author (anyone who boosts a post could claim it) or a second
    // published time (the note would be listed twice, at the later time).
    let (mgr, _dir) = manager();
    let note = "https://alice.brolly.id/~/notes/1";
    let pointer = |author: &str, published: &str| NotePointer {
        note: node(note),
        author: node(author),
        published: published.to_string(),
        audience: node("https://www.w3.org/ns/activitystreams#Public"),
        in_reply_to: None,
        tags: Vec::new(),
    };

    assert!(!index::is_indexed(mgr.instance(), &node(note)).unwrap());
    index::record_note(
        mgr.instance(),
        &pointer("https://alice.brolly.id/actor", "2026-09-17T10:00:00Z"),
    )
    .unwrap();
    assert!(index::is_indexed(mgr.instance(), &node(note)).unwrap());

    index::record_note(
        mgr.instance(),
        &pointer("https://mallory.brolly.id/actor", "2026-09-17T11:00:00Z"),
    )
    .unwrap();

    let values = |predicate: &str| -> Vec<String> {
        mgr.instance()
            .quads_for_pattern(None, Some(node(predicate).as_ref()), None, None)
            .filter_map(Result::ok)
            .map(|quad| quad.object.to_string())
            .collect()
    };
    assert_eq!(
        values(index::P_AUTHOR),
        vec!["<https://alice.brolly.id/actor>".to_string()]
    );
    assert_eq!(
        values(index::P_PUBLISHED),
        vec!["\"2026-09-17T10:00:00Z\"".to_string()],
        "a second published literal lists the note twice"
    );
    assert_eq!(index::count_notes(mgr.instance()).unwrap(), 1);
}

#[test]
fn concurrent_first_records_of_one_note_write_one_pointer() {
    // A redelivered Create can race its original. Both see the note unindexed
    // unless check-then-write is atomic, and the pointer gets two authors.
    let (stores, _dir) = manager();
    let stores = std::sync::Arc::new(stores);
    let note = node("https://alice.brolly.test/~/notes/01J8Z0000000000000000000A1");

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let writers: Vec<_> = (0..8)
        .map(|i| {
            let stores = std::sync::Arc::clone(&stores);
            let barrier = std::sync::Arc::clone(&barrier);
            let note = note.clone();
            std::thread::spawn(move || {
                barrier.wait();
                index::record_note(
                    stores.instance(),
                    &NotePointer {
                        note,
                        author: node(&format!("https://member{i}.brolly.test/actor")),
                        published: format!("2026-09-18T12:00:0{i}Z"),
                        audience: node("https://www.w3.org/ns/activitystreams#Public"),
                        in_reply_to: None,
                        tags: Vec::new(),
                    },
                )
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap().unwrap();
    }

    assert_eq!(index::count_notes(stores.instance()).unwrap(), 1);
}

#[test]
fn forget_unlisted_removes_old_unlisted_rows_once() {
    // Spec U4: rows indexed before the fix for notes that are unlisted
    // (Public in `cc` only) come off the public timeline, once.
    let (mgr, _dir) = manager();
    let index = mgr.instance();
    seed_index(index);
    let public = "https://alice.brolly.id/notes/1";
    let unlisted = "https://alice.brolly.id/notes/2";
    let fetch = |note: &str| {
        Some(if note == unlisted {
            json!({"id": note, "to": ["https://alice.brolly.id/followers"],
                   "cc": ["https://www.w3.org/ns/activitystreams#Public"]})
        } else {
            json!({"id": note, "to": ["https://www.w3.org/ns/activitystreams#Public"]})
        })
    };

    assert_eq!(
        index::forget_unlisted(index, "2026-12-17T00:00:00Z", fetch).unwrap(),
        1
    );
    assert!(index::is_indexed(index, &node(public)).unwrap());
    assert!(!index::is_indexed(index, &node(unlisted)).unwrap());
    assert_eq!(index::count_notes(index).unwrap(), 1);

    // The marker holds: a second run fetches nothing and forgets nothing.
    let mut fetched = 0;
    let again = index::forget_unlisted(index, "2026-12-18T00:00:00Z", |_| {
        fetched += 1;
        None
    })
    .unwrap();
    assert_eq!((again, fetched), (0, 0));

    // And the marker is an allowed predicate, not a note on the timeline.
    let page = index::public_timeline(
        index,
        &node("https://www.w3.org/ns/activitystreams#Public"),
        10,
        None,
    )
    .unwrap();
    assert_eq!(page.len(), 1);
}

// --- the replies graph and tag keys (Mastodon Tier 1, T5, T6) -------------------

const PUBLIC: &str = "https://www.w3.org/ns/activitystreams#Public";

#[test]
fn replies_graph_is_not_the_public_timeline() {
    let (mgr, _dir) = manager();
    let index = mgr.instance();
    index::record_reply(
        index,
        "https://bob.brolly.test/~/notes/2",
        "https://alice.brolly.test/~/notes/1",
        &["https://bob.brolly.test/followers".to_string()],
    )
    .unwrap();
    assert!(
        index::public_note_iris(index, 10, None).unwrap().is_empty(),
        "a reply pointer listed on the public timeline"
    );
    assert_eq!(index::count_notes(index).unwrap(), 0);
    assert_eq!(
        index::replies_of(index, "https://alice.brolly.test/~/notes/1"),
        ["https://bob.brolly.test/~/notes/2"]
    );
    // Only allowlisted predicates in the replies graph too.
    for quad in index
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(node(index::REPLIES).as_ref())),
        )
        .filter_map(Result::ok)
    {
        assert!(
            index::REPLY_PREDICATES.contains(&quad.predicate.as_str()),
            "{}",
            quad.predicate
        );
    }
}

#[test]
fn forget_reply_removes_it() {
    let (mgr, _dir) = manager();
    let index = mgr.instance();
    let parent = "https://alice.brolly.test/~/notes/1";
    let reply = "https://bob.brolly.test/~/notes/2";
    index::record_reply(index, reply, parent, &[PUBLIC.to_string()]).unwrap();
    index::forget_reply(index, reply).unwrap();
    assert!(index::replies_of(index, parent).is_empty());
    assert_eq!(index::reply_count(index, parent), 0);
}

#[test]
fn reply_count_ignores_private_replies() {
    let (mgr, _dir) = manager();
    let index = mgr.instance();
    let parent = "https://alice.brolly.test/~/notes/1";
    for (n, audience) in [
        (2, vec![PUBLIC.to_string()]),
        (
            3,
            vec![
                "https://bob.brolly.test/followers".to_string(),
                "as:Public".to_string(),
            ],
        ),
        (4, vec!["https://bob.brolly.test/followers".to_string()]),
        (5, vec!["https://alice.brolly.test/actor".to_string()]),
    ] {
        index::record_reply(
            index,
            &format!("https://bob.brolly.test/~/notes/{n}"),
            parent,
            &audience,
        )
        .unwrap();
    }
    assert_eq!(index::replies_of(index, parent).len(), 4);
    assert_eq!(
        index::reply_count(index, parent),
        2,
        "public and unlisted only"
    );
}

#[test]
fn the_backfill_marker_sets_and_clears() {
    let (mgr, _dir) = manager();
    let index = mgr.instance();
    assert_eq!(index::backfill_marker(index), None);
    index::set_backfill_marker(index, "2026-12-17T00:00:00Z").unwrap();
    assert_eq!(
        index::backfill_marker(index).as_deref(),
        Some("2026-12-17T00:00:00Z")
    );
    index::clear_backfill_marker(index).unwrap();
    assert_eq!(index::backfill_marker(index), None);
}

fn tagged(index: &InstanceStore, n: u32, published: &str, tags: &[&str]) {
    index::record_note(
        index,
        &NotePointer {
            note: node(&format!("https://alice.brolly.test/~/notes/{n}")),
            author: node("https://alice.brolly.test/actor"),
            published: published.to_string(),
            audience: node(PUBLIC),
            in_reply_to: None,
            tags: tags.iter().map(|t| t.to_string()).collect(),
        },
    )
    .unwrap();
}

#[test]
fn tags_by_prefix_are_distinct() {
    let (mgr, _dir) = manager();
    let index = mgr.instance();
    tagged(index, 1, "2026-01-01T00:00:00Z", &["rust", "rustlang"]);
    tagged(index, 2, "2026-01-02T00:00:00Z", &["rust"]);
    tagged(index, 3, "2026-01-03T00:00:00Z", &["solid"]);
    assert_eq!(
        index::tags_with_prefix(index, "rus", 10),
        ["rust", "rustlang"]
    );
    assert_eq!(index::tags_with_prefix(index, "rus", 1), ["rust"]);
    assert!(index::tags_with_prefix(index, "x", 10).is_empty());
}

#[test]
fn tagged_public_notes_newest_first() {
    let (mgr, _dir) = manager();
    let index = mgr.instance();
    tagged(index, 1, "2026-01-01T00:00:00Z", &["rust"]);
    tagged(index, 2, "2026-01-02T00:00:00Z", &["solid"]);
    tagged(index, 3, "2026-01-03T00:00:00Z", &["rust"]);
    let notes: Vec<String> = index::public_note_iris_tagged(index, "rust", 10, None)
        .into_iter()
        .map(|(iri, _)| iri)
        .collect();
    assert_eq!(
        notes,
        [
            "https://alice.brolly.test/~/notes/3",
            "https://alice.brolly.test/~/notes/1"
        ]
    );
    let older = index::public_note_iris_tagged(index, "rust", 10, Some("2026-01-03T00:00:00Z"));
    assert_eq!(older.len(), 1);
}
