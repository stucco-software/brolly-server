//! Instance moderation's store half (spec 2026-12-18, M1): every query the
//! queue, the audit log, report evidence and account limits run. Instance
//! data, so server-side like `ratelimit`, not in `identity`.
//!
//! Ids are minted here (`Uuid::new_v4()`), as for `reports`: the test
//! Postgres lacks `gen_random_uuid()`.

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use time::OffsetDateTime;
use uuid::Uuid;

// --- reports -----------------------------------------------------------------------

/// One report, with the usernames of the people it names (`LEFT JOIN`: a
/// deleted member is `None`).
#[derive(Debug, Clone)]
pub struct ReportRow {
    pub id: Uuid,
    pub reporter_id: Option<Uuid>,
    pub reporter_name: Option<String>,
    pub target_id: Option<Uuid>,
    pub target_name: Option<String>,
    pub target_actor: String,
    pub status_iris: Vec<String>,
    pub category: String,
    pub comment: String,
    pub forward: bool,
    pub created_at: OffsetDateTime,
    pub resolved_at: Option<OffsetDateTime>,
    pub resolver_name: Option<String>,
    pub resolution: Option<String>,
    pub evidence_purge_after: Option<OffsetDateTime>,
}

const REPORT_COLUMNS: &str = "r.id, r.reporter_id, rep.username AS reporter_name, r.target_id, \
     tgt.username AS target_name, r.target_actor, r.status_iris, r.category, r.comment, \
     r.forward, r.created_at, r.resolved_at, res.username AS resolver_name, r.resolution, \
     r.evidence_purge_after \
     FROM reports r \
     LEFT JOIN users rep ON rep.id = r.reporter_id \
     LEFT JOIN users tgt ON tgt.id = r.target_id \
     LEFT JOIN users res ON res.id = r.resolved_by";

fn report_from(row: &PgRow) -> Result<ReportRow, sqlx::Error> {
    Ok(ReportRow {
        id: row.try_get("id")?,
        reporter_id: row.try_get("reporter_id")?,
        reporter_name: row.try_get("reporter_name")?,
        target_id: row.try_get("target_id")?,
        target_name: row.try_get("target_name")?,
        target_actor: row.try_get("target_actor")?,
        status_iris: row.try_get("status_iris")?,
        category: row.try_get("category")?,
        comment: row.try_get("comment")?,
        forward: row.try_get("forward")?,
        created_at: row.try_get("created_at")?,
        resolved_at: row.try_get("resolved_at")?,
        resolver_name: row.try_get("resolver_name")?,
        resolution: row.try_get("resolution")?,
        evidence_purge_after: row.try_get("evidence_purge_after")?,
    })
}

/// Open reports, newest first, created before `before` when given.
pub async fn open_reports(
    pool: &PgPool,
    before: Option<OffsetDateTime>,
    limit: i64,
) -> Result<Vec<ReportRow>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "SELECT {REPORT_COLUMNS} WHERE r.resolved_at IS NULL \
         AND ($1::timestamptz IS NULL OR r.created_at < $1) \
         ORDER BY r.created_at DESC, r.id DESC LIMIT $2"
    ))
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.iter().map(report_from).collect()
}

/// Resolved reports, newest first by filing, created before `before`.
pub async fn resolved_reports(
    pool: &PgPool,
    before: Option<OffsetDateTime>,
    limit: i64,
) -> Result<Vec<ReportRow>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "SELECT {REPORT_COLUMNS} WHERE r.resolved_at IS NOT NULL \
         AND ($1::timestamptz IS NULL OR r.created_at < $1) \
         ORDER BY r.created_at DESC, r.id DESC LIMIT $2"
    ))
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.iter().map(report_from).collect()
}

/// One report.
pub async fn report(pool: &PgPool, id: Uuid) -> Result<Option<ReportRow>, sqlx::Error> {
    let row = sqlx::query(&format!("SELECT {REPORT_COLUMNS} WHERE r.id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(report_from).transpose()
}

/// How many reports are open.
pub async fn count_open(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM reports WHERE resolved_at IS NULL")
        .fetch_one(pool)
        .await
}

/// How a report was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Dismissed,
    Actioned,
}

impl Resolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::Dismissed => "dismissed",
            Resolution::Actioned => "actioned",
        }
    }
}

