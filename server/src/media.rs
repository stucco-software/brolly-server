//! Media for both protocols (stage 4d, `docs/specs/2026-12-16-media.md`).
//!
//! Streaming (`upload`, `send_file`) is unconditional. Everything here is
//! dormant behind [`MEDIA_SYNC`]: with it off, nothing reads or writes the
//! media tables, no mark is written and no grant is made.

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// The switch production flips (P11). As with `ONE_WRITE_PATH` and
/// `PROFILE_SYNC`, only `main.rs` reads it, into `AppState::media_sync` (and
/// `brolly-admin agent-account`, which provisions with the server stopped).
pub const MEDIA_SYNC: bool = false;

// --- the cleanup queue (P9) --------------------------------------------------------

/// Upsert cleanup rows for `digests`: the earlier due time wins, and legacy
/// is sticky. In the caller's transaction, so a write that dereferenced a
/// blob queues it in the same commit.
pub async fn queue_in(
    conn: &mut sqlx::PgConnection,
    user: Uuid,
    digests: &[String],
    due_at: OffsetDateTime,
    legacy: bool,
) -> Result<(), sqlx::Error> {
    for digest in digests {
        sqlx::query(
            "INSERT INTO media_cleanup (user_id, digest, due_at, legacy) VALUES ($1, $2, $3, $4) \
             ON CONFLICT (user_id, digest) DO UPDATE \
               SET due_at = LEAST(media_cleanup.due_at, EXCLUDED.due_at), \
                   legacy = media_cleanup.legacy OR EXCLUDED.legacy",
        )
        .bind(user)
        .bind(digest)
        .bind(due_at)
        .bind(legacy)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// [`queue_in`] on a connection of its own.
pub async fn queue(
    pool: &PgPool,
    user: Uuid,
    digests: &[String],
    due_at: OffsetDateTime,
    legacy: bool,
) -> Result<(), sqlx::Error> {
    let mut conn = pool.acquire().await?;
    queue_in(&mut conn, user, digests, due_at, legacy).await
}

/// A cleanup row that has come due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub user_id: Uuid,
    pub digest: String,
    pub legacy: bool,
    pub logged_at: Option<OffsetDateTime>,
}

/// Up to `limit` rows due at `now`, earliest first: active members only, and
/// none who are dirty, still backfilling, or whose index is not exact
/// against their mirror (no repo counts as exact). The skips are in SQL so
/// skipped rows can't starve the front of the queue (the one-profile plan's
/// reasoning for `profile_pending::due`). `cleanup_one` still checks
/// exactness against `head::current` under the lock.
pub async fn due(pool: &PgPool, now: OffsetDateTime, limit: i64) -> Result<Vec<Due>, sqlx::Error> {
    let rows: Vec<(Uuid, String, bool, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT c.user_id, c.digest, c.legacy, c.logged_at FROM media_cleanup c \
           JOIN users u ON u.id = c.user_id AND u.status = 'active' \
           LEFT JOIN atproto_repos r ON r.user_id = c.user_id \
           LEFT JOIN atproto_record_blob_heads h ON h.user_id = c.user_id \
          WHERE c.due_at <= $1 \
            AND (r.user_id IS NULL OR h.rev = r.rev) \
            AND NOT EXISTS (SELECT 1 FROM atproto_dirty_repos d WHERE d.user_id = c.user_id) \
            AND NOT EXISTS (SELECT 1 FROM media_backfill b WHERE b.user_id = c.user_id) \
          ORDER BY c.due_at LIMIT $2",
    )
    .bind(now)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(user_id, digest, legacy, logged_at)| Due {
            user_id,
            digest,
            legacy,
            logged_at,
        })
        .collect())
}

/// Move a row's due time, and record when its warning was logged if given.
pub async fn reschedule(
    pool: &PgPool,
    user: Uuid,
    digest: &str,
    due_at: OffsetDateTime,
    logged_at: Option<OffsetDateTime>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE media_cleanup SET due_at = $3, logged_at = COALESCE($4, logged_at) \
          WHERE user_id = $1 AND digest = $2",
    )
    .bind(user)
    .bind(digest)
    .bind(due_at)
    .bind(logged_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Forget a row.
pub async fn drop_row(pool: &PgPool, user: Uuid, digest: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM media_cleanup WHERE user_id = $1 AND digest = $2")
        .bind(user)
        .bind(digest)
        .execute(pool)
        .await?;
    Ok(())
}

// --- a protocol upload (P4) --------------------------------------------------------

/// Where a protocol upload landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub iri: String,
    pub cid: String,
    pub size: u64,
    pub digest: String,
}

