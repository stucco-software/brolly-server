//! Who follows whom.
//!
//! Both sides are recorded, in the pod of whoever the fact is about: a
//! member's followers live in *their* pod, and who they follow lives there
//! too. Delivery resolves recipients by reading the author's own followers,
//! which keeps fan-out a single-store read — the same property the inbox gives
//! the timeline.
//!
//! `as:followers` and `as:following` rather than anything invented: they are
//! the predicates the actor document already advertises as collections, so a
//! Solid client reading the pod sees the same graph a fediverse client sees
//! through the collection endpoints.
//!
//! `#social` is protocol state outside the storage root, so it is written with
//! `PodWrite`'s outside-root methods.

use brolly_store::StoreError;
use brolly_store::resources::{PodRead, PodWrite};
use oxigraph::model::{GraphName, GraphNameRef, Literal, NamedNode, NamedOrBlankNode, Quad, Term};

pub const AS_FOLLOWERS: &str = "https://www.w3.org/ns/activitystreams#followers";
pub const AS_FOLLOWING: &str = "https://www.w3.org/ns/activitystreams#following";

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

/// The graph a member's social relationships live in.
///
/// Derived from the actor IRI rather than being a fixed name, so two actors'
/// relationships cannot end up in one graph if a pod ever holds both.
/// Ours: AS2 has no term for a follow that has been asked for and not yet
/// granted. `as:Follow` is the activity, not the pending state.
const PENDING: &str = "https://brolly.id/ns#pendingFollower";

fn graph_for(actor: &str) -> NamedNode {
    iri(&format!("{actor}#social"))
}

/// Everyone waiting on `actor` to approve them.
///
/// A locked account's Follow lands here instead of in `followers`, which is the
/// whole of what "locked" means. The predecessor accepted the flag and then
/// recorded the follow unconditionally, so locking an account did nothing —
/// and did nothing *invisibly*, since the profile still showed the lock.
pub fn pending(store: &impl PodRead, actor: &str) -> Vec<String> {
    objects(store, actor, &Role::Pending.membership())
}

/// Ours, for what AS2 has no term for; `PENDING` is one of them.
const NS: &str = "https://brolly.id/ns#";

/// Which edge an actor holds in an owner's social graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// They follow the owner.
    Follower,
    /// The owner follows them.
    Following,
    /// They asked to follow the owner, whose account is locked.
    Pending,
    /// The owner asked to follow them and has no answer yet.
    Requested,
}

impl Role {
    /// The membership predicate, `<owner> P <other>`. The two AS2 ones are
    /// what the collections publish (BR2 (6)); the other two are ours.
    fn membership(self) -> String {
        match self {
            Role::Follower => AS_FOLLOWERS.to_string(),
            Role::Following => AS_FOLLOWING.to_string(),
            Role::Pending => PENDING.to_string(),
            Role::Requested => format!("{NS}requestedFollow"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Role::Follower => "follower",
            Role::Following => "following",
            Role::Pending => "pending",
            Role::Requested => "requested",
        }
    }

    /// `<other> brolly:{role}Since "time"`: when this edge began.
    fn since(self) -> String {
        format!("{NS}{}Since", self.name())
    }

    /// `<other> brolly:{role}Via <follow>`: the Follow that made it.
    fn via(self) -> String {
        format!("{NS}{}Via", self.name())
    }
}

/// One edge: the other actor, when it began, and the Follow behind it.
/// `since` and `via` are absent on edges recorded before BR5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub actor: String,
    pub since: Option<String>,
    pub via: Option<String>,
}

/// Record an edge in `owner`'s graph. Idempotent: a Follow re-sent after a
/// missed Accept replaces the edge rather than adding a second.
pub fn put(
    w: &mut PodWrite<'_>,
    owner: &str,
    role: Role,
    other: &str,
    since: &str,
    via: Option<&str>,
) -> Result<(), StoreError> {
    remove(w, owner, role, other)?;
    let graph = GraphName::NamedNode(graph_for(owner));
    let them = NamedOrBlankNode::NamedNode(iri(other));
    let mut quads = vec![
        Quad::new(
            NamedOrBlankNode::NamedNode(iri(owner)),
            iri(&role.membership()),
            Term::NamedNode(iri(other)),
            graph.clone(),
        ),
        Quad::new(
            them.clone(),
            iri(&role.since()),
            Term::Literal(Literal::new_simple_literal(since)),
            graph.clone(),
        ),
    ];
    if let Some(via) = via {
        quads.push(Quad::new(
            them,
            iri(&role.via()),
            Term::NamedNode(iri(via)),
            graph,
        ));
    }
    w.insert(&quads)
}

