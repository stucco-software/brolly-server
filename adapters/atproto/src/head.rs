//! The repo head, in the pod (stage 4c, H1).
//!
//! A member's repo head (the root CID and rev of their latest signed commit)
//! is protocol state outside the storage root: the named graph [`GRAPH`],
//! written with `PodWrite::replace_graph`, so it commits in the same
//! Oxigraph transaction as the record resources it describes. Only there can
//! the head commit atomically with the records (Decision A).
//!
//! ```text
//! <urn:brolly:atproto:repo> brolly:root "bafyrei…" ;
//!                           brolly:rev "3mx7jkbynlu22" ;
//!                           brolly:layout "at" .
//! ```
//!
//! `brolly:layout "at"` records that H10's relocation has run for this pod.
//! Only a complete relocation writes it ([`mark_relocated`]), and [`write`](fn@write)
//! keeps a mark it finds, so moving the head never drops it.
//!
//! `atproto_repos` (`crate::state`) stays as the **mirror**: an index,
//! rebuildable. [`current`] is the rule every reader and writer applies to
//! the two (H1, H9).

use atrium_api::types::string::Tid;
use brolly_domain::vocab;
use brolly_store::StoreError;
use brolly_store::resources::{PodRead, PodWrite};
use oxigraph::model::{
    GraphNameRef, Literal, NamedNode, NamedNodeRef, NamedOrBlankNodeRef, Quad, Term,
};

use crate::state::RepoState;

/// The graph holding the pod head; also the subject of its statements. Not
/// an `https` IRI, so no LDP path names it, and outside every storage root,
/// so `replace_graph` accepts it. It is in the export, which writes every
/// graph (`server/src/account.rs`).
pub const GRAPH: &str = "urn:brolly:atproto:repo";
/// The head commit's CID.
pub const ROOT: &str = "https://brolly.id/ns#root";
/// The head commit's rev, a TID.
pub const REV: &str = "https://brolly.id/ns#rev";
/// The ATProto layout mark. The same IRI the store's upgrade uses for its
/// own mark, which lives on another subject in another graph
/// ([`brolly_store::METADATA_GRAPH`]), so the two never meet.
pub const LAYOUT: &str = vocab::BROLLY_LAYOUT;
/// The one layout value: records live under `/~/at/` (H0, H10).
pub const LAYOUT_AT: &str = "at";

/// The head as the pod holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodHead {
    /// The head commit's CID, as text.
    pub root: String,
    /// The head commit's rev.
    pub rev: Tid,
    /// `brolly:layout "at"` is present: H10's relocation has completed.
    pub relocated: bool,
}

/// The current head (H1): whichever of the pod head and the mirror has the
/// higher rev. `pod_behind` is true when the pod head is absent or older
/// than the mirror, which only an old-path pod copy that failed (or a pod
/// from before this part) leaves, and catch-up repairs (H10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Current {
    /// The current head commit's CID, as text.
    pub root: String,
    /// The current head commit's rev.
    pub rev: Tid,
    /// The pod head is absent or older than the mirror, so catch-up has
    /// work to do (H10). False when the two are equal.
    pub pod_behind: bool,
}

/// One statement in the head graph, about the graph itself, with a plain
/// string value.
fn statement(predicate: &str, value: &str) -> Quad {
    let graph = NamedNode::new_unchecked(GRAPH);
    Quad::new(
        graph.clone(),
        NamedNode::new_unchecked(predicate),
        Literal::new_simple_literal(value),
        graph,
    )
}