/// Queue the digest (due in 24 h), then — under the member lock, on the
/// blocking pool — reuse an ATProto-marked file in /~/media/ with this digest
/// and type (refreshing `uploadedAt`), or mint `/~/media/{note id}` with the
/// mark; then queue it again. No `.acl`: the root's owner-only default governs until a record
/// names it (P7). `BlobMissing` places again and retries once (P1).
pub async fn store_protocol_upload(
    state: &crate::AppState,
    user: &brolly_identity::db::User,
    staged: brolly_store::blobs::Staged,
    media_type: &str,
    via: brolly_store::media::Via,
) -> Result<Stored, String> {
    use brolly_solid::ldp::{self, LdpError};
    use brolly_store::StoreError;
    use brolly_store::media::{Mark, Via, alt, description, in_media, mark};
    use brolly_store::resources::PodRead as _;

    let digest = staged.digest().to_string();
    let size = staged.byte_size();
    // Queued first: should anything below fail after the bytes are placed,
    // the cleanup still finds them (P9).
    let due_at = OffsetDateTime::now_utc() + time::Duration::hours(24);
    queue(
        &state.pool,
        user.id,
        std::slice::from_ref(&digest),
        due_at,
        false,
    )
    .await
    .map_err(|e| e.to_string())?;

    let pod = state.stores.pod(user.id).map_err(|e| e.to_string())?;
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    // The member's own write, as `internal_api::target_for` builds it.
    let subject = brolly_identity::Subject::local(
        user.id,
        user.did_plc.clone().unwrap_or_default(),
        brolly_identity::webid::webid(&user.username, &state.base_domain),
        brolly_identity::Scope::parse(""),
        brolly_identity::Via::ServiceAuth,
    );
    let media_type = media_type.to_string();
    let recorded = brolly_domain::media::recorded_type(&media_type);

    // The guard moves into the blocking work and drops only when it ends:
    // held in this frame, a client that disconnects mid-await would release
    // it while the pod write went on unlocked.
    let held = state.member_locks.lock(user.id).await;
    let placed = crate::upload::with_placement(staged, user.id, move |staged| {
        let _held = &held;
        let digest = staged.digest().to_string();
        pod.write(|w| {
            // Reuse: the same bytes, uploaded the same way, as the same type.
            if via == Via::ATProto {
                for iri in w.resources_with_digest(&digest)? {
                    if !in_media(&root, &iri)
                        || mark(&*w, &iri)?.map(|m| m.via) != Some(Via::ATProto)
                    {
                        continue;
                    }
                    let same_type = w.meta(&iri)?.and_then(|m| m.blob).is_some_and(|b| {
                        brolly_domain::syntax::media_type_of(&b.media_type) == media_type
                    });
                    if !same_type {
                        continue;
                    }
                    let quads =
                        description(&*w, &iri, alt(&*w, &iri).as_deref(), Some(&Mark::now(via)))?;
                    w.set_description(&iri, &quads)?;
                    return Ok(iri);
                }
            }
            // Mint.
            let path = format!("/~/media/{}", brolly_mastodon::status_id::mint_note_id());
            let body = ldp::Body::Binary(staged.meta(recorded.clone()));
            ldp::put_in(
                w,
                &base,
                &path,
                &subject,
                &body,
                &root,
                &brolly_solid::conditional::Preconditions::NONE,
            )
            .map_err(|e| match e {
                LdpError::BlobMissing => StoreError::BlobMissing,
                e => StoreError::Backend(e.to_string()),
            })?;
            let iri = format!("{base}{path}");
            let quads = description(&*w, &iri, None, Some(&Mark::now(via)))?;
            w.set_description(&iri, &quads)?;
            Ok(iri)
        })
        .map_err(LdpError::from)
    })
    .await?;
    let (_staged, written) = placed;
    let iri = written.map_err(|e| e.to_string())?;
    // Queued again now the file is there: a cleanup that judged an earlier
    // row for the same bytes between the first queue and the write may have
    // dropped it. A failure here is logged; `media requeue` finds the mark.
    let due_at = OffsetDateTime::now_utc() + time::Duration::hours(24);
    if let Err(e) = queue(
        &state.pool,
        user.id,
        std::slice::from_ref(&digest),
        due_at,
        false,
    )
    .await
    {
        tracing::warn!(error = %e, user = %user.id, "a protocol upload was not queued again after its write");
    }
    let cid = brolly_atproto::blob::cid_of(&digest)
        .ok_or_else(|| format!("{digest} is not a sha2-256 digest"))?;
    Ok(Stored {
        iri,
        cid,
        size,
        digest,
    })
}