/// Remove an edge and its time and Follow. A no-op when there is none.
///
/// Each side of a follow lives in its own member's pod, so each is dropped
/// there, by whoever holds it: there is no call that drops both.
pub fn remove(
    w: &mut PodWrite<'_>,
    owner: &str,
    role: Role,
    other: &str,
) -> Result<(), StoreError> {
    let graph = graph_for(owner);
    let them = NamedOrBlankNode::NamedNode(iri(other));
    let mut doomed: Vec<Quad> = vec![Quad::new(
        NamedOrBlankNode::NamedNode(iri(owner)),
        iri(&role.membership()),
        Term::NamedNode(iri(other)),
        GraphName::NamedNode(graph.clone()),
    )];
    for predicate in [role.since(), role.via()] {
        doomed.extend(
            w.quads_for_pattern(
                Some((&them).into()),
                Some(iri(&predicate).as_ref()),
                None,
                Some(GraphNameRef::NamedNode(graph.as_ref())),
            )
            .filter_map(Result::ok),
        );
    }
    w.remove_quads(&doomed)
}

/// One edge, if `owner` holds it.
pub fn edge(store: &impl PodRead, owner: &str, role: Role, other: &str) -> Option<Edge> {
    let held = store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(iri(owner))).into()),
            Some(iri(&role.membership()).as_ref()),
            Some((&Term::NamedNode(iri(other))).into()),
            Some(GraphNameRef::NamedNode(graph_for(owner).as_ref())),
        )
        .filter_map(Result::ok)
        .next()
        .is_some();
    held.then(|| Edge {
        actor: other.to_string(),
        since: literal(store, owner, other, &role.since()),
        via: named(store, owner, other, &role.via()),
    })
}

/// Every edge of a role, newest first; undated edges last, then by IRI.
pub fn edges(store: &impl PodRead, owner: &str, role: Role) -> Vec<Edge> {
    let mut out: Vec<Edge> = objects(store, owner, &role.membership())
        .into_iter()
        .filter_map(|other| edge(store, owner, role, &other))
        .collect();
    // `None` sorts below every `Some`, so reversing puts undated edges last.
    out.sort_by(|a, b| b.since.cmp(&a.since).then_with(|| a.actor.cmp(&b.actor)));
    out
}

fn literal(store: &impl PodRead, owner: &str, other: &str, predicate: &str) -> Option<String> {
    first_object(store, owner, other, predicate).and_then(|t| match t {
        Term::Literal(l) => Some(l.value().to_string()),
        _ => None,
    })
}

fn named(store: &impl PodRead, owner: &str, other: &str, predicate: &str) -> Option<String> {
    first_object(store, owner, other, predicate).and_then(|t| match t {
        Term::NamedNode(n) => Some(n.as_str().to_string()),
        _ => None,
    })
}

fn first_object(store: &impl PodRead, owner: &str, other: &str, predicate: &str) -> Option<Term> {
    let graph = graph_for(owner);
    store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(iri(other))).into()),
            Some(iri(predicate).as_ref()),
            None,
            Some(GraphNameRef::NamedNode(graph.as_ref())),
        )
        .filter_map(Result::ok)
        .map(|q| q.object)
        .next()
}

/// What the owner chose when following someone (Mastodon Tier 2, spec T2,
/// D12): carried on the edge, so it leaves and returns with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowOptions {
    /// Their boosts in the owner's home; `false` written only when false.
    pub show_reblogs: bool,
    /// A `status` notification for each of their posts.
    pub notify: bool,
    /// Only posts in these languages, when non-empty.
    pub languages: Vec<String>,
}

impl Default for FollowOptions {
    fn default() -> Self {
        FollowOptions {
            show_reblogs: true,
            notify: false,
            languages: Vec::new(),
        }
    }
}

const SHOW_REBLOGS: &str = "https://brolly.id/ns#showReblogs";
const NOTIFY: &str = "https://brolly.id/ns#notify";
const LANGUAGE: &str = "https://brolly.id/ns#language";

