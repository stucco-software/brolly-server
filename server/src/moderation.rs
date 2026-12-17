//! Instance moderation (spec 2026-12-18, item 3): the reports queue, the
//! hold a removed post moves into, limits, the audit log, and what the
//! member acted on is told.
//!
//! Everything here is dormant behind [`INSTANCE_MODERATION`], read once by
//! `main` into `AppState::instance_moderation`. Every check reads the flag
//! from the state, never from a global, so tests run with it on and off in
//! one process.

/// Instance moderation (spec 2026-12-18). As with `MASTODON_TIER_1`, only
/// `main.rs` reads it, into `AppState::instance_moderation`. Flip after
/// `MASTODON_TIER_1`, once verified on test.brolly.cc.
pub const INSTANCE_MODERATION: bool = false;

/// The limited accounts and when they were read (spec M6): `None` until the
/// first read, and again after a limit changes.
pub type LimitedCache = std::sync::Arc<
    tokio::sync::Mutex<
        Option<(
            std::time::Instant,
            std::sync::Arc<std::collections::HashSet<uuid::Uuid>>,
        )>,
    >,
>;

use brolly_identity::db::User;
use uuid::Uuid;

use crate::AppState;
use crate::moderation_db::{self as db, ActionKind, NewAction, Outcome, Resolution};

/// How long a report's evidence is kept after it is resolved, or after its
/// target's account is deleted (spec M2, D5). A judgment, not a legal
/// reading: change it here if the operator's jurisdiction says otherwise.
pub const EVIDENCE_RETENTION: time::Duration = time::Duration::days(180);

/// The longest reason a moderator may give, in characters (spec M1).
pub const MAX_REASON: usize = 1000;

/// How many evidence-bearing reports one pass purges.
pub const PURGES_PER_TICK: i64 = 100;

/// Why a moderation action did not happen, worded for the console (spec
/// M11).
#[derive(Debug)]
pub enum ActionError {
    /// An unknown report, action or member: 404.
    NotFound,
    /// The moderator's request can't be done: 400, with the sentence.
    Refused(String),
    /// It was tried and failed: 500, with the sentence. The row, if there
    /// is one, is `failed` with the detail.
    Failed(String),
}

impl ActionError {
    fn refused(sentence: &str) -> Self {
        ActionError::Refused(sentence.to_string())
    }
}

impl From<sqlx::Error> for ActionError {
    fn from(e: sqlx::Error) -> Self {
        tracing::error!(error = %e, "a moderation query failed");
        ActionError::Failed("Something went wrong. Try again.".into())
    }
}

/// The reason, trimmed, or the refusal for one that is too long.
pub fn reason(text: &str) -> Result<String, ActionError> {
    let text = text.trim();
    if text.chars().count() > MAX_REASON {
        return Err(ActionError::refused("a reason is at most 1000 characters"));
    }
    Ok(text.to_string())
}

/// Resolve a report `dismissed` or `actioned` and log it, in one
/// transaction (spec M8): `dismiss_report` or `resolve_report`, `done`.
pub async fn resolve_report(
    state: &AppState,
    moderator: &User,
    id: Uuid,
    resolution: Resolution,
    why: &str,
) -> Result<(), ActionError> {
    let why = reason(why)?;
    let Some(report) = db::report(&state.pool, id).await? else {
        return Err(ActionError::NotFound);
    };
    let mut tx = state.pool.begin().await?;
    let purge_after = time::OffsetDateTime::now_utc() + EVIDENCE_RETENTION;
    if !db::resolve(&mut tx, id, Some(moderator.id), resolution, purge_after).await? {
        return Err(ActionError::refused("this report is already resolved"));
    }
    let kind = match resolution {
        Resolution::Dismissed => ActionKind::DismissReport,
        Resolution::Actioned => ActionKind::ResolveReport,
    };
    let mut new = NewAction::by(moderator, kind, None, &why);
    new.target_id = report.target_id;
    new.target_name = report.target_name.clone();
    new.report_id = Some(id);
    db::insert_action(&mut tx, &new).await?;
    tx.commit().await?;
    tracing::info!(moderator = %moderator.username, report = %id, resolution = resolution.as_str(), "report resolved");
    Ok(())
}

/// Resolve a report `actioned` after an action that already logged
/// itself, without a second row: `false` when it was already resolved.
pub(crate) async fn mark_actioned(
    state: &AppState,
    moderator: &User,
    id: Uuid,
) -> Result<bool, sqlx::Error> {
    let mut conn = state.pool.acquire().await?;
    let purge_after = time::OffsetDateTime::now_utc() + EVIDENCE_RETENTION;
    db::resolve(
        &mut conn,
        id,
        Some(moderator.id),
        Resolution::Actioned,
        purge_after,
    )
    .await
}

/// The recovery pass's moderation step (spec M2): reports whose target is
/// gone get a purge time, then up to [`PURGES_PER_TICK`] reports past
/// theirs lose their evidence. Answers (evidence rows purged, reports
/// scheduled).
pub async fn pass_step(state: &AppState, now: time::OffsetDateTime) -> (u64, u64) {
    let scheduled = db::set_purge_for_deleted_targets(&state.pool, now + EVIDENCE_RETENTION)
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "scheduling deleted targets' evidence failed");
            0
        });
    let purged = db::purge_evidence(&state.pool, now, PURGES_PER_TICK)
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "purging report evidence failed");
            0
        });
    (purged, scheduled)
}