/// The value of `predicate` in the head graph, if it has one. Two values are
/// `StoreError::Invalid`: either could iterate first, so neither is the head.
fn value(r: &impl PodRead, predicate: &str) -> Result<Option<String>, StoreError> {
    let graph = NamedNodeRef::new_unchecked(GRAPH);
    let mut matches = r.quads_for_pattern(
        Some(NamedOrBlankNodeRef::NamedNode(graph)),
        Some(NamedNodeRef::new_unchecked(predicate)),
        None,
        Some(GraphNameRef::NamedNode(graph)),
    );
    let first = matches.next().transpose()?;
    if matches.next().transpose()?.is_some() {
        return Err(StoreError::Invalid(format!(
            "the pod head has more than one <{predicate}>"
        )));
    }
    match first.map(|quad| quad.object) {
        None => Ok(None),
        Some(Term::Literal(literal)) => Ok(Some(literal.value().to_string())),
        Some(other) => Err(StoreError::Invalid(format!(
            "the pod head's <{predicate}> is {other}, not a literal"
        ))),
    }
}

/// Whether the layout mark is present (H10), with or without a `brolly:root`
/// beside it: relocation's "already done" and the old path's "relocate
/// first" ask this, not [`read`], so a pod whose head was lost after it was
/// relocated still reads as relocated. A value this server doesn't know is
/// an error, not "unrelocated": a newer server wrote it.
pub fn relocated(r: &impl PodRead) -> Result<bool, StoreError> {
    match value(r, LAYOUT)?.as_deref() {
        None => Ok(false),
        Some(LAYOUT_AT) => Ok(true),
        Some(other) => Err(StoreError::Invalid(format!(
            "the pod's ATProto layout is {other:?}, which this server doesn't know"
        ))),
    }
}

/// The pod head, or `None` when the pod has none (no `brolly:root`). A head
/// with a root and no rev, a rev that isn't a TID, or an unknown layout is
/// `StoreError::Invalid`: "absent" means "behind every mirror", and a broken
/// head must not read as that.
///
/// `r` must be one snapshot: `Pod::read`'s reader or a `PodWrite`. Not
/// `Pod::read_store()`, which snapshots per pattern, so the root, the rev and
/// the mark could come from different commits.
pub fn read(r: &impl PodRead) -> Result<Option<PodHead>, StoreError> {
    let Some(root) = value(r, ROOT)? else {
        return Ok(None);
    };
    let Some(rev) = value(r, REV)? else {
        return Err(StoreError::Invalid(format!(
            "the pod head names root {root} and no rev"
        )));
    };
    let rev = Tid::new(rev.clone())
        .map_err(|e| StoreError::Invalid(format!("the pod head's rev {rev} is not a TID: {e}")))?;
    Ok(Some(PodHead {
        root,
        rev,
        relocated: relocated(r)?,
    }))
}

/// Move the pod head to `root` at `rev`, inside the caller's write. Replaces
/// the root and the rev, and keeps a layout mark it finds (it never adds
/// one: only [`mark_relocated`] does).
pub fn write(w: &mut PodWrite<'_>, root: &str, rev: &Tid) -> Result<(), StoreError> {
    let mut quads = vec![statement(ROOT, root), statement(REV, rev.as_str())];
    if relocated(&*w)? {
        quads.push(statement(LAYOUT, LAYOUT_AT));
    }
    w.replace_graph(GRAPH, &quads)
}

/// Write the layout mark (H10 step 4). Idempotent: a present mark is left as
/// it is. An unknown layout is `StoreError::Invalid`, not overwritten or
/// joined by a second one.
pub fn mark_relocated(w: &mut PodWrite<'_>) -> Result<(), StoreError> {
    if relocated(&*w)? {
        return Ok(());
    }
    w.insert(&[statement(LAYOUT, LAYOUT_AT)])
}

/// Drop the head's root and rev and keep the layout mark (stage 4c, H10),
/// on a relocated pod only; one that isn't is left as it is. Returns whether
/// it dropped them. What a partly failed rebuild does to a head older than
/// the one it rebuilt to (`resync::reconcile_at`):
/// a headless pod is behind every mirror, and every catch-up of a headless
/// pod rebuilds it whole and prunes, while a head left in place would claim
/// the pod holds exactly that commit's records. The mark stays, so nothing
/// relocates the pod again.
pub fn forget(w: &mut PodWrite<'_>) -> Result<bool, StoreError> {
    if !relocated(&*w)? {
        return Ok(false);
    }
    w.replace_graph(GRAPH, &[statement(LAYOUT, LAYOUT_AT)])?;
    Ok(true)
}

