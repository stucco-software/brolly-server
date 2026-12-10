//! The recovery pass (stage 4c, H4, H10): every committed write is
//! announced, and every pod reaches its repo's head, eventually.
//!
//! A write marks its member dirty (`atproto_dirty_repos`) before it commits,
//! and clears the mark only when its announcement was its own `#commit` and
//! its pod copy moved the pod head. Every other outcome — a lost
//! announcement, a pod copy that failed or left the head behind, a later
//! write that announced a `#sync` over a gap — leaves the row, and this pass
//! resolves it, once at startup and then every minute, holding the member's
//! lock so it can't race an in-flight write:
//!
//! - **the pod head behind the mirror, or absent:** catch the pod up, its
//!   records from the mirror's MST and then its head (`resync::rebuild`, at
//!   the old location until Rollout 3);
//! - **the current head past `announced_rev`:** one `#sync` at that head, the
//!   mirror moved forward to it and the row deleted, in one transaction;
//! - **otherwise:** delete the row.
//!
//! A member whose pod can't be opened, or whose catch-up fails, keeps the row
//! and is retried on the next pass. Inactive members are repaired the same
//! way: their repo state is still true, and relays ignore events for
//! inactive accounts.
//!
//! Each member's repair runs in its own task, holding the member's lock to
//! its end ([`finish_holding`]): a pass dropped or aborted mid-repair can't
//! let a write in while the repair's pod work (on a blocking thread) runs
//! on, and a repair that panics is that member's failure, not the pass's.
//! Only the runtime shutting down cancels a repair midway, and then no write
//! follows it in this process; its row, cleared only by the transaction
//! that finishes it, brings the member back on the next start.

use std::time::Duration;

use brolly_atproto::{books, firehose, head, resync, state as repo_state};
use brolly_identity::db;
use uuid::Uuid;

use crate::AppState;
use crate::member_locks::finish_holding;

/// How often the pass runs after its first, immediate run (H4).
pub const PERIOD: Duration = Duration::from_secs(60);

/// How many dirty members one pass takes, oldest mark first (H4's cost).
pub const DIRTY_PER_PASS: u32 = 100;

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    /// Dirty members taken.
    pub dirty: usize,
    /// Pods caught up to their mirror.
    pub caught_up: usize,
    /// `#sync` events appended.
    pub synced: usize,
    /// Rows deleted after a repair (or with nothing to repair).
    pub cleared: usize,
    /// Members deleted between the read of the dirty rows and their repair:
    /// their row went with them (`ON DELETE CASCADE`), so nothing was
    /// cleared.
    pub gone: usize,
    /// Members left dirty for the next pass.
    pub failed: usize,
}

/// One pass over up to [`DIRTY_PER_PASS`] dirty members.
pub async fn pass(state: &AppState) -> PassReport {
    let mut report = PassReport::default();
    let members = match books::dirty(&state.pool, DIRTY_PER_PASS).await {
        Ok(members) => members,
        Err(e) => {
            tracing::error!(error = %e, "the recovery pass cannot read the dirty members");
            return report;
        }
    };
    report.dirty = members.len();
    for member in members {
        // Taken here, released by the repair's own task when it ends: not
        // re-entrant, and nothing in the repair takes it again.
        let held = state.member_locks.lock(member).await;
        let joined = finish_holding(held, repair(state.clone(), member)).await;
        match joined {
            Ok(Ok(repaired)) if repaired.gone => report.gone += 1,
            Ok(Ok(repaired)) => {
                report.cleared += 1;
                report.caught_up += usize::from(repaired.caught_up);
                report.synced += usize::from(repaired.synced);
            }
            Ok(Err(e)) => {
                report.failed += 1;
                tracing::error!(
                    user = %member,
                    error = %e,
                    "a dirty member could not be repaired; the next pass retries"
                );
            }
            Err(e) => {
                report.failed += 1;
                tracing::error!(
                    user = %member,
                    error = %e,
                    "a dirty member's repair did not finish; the next pass retries"
                );
            }
        }
    }
    report
}

