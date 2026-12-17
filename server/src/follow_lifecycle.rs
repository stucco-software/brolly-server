//! The follow lifecycle (BR2): what a `Follow`, its `Accept` or `Reject`, and
//! its `Undo` do to each side's edges.
//!
//! Each side of a follow lives in its own member's pod (BR5), so each side is
//! written there, by whoever holds it:
//!
//! - **The follower** records a request when they send a `Follow`, turns it
//!   into a follow when the `Accept` for *that* `Follow` arrives, and drops
//!   either when they send its `Undo`. Those writes are part of the
//!   activity's own stored copy ([`on_sent`]), so they commit or roll back
//!   with it.
//! - **The followee** records a follower (or, when locked, a pending request)
//!   when the `Follow` arrives ([`on_follow`]), answers at once when it is
//!   not waiting on approval ([`accept_at_once`]), and drops either when the
//!   `Undo` arrives ([`on_undo`]).
//!
//! Every answer and every `Undo` names its `Follow` by id, and counts only
//! for a `Follow` the right member sent to the right member ([`sent_follow`]).

use brolly_activitypub::follows::{self, Role};
use brolly_identity::db::User;
use brolly_identity::webid;
use brolly_store::StoreError;
use brolly_store::resources::{Pod, PodRead, PodWrite};
use serde_json::{Value, json};

use crate::AppState;
use crate::outbox::edge_now;

/// Whom the `Follow` named `id` follows, if it is a `Follow` that `from`
/// sent. `None` for anything else, including an id this store never saw.
pub(crate) fn sent_follow(store: &impl PodRead, id: &str, from: &str) -> Option<String> {
    let follow = brolly_store::collection::read_record(store, id)?;
    if follow["type"] != "Follow" || follow["actor"] != from {
        return None;
    }
    follow["object"].as_str().map(str::to_string)
}

/// The follower's side of what they publish, written inside the same write
/// as the activity's stored copy.
///
/// A `Follow` is a request until the followee's `Accept` arrives
/// ([`on_answer`]). An `Undo` of the author's own `Follow` ends their side,
/// request or follow. The `Follow` is read from the author's own copy, so
/// only the member who sent it can undo it.
pub(crate) fn on_sent(
    w: &mut PodWrite<'_>,
    actor: &str,
    activity: &Value,
) -> Result<(), StoreError> {
    match activity["type"].as_str() {
        Some("Follow") => {
            let Some(followee) = activity["object"].as_str() else {
                return Ok(());
            };
            follows::put(
                w,
                actor,
                Role::Requested,
                followee,
                &edge_now(),
                activity["id"].as_str(),
            )
        }
        Some("Undo") => {
            let Some(followee) = activity["object"]
                .as_str()
                .and_then(|follow| sent_follow(&*w, follow, actor))
            else {
                return Ok(());
            };
            follows::remove(w, actor, Role::Following, &followee)?;
            follows::remove(w, actor, Role::Requested, &followee)
        }
        _ => Ok(()),
    }
}

/// A `Follow` arriving at the member it names. Returns the `Follow`'s id when
/// it is to be accepted at once.
///
/// It is recorded as a follower, or as a pending request when the account is
/// locked, which is the whole of what "locked" means. A follower who is
/// already one and asks again (a re-sent `Follow`, after a lost `Accept`) is
/// accepted at once whatever the lock: they were approved already. Whenever
/// a follower is written, any request they left pending goes.
///
/// FEDERATION: this writes before `processor::process_member` applies its
/// origin check (stage 0, A1). That is only safe while every activity here
/// came through `outbox::deliver` with an actor the server set. Revisit when
/// federation is enabled (ADR 0016): an inbound Follow's `actor` must be
/// verified before it is recorded as a follower.
///
/// Only the member the `Follow` names records it. A `Follow` also reaches the
/// author's followers (`outbox::recipients`), and each of them used to record
/// it in their own pod, under the followee's graph.
pub(crate) fn on_follow(
    pod: &Pod,
    user: &User,
    base_domain: &str,
    activity: &Value,
) -> Option<String> {
    let me = webid::actor(&user.username, base_domain);
    let follow = activity["id"].as_str()?;
    let follower = activity["actor"].as_str()?;
    if activity["type"] != "Follow" || activity["object"].as_str() != Some(me.as_str()) {
        return None;
    }
    let webid = webid::webid(&user.username, base_domain);
    let document = webid::profile_document(&user.username, base_domain);
    // The lock is read in the same write that records the follow, so the two
    // can't disagree.
    let recorded = pod.write(|w| {
        let already = follows::edge(&*w, &me, Role::Follower, follower).is_some();
        let role = if already || !brolly_solid::profile::read(&*w, &webid, &document).locked {
            follows::remove(w, &me, Role::Pending, follower)?;
            Role::Follower
        } else {
            Role::Pending
        };
        follows::put(w, &me, role, follower, &edge_now(), Some(follow))?;
        Ok(role)
    });
    match recorded {
        Ok(Role::Follower) => Some(follow.to_string()),
        Ok(_) => None,
        Err(e) => {
            tracing::error!(error = %e, %follower, "recording an arriving Follow failed");
            None
        }
    }
}

