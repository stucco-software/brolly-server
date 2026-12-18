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
//! - **the pod head behind the mirror, or absent:** relocate an unrelocated
//!   pod (stage 4c, H10: relocation ends at the current head and keeps what
//!   Solid wrote at the old location since the cutover), or catch a
//!   relocated one up at `/~/at/`, its records from the mirror's MST and then
//!   its head (`resync::rebuild`);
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
//! The lock is taken inside that timeout, so a member whose lock is held
//! past it (a long relocation still running from an earlier pass) is
//! counted failed rather than holding the pass up.
//!
//! Then, on the minute ticks (not the startup run, which takes the dirty
//! rows only), up to [`RELOCATIONS_PER_TICK`] members still to relocate
//! (stage 4c, H10), never attempted first, then the longest waiting, so pods
//! that keep failing can't starve the rest; inactive members too, since
//! relocation is pod-internal and announces nothing. One the dirty half just
//! took is left for the next tick, and so is one whose lock is held: a
//! relocation never waits behind a write or an earlier relocation. Each runs
//! to its end holding the lock, as a repair does, and a permit: with
//! [`RELOCATIONS_IN_FLIGHT`] still running past their timeout, the half
//! starts no more, and after [`RELOCATION_BUDGET`] of its own wall time it
//! leaves the rest to a later tick.
//!
//! Last, on the minute ticks and only with one profile on (stage 4c, part
//! e, P4), up to [`PROFILES_PER_TICK`] pending profiles, oldest mark first,
//! active and not dirty: a heal row is healed (P6) before its publish, and
//! each member is published under the lock `publish` takes itself. After
//! [`PROFILE_BUDGET`] of its own wall time the step starts no more turns,
//! and the rows left stay pending for a later tick.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use brolly_atproto::firehose::SyncEvent;
use brolly_atproto::head::{self, Current};
use brolly_atproto::profile_pending::{self, Due};
use brolly_atproto::{books, firehose, relocate, resync, state as repo_state};
use brolly_identity::db;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::AppState;
use crate::member_locks::finish_holding;
use crate::profile_sync::{self, By, Published, SyncError};

/// How often the pass runs after its first, immediate run (H4).
pub const PERIOD: Duration = Duration::from_secs(60);

/// How many dirty members one pass takes, longest waiting first (H4's cost).
pub const DIRTY_PER_PASS: u32 = 100;

/// How long the pass waits on one member's repair (or relocation), the
/// member's lock included, before counting it failed and moving on. A
/// repair that started runs on, holding the member's lock.
pub const REPAIR_TIMEOUT: Duration = Duration::from_secs(60);

/// How many unrelocated members one tick relocates (stage 4c, H10).
pub const RELOCATIONS_PER_TICK: i64 = 20;

/// How long the relocation half starts relocations for: after this much of
/// its own wall time it starts no more, and the members left are
/// `relocations_deferred` to a later tick. One already started still has
/// its [`REPAIR_TIMEOUT`].
pub const RELOCATION_BUDGET: Duration = Duration::from_secs(45);

/// How many of the pass's relocations may run at once, either half's. The
/// pass runs one at a time, so the others are ones that outlasted their
/// timeout and run on: each keeps its permit until it finishes, and a pass
/// that finds none free counts the member busy rather than start another.
pub const RELOCATIONS_IN_FLIGHT: usize = 4;

/// Pending profiles published per tick, oldest mark first (one profile,
/// part e, P4).
pub const PROFILES_PER_TICK: i64 = 50;

/// How long the pending step starts turns for, as [`RELOCATION_BUDGET`]
/// bounds the relocation half: after this much of its own wall time it
/// starts no more, and the members left are `profiles_deferred`, their rows
/// still pending, to a later tick. A turn already started still has its
/// [`REPAIR_TIMEOUT`]. Each turn may wait on the member's lock, so without
/// it [`PROFILES_PER_TICK`] slow turns could hold the pass for far longer
/// than its [`PERIOD`].
pub const PROFILE_BUDGET: Duration = Duration::from_secs(45);

