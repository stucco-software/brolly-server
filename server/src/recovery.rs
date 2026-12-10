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
//! The announcement needs only the mirror and the repo, never the pod: a
//! member whose pod can't be opened, or whose catch-up fails, is still
//! announced, but keeps the row, goes to the back of the queue
//! ([`books::requeue`]) so members that keep failing can't starve the rest,
//! and is retried on a later pass. Inactive members are repaired the same
//! way: their repo state is still true, and relays ignore events for
//! inactive accounts.
//!
//! Each member's repair runs in its own task, holding the member's lock to
//! its end ([`finish_holding`]): a pass dropped or aborted mid-repair can't
//! let a write in while the repair's pod work (on a blocking thread) runs
//! on, and a repair that panics is that member's failure, not the pass's. A
//! repair that outlasts [`REPAIR_TIMEOUT`] is counted failed and left
//! running, still holding the lock, so one stuck member can't stop the
//! pass. Only the runtime shutting down cancels a repair midway, and then no
//! write follows it in this process; its row, cleared only by the
//! transaction that finishes it, brings the member back on the next start.

use std::time::{Duration, Instant};

use brolly_atproto::firehose::SyncEvent;
use brolly_atproto::head::{self, Current};
use brolly_atproto::{books, firehose, resync, state as repo_state};
use brolly_identity::db;
use uuid::Uuid;

use crate::AppState;
use crate::member_locks::finish_holding;

/// How often the pass runs after its first, immediate run (H4).
pub const PERIOD: Duration = Duration::from_secs(60);

/// How many dirty members one pass takes, longest waiting first (H4's cost).
pub const DIRTY_PER_PASS: u32 = 100;

/// How long the pass waits on one member's repair before counting it failed
/// and moving on. The repair itself runs on, holding the member's lock.
pub const REPAIR_TIMEOUT: Duration = Duration::from_secs(60);

/// How many of a catch-up's failed resources a failure names.
const FAILURES_NAMED: usize = 5;

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    /// Dirty members taken.
    pub dirty: usize,
    /// Pods caught up to their mirror.
    pub caught_up: usize,
    /// `#sync` events appended.
    pub synced: usize,
    /// `#sync`s the books refused because the head was already announced
    /// (plan note 10): someone else announced first, and nothing was left to
    /// announce.
    pub stale: usize,
    /// Rows deleted after a repair (or with nothing to repair).
    pub cleared: usize,
    /// Members deleted between the read of the dirty rows and their repair:
    /// their row went with them (`ON DELETE CASCADE`), so nothing was
    /// cleared.
    pub gone: usize,
    /// Members left dirty, requeued for a later pass. One may also count as
    /// `synced`: the announcement doesn't wait on the pod.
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
        let running = finish_holding(held, repair(state.clone(), member));
        let failure = match tokio::time::timeout(REPAIR_TIMEOUT, running).await {
            Ok(Ok(repaired)) => {
                report.caught_up += usize::from(repaired.caught_up);
                report.synced += usize::from(repaired.synced);
                report.stale += usize::from(repaired.stale);
                if repaired.gone {
                    report.gone += 1;
                    continue;
                }
                match repaired.failure {
                    None => {
                        report.cleared += 1;
                        continue;
                    }
                    Some(failure) => failure,
                }
            }
            Ok(Err(e)) => format!("the repair did not finish: {e}"),
            Err(_) => format!(
                "the repair outlasted {} s; it runs on, holding the member's lock",
                REPAIR_TIMEOUT.as_secs()
            ),
        };
        report.failed += 1;
        tracing::error!(
            user = %member,
            error = %failure,
            "a dirty member could not be repaired; a later pass retries"
        );
        if let Err(e) = books::requeue(&state.pool, member).await {
            tracing::warn!(
                user = %member,
                error = %e,
                "a failed member could not be requeued; they keep their place"
            );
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
            let started = Instant::now();
            let ran = tokio::spawn(async move { pass(&state).await }).await;
            let elapsed_ms = started.elapsed().as_millis();
            match ran {
                Ok(report) if report == PassReport::default() => {}
                Ok(report) => tracing::info!(
                    dirty = report.dirty,
                    // More may be waiting: the next tick takes them.
                    batch_full = report.dirty >= DIRTY_PER_PASS as usize,
                    caught_up = report.caught_up,
                    synced = report.synced,
                    stale = report.stale,
                    cleared = report.cleared,
                    gone = report.gone,
                    failed = report.failed,
                    elapsed_ms,
                    "the recovery pass ran"
                ),
                Err(e) => tracing::error!(
                    error = %e,
                    elapsed_ms,
                    "the recovery pass did not finish; the next tick runs it again"
                ),
            }
        }
    });
}

/// What one member's repair did. The row is gone unless `failure` says why
/// not (or the member is `gone`, and the row with them).
#[derive(Default)]
struct Repaired {
    /// The member was deleted before the pass reached them.
    gone: bool,
    caught_up: bool,
    synced: bool,
    stale: bool,
    /// Why the row was kept.
    failure: Option<String>,
}

/// Repair one dirty member. The caller holds their lock for as long as this
/// runs, so the head read here is the head the rebuild and the `#sync` act
/// on (`resync::rebuild`'s precondition).
async fn repair(state: AppState, member: Uuid) -> Repaired {
    let mut repaired = Repaired::default();
    if let Err(failure) = repair_into(&state, member, &mut repaired).await {
        repaired.failure = Some(failure);
    }
    repaired
}

