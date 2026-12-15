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
//!
//! Lock order, in every function here: the member's `users` row (`FOR KEY
//! SHARE`), then their repo row, then their dirty row, then the log's append
//! lock. A member's deletion locks the `users` row first too (`FOR UPDATE`,
//! which `KEY SHARE` blocks), so a deletion and the books take turns on that
//! row before either touches the rest: the order the deletion's cascade then
//! reaches `atproto_repos` and `atproto_dirty_repos` in, which Postgres
//! decides by trigger name and so by OID, can't make a cycle. `KEY SHARE`
//! conflicts with nothing but a deletion or a change of key.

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

/// Why the books refused, or failed.
#[derive(Debug)]
pub enum Error {
    /// The member has no repo: no mirror row to announce against.
    NoRepo,
    /// The event would rewind or fork what the mirror and the log already
    /// hold (Decision I): its rev is not past what was announced, is behind
    /// the mirror's head, or equals the mirror's rev at a different root.
    /// Nothing was appended and nothing moved.
    Stale {
        /// The commit the refused event would have named.
        root: String,
        rev: String,
        /// The mirror as it was locked.
        mirror_root: String,
        mirror_rev: String,
        announced_rev: String,
    },
    /// The base the caller named and the commit's own `since` disagree:
    /// one of them is not this commit's base.
    BaseMismatch {
        base_rev: String,
        since_rev: String,
    },
    Db(DbError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoRepo => write!(f, "the member has no repo to announce"),
            Error::Stale {
                root,
                rev,
                mirror_root,
                mirror_rev,
                announced_rev,
            } => write!(
                f,
                "refused to announce {root} at rev {rev}: it would rewind or fork the repo \
                 (mirror at {mirror_root} rev {mirror_rev}, announced through {announced_rev})"
            ),
            Error::BaseMismatch {
                base_rev,
                since_rev,
            } => write!(
                f,
                "refused to announce a commit whose since ({since_rev}) is not its base ({base_rev})"
            ),
            Error::Db(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<DbError> for Error {
    fn from(e: DbError) -> Self {
        Error::Db(e)
    }
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        Error::Db(DbError::Sql(e))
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
///
/// Locks the member and their repo row first, as [`clear_dirty_in`] does,
/// so every path through the books takes the module's lock order.
pub async fn clear_dirty(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    let mut tx = pool.begin().await?;
    lock_then_clear(&mut tx, user_id).await?;
    tx.commit().await?;
    Ok(())
}

/// [`clear_dirty`], inside the caller's transaction: the pass and the new
/// path clear a row in the same commit as the announcement that resolves it.
///
/// Clearing *before* [`announce_in`] or [`sync_in`] is preferred, so the log
/// append stays the last statement (it holds the log's append lock until
/// commit). Either order is free of deadlock: this locks the member, then
/// their repo row, before it touches the dirty row, so every order through
/// the books takes the module's lock order, and a concurrent deletion
/// waits on the member (or the books wait on it) before either holds the
/// rest. A member with no repo has no row to lock, and the mark is cleared
/// all the same.
pub async fn clear_dirty_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> Result<(), Error> {
    Ok(lock_then_clear(tx, user_id).await?)
}

async fn lock_then_clear(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> Result<(), sqlx::Error> {
    hold_member(tx, user_id).await?;
    sqlx::query("SELECT 1 FROM atproto_repos WHERE user_id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM atproto_dirty_repos WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Send `user_id`'s mark to the back of the queue: the recovery pass's
/// answer to a repair that failed, so members that keep failing can't hold
/// the front of [`dirty`] and starve the rest. `marked_at` then reads "waiting
/// since", not "first marked". A member not marked stays unmarked.
///
/// Takes the module's lock order (the member, then their repo row, then the
/// dirty row), and waits at most ten seconds for any of them: it runs from
/// the background pass, beside a repair that may still hold them.
pub async fn requeue(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '10s'")
        .execute(&mut *tx)
        .await?;
    hold_member(&mut tx, user_id).await?;
    sqlx::query("SELECT 1 FROM atproto_repos WHERE user_id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    sqlx::query("UPDATE atproto_dirty_repos SET marked_at = now() WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Up to `limit` dirty members, longest waiting first: oldest mark, or
/// oldest [`requeue`].
pub async fn dirty(pool: &PgPool, limit: u32) -> Result<Vec<Uuid>, DbError> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT user_id FROM atproto_dirty_repos ORDER BY marked_at, user_id LIMIT $1",
    )
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Whether `user_id` has a dirty row: a member whose pod may be missing a
/// commit (one-profile spec, P2: a publish defers for them).
pub async fn is_dirty(pool: &PgPool, user_id: Uuid) -> Result<bool, DbError> {
    let (dirty,): (bool,) =
        sqlx::query_as("SELECT EXISTS (SELECT 1 FROM atproto_dirty_repos WHERE user_id = $1)")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    Ok(dirty)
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
/// `commit.did` must be the member's own DID; the books key by member and
/// trust the caller for it. `commit.since_rev`, when present, must equal
/// `base_rev` ([`Error::BaseMismatch`]).
///
/// Refuses with [`Error::Stale`], appending nothing and moving nothing, a
/// commit that would rewind or fork (Decision I): its rev not past
/// `announced_rev`, behind the mirror's rev, or at the mirror's rev with a
/// different root. The mirror already at this very commit is the old path's
/// normal case (`state::advance` moved it first), and is announced.
///
/// The event is appended last: the append holds the log's append lock
/// ([`firehose::LOG_APPEND_LOCK`]) until commit, so the caller should add
/// nothing after it and commit promptly.
pub async fn announce_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    base_rev: &Tid,
    commit: &NewCommit<'_>,
) -> Result<Announced, Error> {
    if let Some(since) = commit.since_rev.filter(|since| *since != base_rev) {
        return Err(Error::BaseMismatch {
            base_rev: base_rev.as_str().to_string(),
            since_rev: since.as_str().to_string(),
        });
    }
    let mirror = lock_mirror(tx, user_id).await?;
    mirror.refuse_stale(commit.commit_cid, commit.rev)?;
    advance_mirror(tx, user_id, commit.commit_cid, commit.rev).await?;
    // Decided on the row as it was locked, before the advance above.
    if mirror.announced_rev == base_rev.as_str() {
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
///
/// `did` must be the member's own DID; the books trust the caller for it.
/// Refuses with [`Error::Stale`] on the same terms as [`announce_in`]: a
/// `#sync` at a head that is not past what was announced, or that would
/// rewind or fork the mirror, is never appended.
pub async fn sync_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    did: &str,
    head_root: &str,
    head_rev: &Tid,
) -> Result<SyncEvent, Error> {
    let mirror = lock_mirror(tx, user_id).await?;
    mirror.refuse_stale(head_root, head_rev)?;
    advance_mirror(tx, user_id, head_root, head_rev).await?;
    Ok(firehose::record_sync_in(tx, did, head_root, head_rev).await?)
}

/// The mirror row as [`lock_mirror`] locked it.
struct Mirror {
    root: String,
    rev: String,
    announced_rev: String,
}

impl Mirror {
    /// Refuse an event at `root`/`rev` that would rewind or fork (Decision
    /// I). Revs are TIDs, fixed-width and sortable, so they compare as
    /// strings, as the column's `COLLATE "C"` does.
    fn refuse_stale(&self, root: &str, rev: &Tid) -> Result<(), Error> {
        let rev = rev.as_str();
        let stale = rev <= self.announced_rev.as_str()
            || rev < self.rev.as_str()
            || (rev == self.rev && root != self.root);
        if stale {
            return Err(Error::Stale {
                root: root.to_string(),
                rev: rev.to_string(),
                mirror_root: self.root.clone(),
                mirror_rev: self.rev.clone(),
                announced_rev: self.announced_rev.clone(),
            });
        }
        Ok(())
    }
}

/// Hold the member's `users` row against deletion for the rest of the
/// transaction: the first lock in the module's order. A member already
/// deleted has no row, and the statements after this find nothing.
async fn hold_member(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR KEY SHARE")
        .bind(user_id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(())
}

/// The mirror row, locked for the rest of the transaction, after the
/// member ([`hold_member`]). A member with no repo has no row:
/// [`Error::NoRepo`].
async fn lock_mirror(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<Mirror, Error> {
    hold_member(tx, user_id).await?;
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT root_cid, rev, announced_rev FROM atproto_repos WHERE user_id = $1 FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut **tx)
    .await?;
    let (root, rev, announced_rev) = row.ok_or(Error::NoRepo)?;
    Ok(Mirror {
        root,
        rev,
        announced_rev,
    })
}

/// Move the mirror to `root`/`rev` and record `rev` as announced. Only
/// called past [`Mirror::refuse_stale`], so `rev` is at or past the
/// mirror's head (at it only when `root` is the mirror's own root, the old
/// path's case) — never back, and unlike `state::advance`'s compare-and-set
/// it accepts a mirror that lags after a crash.
async fn advance_mirror(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    root: &str,
    rev: &Tid,
) -> Result<(), Error> {
    sqlx::query(
        "UPDATE atproto_repos
            SET root_cid = $2,
                updated_at = CASE WHEN rev < $3 THEN now() ELSE updated_at END,
                rev = $3,
                announced_rev = $3
          WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(root)
    .bind(rev.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(())
}
