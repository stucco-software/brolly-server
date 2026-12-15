//! Who needs their Bluesky profile republished from their WebID
//! (one-profile spec, P4). The table is `atproto_profile_pending`.
//!
//! - A caller **ensures** a row before its pod write, and remembers whether
//!   it created it ([`ensure`]).
//! - After a change, and after a publish that didn't succeed, it is
//!   **marked**: `marked_at` moves on, `heal` is kept ([`mark`]); after a
//!   change that replaced each field, leaving one value apiece, `heal` is
//!   dropped as well ([`mark_healed`]).
//! - A publish **clears** it only if `marked_at` is what it read, under the
//!   member lock, before it read the WebID ([`clear_seen`]); a caller's
//!   publish never clears a heal row, the pass's does ([`clear_healed`]).
//!
//! `seen` must always be a `marked_at` read from this table ([`marked_at`],
//! [`ensure`]), never `OffsetDateTime::now_utc()`: the clears compare it
//! for exact equality with what the database wrote.

use brolly_identity::db::DbError;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// A member the pass will publish, and whether they are healed first (P6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub user_id: Uuid,
    pub heal: bool,
}

/// Make sure `user_id` has a row: `Some(marked_at)` when this call created
/// it, `None` when one was already there.
pub async fn ensure(pool: &PgPool, user_id: Uuid) -> Result<Option<OffsetDateTime>, DbError> {
    let created: Option<(OffsetDateTime,)> = sqlx::query_as(
        "INSERT INTO atproto_profile_pending (user_id) VALUES ($1)
         ON CONFLICT (user_id) DO NOTHING RETURNING marked_at",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(created.map(|(at,)| at))
}

/// Mark `user_id` pending now, inserting the row if needed. An existing
/// row keeps its `heal`.
pub async fn mark(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO atproto_profile_pending (user_id, marked_at) VALUES ($1, clock_timestamp())
         ON CONFLICT (user_id) DO UPDATE SET marked_at = clock_timestamp()",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Mark `user_id` pending now, as [`mark`] does, and drop `heal`: for a
/// caller whose write replaced each mapped field (`profile::write`), so the
/// WebID holds one value per field and is healed already. Healing it again
/// against the old record could bring back a field the member just
/// cleared. The clears stay exact: `marked_at` moves on here as in
/// [`mark`], so a publish that read an earlier mark still clears nothing.
pub async fn mark_healed(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO atproto_profile_pending (user_id, marked_at) VALUES ($1, clock_timestamp())
         ON CONFLICT (user_id) DO UPDATE SET marked_at = clock_timestamp(), heal = false",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The row's `marked_at`, if there is a row: what a publish reads as
/// `seen` before it reads the WebID.
pub async fn marked_at(pool: &PgPool, user_id: Uuid) -> Result<Option<OffsetDateTime>, DbError> {
    let row: Option<(OffsetDateTime,)> =
        sqlx::query_as("SELECT marked_at FROM atproto_profile_pending WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(at,)| at))
}

/// A caller's clear: the row goes only if it is still the mark `seen` and
/// not a heal row. `true` if it went.
pub async fn clear_seen(
    pool: &PgPool,
    user_id: Uuid,
    seen: OffsetDateTime,
) -> Result<bool, DbError> {
    let done = sqlx::query(
        "DELETE FROM atproto_profile_pending
          WHERE user_id = $1 AND marked_at = $2 AND NOT heal",
    )
    .bind(user_id)
    .bind(seen)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The pass's clear, after it has healed: the row goes if it is still the
/// mark `seen`, heal or not. `true` if it went.
pub async fn clear_healed(
    pool: &PgPool,
    user_id: Uuid,
    seen: OffsetDateTime,
) -> Result<bool, DbError> {
    let done =
        sqlx::query("DELETE FROM atproto_profile_pending WHERE user_id = $1 AND marked_at = $2")
            .bind(user_id)
            .bind(seen)
            .execute(pool)
            .await?;
    Ok(done.rows_affected() == 1)
}

/// Delete the row whatever it says: a member with no repo, or a refusal
/// that no retry can fix.
pub async fn delete(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query("DELETE FROM atproto_profile_pending WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Send the row to the back of the queue, so members that keep failing
/// can't starve the rest (as `books::requeue` does).
pub async fn requeue(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE atproto_profile_pending SET marked_at = clock_timestamp() WHERE user_id = $1",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Up to `limit` members to publish, oldest mark first. Members who aren't
/// active, and members with a dirty row (whose repair goes first), are
/// skipped here rather than by the caller: skipped rows left at the front
/// of the order would fill every batch.
pub async fn due(pool: &PgPool, limit: i64) -> Result<Vec<Due>, DbError> {
    let rows: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT p.user_id, p.heal
           FROM atproto_profile_pending p
           JOIN users u ON u.id = p.user_id
          WHERE u.status = 'active'
            AND NOT EXISTS (SELECT 1 FROM atproto_dirty_repos d WHERE d.user_id = p.user_id)
          ORDER BY p.marked_at, p.user_id
          LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(user_id, heal)| Due { user_id, heal })
        .collect())
}