/// Resolve a report, only if it is still open: `true` when this call did.
pub async fn resolve(
    conn: &mut PgConnection,
    id: Uuid,
    by: Option<Uuid>,
    resolution: Resolution,
    purge_after: OffsetDateTime,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE reports SET resolved_at = now(), resolved_by = $2, resolution = $3, \
         evidence_purge_after = $4 WHERE id = $1 AND resolved_at IS NULL",
    )
    .bind(id)
    .bind(by)
    .bind(resolution.as_str())
    .bind(purge_after)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

// --- evidence ----------------------------------------------------------------------

/// One reported status as it was when the report was filed.
#[derive(Debug, Clone)]
pub struct Evidence {
    pub iri: String,
    pub object: Value,
    pub captured_at: OffsetDateTime,
}

pub async fn insert_evidence(
    conn: &mut PgConnection,
    report_id: Uuid,
    iri: &str,
    object: &Value,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO report_evidence (report_id, iri, object) VALUES ($1, $2, $3) \
         ON CONFLICT (report_id, iri) DO NOTHING",
    )
    .bind(report_id)
    .bind(iri)
    .bind(sqlx::types::Json(object))
    .execute(conn)
    .await?;
    Ok(())
}

/// A report's evidence, in the order its statuses were captured.
pub async fn evidence(pool: &PgPool, report_id: Uuid) -> Result<Vec<Evidence>, sqlx::Error> {
    let rows: Vec<(String, sqlx::types::Json<Value>, OffsetDateTime)> = sqlx::query_as(
        "SELECT iri, object, captured_at FROM report_evidence WHERE report_id = $1 ORDER BY captured_at, iri",
    )
    .bind(report_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(iri, object, captured_at)| Evidence {
            iri,
            object: object.0,
            captured_at,
        })
        .collect())
}

/// Is `iri` one of the report's reported statuses, or an attachment one of
/// them carried? What the media route serves, and nothing else (spec M2).
pub async fn evidence_iri_in(
    pool: &PgPool,
    report_id: Uuid,
    iri: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM report_evidence e WHERE e.report_id = $1 AND ( \
             e.iri = $2 \
             OR e.object -> 'attachment' ->> 'url' = $2 \
             OR EXISTS (SELECT 1 FROM jsonb_array_elements( \
                    CASE WHEN jsonb_typeof(e.object -> 'attachment') = 'array' \
                         THEN e.object -> 'attachment' ELSE '[]'::jsonb END) a \
                    WHERE a ->> 'url' = $2)))",
    )
    .bind(report_id)
    .bind(iri)
    .fetch_one(pool)
    .await
}

/// Delete the evidence of up to `limit` reports past their purge time,
/// open or not. Answers how many evidence rows went.
pub async fn purge_evidence(
    pool: &PgPool,
    now: OffsetDateTime,
    limit: i64,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "DELETE FROM report_evidence WHERE report_id IN ( \
             SELECT r.id FROM reports r WHERE r.evidence_purge_after IS NOT NULL \
             AND r.evidence_purge_after <= $1 \
             AND EXISTS (SELECT 1 FROM report_evidence e WHERE e.report_id = r.id) \
             ORDER BY r.evidence_purge_after LIMIT $2)",
    )
    .bind(now)
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// Give every report whose target is gone, and that has no purge time yet,
/// one (spec M2). It stays open. Answers how many reports.
pub async fn set_purge_for_deleted_targets(
    pool: &PgPool,
    purge_after: OffsetDateTime,
) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(
        "UPDATE reports SET evidence_purge_after = $1 \
         WHERE target_id IS NULL AND evidence_purge_after IS NULL",
    )
    .bind(purge_after)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

// --- actions -----------------------------------------------------------------------

/// What a moderator did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    RemovePost,
    RestorePost,
    Limit,
    Unlimit,
    Suspend,
    Unsuspend,
    DeleteAccount,
    DismissReport,
    ResolveReport,
}

impl ActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ActionKind::RemovePost => "remove_post",
            ActionKind::RestorePost => "restore_post",
            ActionKind::Limit => "limit",
            ActionKind::Unlimit => "unlimit",
            ActionKind::Suspend => "suspend",
            ActionKind::Unsuspend => "unsuspend",
            ActionKind::DeleteAccount => "delete_account",
            ActionKind::DismissReport => "dismiss_report",
            ActionKind::ResolveReport => "resolve_report",
        }
    }
}