/// Run the pass now, then every [`PERIOD`], for the life of the process.
/// Spawned after the listener binds, so a slow first pass can't fail a
/// healthcheck; writes that arrive before it reaches a member are safe, since
/// they take the same lock and compare against `announced_rev` (H4).
///
/// Each pass runs in its own task, so one that panics is logged and the next
/// tick runs all the same.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(PERIOD);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // The first tick completes at once: the startup run.
            ticks.tick().await;
            let state = state.clone();
            match tokio::spawn(async move { pass(&state).await }).await {
                Ok(report) if report == PassReport::default() => {}
                Ok(report) => tracing::info!(
                    dirty = report.dirty,
                    caught_up = report.caught_up,
                    synced = report.synced,
                    cleared = report.cleared,
                    gone = report.gone,
                    failed = report.failed,
                    "the recovery pass ran"
                ),
                Err(e) => tracing::error!(
                    error = %e,
                    "the recovery pass did not finish; the next tick runs it again"
                ),
            }
        }
    });
}

/// What one member's repair did; the row is gone whenever this is `Ok`.
#[derive(Default)]
struct Repaired {
    /// The member was deleted before the pass reached them.
    gone: bool,
    caught_up: bool,
    synced: bool,
}

/// Repair one dirty member. The caller holds their lock for as long as this
/// runs, so the head read here is the head the rebuild and the `#sync` act
/// on (`resync::rebuild`'s precondition).
async fn repair(state: AppState, member: Uuid) -> Result<Repaired, String> {
    let gone = Repaired {
        gone: true,
        ..Repaired::default()
    };
    let Some(user) = db::find_by_id(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    else {
        // Deleted since the read: the row went with them (ON DELETE CASCADE).
        return Ok(gone);
    };
    let Some(mirror) = repo_state::load(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    else {
        // No repo, so nothing to announce or copy.
        books::clear_dirty(&state.pool, member)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(Repaired::default());
    };
    // One snapshot, so the root and the rev are one commit's (plan note 9).
    let pod_head = state
        .stores
        .pod(member)
        .map_err(|e| format!("the pod can't be opened: {e}"))?
        .read(|r| head::read(r))
        .map_err(|e| format!("the pod head can't be read: {e}"))?;
    let current = head::current(pod_head.as_ref(), &mirror);
    let mut repaired = Repaired::default();

    if current.pod_behind {
        // H10's catch-up, against the mirror (the current head when the pod
        // is behind). `rebuild` writes the pod head only if every record
        // landed; a failure leaves the row.
        let rebuilt = resync::rebuild(
            &state.pool,
            &state.stores,
            &user,
            &state.base_domain,
            &current,
        )
        .await
        .map_err(|e| format!("catch-up: {e}"))?;
        if !rebuilt.failed.is_empty() {
            return Err(format!(
                "catch-up left {} resources unwritten: {:?}",
                rebuilt.failed.len(),
                rebuilt.failed
            ));
        }
        repaired.caught_up = true;
    }

    if current.rev.as_str() > mirror.announced_rev.as_str() {
        // Commits landed unannounced, perhaps several: one #sync at the
        // current head, which can't rewind a consumer (Decision I), the
        // mirror forward to it, and the row gone, in one transaction. The
        // row is cleared first, so the log's append is the transaction's
        // last statement (plan note 10).
        let did = crate::xrpc::did_of(&user, &state);
        let synced = async {
            let mut tx = state.pool.begin().await?;
            books::clear_dirty_in(&mut tx, member).await?;
            let event = books::sync_in(&mut tx, member, &did, &current.root, &current.rev).await?;
            tx.commit().await?;
            Ok::<_, books::Error>(event)
        }
        .await;
        match synced {
            Ok(event) => {
                // `send` fails only when nobody is listening, which is normal.
                let _ = state.commits.send(firehose::Event::Sync(event));
                repaired.synced = true;
            }
            Err(e @ books::Error::Stale { .. }) => {
                // Another actor announced at or past this head first (plan
                // note 10). Under the member lock that should not happen,
                // but if it does nothing is left unannounced: the row goes
                // (the refusal rolled back its clearing), rather than fail
                // on every pass.
                tracing::warn!(
                    user = %member,
                    refusal = %e,
                    "the recovery pass's #sync was refused as already announced; clearing the row"
                );
                books::clear_dirty(&state.pool, member)
                    .await
                    .map_err(|e| e.to_string())?;
            }
            // The repo row went between the mirror's read and the #sync,
            // which only the member's deletion does (ON DELETE CASCADE), and
            // their dirty row went with it.
            Err(books::Error::NoRepo) => return Ok(gone),
            Err(e) => return Err(format!("the #sync: {e}")),
        }
    } else {
        books::clear_dirty(&state.pool, member)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(repaired)
}