/// The relocation half's bounds (stage 4c, H10): its permits, its
/// budget, and each relocation's timeout. One per process, in
/// [`AppState`]; tests build tighter ones.
#[derive(Debug)]
pub struct Relocations {
    permits: Arc<Semaphore>,
    budget: Duration,
    timeout: Duration,
}

impl Relocations {
    /// `in_flight` permits, a `budget` of the half's wall time, and a
    /// `timeout` for each relocation.
    pub fn new(in_flight: usize, budget: Duration, timeout: Duration) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(in_flight)),
            budget,
            timeout,
        }
    }
}

impl Default for Relocations {
    fn default() -> Self {
        Self::new(RELOCATIONS_IN_FLIGHT, RELOCATION_BUDGET, REPAIR_TIMEOUT)
    }
}

/// How many of a catch-up's failed resources a failure names.
const FAILURES_NAMED: usize = 5;

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    /// Dirty members taken.
    pub dirty: usize,
    /// Pods caught up to their mirror, at `/~/at/`.
    pub caught_up: usize,
    /// Pods relocated to `/~/at/` (stage 4c, H10), by either half: a dirty
    /// one behind its mirror, or one the relocation half took. Only pods
    /// that moved: one already marked is `already_marked`.
    pub relocated: usize,
    /// Pods a relocation found already marked (genesis laid them out, and
    /// `relocated_at` didn't land): `relocated_at` recorded, nothing moved.
    pub already_marked: usize,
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
    /// Relocations the relocation half attempted that failed or outlasted
    /// their timeout; a later tick retries them, after the members that
    /// waited longer.
    pub relocations_failed: usize,
    /// Members still to relocate whose lock was held (a write, or an earlier
    /// relocation still running), or for whom no permit was free
    /// ([`RELOCATIONS_IN_FLIGHT`]), left for a later tick; a dirty one keeps
    /// its row.
    pub relocations_busy: usize,
    /// Members still to relocate that the half reached after its
    /// [`RELOCATION_BUDGET`] was spent, left for a later tick.
    pub relocations_deferred: usize,
    /// Pending profiles taken this tick (part e, P4).
    pub profiles: usize,
    /// Of those, published with a new record.
    pub profiles_published: usize,
    /// Already up to date, or a member with no repo: cleared all the same.
    pub profiles_unchanged: usize,
    /// Refused for good (the record no longer validates): cleared and logged.
    pub profiles_refused: usize,
    /// Deferred, failed, timed out or not healed: back of the queue.
    pub profiles_requeued: usize,
    /// Pending profiles the step reached after its [`PROFILE_BUDGET`] was
    /// spent: not attempted, still pending, left for a later tick.
    pub profiles_deferred: usize,
    /// Members whose media backfill finished this tick (stage 4d, P10).
    pub backfilled: usize,
    /// Members whose blob index was rebuilt (P7).
    pub indexed: usize,
    /// Protocol uploads the cleanup deleted (P9).
    pub cleaned: usize,
    /// Cleanup rows that kept their files.
    pub cleanup_kept: usize,
    /// Cleanup rows left for a later tick: a busy, dirty or inexact member,
    /// or the step's budget spent.
    pub cleanup_deferred: usize,
    /// Report evidence rows deleted past their purge time (spec 2026-12-18,
    /// M2).
    pub evidence_purged: u64,
    /// Reports whose target was deleted, given a purge time this tick.
    pub evidence_scheduled: u64,
    /// Scheduled posts published this tick (spec 2026-12-18, T8).
    pub scheduled_published: usize,
    /// Custom handle columns set from the PLC log (spec T15, R12).
    pub handles_repaired: usize,
    /// Scheduled posts whose attempt failed this tick.
    pub scheduled_failed: usize,
}

