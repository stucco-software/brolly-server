//! The books (stage 4c, H4): what the firehose has announced, and which
//! members may have a commit unannounced or a pod copy missing.
//!
//! Two records, both beside the mirror in Postgres:
//!
//! - **`atproto_repos.announced_rev`**, the rev of the last `#commit` or
//!   `#sync` the log holds for the repo. Only the transaction that appends
//!   that event moves it ([`announce_in`], [`sync_in`]), so it can't claim an
//!   announcement that rolled back (Decision L). Genesis and the migration
//!   set its starting value.
//! - **`atproto_dirty_repos`**, one row per member whose last write may have
//!   left something undone. A write marks it before it commits and clears it
//!   only when everything landed in order; the recovery pass resolves the
//!   rest.
//!
//! "Is anything unannounced" is `current head rev > announced_rev`, never a
//! comparison against the mirror's own `rev`, which the old path moves
//! before it announces.

use atrium_api::types::string::Tid;
use brolly_identity::db::DbError;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::firehose::{self, CommitEvent, Event, NewCommit, SyncEvent};

/// How a commit was announced (H4).
#[derive(Debug, Clone, PartialEq)]
pub enum Announced {
    /// The commit followed the announced history: its own `#commit`.
    Commit(CommitEvent),
    /// An earlier commit was never announced: one `#sync` at this commit
    /// instead, so nothing is skipped silently (Decision I).
    Sync(SyncEvent),
}

impl Announced {
    /// The event, for the in-process broadcast.
    pub fn into_event(self) -> Event {
        match self {
            Announced::Commit(event) => Event::Commit(event),
            Announced::Sync(event) => Event::Sync(event),
        }
    }
}

/// Mark `user_id` dirty, before a write commits. Idempotent: a member
/// already marked keeps their first mark, so the pass takes them in order.
pub async fn mark_dirty(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO atproto_dirty_repos (user_id) VALUES ($1) ON CONFLICT (user_id) DO NOTHING",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Clear `user_id`'s mark. Clearing what is not marked is no error.
pub async fn clear_dirty(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query("DELETE FROM atproto_dirty_repos WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// [`clear_dirty`], inside the caller's transaction: the pass clears a row
/// in the same commit as the `#sync` that repairs it. Call it before the
/// append ([`sync_in`], [`announce_in`]), which goes last.
pub async fn clear_dirty_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> Result<(), DbError> {
    sqlx::query("DELETE FROM atproto_dirty_repos WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Up to `limit` dirty members, oldest mark first.
pub async fn dirty(pool: &PgPool, limit: i64) -> Result<Vec<Uuid>, DbError> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT user_id FROM atproto_dirty_repos ORDER BY marked_at, user_id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Announce a commit inside the caller's transaction (H4 steps 1–3).
///
/// Reads the mirror row `FOR UPDATE`; if `announced_rev` equals the commit's
/// `base_rev`, the commit follows the announced history and gets its own
/// `#commit`; otherwise an earlier commit was never announced, and it gets
/// one `#sync` at its own head. The mirror moves forward to the commit and
/// `announced_rev` to its rev in the same transaction. Never touches the
/// dirty row: the new path clears it in the same transaction, the old path
/// only after its pod copy.
///
/// The event is appended last: the append holds the log's append lock
/// ([`firehose::LOG_APPEND_LOCK`]) until commit, so the caller should add
/// nothing after it and commit promptly. A caller that clears the dirty row
/// in the same transaction does so before calling this.
pub async fn announce_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    base_rev: &Tid,
    commit: &NewCommit<'_>,
) -> Result<Announced, DbError> {
    let announced_rev = lock_mirror(tx, user_id).await?;
    advance_mirror(tx, user_id, commit.commit_cid, commit.rev).await?;
    // Decided on the row as it was locked, before the advance above.
    if announced_rev == base_rev.as_str() {
        Ok(Announced::Commit(firehose::record_in(tx, commit).await?))
    } else {
        Ok(Announced::Sync(
            firehose::record_sync_in(tx, commit.did, commit.commit_cid, commit.rev).await?,
        ))
    }
}

/// One `#sync` at `head_root`/`head_rev` inside the caller's transaction:
/// the pass's repair for commits that landed unannounced (H4). The mirror
/// moves forward to the head and `announced_rev` to its rev, as in
/// [`announce_in`], and, as there, the event is appended last: anything else
/// the caller puts in the transaction (the pass's [`clear_dirty_in`]) goes
/// before this call.
pub async fn sync_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    did: &str,
    head_root: &str,
    head_rev: &Tid,
) -> Result<SyncEvent, DbError> {
    lock_mirror(tx, user_id).await?;
    advance_mirror(tx, user_id, head_root, head_rev).await?;
    firehose::record_sync_in(tx, did, head_root, head_rev).await
}

/// The mirror row, locked for the rest of the transaction, and what it says
/// was announced. A member with no repo has no row: `RowNotFound`.
async fn lock_mirror(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<String, DbError> {
    let (announced_rev,): (String,) =
        sqlx::query_as("SELECT announced_rev FROM atproto_repos WHERE user_id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(announced_rev)
}

/// Move the mirror to `root`/`rev` if that is forward, never back — unlike
/// `state::advance`'s compare-and-set, which would refuse a mirror that lags
/// after a crash — and record `rev` as announced. Every expression reads
/// the row as it was before this statement.
async fn advance_mirror(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    root: &str,
    rev: &Tid,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE atproto_repos
            SET root_cid = CASE WHEN rev < $3 THEN $2 ELSE root_cid END,
                updated_at = CASE WHEN rev < $3 THEN now() ELSE updated_at END,
                rev = GREATEST(rev, $3),
                announced_rev = GREATEST(announced_rev, $3)
          WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(root)
    .bind(rev.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(())
}