/// The options on the owner's follow of `other` (defaults when none).
pub fn options(store: &impl PodRead, owner: &str, other: &str) -> FollowOptions {
    let graph = graph_for(owner);
    let them = NamedOrBlankNode::NamedNode(iri(other));
    let values = |predicate: &str| -> Vec<String> {
        store
            .quads_for_pattern(
                Some((&them).into()),
                Some(iri(predicate).as_ref()),
                None,
                Some(GraphNameRef::NamedNode(graph.as_ref())),
            )
            .filter_map(Result::ok)
            .filter_map(|q| match q.object {
                Term::Literal(l) => Some(l.value().to_string()),
                _ => None,
            })
            .collect()
    };
    let mut languages = values(LANGUAGE);
    languages.sort();
    languages.dedup();
    FollowOptions {
        show_reblogs: !values(SHOW_REBLOGS).iter().any(|v| v == "false"),
        notify: values(NOTIFY).iter().any(|v| v == "true"),
        languages,
    }
}

/// Replace the options on the owner's follow of `other`: only what differs
/// from the defaults is written.
pub fn set_options(
    w: &mut PodWrite<'_>,
    owner: &str,
    other: &str,
    options: &FollowOptions,
) -> Result<(), StoreError> {
    let graph = graph_for(owner);
    let them = NamedOrBlankNode::NamedNode(iri(other));
    let mut doomed = Vec::new();
    for predicate in [SHOW_REBLOGS, NOTIFY, LANGUAGE] {
        doomed.extend(
            w.quads_for_pattern(
                Some((&them).into()),
                Some(iri(predicate).as_ref()),
                None,
                Some(GraphNameRef::NamedNode(graph.as_ref())),
            )
            .filter_map(Result::ok),
        );
    }
    w.remove_quads(&doomed)?;
    let g = GraphName::NamedNode(graph);
    let literal = |predicate: &str, value: &str| {
        Quad::new(
            them.clone(),
            iri(predicate),
            Term::Literal(Literal::new_simple_literal(value)),
            g.clone(),
        )
    };
    let mut quads = Vec::new();
    if !options.show_reblogs {
        quads.push(literal(SHOW_REBLOGS, "false"));
    }
    if options.notify {
        quads.push(literal(NOTIFY, "true"));
    }
    for language in &options.languages {
        quads.push(literal(LANGUAGE, language));
    }
    if quads.is_empty() {
        return Ok(());
    }
    w.insert(&quads)
}

/// Everyone following `actor`. The recipient list for a post.
pub fn followers(store: &impl PodRead, actor: &str) -> Vec<String> {
    objects(store, actor, AS_FOLLOWERS)
}

/// Everyone `actor` follows.
pub fn following(store: &impl PodRead, actor: &str) -> Vec<String> {
    objects(store, actor, AS_FOLLOWING)
}