// --- verification (P7) -----------------------------------------------------------

/// Why [`verify_writes`] did not pass a write.
#[derive(Debug)]
pub enum VerifyError {
    /// The write names a blob it may not: the client's to fix (a 400).
    Refused(brolly_atproto::repo::RepoError),
    /// The index or the pod could not be read: the server's fault (a 500).
    Internal(String),
}

/// P7 for one attempt's writes, under the member lock: gather (b) and (c),
/// then `blob::verify` over one pod snapshot.
pub(crate) async fn verify_writes(
    state: &crate::AppState,
    user: &brolly_identity::db::User,
    writes: &[brolly_atproto::repo::PlannedWrite],
    author: crate::record_write::Author,
) -> Result<(), VerifyError> {
    use brolly_atproto::blob::{self, BlobRef, VerifyCtx};
    use brolly_atproto::profile as bsky;
    use brolly_atproto::repo::PlannedWrite;

    let mut refs: Vec<BlobRef> = writes
        .iter()
        .filter_map(PlannedWrite::record_json)
        .flat_map(|record| blob::refs(&record))
        .collect();
    refs.sort_by(|a, b| a.cid.cmp(&b.cid));
    refs.dedup_by(|a, b| a.cid == b.cid);
    if refs.is_empty() {
        return Ok(());
    }
    let cids: Vec<String> = refs.iter().map(|r| r.cid.clone()).collect();
    let referenced = brolly_atproto::blob_index::referenced_any(&state.pool, user.id, &cids)
        .await
        .map_err(|e| VerifyError::Internal(format!("the blob index did not read: {e}")))?;
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let webid = brolly_identity::webid::webid(&user.username, &state.base_domain);
    let document = brolly_identity::webid::profile_document(&user.username, &state.base_domain);
    let pod = state
        .stores
        .pod(user.id)
        .map_err(|e| VerifyError::Internal(e.to_string()))?;
    pod.read(|r| {
        let targets = bsky::media_targets(r, &webid, &document)?;
        let profile_refs: Vec<BlobRef> = [targets.avatar, targets.banner]
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let held = |target: &str| {
                    state.instance_moderation && brolly_solid::hold::is_held_iri(r, &root, target)
                };
                bsky::media_ref_unless(r, &t, &root, &held).ok()
            })
            .collect();
        Ok(blob::verify(
            r,
            &refs,
            &VerifyCtx {
                root: &root,
                profile_refs: &profile_refs,
                referenced: &referenced,
                // Stage 4c-b, R6: a grantee attaches only (c).
                referenced_only: author == crate::record_write::Author::Grantee,
            },
        ))
    })
    .map_err(|e| VerifyError::Internal(e.to_string()))?
    .map_err(VerifyError::Refused)
}

// --- the index kept exact (P7) -------------------------------------------------------

/// The member's current head (`head::current`), or `None` with no repo.
async fn current_head(
    pool: &PgPool,
    stores: &brolly_store::StoreManager,
    user: Uuid,
) -> Result<Option<brolly_atproto::head::Current>, String> {
    let Some(mirror) = brolly_atproto::state::load(pool, user)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    // No pod, no pod head; and opening one would create an empty pod.
    let pod_head = if stores.pod_exists(user) {
        stores
            .pod(user)
            .and_then(|pod| pod.read(|r| brolly_atproto::head::read(r)))
            .map_err(|e| e.to_string())?
    } else {
        None
    };
    Ok(Some(brolly_atproto::head::current(
        pod_head.as_ref(),
        &mirror,
    )))
}

