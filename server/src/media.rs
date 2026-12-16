//! Media for both protocols (stage 4d, `docs/specs/2026-12-16-media.md`).
//!
//! Streaming (`upload`, `send_file`) is unconditional. Everything here is
//! dormant behind [`MEDIA_SYNC`]: with it off, nothing reads or writes the
//! media tables, no mark is written and no grant is made.

use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// The switch production flips (P11). As with `ONE_WRITE_PATH` and
/// `PROFILE_SYNC`, only `main.rs` reads it, into `AppState::media_sync`.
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
/// none who are dirty or still backfilling. The skips are in SQL so skipped
/// rows can't starve the front of the queue (the one-profile plan's
/// reasoning for `profile_pending::due`).
pub async fn due(pool: &PgPool, now: OffsetDateTime, limit: i64) -> Result<Vec<Due>, sqlx::Error> {
    let rows: Vec<(Uuid, String, bool, Option<OffsetDateTime>)> = sqlx::query_as(
        "SELECT c.user_id, c.digest, c.legacy, c.logged_at FROM media_cleanup c \
           JOIN users u ON u.id = c.user_id AND u.status = 'active' \
          WHERE c.due_at <= $1 \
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
/// mark. No `.acl`: the root's owner-only default governs until a record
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

/// P7 for one attempt's writes, under the member lock: gather (b) and (c),
/// then `blob::verify` over one pod snapshot.
pub async fn verify_writes(
    state: &crate::AppState,
    user: &brolly_identity::db::User,
    writes: &[brolly_atproto::repo::PlannedWrite],
) -> Result<(), brolly_atproto::repo::RepoError> {
    use brolly_atproto::blob::{self, BlobRef, VerifyCtx};
    use brolly_atproto::profile as bsky;
    use brolly_atproto::repo::{PlannedWrite, RepoError};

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
        .map_err(|e| RepoError::Repo(format!("the blob index did not read: {e}")))?;
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let webid = brolly_identity::webid::webid(&user.username, &state.base_domain);
    let document = brolly_identity::webid::profile_document(&user.username, &state.base_domain);
    let pod = state
        .stores
        .pod(user.id)
        .map_err(|e| RepoError::Repo(e.to_string()))?;
    pod.read(|r| {
        let targets = bsky::media_targets(r, &webid, &document)?;
        let profile_refs: Vec<BlobRef> = [targets.avatar, targets.banner]
            .into_iter()
            .flatten()
            .filter_map(|t| bsky::media_ref(r, &t, &root).ok())
            .collect();
        Ok(blob::verify(
            r,
            &refs,
            &VerifyCtx {
                root: &root,
                profile_refs: &profile_refs,
                referenced: &referenced,
            },
        ))
    })
    .map_err(|e| RepoError::Repo(e.to_string()))?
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
    let pod_head = stores
        .pod(user)
        .and_then(|pod| pod.read(|r| brolly_atproto::head::read(r)))
        .map_err(|e| e.to_string())?;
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
