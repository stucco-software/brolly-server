//! The record → blob index (stage 4d, P7), stamped with the commit it is
//! exact for.
//!
//! `atproto_record_blobs` holds one row per (member, record path, blob CID),
//! the reference PDS's `record_blob`. `atproto_record_blob_heads` holds the
//! rev the member's rows are exact for: [`apply_in`] advances it only from a
//! write's own base, so a lost or out-of-order write leaves the stamp behind
//! and a rebuild ([`walk`] then [`replace_in`]) catches it up.
//!
//! The functions that change rows **return** the digests a change left with
//! no reference, rather than queueing them: the cleanup queue is the
//! server's table, and an adapter writes only its own (SPEC CONFLICT 5).

use std::collections::{BTreeSet, HashSet};

use atrium_repo::Cid;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::blocks::PodBlocks;
use crate::repo::{Applied, RepoError};

/// One row of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexRow {
    pub record_path: String,
    pub cid: String,
}

/// The repo's refs at `root`: every record's `blob::refs`. Any unreadable
/// record is an error: an index built past it would not be exact.
pub async fn walk(blocks: &mut PodBlocks, root: Cid) -> Result<Vec<IndexRow>, RepoError> {
    let mut rows = Vec::new();
    for record in crate::resync::records(blocks, root).await? {
        let value = record.value.map_err(RepoError::Repo)?;
        let path = format!("{}/{}", record.collection, record.rkey);
        for r in crate::blob::refs(&value) {
            rows.push(IndexRow {
                record_path: path.clone(),
                cid: r.cid,
            });
        }
    }
    Ok(rows)
}

/// What [`apply_in`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Indexed {
    /// The stamp was not at `base_rev`: nothing written, the stamp stays behind.
    Behind,
    /// Advanced to the commit; these digests have no row left for the member.
    Advanced { dereferenced: Vec<String> },
}

/// Apply one commit's ops to the member's rows, in the caller's transaction,
/// if and only if the stamp is at `base_rev`; then the stamp is the commit's
/// rev.
pub async fn apply_in(
    conn: &mut PgConnection,
    user: Uuid,
    base_rev: &str,
    applied: &Applied,
) -> Result<Indexed, sqlx::Error> {
    let moved = sqlx::query(
        "UPDATE atproto_record_blob_heads SET rev = $3 WHERE user_id = $1 AND rev = $2",
    )
    .bind(user)
    .bind(base_rev)
    .bind(applied.rev.as_str())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if moved == 0 {
        return Ok(Indexed::Behind);
    }
    let mut removed = BTreeSet::new();
    for op in &applied.ops {
        let gone: Vec<(String,)> = sqlx::query_as(
            "DELETE FROM atproto_record_blobs WHERE user_id = $1 AND record_path = $2 RETURNING cid",
        )
        .bind(user)
        .bind(&op.path)
        .fetch_all(&mut *conn)
        .await?;
        removed.extend(gone.into_iter().map(|(cid,)| cid));
        if let Some(record) = &op.record {
            for r in crate::blob::refs(&crate::data_model::to_json(record)) {
                sqlx::query(
                    "INSERT INTO atproto_record_blobs (user_id, record_path, cid, rev) \
                     VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                )
                .bind(user)
                .bind(&op.path)
                .bind(&r.cid)
                .bind(applied.rev.as_str())
                .execute(&mut *conn)
                .await?;
            }
        }
    }
    Ok(Indexed::Advanced {
        dereferenced: unreferenced(conn, user, removed).await?,
    })
}

/// Replace the member's rows with `rows` at `rev` and stamp `rev` (a
/// rebuild). Returns the digests that had a row before and have none now.
pub async fn replace_in(
    conn: &mut PgConnection,
    user: Uuid,
    rev: &str,
    rows: &[IndexRow],
) -> Result<Vec<String>, sqlx::Error> {
    let before: Vec<(String,)> =
        sqlx::query_as("DELETE FROM atproto_record_blobs WHERE user_id = $1 RETURNING cid")
            .bind(user)
            .fetch_all(&mut *conn)
            .await?;
    for row in rows {
        sqlx::query(
            "INSERT INTO atproto_record_blobs (user_id, record_path, cid, rev) \
             VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
        )
        .bind(user)
        .bind(&row.record_path)
        .bind(&row.cid)
        .bind(rev)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query(
        "INSERT INTO atproto_record_blob_heads (user_id, rev) VALUES ($1, $2) \
         ON CONFLICT (user_id) DO UPDATE SET rev = EXCLUDED.rev",
    )
    .bind(user)
    .bind(rev)
    .execute(&mut *conn)
    .await?;
    unreferenced(conn, user, before.into_iter().map(|(cid,)| cid).collect()).await
}

/// Of `cids`, those with no row for the member, as digests.
async fn unreferenced(
    conn: &mut PgConnection,
    user: Uuid,
    cids: BTreeSet<String>,
) -> Result<Vec<String>, sqlx::Error> {
    let mut digests = Vec::new();
    for cid in cids {
        let gone: bool = sqlx::query_scalar(
            "SELECT NOT EXISTS (SELECT 1 FROM atproto_record_blobs WHERE user_id = $1 AND cid = $2)",
        )
        .bind(user)
        .bind(&cid)
        .fetch_one(&mut *conn)
        .await?;
        if gone && let Some(digest) = crate::blob::digest_of(&cid) {
            digests.push(digest);
        }
    }
    Ok(digests)
}

/// Stamp a new repo's index at its genesis `rev` (P7): a genesis commit
/// names no blob, so no rows is exact. `ON CONFLICT DO NOTHING`, so a stamp
/// that is already there (a re-run) is never moved back.
pub async fn stamp_genesis(pool: &PgPool, user: Uuid, rev: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO atproto_record_blob_heads (user_id, rev) VALUES ($1, $2) \
         ON CONFLICT (user_id) DO NOTHING",
    )
    .bind(user)
    .bind(rev)
    .execute(pool)
    .await?;
    Ok(())
}

/// The rev the member's rows are exact for; `None` when never built.
pub async fn stamp(pool: &PgPool, user: Uuid) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT rev FROM atproto_record_blob_heads WHERE user_id = $1")
        .bind(user)
        .fetch_optional(pool)
        .await
}