fn objects(store: &impl PodRead, actor: &str, predicate: &str) -> Vec<String> {
    let graph = graph_for(actor);
    let mut out: Vec<String> = store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(iri(actor))).into()),
            Some(iri(predicate).as_ref()),
            None,
            Some(GraphNameRef::NamedNode(graph.as_ref())),
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.object {
            Term::NamedNode(n) => Some(n.as_str().to_string()),
            _ => None,
        })
        .collect();
    // Stable order, so a recipient list is reproducible and a test can assert
    // on it without sorting at every call site.
    out.sort();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use brolly_store::resources::Pod;

    const ALICE: &str = "https://alice.brolly.test/actor";
    const BOB: &str = "https://bob.brolly.test/actor";
    const T1: &str = "2026-12-07T10:00:00Z";
    const T2: &str = "2026-12-07T11:00:00Z";
    const VIA: &str = "https://bob.brolly.test/~/activities/1";

    fn store() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60).expect("stores");
        let store = manager.pod(uuid::Uuid::new_v4()).expect("pod");
        (dir, store)
    }

    #[test]
    fn a_follower_is_recorded_and_listed() {
        let (_dir, store) = store();
        store
            .write(|w| put(w, ALICE, Role::Follower, BOB, T1, None))
            .expect("put");
        assert_eq!(followers(&store.read_store(), ALICE), vec![BOB.to_string()]);
    }

    #[test]
    fn recording_the_same_follow_twice_yields_one_follower() {
        // A Follow re-sent after a missed Accept is normal.
        let (_dir, store) = store();
        store
            .write(|w| put(w, ALICE, Role::Follower, BOB, T1, None))
            .expect("first");
        store
            .write(|w| put(w, ALICE, Role::Follower, BOB, T2, None))
            .expect("second");
        assert_eq!(followers(&store.read_store(), ALICE).len(), 1);
        assert_eq!(
            edge(&store.read_store(), ALICE, Role::Follower, BOB)
                .expect("edge")
                .since
                .as_deref(),
            Some(T2),
            "the second Follow replaces the first, time and all"
        );
    }

    #[test]
    fn the_two_directions_are_independent() {
        let (_dir, store) = store();
        store
            .write(|w| put(w, ALICE, Role::Follower, BOB, T1, None))
            .expect("put");

        assert_eq!(followers(&store.read_store(), ALICE), vec![BOB.to_string()]);
        assert!(
            followers(&store.read_store(), BOB).is_empty(),
            "following someone must not make them follow you"
        );
        assert!(following(&store.read_store(), ALICE).is_empty());
    }

    #[test]
    fn two_actors_relationships_stay_separate() {
        // Both can live in one store during tests, and in principle a pod could
        // hold more than one actor's graph.
        let (_dir, store) = store();
        store
            .write(|w| put(w, ALICE, Role::Follower, BOB, T1, None))
            .expect("put");
        store
            .write(|w| put(w, BOB, Role::Follower, ALICE, T1, None))
            .expect("put");

        assert_eq!(followers(&store.read_store(), ALICE), vec![BOB.to_string()]);
        assert_eq!(followers(&store.read_store(), BOB), vec![ALICE.to_string()]);
    }

    #[test]
    fn an_edge_keeps_its_time_and_its_follow() {
        let (_dir, store) = store();
        store
            .write(|w| put(w, ALICE, Role::Follower, BOB, T1, Some(VIA)))
            .expect("put");
        let edge = edge(&store.read_store(), ALICE, Role::Follower, BOB).expect("edge");
        assert_eq!(edge.since.as_deref(), Some(T1));
        assert_eq!(edge.via.as_deref(), Some(VIA));
        assert_eq!(followers(&store.read_store(), ALICE), vec![BOB.to_string()]);
    }

    #[test]
    fn edges_list_newest_first() {
        const CAROL: &str = "https://carol.brolly.test/actor";
        let (_dir, store) = store();
        store
            .write(|w| put(w, ALICE, Role::Follower, BOB, T1, None))
            .expect("bob");
        store
            .write(|w| put(w, ALICE, Role::Follower, CAROL, T2, None))
            .expect("carol");
        let actors: Vec<String> = edges(&store.read_store(), ALICE, Role::Follower)
            .into_iter()
            .map(|e| e.actor)
            .collect();
        assert_eq!(actors, vec![CAROL.to_string(), BOB.to_string()]);
    }

    #[test]
    fn dropping_an_edge_takes_its_time_and_follow_with_it() {
        let (_dir, store) = store();
        store
            .write(|w| put(w, ALICE, Role::Pending, BOB, T1, Some(VIA)))
            .expect("put");
        store
            .write(|w| remove(w, ALICE, Role::Pending, BOB))
            .expect("remove");
        assert!(edge(&store.read_store(), ALICE, Role::Pending, BOB).is_none());
        assert!(pending(&store.read_store(), ALICE).is_empty());
        let left = store
            .read_store()
            .quads_for_pattern(
                Some((&NamedOrBlankNode::NamedNode(iri(BOB))).into()),
                None,
                None,
                Some(GraphNameRef::NamedNode(graph_for(ALICE).as_ref())),
            )
            .count();
        assert_eq!(left, 0, "the edge's time and follow must not outlive it");
    }

    #[test]
    fn roles_are_independent_even_between_the_same_two_actors() {
        // Alice follows Bob, and Bob follows Alice: in Alice's graph, Bob is
        // both a follower and someone she follows, with different times.
        let (_dir, store) = store();
        store
            .write(|w| put(w, ALICE, Role::Follower, BOB, T1, None))
            .expect("follower");
        store
            .write(|w| put(w, ALICE, Role::Following, BOB, T2, None))
            .expect("following");
        assert_eq!(
            edge(&store.read_store(), ALICE, Role::Follower, BOB)
                .expect("follower")
                .since
                .as_deref(),
            Some(T1)
        );
        assert_eq!(
            edge(&store.read_store(), ALICE, Role::Following, BOB)
                .expect("following")
                .since
                .as_deref(),
            Some(T2)
        );
        store
            .write(|w| remove(w, ALICE, Role::Following, BOB))
            .expect("remove");
        assert!(edge(&store.read_store(), ALICE, Role::Follower, BOB).is_some());
    }

    #[test]
    fn requested_follows_are_not_following() {
        let (_dir, store) = store();
        store
            .write(|w| put(w, BOB, Role::Requested, ALICE, T1, Some(VIA)))
            .expect("put");
        assert!(following(&store.read_store(), BOB).is_empty());
        assert_eq!(edges(&store.read_store(), BOB, Role::Requested).len(), 1);
    }
}