/// Whether the member's index is exact (P7): its stamp is the rev of
/// `head::current`. A member with no repo is exact by definition. Read under
/// the member lock by every caller that trusts the answer.
pub async fn index_exact(
    pool: &PgPool,
    stores: &brolly_store::StoreManager,
    user: Uuid,
) -> Result<bool, String> {
    let Some(current) = current_head(pool, stores, user).await? else {
        return Ok(true);
    };
    let stamp = brolly_atproto::blob_index::stamp(pool, user)
        .await
        .map_err(|e| e.to_string())?;
    Ok(stamp.as_deref() == Some(current.rev.as_str()))
}

/// What [`rebuild_index`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rebuilt {
    NoRepo,
    Rebuilt { rows: usize, dereferenced: usize },
}

/// Rebuild the member's index at `head::current`, queueing what it dropped
/// (due now) in the same transaction. Caller holds the member lock (or is
/// `brolly-admin`, with the server stopped) and has checked they aren't dirty.
pub async fn rebuild_index(
    pool: &PgPool,
    stores: &brolly_store::StoreManager,
    user: Uuid,
) -> Result<Rebuilt, String> {
    let Some(current) = current_head(pool, stores, user).await? else {
        return Ok(Rebuilt::NoRepo);
    };
    let root: atrium_repo::Cid = current
        .root
        .parse()
        .map_err(|e| format!("the head is not a CID: {e}"))?;
    let mut blocks = brolly_atproto::blocks::PodBlocks::new(
        stores.repo_blocks(user).map_err(|e| e.to_string())?,
    );
    let rows = brolly_atproto::blob_index::walk(&mut blocks, root)
        .await
        .map_err(|e| e.to_string())?;
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    let dropped =
        brolly_atproto::blob_index::replace_in(&mut tx, user, current.rev.as_str(), &rows)
            .await
            .map_err(|e| e.to_string())?;
    queue_in(&mut tx, user, &dropped, OffsetDateTime::now_utc(), false)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(Rebuilt::Rebuilt {
        rows: rows.len(),
        dereferenced: dropped.len(),
    })
}

/// The old path's index step (P7): its own transaction, right after the
/// head moved. A failure is logged and leaves the stamp behind.
pub async fn index_landed(
    state: &crate::AppState,
    user: &brolly_identity::db::User,
    applied: &brolly_atproto::repo::Applied,
    base_rev: &brolly_atproto::tid::Tid,
) {
    use brolly_atproto::blob_index::{self, Indexed};
    let result = async {
        let mut tx = state.pool.begin().await?;
        if let Indexed::Advanced { dereferenced } =
            blob_index::apply_in(&mut tx, user.id, base_rev.as_str(), applied).await?
        {
            queue_in(
                &mut tx,
                user.id,
                &dereferenced,
                OffsetDateTime::now_utc(),
                false,
            )
            .await?;
        }
        tx.commit().await
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(error = %e, user = %user.id, "the blob index did not follow a write; it stays behind for the pass to rebuild");
    }
}

// --- the cleanup (P9) ------------------------------------------------------------------

/// Rows one cleanup step takes at most.
pub const CLEANUPS_PER_TICK: i64 = 100;
/// Wall-clock a cleanup step spends before it defers the rest.
pub const CLEANUP_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);
/// How old an unreferenced upload must be, and how long a legacy upload's
/// warning stands before its delete.
const YOUNG: time::Duration = time::Duration::hours(24);

/// What one cleanup step did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Cleaned {
    pub deleted: usize,
    pub kept: usize,
    pub deferred: usize,
    pub legacy_logged: usize,
}

/// One row's outcome.
enum Turn {
    Deleted(usize),
    Kept,
    Skipped,
    Logged {
        files: usize,
        delete_after: OffsetDateTime,
    },
}