/// The current-head rule (H1): the higher rev wins; an absent pod head is
/// behind; equal revs are the same commit, so they take the mirror's root
/// and are not behind. TIDs order as their text does (`crate::tid`).
pub fn current(pod: Option<&PodHead>, mirror: &RepoState) -> Current {
    match pod {
        Some(head) if head.rev.as_str() > mirror.rev.as_str() => Current {
            root: head.root.clone(),
            rev: head.rev.clone(),
            pod_behind: false,
        },
        Some(head) if head.rev == mirror.rev => Current {
            root: mirror.root_cid.clone(),
            rev: mirror.rev.clone(),
            pod_behind: false,
        },
        _ => Current {
            root: mirror.root_cid.clone(),
            rev: mirror.rev.clone(),
            pod_behind: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use brolly_store::StoreManager;
    use brolly_store::resources::{Content, Pod};

    const STORAGE: &str = "https://alice.brolly.test/~/";
    const A: &str = "3kaaaaaaaaaaa";
    const B: &str = "3kbbbbbbbbbbb";
    const C: &str = "3kccccccccccc";

    /// A pod with a storage root, so "outside the root" means something.
    fn pod() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(STORAGE)).unwrap();
        (dir, pod)
    }

    fn tid(text: &str) -> Tid {
        Tid::new(text.to_string()).unwrap()
    }

    fn mirror(root: &str, rev: &str) -> RepoState {
        RepoState {
            root_cid: root.to_string(),
            rev: tid(rev),
            // The books play no part in the current-head rule.
            announced_rev: tid(rev),
        }
    }

    fn pod_head(root: &str, rev: &str) -> PodHead {
        PodHead {
            root: root.to_string(),
            rev: tid(rev),
            relocated: false,
        }
    }

    /// How many statements the head graph holds.
    fn statements(pod: &Pod) -> usize {
        pod.read_store()
            .quads_for_pattern(
                None,
                None,
                None,
                Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(GRAPH))),
            )
            .count()
    }

    #[test]
    fn a_pod_with_no_head_reads_none() {
        let (_dir, pod) = pod();
        assert_eq!(read(&pod.read_store()).unwrap(), None);
    }

    #[test]
    fn the_head_round_trips_and_a_second_write_replaces_it() {
        let (_dir, pod) = pod();
        pod.write(|w| write(w, "bafyone", &tid(A))).unwrap();
        assert_eq!(
            read(&pod.read_store()).unwrap(),
            Some(pod_head("bafyone", A))
        );
        pod.write(|w| write(w, "bafytwo", &tid(B))).unwrap();
        assert_eq!(
            read(&pod.read_store()).unwrap(),
            Some(pod_head("bafytwo", B))
        );
        assert_eq!(
            statements(&pod),
            2,
            "one root and one rev: replaced, not added to"
        );
    }

    #[test]
    fn the_head_commits_in_the_same_write_as_a_record_or_not_at_all() {
        // H1: the head lives in the pod so that it commits atomically with
        // the record resources (Decision A).
        let (_dir, pod) = pod();
        let doc = format!("{STORAGE}doc");
        pod.write(|w| {
            w.put(&doc, Content::Rdf(&[]))?;
            write(w, "bafyone", &tid(A))
        })
        .unwrap();
        assert!(pod.read_store().meta(&doc).unwrap().is_some());
        assert_eq!(
            read(&pod.read_store()).unwrap().map(|head| head.root),
            Some("bafyone".to_string())
        );

        let other = format!("{STORAGE}other");
        let refused = crate::ingest::in_one_write(&pod, |w| {
            w.put(&other, Content::Rdf(&[]))?;
            write(w, "bafytwo", &tid(B))?;
            Err::<(), _>(crate::ingest::IngestError::NoType)
        });
        assert!(refused.is_err());
        assert_eq!(
            read(&pod.read_store()).unwrap().map(|head| head.root),
            Some("bafyone".to_string()),
            "a refused write moves no head"
        );
        assert_eq!(pod.read_store().meta(&other).unwrap(), None);
    }

    #[test]
    fn moving_the_head_keeps_the_layout_mark() {
        // Only a complete relocation writes the mark (H10); nothing that
        // moves the head may drop it.
        let (_dir, pod) = pod();
        pod.write(|w| write(w, "bafyone", &tid(A))).unwrap();
        pod.write(mark_relocated).unwrap();
        pod.write(|w| write(w, "bafytwo", &tid(B))).unwrap();
        assert_eq!(
            read(&pod.read_store()).unwrap(),
            Some(PodHead {
                relocated: true,
                ..pod_head("bafytwo", B)
            })
        );
        pod.write(mark_relocated).unwrap();
        assert_eq!(statements(&pod), 3, "marking twice is one mark");
    }

    #[test]
    fn a_head_that_does_not_parse_is_invalid_not_absent() {
        // Absent means "behind every mirror", which a reader then acts on.
        // A broken head must not read as that.
        for (rev, layout) in [
            (Some("not-a-tid"), None),
            (None, None),
            (Some(A), Some("elsewhere")),
        ] {
            let (_dir, pod) = pod();
            let mut quads = vec![statement(ROOT, "bafyone")];
            if let Some(rev) = rev {
                quads.push(statement(REV, rev));
            }
            if let Some(layout) = layout {
                quads.push(statement(LAYOUT, layout));
            }
            pod.write(|w| w.replace_graph(GRAPH, &quads)).unwrap();
            assert!(
                matches!(read(&pod.read_store()), Err(StoreError::Invalid(_))),
                "{rev:?} {layout:?}"
            );
        }
    }

    #[test]
    fn a_head_with_two_values_for_one_field_is_invalid() {
        // Two revs would read as whichever quad iterates first.
        let (_dir, pod) = pod();
        let quads = [
            statement(ROOT, "bafyone"),
            statement(REV, A),
            statement(REV, B),
        ];
        pod.write(|w| w.replace_graph(GRAPH, &quads)).unwrap();
        assert!(matches!(
            read(&pod.read_store()),
            Err(StoreError::Invalid(_))
        ));
    }

    #[test]
    fn marking_over_an_unknown_layout_is_refused_and_adds_no_second_one() {
        let (_dir, pod) = pod();
        let quads = [
            statement(ROOT, "bafyone"),
            statement(REV, A),
            statement(LAYOUT, "elsewhere"),
        ];
        pod.write(|w| w.replace_graph(GRAPH, &quads)).unwrap();
        assert!(matches!(
            pod.write(mark_relocated),
            Err(StoreError::Invalid(_))
        ));
        let layouts = pod
            .read_store()
            .quads_for_pattern(
                None,
                Some(NamedNodeRef::new_unchecked(LAYOUT)),
                None,
                Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(GRAPH))),
            )
            .count();
        assert_eq!(layouts, 1, "the unknown layout stays the only one");
    }

    #[test]
    fn the_current_head_is_the_higher_rev_and_an_absent_pod_head_is_behind() {
        let at_b = mirror("bafymirror", B);
        assert_eq!(
            current(Some(&pod_head("bafypod", C)), &at_b),
            Current {
                root: "bafypod".into(),
                rev: tid(C),
                pod_behind: false,
            },
            "the pod ahead"
        );
        assert_eq!(
            current(Some(&pod_head("bafypod", A)), &at_b),
            Current {
                root: "bafymirror".into(),
                rev: tid(B),
                pod_behind: true,
            },
            "the mirror ahead"
        );
        assert_eq!(
            current(None, &at_b),
            Current {
                root: "bafymirror".into(),
                rev: tid(B),
                pod_behind: true,
            },
            "no pod head"
        );
        assert_eq!(
            current(Some(&pod_head("bafymirror", B)), &at_b),
            Current {
                root: "bafymirror".into(),
                rev: tid(B),
                pod_behind: false,
            },
            "equal revs: one commit, not behind"
        );
    }
}