/// One pass: up to [`DIRTY_PER_PASS`] dirty members, then up to
/// [`RELOCATIONS_PER_TICK`] unrelocated ones the first half didn't take,
/// then, with one profile on, up to [`PROFILES_PER_TICK`] pending profiles,
/// then, with media on, the media backfill, index and cleanup steps.
pub async fn pass(state: &AppState) -> PassReport {
    let (mut report, handled) = repair_dirty(state).await;
    relocate_some(state, &handled, &mut report).await;
    // One profile (part e, P4): on minute ticks only, after the repairs it
    // must not overtake.
    if state.profile_sync {
        publish_pending(state, &mut report).await;
    }
    // Media (stage 4d, P7, P9, P10): the backfill first, so the index and
    // the cleanup see its marks; the cleanup last, on exact indexes.
    if state.media_sync {
        let now = time::OffsetDateTime::now_utc();
        report.backfilled = crate::media::backfill_step(state, now).await;
        report.indexed = crate::media::index_step(state).await;
        let cleaned = crate::media::cleanup_step(state, now).await;
        report.cleaned = cleaned.deleted;
        report.cleanup_kept = cleaned.kept;
        report.cleanup_deferred = cleaned.deferred;
    }
    // Instance moderation (spec M2): evidence past its retention goes.
    if state.instance_moderation {
        let (purged, scheduled) =
            crate::moderation::pass_step(state, time::OffsetDateTime::now_utc()).await;
        report.evidence_purged = purged;
        report.evidence_scheduled = scheduled;
    }
    // Mastodon Tier 2 (spec T8, R11): scheduled posts that are due, in
    // their own budget. Nothing runs with the switch off; they wait.
    if state.mastodon_tier_2 {
        let published = crate::mastodon_scheduled::publish_due(state).await;
        report.scheduled_published = published.published;
        report.scheduled_failed = published.failed;
    }
    // Custom handles (spec T15, R12): the column follows the PLC log.
    if state.bluesky_account {
        report.handles_repaired = crate::bluesky_account::repair_handles(state).await;
    }
    report
}

/// The startup run: the dirty half alone (H4's cost), no relocations.
pub async fn startup_run(state: &AppState) -> PassReport {
    repair_dirty(state).await.0
}