/// Whether any of the member's records names `cid`.
pub async fn is_referenced(pool: &PgPool, user: Uuid, cid: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM atproto_record_blobs WHERE user_id = $1 AND cid = $2)",
    )
    .bind(user)
    .bind(cid)
    .fetch_one(pool)
    .await
}

/// Of `cids`, those some record of the member's names.
pub async fn referenced_any(
    pool: &PgPool,
    user: Uuid,
    cids: &[String],
) -> Result<HashSet<String>, sqlx::Error> {
    let found: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT cid FROM atproto_record_blobs WHERE user_id = $1 AND cid = ANY($2)",
    )
    .bind(user)
    .bind(cids)
    .fetch_all(pool)
    .await?;
    Ok(found.into_iter().collect())
}

/// One page of the member's blob CIDs (`listBlobs`, P6): after `cursor`,
/// written after `since`, in CID order.
pub async fn list(
    pool: &PgPool,
    user: Uuid,
    since: Option<&str>,
    cursor: Option<&str>,
    limit: i64,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT cid FROM atproto_record_blobs \
          WHERE user_id = $1 \
            AND ($3::text IS NULL OR cid > $3) \
            AND ($2::text IS NULL OR rev > $2) \
          ORDER BY cid LIMIT $4",
    )
    .bind(user)
    .bind(since)
    .bind(cursor)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Members whose stamp is not their repo's rev, and who aren't dirty, in
/// member order. The dirty skip is in SQL for the reason `due`'s are: the
/// index step skips a dirty member anyway, and dirty members at the front of
/// the order would otherwise starve everyone behind them.
pub async fn stale(pool: &PgPool, limit: i64) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT r.user_id FROM atproto_repos r \
           LEFT JOIN atproto_record_blob_heads h USING (user_id) \
          WHERE h.rev IS DISTINCT FROM r.rev \
            AND NOT EXISTS (SELECT 1 FROM atproto_dirty_repos d WHERE d.user_id = r.user_id) \
          ORDER BY r.user_id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}