/// One pass over the rows due at `now` (P9): each under its member's lock
/// (`try_lock`, so a busy member is deferred), within the step's bounds.
pub async fn cleanup_step(state: &crate::AppState, now: OffsetDateTime) -> Cleaned {
    let started = std::time::Instant::now();
    let mut report = Cleaned::default();
    let due = match due(&state.pool, now, CLEANUPS_PER_TICK).await {
        Ok(due) => due,
        Err(e) => {
            tracing::error!(error = %e, "the cleanup cannot read its queue");
            return report;
        }
    };
    let mut legacy_earliest: Option<OffsetDateTime> = None;
    for row in due {
        if started.elapsed() >= CLEANUP_BUDGET {
            report.deferred += 1;
            continue;
        }
        let Some(held) = state.member_locks.try_lock(row.user_id) else {
            report.deferred += 1;
            continue;
        };
        let turn = crate::member_locks::finish_holding(held, cleanup_one(state.clone(), row, now));
        match tokio::time::timeout(crate::recovery::REPAIR_TIMEOUT, turn).await {
            Ok(Ok(Ok(Turn::Deleted(n)))) => report.deleted += n,
            Ok(Ok(Ok(Turn::Kept))) => report.kept += 1,
            Ok(Ok(Ok(Turn::Skipped))) => report.deferred += 1,
            Ok(Ok(Ok(Turn::Logged {
                files,
                delete_after,
            }))) => {
                report.legacy_logged += files;
                legacy_earliest =
                    Some(legacy_earliest.map_or(delete_after, |e| e.min(delete_after)));
            }
            Ok(Ok(Err(e))) => tracing::warn!(error = %e, "a cleanup row failed; it stays due"),
            _ => tracing::warn!("a cleanup row outlasted its timeout or its task; it stays due"),
        }
    }
    if report.legacy_logged > 0 {
        tracing::warn!(files = report.legacy_logged, earliest = ?legacy_earliest, "pre-media Mastodon uploads never attached are scheduled for deletion");
    }
    report
}

/// What the deleting write found.
#[derive(Default)]
struct Look {
    deleted: usize,
    young: Option<OffsetDateTime>,
    to_log: Vec<(String, u64, Option<OffsetDateTime>)>,
}