async fn repair_into(
    state: &AppState,
    member: Uuid,
    repaired: &mut Repaired,
) -> Result<(), String> {
    let Some(user) = db::find_by_id(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    else {
        // Deleted since the read: the row went with them (ON DELETE CASCADE).
        repaired.gone = true;
        return Ok(());
    };
    let Some(mirror) = repo_state::load(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    else {
        // No repo, so nothing to announce or copy.
        return books::clear_dirty(&state.pool, member)
            .await
            .map_err(|e| e.to_string());
    };
    // One snapshot, so the root and the rev are one commit's (plan note 9).
    // A pod that can't be read leaves the announcement to the mirror alone:
    // the mirror's head is a commit the repo holds, and announcing it never
    // rewinds anyone, whatever the pod holds.
    let pod_head = state
        .stores
        .pod(member)
        .map_err(|e| format!("the pod can't be opened: {e}"))
        .and_then(|pod| {
            pod.read(|r| head::read(r))
                .map_err(|e| format!("the pod head can't be read: {e}"))
        });
    let (current, mut level) = match pod_head {
        Ok(pod_head) => (head::current(pod_head.as_ref(), &mirror), Ok(())),
        Err(e) => (head::current(None, &mirror), Err(e)),
    };

    if level.is_ok() && current.pod_behind {
        // H10's catch-up, against the mirror (the current head when the pod
        // is behind). `rebuild` writes the pod head only if every record
        // landed; a failure keeps the row, but not the announcement below.
        level = match resync::rebuild(
            &state.pool,
            &state.stores,
            &user,
            &state.base_domain,
            &current,
        )
        .await
        {
            Err(e) => Err(format!("catch-up: {e}")),
            Ok(rebuilt) if !rebuilt.failed.is_empty() => Err(format!(
                "catch-up left {} resources unwritten, first {:?}",
                rebuilt.failed.len(),
                rebuilt
                    .failed
                    .iter()
                    .take(FAILURES_NAMED)
                    .collect::<Vec<_>>()
            )),
            Ok(_) => {
                repaired.caught_up = true;
                Ok(())
            }
        };
    }
    // The row comes off only with a level pod.
    let clear = level.is_ok();

    if current.rev.as_str() > mirror.announced_rev.as_str() {
        // Commits landed unannounced, perhaps several: one #sync at the
        // current head, which can't rewind a consumer (Decision I), and the
        // mirror forward to it, in one transaction, with the row's deletion
        // when the pod is level too.
        let did = crate::xrpc::did_of(&user, state);
        match announce(state, member, &did, &current, clear).await {
            Ok(event) => {
                // `send` fails only when nobody is listening, which is normal.
                let _ = state.commits.send(firehose::Event::Sync(event));
                repaired.synced = true;
            }
            Err(books::Error::Stale {
                ref mirror_rev,
                ref announced_rev,
                ..
            }) if announced_rev.as_str() >= mirror_rev.as_str()
                && announced_rev.as_str() >= current.rev.as_str() =>
            {
                // Someone else announced through this head first (plan note
                // 10). Under the member lock that should not happen, but if
                // it does nothing is left to announce: the row goes (the
                // refusal rolled its deletion back) rather than fail on
                // every pass.
                tracing::warn!(
                    user = %member,
                    rev = current.rev.as_str(),
                    announced_rev = announced_rev.as_str(),
                    "the recovery pass's #sync was refused as already announced"
                );
                repaired.stale = true;
                if clear {
                    books::clear_dirty(&state.pool, member)
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
            Err(e @ books::Error::Stale { .. }) => {
                // The books refused a head that is past what was announced:
                // the mirror is ahead of the head this pass read under the
                // lock, or forks from it. An invariant is broken; keep the
                // row for an operator (the pass logs it as an error).
                return Err(format!(
                    "the #sync was refused and the head is not announced, an invariant breach: {e}"
                ));
            }
            // The repo row went between the mirror's read and the #sync,
            // which only the member's deletion does (ON DELETE CASCADE), and
            // their dirty row went with it.
            Err(books::Error::NoRepo) => {
                repaired.gone = true;
                return Ok(());
            }
            Err(e) => return Err(format!("the #sync: {e}")),
        }
    } else if clear {
        books::clear_dirty(&state.pool, member)
            .await
            .map_err(|e| e.to_string())?;
    }
    level
}

/// One `#sync` at `current`, in its own transaction, and the row's deletion
/// first when `clear` (so the log's append is the last statement, plan note
/// 10). Waits at most ten seconds for any lock: the pass mustn't hang on
/// one member.
async fn announce(
    state: &AppState,
    member: Uuid,
    did: &str,
    current: &Current,
    clear: bool,
) -> Result<SyncEvent, books::Error> {
    let mut tx = state.pool.begin().await?;
    let appended = async {
        sqlx::query("SET LOCAL lock_timeout = '10s'")
            .execute(&mut *tx)
            .await?;
        if clear {
            books::clear_dirty_in(&mut tx, member).await?;
        }
        books::sync_in(&mut tx, member, did, &current.root, &current.rev).await
    }
    .await;
    match appended {
        Ok(event) => {
            tx.commit().await?;
            Ok(event)
        }
        Err(e) => {
            if let Err(rollback) = tx.rollback().await {
                tracing::warn!(
                    user = %member,
                    error = %rollback,
                    "rolling back a refused #sync failed; the connection drops it"
                );
            }
            Err(e)
        }
    }
}