/// Answer `follow` with an `Accept` from `user` (BR2 (2)).
///
/// The answer is a real `Accept`, published from the followee's outbox, so it
/// reaches the follower the way every other activity does, and the follower's
/// side only ever changes on one. Delivery called from delivery is recursive,
/// so it is boxed.
pub(crate) async fn accept_at_once(state: &AppState, user: &User, follow: &str) {
    let me = webid::actor(&user.username, &state.base_domain);
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let accept =
        crate::outbox::as_activity_now(&json!({"type": "Accept", "object": follow}), &me, &base);
    if let Err(e) = Box::pin(crate::outbox::deliver(state, user, &me, &accept)).await {
        tracing::error!(error = ?e, "the automatic Accept failed");
    }
}

/// Answer `follow` with a `Reject` from `user`, recording nothing (spec
/// T11: a Follow from someone the recipient blocks).
pub(crate) async fn reject_at_once(state: &AppState, user: &User, follow: &str) {
    let me = webid::actor(&user.username, &state.base_domain);
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let reject =
        crate::outbox::as_activity_now(&json!({"type": "Reject", "object": follow}), &me, &base);
    if let Err(e) = Box::pin(crate::outbox::deliver(state, user, &me, &reject)).await {
        tracing::error!(error = ?e, "the automatic Reject failed");
    }
}

/// An `Accept` or `Reject` arriving at the follower.
///
/// It counts only for a `Follow` this member sent to the answer's actor, and
/// only while that `Follow` is still the request they hold: an answer to a
/// `Follow` they have since undone, or re-sent, changes nothing. Otherwise
/// anyone could make this member follow them, and a late answer could
/// restore a follow the member ended.
pub(crate) fn on_answer(pod: &Pod, user: &User, base_domain: &str, activity: &Value) {
    let accepted = match activity["type"].as_str() {
        Some("Accept") => true,
        Some("Reject") => false,
        _ => return,
    };
    let (Some(follow), Some(answerer)) = (activity["object"].as_str(), activity["actor"].as_str())
    else {
        return;
    };
    let me = webid::actor(&user.username, base_domain);
    let written = pod.write(|w| {
        if sent_follow(&*w, follow, &me).as_deref() != Some(answerer) {
            return Ok(());
        }
        let Some(requested) = follows::edge(&*w, &me, Role::Requested, answerer) else {
            return Ok(());
        };
        if requested.via.as_deref().is_some_and(|via| via != follow) {
            return Ok(());
        }
        follows::remove(w, &me, Role::Requested, answerer)?;
        if accepted {
            follows::put(w, &me, Role::Following, answerer, &edge_now(), Some(follow))?;
        }
        Ok(())
    });
    if let Err(e) = written {
        tracing::error!(error = %e, %answerer, "recording an arriving answer failed");
    }
}

/// An `Undo` arriving at the followee (BR2 (5)) ends their side: the follower
/// edge, or the request still waiting. The `Follow` is read from this
/// member's own inbox, and counts only if the undoer sent it, to them.
pub(crate) fn on_undo(pod: &Pod, user: &User, base_domain: &str, activity: &Value) {
    if activity["type"] != "Undo" {
        return;
    }
    let (Some(follow), Some(undoer)) = (activity["object"].as_str(), activity["actor"].as_str())
    else {
        return;
    };
    let me = webid::actor(&user.username, base_domain);
    let written = pod.write(|w| {
        if sent_follow(&*w, follow, undoer).as_deref() != Some(me.as_str()) {
            return Ok(());
        }
        follows::remove(w, &me, Role::Follower, undoer)?;
        follows::remove(w, &me, Role::Pending, undoer)
    });
    if let Err(e) = written {
        tracing::error!(error = %e, %undoer, "recording an arriving Undo failed");
    }
}