/// Where an action stands (spec M1, D14).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Done,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Pending => "pending",
            Outcome::Done => "done",
            Outcome::Failed => "failed",
        }
    }
}

/// An action about to be written.
#[derive(Debug, Clone)]
pub struct NewAction {
    pub moderator_id: Option<Uuid>,
    pub moderator_name: String,
    pub action: ActionKind,
    pub target_id: Option<Uuid>,
    pub target_name: Option<String>,
    pub subject_iri: Option<String>,
    pub held_iri: Option<String>,
    pub report_id: Option<Uuid>,
    pub reverses: Option<Uuid>,
    pub reason: String,
    pub outcome: Outcome,
}

impl NewAction {
    /// A `done` action by `moderator` on `target`, with nothing else set.
    pub fn by(
        moderator: &brolly_identity::db::User,
        action: ActionKind,
        target: Option<&brolly_identity::db::User>,
        reason: &str,
    ) -> Self {
        NewAction {
            moderator_id: Some(moderator.id),
            moderator_name: moderator.username.clone(),
            action,
            target_id: target.map(|t| t.id),
            target_name: target.map(|t| t.username.clone()),
            subject_iri: None,
            held_iri: None,
            report_id: None,
            reverses: None,
            reason: reason.to_string(),
            outcome: Outcome::Done,
        }
    }
}

pub async fn insert_action(conn: &mut PgConnection, new: &NewAction) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO moderation_actions (id, moderator_id, moderator_name, action, target_id, \
         target_name, subject_iri, held_iri, report_id, reverses, reason, outcome) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(id)
    .bind(new.moderator_id)
    .bind(&new.moderator_name)
    .bind(new.action.as_str())
    .bind(new.target_id)
    .bind(&new.target_name)
    .bind(&new.subject_iri)
    .bind(&new.held_iri)
    .bind(new.report_id)
    .bind(new.reverses)
    .bind(&new.reason)
    .bind(new.outcome.as_str())
    .execute(conn)
    .await?;
    Ok(id)
}

/// Finish a `pending` action: `done`, or `failed` with why.
pub async fn set_outcome(
    pool: &PgPool,
    id: Uuid,
    outcome: Outcome,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE moderation_actions SET outcome = $2, error = $3 WHERE id = $1")
        .bind(id)
        .bind(outcome.as_str())
        .bind(error)
        .execute(pool)
        .await?;
    Ok(())
}

/// One row of the audit log.
#[derive(Debug, Clone)]
pub struct ActionRow {
    pub id: Uuid,
    pub moderator_id: Option<Uuid>,
    pub moderator_name: String,
    pub action: String,
    pub target_id: Option<Uuid>,
    pub target_name: Option<String>,
    pub subject_iri: Option<String>,
    pub held_iri: Option<String>,
    pub report_id: Option<Uuid>,
    pub reverses: Option<Uuid>,
    pub reason: String,
    pub outcome: String,
    pub error: Option<String>,
    pub created_at: OffsetDateTime,
    /// A live reversal of this action, if there is one.
    pub reversed_by: Option<Uuid>,
}

const ACTION_COLUMNS: &str = "a.id, a.moderator_id, a.moderator_name, a.action, a.target_id, \
     a.target_name, a.subject_iri, a.held_iri, a.report_id, a.reverses, a.reason, a.outcome, \
     a.error, a.created_at, \
     (SELECT r.id FROM moderation_actions r WHERE r.reverses = a.id AND r.outcome <> 'failed' LIMIT 1) AS reversed_by \
     FROM moderation_actions a";

fn action_from(row: &PgRow) -> Result<ActionRow, sqlx::Error> {
    Ok(ActionRow {
        id: row.try_get("id")?,
        moderator_id: row.try_get("moderator_id")?,
        moderator_name: row.try_get("moderator_name")?,
        action: row.try_get("action")?,
        target_id: row.try_get("target_id")?,
        target_name: row.try_get("target_name")?,
        subject_iri: row.try_get("subject_iri")?,
        held_iri: row.try_get("held_iri")?,
        report_id: row.try_get("report_id")?,
        reverses: row.try_get("reverses")?,
        reason: row.try_get("reason")?,
        outcome: row.try_get("outcome")?,
        error: row.try_get("error")?,
        created_at: row.try_get("created_at")?,
        reversed_by: row.try_get("reversed_by")?,
    })
}