/// The dirty half, and the whole of the startup run (H4's cost). Answers
/// which members it took.
async fn repair_dirty(state: &AppState) -> (PassReport, HashSet<Uuid>) {
    let mut report = PassReport::default();
    let mut handled = HashSet::new();
    let members = match books::dirty(&state.pool, DIRTY_PER_PASS).await {
        Ok(members) => members,
        Err(e) => {
            tracing::error!(error = %e, "the recovery pass cannot read the dirty members");
            return (report, handled);
        }
    };
    report.dirty = members.len();
    for member in members {
        handled.insert(member);
        // The lock is taken inside the timeout and released by the repair's
        // own task when it ends: not re-entrant, and nothing in the repair
        // takes it again.
        let running = async {
            let held = state.member_locks.lock(member).await;
            finish_holding(held, repair(state.clone(), member)).await
        };
        let failure = match tokio::time::timeout(REPAIR_TIMEOUT, running).await {
            Ok(Ok(repaired)) => {
                report.caught_up += usize::from(repaired.caught_up);
                report.relocated += usize::from(repaired.relocated);
                report.already_marked += usize::from(repaired.already_marked);
                report.synced += usize::from(repaired.synced);
                report.stale += usize::from(repaired.stale);
                if repaired.gone {
                    report.gone += 1;
                    continue;
                }
                if repaired.busy && repaired.failure.is_none() {
                    // Behind the members that waited longer, so a cap
                    // that stays full can't fill every pass's batch.
                    report.relocations_busy += 1;
                    if let Err(e) = books::requeue(&state.pool, member).await {
                        tracing::warn!(
                            user = %member,
                            error = %e,
                            "a member left for a free relocation permit could not be requeued"
                        );
                    }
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
                "the repair did not start and finish within {} s; one that started runs on, \
                 holding the member's lock",
                REPAIR_TIMEOUT.as_secs()
            ),
        };
        report.failed += 1;
        tracing::error!(
            user = %member,
            error = %failure,
            "a dirty member could not be repaired: their pod receives no new records over Solid until the failure is fixed; a later pass retries"
        );
        if let Err(e) = books::requeue(&state.pool, member).await {
            tracing::warn!(
                user = %member,
                error = %e,
                "a failed member could not be requeued; they keep their place"
            );
        }
    }
    (report, handled)
}

/// The relocation half (stage 4c, H10): members whose `relocated_at` is
/// unset, never attempted first, skipping any the dirty half just took and
/// any whose lock is held. Each relocation runs in its own task holding the
/// member's lock and a permit to its end ([`finish_holding`]), so one that
/// outlasts its timeout runs on, locked, and the next tick finds it busy;
/// with [`RELOCATIONS_IN_FLIGHT`] still running, the half starts no more.
/// Nor does it once [`RELOCATION_BUDGET`] of its wall time is spent.
async fn relocate_some(state: &AppState, handled: &HashSet<Uuid>, report: &mut PassReport) {
    let started = Instant::now();
    let bounds = &state.relocations;
    let due = match relocate::due(&state.pool, RELOCATIONS_PER_TICK).await {
        Ok(due) => due,
        Err(e) => {
            tracing::error!(error = %e, "the recovery pass cannot read the members still to relocate");
            return;
        }
    };
    for member in due {
        if handled.contains(&member) {
            continue;
        }
        if started.elapsed() >= bounds.budget {
            report.relocations_deferred += 1;
            continue;
        }
        let Some(held) = state.member_locks.try_lock(member) else {
            report.relocations_busy += 1;
            tracing::info!(
                user = %member,
                "a member still to relocate is busy (a write, or an earlier relocation); a later tick takes them"
            );
            continue;
        };
        let Ok(permit) = Arc::clone(&bounds.permits).try_acquire_owned() else {
            report.relocations_busy += 1;
            tracing::info!(
                user = %member,
                in_flight = RELOCATIONS_IN_FLIGHT,
                "earlier relocations still run on; a later tick takes this member"
            );
            continue;
        };
        let state = state.clone();
        let running = finish_holding(held, async move {
            let outcome = relocate_one(state, member).await;
            drop(permit);
            outcome
        });
        let failure = match tokio::time::timeout(bounds.timeout, running).await {
            Ok(Ok(Ok(Moved::Relocated))) => {
                report.relocated += 1;
                continue;
            }
            Ok(Ok(Ok(Moved::AlreadyMarked))) => {
                report.already_marked += 1;
                continue;
            }
            Ok(Ok(Ok(Moved::Gone))) => continue,
            // `relocate::run` logged the error itself, naming the member.
            Ok(Ok(Err(Failed::Logged))) => None,
            Ok(Ok(Err(Failed::Unread(e)))) => Some(e),
            Ok(Err(e)) => Some(format!("the relocation did not finish: {e}")),
            Err(_) => Some(format!(
                "the relocation outlasted {} ms; it runs on, holding the member's lock",
                bounds.timeout.as_millis()
            )),
        };
        report.relocations_failed += 1;
        match failure {
            Some(error) => tracing::warn!(
                user = %member,
                error = %error,
                "a pod could not be relocated this tick; a later tick retries it"
            ),
            None => tracing::warn!(
                user = %member,
                "a pod could not be relocated this tick (logged above); a later tick retries it"
            ),
        }
    }
}

/// What one of the relocation half's relocations did.
enum Moved {
    /// The pod moved to `/~/at/`.
    Relocated,
    /// The pod was already marked; `relocated_at` recorded.
    AlreadyMarked,
    /// The member was deleted since the read.
    Gone,
}

/// Why one of the relocation half's relocations failed.
enum Failed {
    /// `relocate::run` failed, and logged why.
    Logged,
    /// The member couldn't be read.
    Unread(String),
}

/// One member's relocation; the caller holds their lock.
async fn relocate_one(state: AppState, member: Uuid) -> Result<Moved, Failed> {
    let Some(user) = db::find_by_id(&state.pool, member)
        .await
        .map_err(|e| Failed::Unread(format!("the member can't be read: {e}")))?
    else {
        return Ok(Moved::Gone);
    };
    match relocate::run(
        &state.pool,
        &state.stores,
        &user,
        &state.base_domain,
        state.layout_cutover_ms,
    )
    .await
    {
        Ok(relocate::Relocated::Done(_)) => Ok(Moved::Relocated),
        Ok(relocate::Relocated::AlreadyMarked) => Ok(Moved::AlreadyMarked),
        Err(_) => Err(Failed::Logged),
    }
}

/// The startup run (the dirty rows only), then a [`pass`] every [`PERIOD`],
/// for the life of the process. Spawned after the listener binds, so a slow
/// first run can't fail a healthcheck; writes that arrive before it reaches a
/// member are safe, since they take the same lock and compare against
/// `announced_rev` (H4).
///
/// Each run is its own task, so one that panics is logged and the next tick
/// runs all the same.
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(PERIOD);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut startup = true;
        loop {
            // The first tick completes at once: the startup run.
            ticks.tick().await;
            let state = state.clone();
            let dirty_only = std::mem::replace(&mut startup, false);
            let started = Instant::now();
            let ran = tokio::spawn(async move {
                if dirty_only {
                    startup_run(&state).await
                } else {
                    pass(&state).await
                }
            })
            .await;
            let elapsed_ms = started.elapsed().as_millis();
            match ran {
                Ok(report) if report == PassReport::default() => {}
                Ok(report) => tracing::info!(
                    startup = dirty_only,
                    dirty = report.dirty,
                    // More may be waiting: the next tick takes them.
                    batch_full = report.dirty >= DIRTY_PER_PASS as usize,
                    caught_up = report.caught_up,
                    relocated = report.relocated,
                    already_marked = report.already_marked,
                    synced = report.synced,
                    stale = report.stale,
                    cleared = report.cleared,
                    gone = report.gone,
                    failed = report.failed,
                    relocations_failed = report.relocations_failed,
                    relocations_busy = report.relocations_busy,
                    relocations_deferred = report.relocations_deferred,
                    profiles = report.profiles,
                    profiles_published = report.profiles_published,
                    profiles_unchanged = report.profiles_unchanged,
                    profiles_refused = report.profiles_refused,
                    profiles_requeued = report.profiles_requeued,
                    backfilled = report.backfilled,
                    indexed = report.indexed,
                    cleaned = report.cleaned,
                    cleanup_kept = report.cleanup_kept,
                    cleanup_deferred = report.cleanup_deferred,
                    evidence_purged = report.evidence_purged,
                    evidence_scheduled = report.evidence_scheduled,
                    scheduled_published = report.scheduled_published,
                    scheduled_failed = report.scheduled_failed,
                    handles_repaired = report.handles_repaired,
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
    /// An unrelocated pod behind its mirror was relocated rather than caught
    /// up at the old location (stage 4c, H10).
    relocated: bool,
    /// Its relocation found the pod already marked: nothing moved.
    already_marked: bool,
    /// Its pod needed relocating and no permit was free
    /// ([`RELOCATIONS_IN_FLIGHT`]): the row stays for a later pass.
    busy: bool,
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
            pod.read(|r| Ok((head::read(r)?, head::relocated(r)?)))
                .map_err(|e| format!("the pod head or its layout can't be read: {e}"))
        });
    let (current, relocated, mut level) = match pod_head {
        Ok((pod_head, relocated)) => (head::current(pod_head.as_ref(), &mirror), relocated, Ok(())),
        Err(e) => (head::current(None, &mirror), false, Err(e)),
    };

    // Held until this repair ends, in its own task: a relocation that
    // outlasts the pass's timeout keeps its permit while it runs on.
    let mut _permit = None;
    if level.is_ok() && current.pod_behind && !relocated {
        // From Rollout 3 an unrelocated pod is relocated instead of caught
        // up at the old location: relocation ends at the current head, so it
        // covers catch-up, and its step 3 keeps what Solid wrote at the old
        // location since the cutover, which catch-up's removals would not
        // (H10). A failure keeps the row, but not the announcement below.
        // Under the relocation half's in-flight cap: with no permit free the
        // row stays for a later pass, counted busy, and the announcement
        // below goes ahead.
        level = match Arc::clone(&state.relocations.permits).try_acquire_owned() {
            Err(_) => {
                repaired.busy = true;
                Ok(())
            }
            Ok(permit) => {
                _permit = Some(permit);
                relocate_dirty(state, &user, repaired).await
            }
        };
    } else if level.is_ok() && current.pod_behind {
        // H10's catch-up at /~/at/, against the mirror (the current head
        // when the pod is behind). `rebuild` writes the pod head only if
        // every record landed; a failure keeps the row, but not the
        // announcement below.
        level = match resync::rebuild(
            &state.pool,
            &state.stores,
            &user,
            &state.base_domain,
            &current,
            // One profile (part e, P3): the repair lands a skipped Bluesky
            // edit on the WebID.
            state.profile_sync,
            // Media (stage 4d, P7): the landing grants the uploads it names.
            state.media_sync,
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
    let clear = level.is_ok() && !repaired.busy;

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

/// The dirty half's relocation of an unrelocated pod behind its mirror;
/// the caller holds the member's lock and a permit.
async fn relocate_dirty(
    state: &AppState,
    user: &db::User,
    repaired: &mut Repaired,
) -> Result<(), String> {
    match relocate::run(
        &state.pool,
        &state.stores,
        user,
        &state.base_domain,
        state.layout_cutover_ms,
    )
    .await
    {
        Err(e) => Err(format!("relocation: {e}")),
        Ok(relocate::Relocated::Done(_)) => {
            repaired.relocated = true;
            Ok(())
        }
        Ok(relocate::Relocated::AlreadyMarked) => {
            repaired.already_marked = true;
            Ok(())
        }
    }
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

// --- one profile's pending step (stage 4c, part e, P4) -----------------------------

/// One pending member's turn, before the pass acts on it.
#[derive(Debug)]
enum Turn {
    /// Deleted or no longer active since `due` read them: the row is left.
    Skipped,
    Published(Published),
    /// The heal failed: `publish` was not run.
    HealFailed(String),
    /// `publish` was refused for good.
    Refused(String),
    /// `publish` failed, or the turn timed out.
    Failed(String),
}

/// What the pass does with the row after a turn (P4's table).
#[derive(Debug, PartialEq, Eq)]
enum Then {
    /// `publish` kept the books already (cleared, deleted), or the member
    /// was skipped.
    Done,
    /// Delete it whatever it says: `publish` re-marked it, and no retry
    /// fixes the refusal (SPEC CONFLICT 9).
    Delete,
    /// Back of the queue, so failing members can't starve the rest.
    Requeue,
}

impl Turn {
    /// Why, for the log. (Read here, not only through `Debug`, which
    /// dead-code analysis ignores.)
    fn reason(&self) -> &str {
        match self {
            Turn::Skipped | Turn::Published(_) => "",
            Turn::HealFailed(why) | Turn::Refused(why) | Turn::Failed(why) => why,
        }
    }
}

fn settle_pending(turn: &Turn) -> Then {
    match turn {
        Turn::Skipped
        | Turn::Published(Published::Unchanged | Published::Written | Published::NoRepo) => {
            Then::Done
        }
        Turn::Refused(_) => Then::Delete,
        Turn::Published(Published::Deferred) | Turn::HealFailed(_) | Turn::Failed(_) => {
            Then::Requeue
        }
    }
}

/// The pending step (part e, P4): up to [`PROFILES_PER_TICK`] members,
/// oldest mark first, each under [`REPAIR_TIMEOUT`], starting none once
/// [`PROFILE_BUDGET`] of the step's wall time is spent.
async fn publish_pending(state: &AppState, report: &mut PassReport) {
    let started = Instant::now();
    let due = match profile_pending::due(&state.pool, PROFILES_PER_TICK).await {
        Ok(due) => due,
        Err(e) => {
            tracing::error!(error = %e, "the recovery pass cannot read the pending profiles");
            return;
        }
    };
    report.profiles = due.len();
    for (at, member) in due.iter().enumerate() {
        if started.elapsed() >= PROFILE_BUDGET {
            // The rows are left as they are: still pending, in their place.
            report.profiles_deferred = due.len() - at;
            tracing::info!(
                deferred = report.profiles_deferred,
                budget_s = PROFILE_BUDGET.as_secs(),
                "the pending profile step spent its budget; a later tick takes the rest"
            );
            break;
        }
        let turn = match tokio::time::timeout(REPAIR_TIMEOUT, pending_turn(state, member)).await {
            Ok(turn) => turn,
            Err(_) => Turn::Failed(format!(
                "the turn did not finish within {} s",
                REPAIR_TIMEOUT.as_secs()
            )),
        };
        match &turn {
            Turn::Skipped => {}
            Turn::Published(Published::Written) => report.profiles_published += 1,
            Turn::Published(Published::Unchanged | Published::NoRepo) => {
                report.profiles_unchanged += 1;
            }
            Turn::Refused(_) => report.profiles_refused += 1,
            Turn::Published(Published::Deferred) | Turn::HealFailed(_) | Turn::Failed(_) => {
                report.profiles_requeued += 1;
            }
        }
        match settle_pending(&turn) {
            Then::Done => {}
            Then::Delete => {
                tracing::error!(
                    user = %member.user_id,
                    reason = turn.reason(),
                    "the member's Bluesky profile no longer validates and is out of date until the record is fixed; their pending row is cleared"
                );
                if let Err(e) = profile_pending::delete(&state.pool, member.user_id).await {
                    tracing::warn!(user = %member.user_id, error = %e, "a refused member's pending row was not deleted; the next pass refuses it again");
                }
            }
            Then::Requeue => {
                tracing::warn!(
                    user = %member.user_id,
                    heal = member.heal,
                    reason = turn.reason(),
                    "a pending profile was not published; it goes to the back of the queue"
                );
                if let Err(e) = profile_pending::requeue(&state.pool, member.user_id).await {
                    tracing::warn!(user = %member.user_id, error = %e, "a pending profile could not be requeued; it keeps its place");
                }
            }
        }
    }
}

/// One member: heal a heal row first (a failed heal skips the publish, so a
/// heal row is never cleared unhealed), then publish as the pass.
async fn pending_turn(state: &AppState, member: &Due) -> Turn {
    let user = match db::find_by_id(&state.pool, member.user_id).await {
        Ok(Some(user)) if user.is_active() => user,
        Ok(_) => return Turn::Skipped,
        Err(e) => return Turn::Failed(format!("the member did not load: {e}")),
    };
    if member.heal
        && let Err(e) = profile_sync::heal(state, &user).await
    {
        return Turn::HealFailed(e);
    }
    match profile_sync::publish_by(state, &user, By::Pass).await {
        Ok(published) => Turn::Published(published),
        Err(SyncError::Invalid(why)) => Turn::Refused(why),
        Err(SyncError::Failed(why)) => Turn::Failed(why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pending_step_acts_on_p4s_table() {
        let cases = [
            (Turn::Published(Published::Unchanged), Then::Done),
            (Turn::Published(Published::Written), Then::Done),
            (Turn::Published(Published::NoRepo), Then::Done),
            (Turn::Skipped, Then::Done),
            (
                Turn::Refused("the record no longer validates".into()),
                Then::Delete,
            ),
            (Turn::Published(Published::Deferred), Then::Requeue),
            (
                Turn::HealFailed("the pod did not open".into()),
                Then::Requeue,
            ),
            (Turn::Failed("the key store is down".into()), Then::Requeue),
        ];
        for (turn, then) in cases {
            assert_eq!(settle_pending(&turn), then, "{turn:?}");
        }
    }
}