/// One row, under the member lock. Only a member whose index is exact and
/// who isn't dirty is judged; only marked files directly in `/~/media/` are
/// candidates; a referenced, linked, young or doubtful one is kept. The
/// mark and the links are read inside the deleting write, so a re-upload
/// (whose fresh `uploadedAt` the queue's earlier due time hides) or a link
/// made since the row came due keeps the file.
async fn cleanup_one(
    state: crate::AppState,
    row: Due,
    now: OffsetDateTime,
) -> Result<Turn, String> {
    use brolly_store::media;
    use brolly_store::resources::PodRead as _;

    // 1. Under the lock: active, not dirty, exact, referenced.
    let Some(user) = brolly_identity::db::find_by_id(&state.pool, row.user_id)
        .await
        .map_err(|e| e.to_string())?
        .filter(brolly_identity::db::User::is_active)
    else {
        return Ok(Turn::Skipped);
    };
    if brolly_atproto::books::is_dirty(&state.pool, user.id)
        .await
        .map_err(|e| e.to_string())?
        || !index_exact(&state.pool, &state.stores, user.id).await?
    {
        return Ok(Turn::Skipped);
    }
    let cid = brolly_atproto::blob::cid_of(&row.digest)
        .ok_or_else(|| format!("a queued digest is not a digest: {}", row.digest))?;
    let referenced = brolly_atproto::blob_index::is_referenced(&state.pool, user.id, &cid)
        .await
        .map_err(|e| e.to_string())?;
    #[cfg(feature = "test-hooks")]
    crate::record_write::seam::run_before_cleanup_write(user.id).await;
    // 2. One pod write; the marks and the links are read inside it.
    let legacy_ready = row.logged_at.is_some_and(|at| at + YOUNG <= now);
    let pod = state.stores.pod(user.id).map_err(|e| e.to_string())?;
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let (digest, legacy) = (row.digest.clone(), row.legacy);
    let looked =
        tokio::task::spawn_blocking(move || {
            pod.write(|w| {
            let mut look = Look::default();
            for iri in w.resources_with_digest(&digest)? {
                if !media::in_media(&root, &iri) {
                    continue;
                }
                let Some(mark) = media::mark(&*w, &iri)? else {
                    continue;
                };
                if referenced {
                    continue;
                }
                match mark.uploaded_at {
                    None => {
                        tracing::info!(%iri, "an upload's uploadedAt doesn't parse; it is kept");
                        continue;
                    }
                    Some(at) if at + YOUNG > now => {
                        look.young = Some(look.young.map_or(at + YOUNG, |y| y.min(at + YOUNG)));
                        continue;
                    }
                    Some(_) => {}
                }
                if w.is_linked(&iri)? {
                    continue;
                }
                if legacy && !legacy_ready {
                    let size = w.meta(&iri)?.and_then(|m| m.blob).map_or(0, |b| b.byte_size);
                    look.to_log.push((iri, size, mark.uploaded_at));
                    continue;
                }
                if w.remove(&iri)? {
                    look.deleted += 1;
                }
            }
            Ok(look)
        })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    // 3. The row.
    if !looked.to_log.is_empty() {
        // A legacy row keeps its first warning's time: a requeue can't pull
        // the delete forward (SPEC CONFLICT 9).
        let delete_after = row.logged_at.map_or(now + YOUNG, |at| at + YOUNG);
        for (iri, size, uploaded_at) in &looked.to_log {
            tracing::warn!(user = %user.id, %iri, size, ?uploaded_at, %delete_after, "a pre-media Mastodon upload never attached; it will be deleted after {delete_after}");
        }
        reschedule(
            &state.pool,
            user.id,
            &row.digest,
            delete_after,
            Some(row.logged_at.unwrap_or(now)),
        )
        .await
        .map_err(|e| e.to_string())?;
        return Ok(Turn::Logged {
            files: looked.to_log.len(),
            delete_after,
        });
    }
    let turn = if looked.deleted > 0 {
        Turn::Deleted(looked.deleted)
    } else {
        Turn::Kept
    };
    if let Some(young) = looked.young {
        reschedule(&state.pool, user.id, &row.digest, young, None)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(turn);
    }
    drop_row(&state.pool, user.id, &row.digest)
        .await
        .map_err(|e| e.to_string())?;
    Ok(turn)
}

// --- the cutover, the backfill, the index step (P7, P10) -------------------------------

/// At startup with the switch on (P10): the first such start records the
/// cutover and a backfill row per member; every later start is a no-op.
/// Answers whether this start was the first.
pub async fn cutover(pool: &PgPool) -> Result<bool, sqlx::Error> {
    // One transaction, so the cutover and its backfill rows land together.
    let mut tx = pool.begin().await?;
    let first: Option<i32> = sqlx::query_scalar(
        "INSERT INTO media_cutover (cutover_at) VALUES (now()) \
         ON CONFLICT (singleton) DO NOTHING RETURNING 1",
    )
    .fetch_optional(&mut *tx)
    .await?;
    if first.is_some() {
        sqlx::query(
            "INSERT INTO media_backfill (user_id) SELECT id FROM users ON CONFLICT DO NOTHING",
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(first.is_some())
}

/// Backfills one pass takes at most.
pub const BACKFILLS_PER_TICK: i64 = 20;
/// Index rebuilds one pass takes at most.
pub const INDEX_REBUILDS_PER_TICK: i64 = 20;

/// One member's backfill outcome.
enum Backfill {
    Done,
    Skipped,
}

/// One pass over the members still to backfill (P10): each under its lock
/// (`try_lock`, so a busy member waits for a later tick) and
/// `REPAIR_TIMEOUT`. Answers how many finished.
pub async fn backfill_step(state: &crate::AppState, now: OffsetDateTime) -> usize {
    // The least recently tried first, and every member taken is stamped as
    // tried, in one statement: a member that keeps failing (or is busy)
    // goes to the back instead of holding the front of every tick.
    let members: Vec<Uuid> = match sqlx::query_scalar(
        "UPDATE media_backfill SET attempted_at = $2 WHERE user_id IN ( \
           SELECT b.user_id FROM media_backfill b \
            WHERE NOT EXISTS (SELECT 1 FROM atproto_dirty_repos d WHERE d.user_id = b.user_id) \
            ORDER BY b.attempted_at NULLS FIRST, b.user_id LIMIT $1 \
            FOR UPDATE SKIP LOCKED) \
         RETURNING user_id",
    )
    .bind(BACKFILLS_PER_TICK)
    .bind(now)
    .fetch_all(&state.pool)
    .await
    {
        Ok(members) => members,
        Err(e) => {
            tracing::error!(error = %e, "the media backfill cannot read its members");
            return 0;
        }
    };
    let mut done = 0;
    for member in members {
        let Some(held) = state.member_locks.try_lock(member) else {
            continue;
        };
        let turn =
            crate::member_locks::finish_holding(held, backfill_one(state.clone(), member, now));
        match tokio::time::timeout(crate::recovery::REPAIR_TIMEOUT, turn).await {
            Ok(Ok(Ok(Backfill::Done))) => done += 1,
            Ok(Ok(Ok(Backfill::Skipped))) => {}
            Ok(Ok(Err(e))) => {
                tracing::warn!(user = %member, error = %e, "a member's media backfill failed; a later pass retries it");
            }
            _ => {
                tracing::warn!(user = %member, "a member's media backfill outlasted its timeout or its task; a later pass retries it");
            }
        }
    }
    done
}

/// A pre-media upload the backfill marks.
struct Legacy {
    iri: String,
    digest: String,
    uploaded_at: Option<OffsetDateTime>,
}

/// One member's backfill, under their lock: the index, then queue rows
/// (legacy, due now) before the marks, so a crash between them leaves rows
/// over unmarked files, which the cleanup ignores and the retry requeues.
async fn backfill_one(
    state: crate::AppState,
    member: Uuid,
    now: OffsetDateTime,
) -> Result<Backfill, String> {
    use brolly_store::media::{self, Mark, Via};
    use brolly_store::resources::{Kind, PodRead as _};
    use time::format_description::well_known::Rfc3339;

    let Some(user) = brolly_identity::db::find_by_id(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    else {
        // Deleted since the read: the row went with them.
        return Ok(Backfill::Skipped);
    };
    if brolly_atproto::books::is_dirty(&state.pool, user.id)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(Backfill::Skipped);
    }
    // 1. The index (a member with no repo has none to build).
    rebuild_index(&state.pool, &state.stores, user.id).await?;
    // A member with no pod (an agent) has no uploads to mark, and opening
    // one would create an empty pod directory (as the admin commands
    // guard it).
    if state.stores.pod_exists(user.id) {
        // 2. The minted uploads with no mark.
        let pod = state.stores.pod(user.id).map_err(|e| e.to_string())?;
        let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
        let found = {
            let pod = pod.clone();
            tokio::task::spawn_blocking(move || {
                pod.read(|r| {
                    let container = format!("{root}media/");
                    let mut found = Vec::new();
                    for iri in r.members(&container)? {
                        let Some(name) = iri.strip_prefix(&container) else {
                            continue;
                        };
                        if !brolly_mastodon::status_id::is_note_id(name) {
                            continue;
                        }
                        let Some(meta) = r.meta(&iri)? else {
                            continue;
                        };
                        let (Kind::NonRdfSource, Some(blob)) = (&meta.kind, &meta.blob) else {
                            continue;
                        };
                        if !brolly_domain::media::is_allowed_media_type(
                            brolly_domain::syntax::media_type_of(&blob.media_type),
                        ) || media::mark(r, &iri)?.is_some()
                        {
                            continue;
                        }
                        found.push(Legacy {
                            digest: blob.digest.clone(),
                            uploaded_at: OffsetDateTime::parse(&meta.modified, &Rfc3339).ok(),
                            iri,
                        });
                    }
                    Ok(found)
                })
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?
        };
        // 3. Queued, legacy, due now.
        let digests: Vec<String> = found.iter().map(|f| f.digest.clone()).collect();
        queue(&state.pool, user.id, &digests, now, true)
            .await
            .map_err(|e| e.to_string())?;
        // 4. Marked, keeping their alt text.
        if !found.is_empty() {
            tokio::task::spawn_blocking(move || {
                pod.write(|w| {
                    for file in &found {
                        let mark = Mark {
                            via: Via::Mastodon,
                            uploaded_at: file.uploaded_at,
                        };
                        let quads = media::description(
                            &*w,
                            &file.iri,
                            media::alt(&*w, &file.iri).as_deref(),
                            Some(&mark),
                        )?;
                        w.set_description(&file.iri, &quads)?;
                    }
                    Ok(())
                })
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
        }
    }
    // 5. Their avatar reaches Bluesky on the next pending step.
    brolly_atproto::profile_pending::mark(&state.pool, user.id)
        .await
        .map_err(|e| e.to_string())?;
    // 6. Done.
    sqlx::query("DELETE FROM media_backfill WHERE user_id = $1")
        .bind(user.id)
        .execute(&state.pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Backfill::Done)
}

/// One pass over the members whose index is stale (P7): each under its
/// lock (`try_lock`), skipping a dirty member or one still backfilling, and
/// rebuilding only if the index is still not exact under the lock. Answers
/// how many were rebuilt.
pub async fn index_step(state: &crate::AppState) -> usize {
    let members = match stale(&state.pool, INDEX_REBUILDS_PER_TICK).await {
        Ok(members) => members,
        Err(e) => {
            tracing::error!(error = %e, "the index step cannot read the stale members");
            return 0;
        }
    };
    let mut rebuilt = 0;
    for member in members {
        let Some(held) = state.member_locks.try_lock(member) else {
            continue;
        };
        let turn = crate::member_locks::finish_holding(held, index_one(state.clone(), member));
        match tokio::time::timeout(crate::recovery::REPAIR_TIMEOUT, turn).await {
            Ok(Ok(Ok(true))) => rebuilt += 1,
            Ok(Ok(Ok(false))) => {}
            Ok(Ok(Err(e))) => {
                tracing::warn!(user = %member, error = %e, "a member's blob index was not rebuilt; a later pass retries it");
            }
            _ => {
                tracing::warn!(user = %member, "a member's blob index rebuild outlasted its timeout or its task; a later pass retries it");
            }
        }
    }
    rebuilt
}

/// Up to `limit` members whose stamp is not their repo's rev, and who are
/// neither dirty nor still backfilling, the least recently tried first; each
/// is stamped as tried in the same transaction. The skips are in SQL, and
/// the order rotates, so neither skipped members nor members whose rebuild
/// keeps failing hold the front of every tick (`blob_index::stale`'s
/// candidates, with the server's own tables joined).
async fn stale(pool: &PgPool, limit: i64) -> Result<Vec<Uuid>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let members: Vec<Uuid> = sqlx::query_scalar(
        "SELECT r.user_id FROM atproto_repos r \
           LEFT JOIN atproto_record_blob_heads h USING (user_id) \
           LEFT JOIN media_index_attempts a USING (user_id) \
          WHERE h.rev IS DISTINCT FROM r.rev \
            AND NOT EXISTS (SELECT 1 FROM atproto_dirty_repos d WHERE d.user_id = r.user_id) \
            AND NOT EXISTS (SELECT 1 FROM media_backfill b WHERE b.user_id = r.user_id) \
          ORDER BY a.attempted_at NULLS FIRST, r.user_id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO media_index_attempts (user_id, attempted_at) \
         SELECT unnest($1::uuid[]), now() \
         ON CONFLICT (user_id) DO UPDATE SET attempted_at = EXCLUDED.attempted_at",
    )
    .bind(&members)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(members)
}

/// One member's rebuild, under their lock. Answers whether it rebuilt.
async fn index_one(state: crate::AppState, member: Uuid) -> Result<bool, String> {
    if brolly_atproto::books::is_dirty(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    let backfilling: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM media_backfill WHERE user_id = $1)")
            .bind(member)
            .fetch_one(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    if backfilling || index_exact(&state.pool, &state.stores, member).await? {
        return Ok(false);
    }
    Ok(matches!(
        rebuild_index(&state.pool, &state.stores, member).await?,
        Rebuilt::Rebuilt { .. }
    ))
}

/// Queue every marked file in the member's `/~/media/`, due now
/// (`brolly-admin media requeue`): rebuilds the queue from the marks. The
/// earlier due time and legacy win, so a requeue never pulls a legacy
/// deletion forward. Answers how many digests were queued.
pub async fn requeue(
    pool: &PgPool,
    stores: &brolly_store::StoreManager,
    user: &brolly_identity::db::User,
    base_domain: &str,
) -> Result<usize, String> {
    use brolly_store::resources::PodRead as _;
    let root = brolly_identity::routing::storage_root(&user.username, base_domain);
    let container = format!("{root}media/");
    let digests = stores
        .pod(user.id)
        .and_then(|pod| {
            pod.read(|r| {
                let mut digests = std::collections::BTreeSet::new();
                for iri in r.members(&container)? {
                    if !brolly_store::media::in_media(&root, &iri)
                        || brolly_store::media::mark(r, &iri)?.is_none()
                    {
                        continue;
                    }
                    if let Some(blob) = r.meta(&iri)?.and_then(|m| m.blob) {
                        digests.insert(blob.digest);
                    }
                }
                Ok(digests)
            })
        })
        .map_err(|e| e.to_string())?;
    let digests: Vec<String> = digests.into_iter().collect();
    queue(pool, user.id, &digests, OffsetDateTime::now_utc(), false)
        .await
        .map_err(|e| e.to_string())?;
    Ok(digests.len())
}