/// The audit log, newest first, for one member when `member` is set,
/// created before `before` when given.
pub async fn actions(
    pool: &PgPool,
    member: Option<Uuid>,
    before: Option<OffsetDateTime>,
    limit: i64,
) -> Result<Vec<ActionRow>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "SELECT {ACTION_COLUMNS} WHERE ($1::uuid IS NULL OR a.target_id = $1) \
         AND ($2::timestamptz IS NULL OR a.created_at < $2) \
         ORDER BY a.created_at DESC, a.id DESC LIMIT $3"
    ))
    .bind(member)
    .bind(before)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.iter().map(action_from).collect()
}

pub async fn action(pool: &PgPool, id: Uuid) -> Result<Option<ActionRow>, sqlx::Error> {
    let row = sqlx::query(&format!("SELECT {ACTION_COLUMNS} WHERE a.id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.as_ref().map(action_from).transpose()
}

/// The newest `limit` actions taken on `target`.
pub async fn actions_for_target(
    pool: &PgPool,
    target: Uuid,
    limit: i64,
) -> Result<Vec<ActionRow>, sqlx::Error> {
    actions(pool, Some(target), None, limit).await
}

/// What `target` is told (spec M7): their `remove_post`, `restore_post`,
/// `limit`, `unlimit` and `unsuspend` rows that are `done`, newest first.
pub async fn warnings_for(
    pool: &PgPool,
    target: Uuid,
    limit: i64,
) -> Result<Vec<ActionRow>, sqlx::Error> {
    let rows = sqlx::query(&format!(
        "SELECT {ACTION_COLUMNS} WHERE a.target_id = $1 AND a.outcome = 'done' \
         AND a.action IN ('remove_post', 'restore_post', 'limit', 'unlimit', 'unsuspend') \
         ORDER BY a.created_at DESC, a.id DESC LIMIT $2"
    ))
    .bind(target)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.iter().map(action_from).collect()
}

/// Does `id` have a reversal that didn't fail?
pub async fn has_live_reversal(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM moderation_actions WHERE reverses = $1 AND outcome <> 'failed')",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

/// The newest `done` removal of `subject_iri` that no live restore undid.
pub async fn done_removal_of(
    pool: &PgPool,
    subject_iri: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT a.id FROM moderation_actions a WHERE a.action = 'remove_post' \
         AND a.outcome = 'done' AND a.subject_iri = $1 \
         AND NOT EXISTS (SELECT 1 FROM moderation_actions r WHERE r.reverses = a.id AND r.outcome = 'done') \
         ORDER BY a.created_at DESC LIMIT 1",
    )
    .bind(subject_iri)
    .fetch_optional(pool)
    .await
}

/// The newest `done` suspension of `target`, for an unsuspend to reverse.
pub async fn latest_suspension(pool: &PgPool, target: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM moderation_actions WHERE action = 'suspend' AND outcome = 'done' \
         AND target_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(target)
    .fetch_optional(pool)
    .await
}

/// The newest `done` limit of `target`, for an unlimit to reverse.
pub async fn latest_limit(pool: &PgPool, target: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM moderation_actions WHERE action = 'limit' AND outcome = 'done' \
         AND target_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(target)
    .fetch_optional(pool)
    .await
}

// --- limits ------------------------------------------------------------------------

/// Limit `user`: `true` when they weren't already.
pub async fn limit(
    conn: &mut PgConnection,
    user: Uuid,
    by: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query(
        "INSERT INTO account_limits (user_id, moderator_id) VALUES ($1, $2) ON CONFLICT (user_id) DO NOTHING",
    )
    .bind(user)
    .bind(by)
    .execute(conn)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Lift `user`'s limit: `true` when there was one.
pub async fn unlimit(conn: &mut PgConnection, user: Uuid) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("DELETE FROM account_limits WHERE user_id = $1")
        .bind(user)
        .execute(conn)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// Every limited member.
pub async fn limited_ids(pool: &PgPool) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT user_id FROM account_limits")
        .fetch_all(pool)
        .await
}

pub async fn is_limited(pool: &PgPool, user: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM account_limits WHERE user_id = $1)")
        .bind(user)
        .fetch_one(pool)
        .await
}
