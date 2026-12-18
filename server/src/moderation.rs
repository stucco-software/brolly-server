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

// --- the hold: removing and restoring a post (spec M3–M5) ------------------------

use brolly_identity::webid;
use brolly_solid::hold;
use brolly_store::StoreError;
use brolly_store::resources::{Content, PodRead, PodWrite};
use oxigraph_model::{GraphName, GraphNameRef, NamedNode, Quad};
use serde_json::{Value, json};

/// The sentence a removal that failed answers (spec M11).
pub const REMOVAL_FAILED: &str = "removal failed; the post is still public; try again";
/// The sentence for an IRI the instance can't remove (spec M11).
pub const NOT_REMOVABLE: &str = "this isn't a post the instance can remove";

/// What a removal names (spec M4, step 1).
#[derive(Debug, Clone)]
pub enum Target {
    /// A Mastodon note at `/~/notes/<id>`.
    Note {
        user: User,
        note_id: String,
        /// The note's IRI.
        iri: String,
    },
    /// A Bluesky record at `/~/at/<collection>/<rkey>`.
    Record {
        user: User,
        collection: String,
        rkey: String,
        /// The record's pod IRI.
        iri: String,
    },
}

impl Target {
    pub fn user(&self) -> &User {
        match self {
            Target::Note { user, .. } | Target::Record { user, .. } => user,
        }
    }

    /// The pod IRI the post lives at: what `subject_iri` records.
    pub fn iri(&self) -> &str {
        match self {
            Target::Note { iri, .. } | Target::Record { iri, .. } => iri,
        }
    }

    /// Where the hold keeps it.
    pub fn held_iri(&self, state: &AppState) -> String {
        let root = crate::social::root_of(state, self.user());
        match self {
            Target::Note { note_id, .. } => format!("{root}{}notes/{note_id}", hold::HELD),
            Target::Record {
                collection, rkey, ..
            } => format!("{root}{}at/{collection}/{rkey}", hold::HELD),
        }
    }
}

/// Classify an IRI a moderator named (spec M4, step 1): a note or a record
/// IRI in a member's pod, or an `at://` URI resolved to its member by DID.
/// Anything else is refused.
pub async fn classify(state: &AppState, iri: &str) -> Result<Target, ActionError> {
    let refused = || ActionError::refused(NOT_REMOVABLE);
    let iri = iri.trim();
    if let Some(rest) = iri.strip_prefix("at://") {
        let mut parts = rest.splitn(3, '/');
        let (Some(did), Some(collection), Some(rkey)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(refused());
        };
        let id: Option<Uuid> = sqlx::query_scalar("SELECT id FROM users WHERE did_plc = $1")
            .bind(did)
            .fetch_optional(&state.pool)
            .await?;
        let Some(user) = (match id {
            Some(id) => brolly_identity::db::find_by_id(&state.pool, id)
                .await
                .map_err(|_| ActionError::Failed("Something went wrong. Try again.".into()))?,
            None => None,
        }) else {
            return Err(refused());
        };
        return record_target(state, user, collection, rkey).ok_or_else(refused);
    }
    let Ok(url) = url::Url::parse(iri) else {
        return Err(refused());
    };
    if url.scheme() != "https" || url.query().is_some() || url.fragment().is_some() {
        return Err(refused());
    }
    let Some(username) = url
        .host_str()
        .and_then(|host| brolly_identity::extract::subdomain_user(host, &state.base_domain))
    else {
        return Err(refused());
    };
    let Some(user) = brolly_identity::db::find_by_username(&state.pool, &username)
        .await
        .map_err(|_| ActionError::Failed("Something went wrong. Try again.".into()))?
    else {
        return Err(refused());
    };
    let path = url.path();
    if let Some(note_id) = path.strip_prefix("/~/notes/")
        && brolly_mastodon::status_id::is_note_id(note_id)
    {
        let iri = brolly_mastodon::status_id::note_iri(note_id, &user.username, &state.base_domain);
        return Ok(Target::Note {
            user,
            note_id: note_id.to_string(),
            iri,
        });
    }
    if let Some(rest) = path.strip_prefix("/~/at/")
        && let Some((collection, rkey)) = rest.split_once('/')
    {
        return record_target(state, user, collection, rkey).ok_or_else(refused);
    }
    Err(refused())
}

fn record_target(state: &AppState, user: User, collection: &str, rkey: &str) -> Option<Target> {
    let root = crate::social::root_of(state, &user);
    let iri = brolly_atproto::ingest::resource_iri(&root, collection, rkey);
    if brolly_atproto::layout::classify(&root, &iri) != brolly_store::reserved::Class::Reserved {
        return None;
    }
    Some(Target::Record {
        user,
        collection: collection.to_string(),
        rkey: rkey.to_string(),
        iri,
    })
}

/// What a removal did.
#[derive(Debug, Clone)]
pub struct Removed {
    pub action_id: Uuid,
    pub target: Target,
}

/// Remove a post (spec M4) in a task of its own, awaited: closing the
/// moderator's tab can't cancel it halfway.
pub async fn remove_post(
    state: &AppState,
    moderator: &User,
    expected: Option<&User>,
    iri: &str,
    why: &str,
    report_id: Option<Uuid>,
) -> Result<Removed, ActionError> {
    let (state, moderator) = (state.clone(), moderator.clone());
    let (expected, iri, why) = (expected.cloned(), iri.to_string(), why.to_string());
    tokio::spawn(async move {
        remove_post_now(&state, &moderator, expected.as_ref(), &iri, &why, report_id).await
    })
    .await
    .unwrap_or_else(|e| {
        tracing::error!(error = %e, "a removal's task did not finish");
        Err(ActionError::Failed(REMOVAL_FAILED.into()))
    })
}

async fn remove_post_now(
    state: &AppState,
    moderator: &User,
    expected: Option<&User>,
    iri: &str,
    why: &str,
    report_id: Option<Uuid>,
) -> Result<Removed, ActionError> {
    let why = reason(why)?;
    // 1. Classify, and refuse what is already gone.
    let target = classify(state, iri).await?;
    if expected.is_some_and(|member| member.id != target.user().id) {
        return Err(ActionError::refused(NOT_REMOVABLE));
    }
    if !exists(state, &target)? {
        return Err(
            match db::done_removal_of(&state.pool, target.iri()).await? {
                Some(_) => ActionError::refused("already removed"),
                None => ActionError::refused("deleted by the author"),
            },
        );
    }
    // 2. The pending row, before anything in the pod changes (D14).
    let held_iri = target.held_iri(state);
    let mut new = NewAction::by(moderator, ActionKind::RemovePost, Some(target.user()), &why);
    new.subject_iri = Some(target.iri().to_string());
    new.held_iri = Some(held_iri.clone());
    new.report_id = report_id;
    new.outcome = Outcome::Pending;
    let action_id = {
        let mut conn = state.pool.acquire().await?;
        db::insert_action(&mut conn, &new).await?
    };
    match remove_steps(state, &target, action_id).await {
        Ok(()) => {
            db::set_outcome(&state.pool, action_id, Outcome::Done, None).await?;
            announce_warning(state, action_id).await;
            tracing::info!(moderator = %moderator.username, member = %target.user().username, iri = target.iri(), action = %action_id, "post removed into the hold");
            Ok(Removed { action_id, target })
        }
        Err(detail) => {
            tracing::error!(action = %action_id, iri = target.iri(), error = %detail, "a removal failed; the held copy stays");
            if let Err(e) =
                db::set_outcome(&state.pool, action_id, Outcome::Failed, Some(&detail)).await
            {
                tracing::error!(error = %e, action = %action_id, "recording a failed removal failed; it shows as interrupted");
            }
            Err(ActionError::Failed(REMOVAL_FAILED.into()))
        }
    }
}

/// Is the post still at its original place?
fn exists(state: &AppState, target: &Target) -> Result<bool, ActionError> {
    let pod = state
        .stores
        .pod(target.user().id)
        .map_err(|e| ActionError::Failed(e.to_string()))?;
    let read = pod.read_store();
    Ok(match target {
        Target::Note { iri, .. } => brolly_store::collection::read_record(&read, iri).is_some(),
        Target::Record { iri, .. } => brolly_atproto::ingest::read(&read, iri).is_some(),
    })
}

/// Steps 3 and 4: the hold under the member's lock, released, then the
/// ordinary delete. An `Err` is the detail the row's `error` keeps.
///
/// The lock is released between the hold and a record's delete, so a
/// write can land in that gap. The delete therefore names the held
/// record's CID (`swapRecord`): when it no longer holds, the hold is
/// redone from the record as it is now and the delete tried again, up to
/// `WRITE_ATTEMPTS` times in all (4c-b, Task 1.0). The version deleted is
/// always the version held.
async fn remove_steps(state: &AppState, target: &Target, action_id: Uuid) -> Result<(), String> {
    let user = target.user().clone();
    let mut last = String::new();
    for _ in 0..crate::xrpc::WRITE_ATTEMPTS {
        let held = hold(state, &user, target, action_id).await?;
        #[cfg(feature = "test-hooks")]
        if let Some(detail) = seam::fail_delete(user.id) {
            return Err(detail);
        }
        #[cfg(feature = "test-hooks")]
        seam::run_between(user.id).await;
        // 4. The ordinary delete, as the author.
        match target {
            Target::Note { iri, .. } => return delete_note_everywhere(state, &user, iri).await,
            Target::Record {
                collection, rkey, ..
            } => match delete_record(state, &user, collection, rkey, &held).await {
                Ok(()) => return Ok(()),
                Err(DeleteFailed::Moved(detail)) => {
                    tracing::info!(member = %user.username, %collection, %rkey, "the record changed between its hold and its delete; holding it again");
                    last = detail;
                }
                Err(DeleteFailed::Other(detail)) => return Err(detail),
            },
        }
    }
    Err(format!(
        "the record kept changing between its hold and its delete: {last}"
    ))
}

/// Step 3: the hold, under the member's lock for this one write. The lock
/// is released when the write ends: both delete paths take it themselves,
/// and it isn't reentrant.
async fn hold(
    state: &AppState,
    user: &User,
    target: &Target,
    action_id: Uuid,
) -> Result<Held, String> {
    let plan = HoldPlan::new(state, user, action_id);
    let serial = state.member_locks.lock(user.id).await;
    let pod = state.stores.pod(user.id).map_err(|e| e.to_string())?;
    let target = target.clone();
    crate::member_locks::finish_holding(serial, async move {
        tokio::task::spawn_blocking(move || pod.write(|w| plan.write_hold(w, &target)))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Why a record's delete commit did not land.
enum DeleteFailed {
    /// The record is no longer the held version (`InvalidSwap`).
    Moved(String),
    Other(String),
}

/// Step 4 for a note: the author's own delete, then, for a note no carrier
/// names (a Solid client's PUT), one pod write that removes it, and the
/// instance processor on a synthesized `Delete` for its pointers.
async fn delete_note_everywhere(state: &AppState, user: &User, iri: &str) -> Result<(), String> {
    match crate::mastodon_api::delete_note(state, user, iri).await {
        Ok(_) | Err(crate::mastodon_api::DeleteNoteError::NotFound) => {}
        Err(e) => return Err(format!("the author's delete failed: {e:?}")),
    }
    let pod = state.stores.pod(user.id).map_err(|e| e.to_string())?;
    if brolly_store::collection::read_record(&pod.read_store(), iri).is_none() {
        return Ok(());
    }
    // No carrier: the Delete removed nothing in the pod.
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let actor = webid::actor(&user.username, &state.base_domain);
    {
        let serial = state.member_locks.lock(user.id).await;
        let (pod, iri) = (pod.clone(), iri.to_string());
        crate::member_locks::finish_holding(serial, async move {
            tokio::task::spawn_blocking(move || {
                pod.write(|w| {
                    w.remove(&iri)?;
                    Ok(())
                })
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())??;
    }
    let delete = json!({
        "type": "Delete",
        "id": format!("{base}/~/activities/{}", Uuid::new_v4()),
        "actor": actor,
        "object": iri,
    });
    let social = brolly_activitypub::processor::Social {
        replies: state.mastodon_tier_1,
        tags: state.mastodon_tier_1,
        votes: state.mastodon_tier_2,
    };
    if let Err(e) = brolly_activitypub::processor::process_instance_with(
        state.stores.instance(),
        &delete,
        social,
    ) {
        tracing::warn!(error = %e, iri, "dropping a carrierless note's pointers failed");
    }
    if brolly_store::collection::read_record(&pod.read_store(), iri).is_some() {
        return Err("the note is still there after its direct removal".into());
    }
    Ok(())
}

/// Step 4 for a record: a delete commit through the write path the switch
/// names (`xrpc::commit_write`), then, with media on and an exact index,
/// the originals of blobs no other record names.
async fn delete_record(
    state: &AppState,
    user: &User,
    collection: &str,
    rkey: &str,
    held: &Held,
) -> Result<(), DeleteFailed> {
    let swap = match &held.record_cid {
        Some(cid) => brolly_atproto::repo::RecordSwap::MustBe(cid.parse().map_err(|e| {
            DeleteFailed::Other(format!("the held record's CID did not parse: {e}"))
        })?),
        None => brolly_atproto::repo::RecordSwap::Any,
    };
    let write = brolly_atproto::repo::PlannedWrite::delete_swap(collection, rkey, swap)
        .map_err(|e| DeleteFailed::Other(format!("the delete did not plan: {e}")))?;
    if let Err(response) =
        crate::xrpc::commit_write(state, user, vec![write], crate::xrpc::HeadSwap::Plain, 0).await
    {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .map(|b| String::from_utf8_lossy(&b).to_string())
            .unwrap_or_default();
        let detail = format!("the delete commit failed: {status} {body}");
        let swap_failed = serde_json::from_str::<Value>(&body)
            .is_ok_and(|v| v["error"] == "InvalidSwap");
        return Err(if swap_failed {
            DeleteFailed::Moved(detail)
        } else {
            DeleteFailed::Other(detail)
        });
    }
    let cids = &held.blob_cids;
    if !state.media_sync || cids.is_empty() {
        return Ok(());
    }
    match crate::media::index_exact(&state.pool, &state.stores, user.id).await {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(e) => {
            tracing::warn!(error = %e, user = %user.id, "the blob index did not read; the blob originals stay");
            return Ok(());
        }
    }
    let referenced = match brolly_atproto::blob_index::referenced_any(&state.pool, user.id, cids)
        .await
    {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(error = %e, user = %user.id, "the blob index did not read; the blob originals stay");
            return Ok(());
        }
    };
    let digests: Vec<String> = cids
        .iter()
        .filter(|cid| !referenced.contains(*cid))
        .filter_map(|cid| brolly_atproto::blob::digest_of(cid))
        .collect();
    if digests.is_empty() {
        return Ok(());
    }
    let root = crate::social::root_of(state, user);
    let serial = state.member_locks.lock(user.id).await;
    let pod = state
        .stores
        .pod(user.id)
        .map_err(|e| DeleteFailed::Other(e.to_string()))?;
    let removed = crate::member_locks::finish_holding(serial, async move {
        tokio::task::spawn_blocking(move || {
            pod.write(|w| {
                for digest in &digests {
                    for iri in w.resources_with_digest(digest)? {
                        if brolly_store::media::in_media(&root, &iri) {
                            w.remove(&iri)?;
                        }
                    }
                }
                Ok(())
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    })
    .await;
    if let Err(e) = removed.map_err(|e| e.to_string()).and_then(|r| r) {
        // The record left the repo; its blob originals outliving it is
        // today's author-delete behaviour, logged.
        tracing::warn!(error = %e, user = %user.id, "removing a removed record's blob originals failed");
    }
    Ok(())
}

/// What one hold write needs: where, as whom, for which action, when.
struct HoldPlan {
    owner: Uuid,
    root: String,
    webid: String,
    outbox: String,
    action: String,
    now: String,
}

/// What a hold write found.
struct Held {
    /// The removed record's blob CIDs.
    blob_cids: Vec<String>,
    /// The held record's own CID, which its delete names (`swapRecord`).
    /// `None` for a note.
    record_cid: Option<String>,
}

impl HoldPlan {
    fn new(state: &AppState, user: &User, action_id: Uuid) -> Self {
        HoldPlan {
            owner: user.id,
            root: crate::social::root_of(state, user),
            webid: webid::webid(&user.username, &state.base_domain),
            outbox: webid::outbox(&user.username, &state.base_domain),
            action: action_id.to_string(),
            now: crate::social::now_stamp(),
        }
    }

    fn held(&self, rest: &str) -> String {
        format!("{}{}{rest}", self.root, hold::HELD)
    }

    /// The marks every held resource carries, plus `extra`.
    fn marks(&self, from: &str, extra: &[(&str, &str)]) -> Vec<(String, String)> {
        let mut marks = vec![
            (hold::HELD_AT.to_string(), self.now.clone()),
            (hold::HELD_BY.to_string(), self.action.clone()),
            (hold::HELD_FROM.to_string(), from.to_string()),
        ];
        marks.extend(extra.iter().map(|(p, v)| (p.to_string(), v.to_string())));
        marks
    }

    /// Make each folder of the hold the first time, owner-only and marked
    /// `heldFor "container"` (spec M3). A folder already there, the
    /// member's own, is left exactly as it is.
    fn ensure(&self, w: &mut PodWrite<'_>, folders: &[&str]) -> Result<(), StoreError> {
        let mut path = self.root.clone();
        let mut chain: Vec<String> = Vec::new();
        for segment in hold::MODERATION
            .split('/')
            .chain(["held"])
            .filter(|s| !s.is_empty())
        {
            path.push_str(segment);
            path.push('/');
            chain.push(path.clone());
        }
        for folder in folders {
            let mut sub = chain.last().cloned().unwrap_or_default();
            for segment in folder.split('/').filter(|s| !s.is_empty()) {
                sub.push_str(segment);
                sub.push('/');
                if !chain.contains(&sub) {
                    chain.push(sub.clone());
                }
            }
        }
        for container in chain {
            if w.meta(&container)?.is_none() {
                w.put(&container, Content::Container(&[]))?;
                w.put(
                    &format!("{container}.acl"),
                    Content::Auxiliary(&hold::owner_only_acl(&container, &self.webid)),
                )?;
                w.put(
                    &format!("{container}.meta"),
                    Content::Auxiliary(&hold::mark(&container, hold::FOR_CONTAINER, &[])),
                )?;
            }
        }
        Ok(())
    }

    /// The hold write (spec M4, step 3): the post, what carried it, and its
    /// media, copied, never moved. A held copy already at the place with the
    /// same content (a retry) is kept, and re-marked for this action.
    fn write_hold(&self, w: &mut PodWrite<'_>, target: &Target) -> Result<Held, StoreError> {
        match target {
            Target::Note { note_id, iri, .. } => {
                let note = brolly_store::collection::read_record(&*w, iri)
                    .ok_or_else(|| StoreError::Invalid("the note is gone".into()))?;
                self.ensure(w, &["notes/", "activities/", "media/"])?;
                let held_note = self.held(&format!("notes/{note_id}"));
                self.copy(w, iri, &held_note, &self.marks(iri, &[]))?;
                // The carrier: the outbox's Create that brought this note in,
                // found as the Delete will find it.
                for carrier in carriers(&*w, &self.outbox, iri) {
                    let received =
                        brolly_store::collection::received_at(&*w, &self.outbox, &carrier)
                            .unwrap_or_default();
                    let name = carrier.rsplit('/').next().unwrap_or_default().to_string();
                    let held_carrier = self.held(&format!("activities/{name}"));
                    self.copy(
                        w,
                        &carrier,
                        &held_carrier,
                        &self.marks(&carrier, &[(hold::HELD_RECEIVED, &received)]),
                    )?;
                }
                let ground = format!("{}media/", self.root);
                let mut media: Vec<String> = note["attachment"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|a| a["url"].as_str())
                    .map(str::to_string)
                    .collect();
                // Mastodon Tier 2 (spec T3): the edit history is held with
                // the note, and the media only its earlier versions name.
                if let Some(status) = brolly_mastodon::status_id::encode(note_id, self.owner) {
                    let edits = format!("{}edits/{status}", self.root);
                    if w.meta(&edits)?.is_some() {
                        self.ensure(w, &["edits/"])?;
                        let held_edits = self.held(&format!("edits/{status}"));
                        self.copy(w, &edits, &held_edits, &self.marks(&edits, &[]))?;
                        let quads: Vec<Quad> = graph_as(&*w, &edits, &edits);
                        for version in brolly_mastodon::edits::read_history(quads.into_iter(), &edits) {
                            media.extend(version.attachments);
                        }
                    }
                }
                media.sort();
                media.dedup();
                for url in media
                    .iter()
                    .filter(|u| brolly_store::media::in_media(&self.root, u))
                {
                    let name = url.strip_prefix(&ground).unwrap_or_default();
                    self.copy_media(w, url, &self.held(&format!("media/{name}")))?;
                }
                Ok(Held {
                    blob_cids: Vec::new(),
                    record_cid: None,
                })
            }
            Target::Record {
                collection,
                rkey,
                iri,
                ..
            } => {
                let record = brolly_atproto::ingest::read(&*w, iri)
                    .ok_or_else(|| StoreError::Invalid("the record is gone".into()))?;
                let record_cid = brolly_atproto::repo::record_cid(&record)
                    .map_err(|e| StoreError::Invalid(format!("the record has no CID: {e}")))?
                    .to_string();
                self.ensure(w, &[&format!("at/{collection}/"), "media/"])?;
                let held_record = self.held(&format!("at/{collection}/{rkey}"));
                let quads = brolly_atproto::ingest::record_quads(&record, &held_record)
                    .map_err(|e| StoreError::Invalid(e.to_string()))?;
                self.place(w, &held_record, &quads, &self.marks(iri, &[]))?;
                copy_acl(w, iri, &held_record)?;
                let mut cids = Vec::new();
                for blob in brolly_atproto::blob::refs(&record) {
                    cids.push(blob.cid.clone());
                    let ground = format!("{}media/", self.root);
                    for original in w.resources_with_digest(&blob.digest)? {
                        if !brolly_store::media::in_media(&self.root, &original) {
                            continue;
                        }
                        let name = original.strip_prefix(&ground).unwrap_or_default();
                        self.copy_media(w, &original, &self.held(&format!("media/{name}")))?;
                    }
                }
                cids.sort();
                cids.dedup();
                Ok(Held {
                    blob_cids: cids,
                    record_cid: Some(record_cid),
                })
            }
        }
    }

    /// Copy an RDF resource and its `.acl` to `to`, marked. A copy with the
    /// same content already there is kept.
    fn copy(
        &self,
        w: &mut PodWrite<'_>,
        from: &str,
        to: &str,
        marks: &[(String, String)],
    ) -> Result<(), StoreError> {
        let quads = graph_as(&*w, from, to);
        self.place(w, to, &quads, marks)?;
        copy_acl(w, from, to)
    }

    /// Put `quads` at `to` unless the same content is there, then mark it.
    /// A different held copy in the way is refused: a held copy is never
    /// overwritten.
    fn place(
        &self,
        w: &mut PodWrite<'_>,
        to: &str,
        quads: &[Quad],
        marks: &[(String, String)],
    ) -> Result<(), StoreError> {
        if w.meta(to)?.is_some() {
            // This action's own copy, from an attempt whose delete found the
            // record changed (Task 1.0), is replaced by the record as it is
            // now. Any other held copy is never overwritten.
            let ours = hold::literal(&*w, to, hold::HELD_BY).as_deref() == Some(&self.action);
            if ours {
                if !same_quads(&graph_as(&*w, to, to), quads) {
                    w.put(to, Content::Rdf(quads))?;
                }
            } else if !same_quads(&graph_as(&*w, to, to), quads) {
                return Err(StoreError::Invalid(format!(
                    "a different held copy is already at {to}"
                )));
            }
        } else {
            w.put(to, Content::Rdf(quads))?;
        }
        self.mark(w, to, marks)
    }

    fn mark(
        &self,
        w: &mut PodWrite<'_>,
        to: &str,
        marks: &[(String, String)],
    ) -> Result<(), StoreError> {
        let extra: Vec<(&str, &str)> = marks
            .iter()
            .map(|(p, v)| (p.as_str(), v.as_str()))
            .collect();
        w.put(
            &format!("{to}.meta"),
            Content::Auxiliary(&hold::mark(to, hold::FOR_REMOVE_POST, &extra)),
        )?;
        Ok(())
    }

    /// Copy a binary in `/~/media/`, its `.acl`, and its description with
    /// the upload mark under held predicates (spec M3).
    fn copy_media(&self, w: &mut PodWrite<'_>, from: &str, to: &str) -> Result<(), StoreError> {
        let Some(blob) = w.meta(from)?.and_then(|m| m.blob) else {
            return Ok(());
        };
        match w.meta(to)?.and_then(|m| m.blob) {
            Some(existing) if existing.digest == blob.digest => {}
            Some(_) => {
                return Err(StoreError::Invalid(format!(
                    "a different held copy is already at {to}"
                )));
            }
            None => {
                w.put(to, Content::Binary(blob))?;
            }
        }
        copy_acl(w, from, to)?;
        let mut extra: Vec<(String, String)> = Vec::new();
        if let Some(alt) = brolly_store::media::alt(&*w, from) {
            extra.push((brolly_domain::vocab::BROLLY_ALT_TEXT.to_string(), alt));
        }
        if let Some(via) = hold::literal(&*w, from, brolly_domain::vocab::BROLLY_UPLOADED_VIA) {
            extra.push((hold::HELD_UPLOADED_VIA.to_string(), via));
        }
        if let Some(at) = hold::literal(&*w, from, brolly_domain::vocab::BROLLY_UPLOADED_AT) {
            extra.push((hold::HELD_UPLOADED_AT.to_string(), at));
        }
        let extra_refs: Vec<(&str, &str)> = extra
            .iter()
            .map(|(p, v)| (p.as_str(), v.as_str()))
            .collect();
        let marks = self.marks(from, &extra_refs);
        self.mark(w, to, &marks)
    }
}

/// The quads of `from`'s graph, renamed into `to`'s. Subjects and objects
/// are kept, so a held copy decodes as the original did and puts back
/// byte for byte.
fn graph_as(r: &impl PodRead, from: &str, to: &str) -> Vec<Quad> {
    let graph = GraphName::NamedNode(NamedNode::new_unchecked(to));
    r.quads_for_pattern(
        None,
        None,
        None,
        Some(GraphNameRef::NamedNode(
            NamedNode::new_unchecked(from).as_ref(),
        )),
    )
    .filter_map(Result::ok)
    .map(|q| Quad::new(q.subject, q.predicate, q.object, graph.clone()))
    .collect()
}

fn same_quads(a: &[Quad], b: &[Quad]) -> bool {
    let mut a: Vec<String> = a.iter().map(ToString::to_string).collect();
    let mut b: Vec<String> = b.iter().map(ToString::to_string).collect();
    a.sort();
    b.sort();
    a == b
}

/// Copy `from`'s `.acl`, if it has one, to `to`'s. Its grants still name
/// the original, so a held copy grants nothing by it and a restore puts it
/// back exactly.
fn copy_acl(w: &mut PodWrite<'_>, from: &str, to: &str) -> Result<(), StoreError> {
    let (from_acl, to_acl) = (format!("{from}.acl"), format!("{to}.acl"));
    if w.meta(&from_acl)?.is_none() {
        return Ok(());
    }
    let quads = graph_as(&*w, &from_acl, &to_acl);
    w.put(&to_acl, Content::Auxiliary(&quads))?;
    Ok(())
}

/// The outbox's `Create`s that carried `note` in as their embedded object,
/// as `processor::carriers` finds them for a `Delete`.
fn carriers(r: &impl PodRead, outbox: &str, note: &str) -> Vec<String> {
    brolly_store::collection::members(r, outbox)
        .into_iter()
        .filter(|member| {
            brolly_store::collection::read_record(r, member).is_some_and(|stored| {
                // An edit's `Update` carries the note too (Tier 2, spec T3):
                // held and restored as the `Create` is.
                matches!(stored["type"].as_str(), Some("Create" | "Update"))
                    && stored["object"].is_object()
                    && stored["object"]["id"].as_str() == Some(note)
            })
        })
        .collect()
}

/// Test hooks for the removal's failure path.
#[cfg(feature = "test-hooks")]
pub mod seam {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use uuid::Uuid;

    static FAIL: Mutex<Option<HashMap<Uuid, String>>> = Mutex::new(None);

    /// Make `member`'s next removals fail at the delete step with `detail`,
    /// until [`allow_delete`].
    pub fn refuse_delete(member: Uuid, detail: &str) {
        let mut fail = FAIL.lock().unwrap_or_else(|e| e.into_inner());
        fail.get_or_insert_with(HashMap::new)
            .insert(member, detail.to_string());
    }

    pub fn allow_delete(member: Uuid) {
        let mut fail = FAIL.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(map) = fail.as_mut() {
            map.remove(&member);
        }
    }

    pub(crate) fn fail_delete(member: Uuid) -> Option<String> {
        let fail = FAIL.lock().unwrap_or_else(|e| e.into_inner());
        fail.as_ref().and_then(|map| map.get(&member).cloned())
    }

    type Hook = Box<
        dyn FnMut() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send,
    >;

    static BETWEEN: Mutex<Option<HashMap<Uuid, (usize, Hook)>>> = Mutex::new(None);

    /// Run `hook` in each of `member`'s next `times` removals, between the
    /// hold and the delete, with the member lock released: a write that
    /// lands in that gap (4c-b, Task 1.0).
    pub fn between_hold_and_delete<F, Fut>(member: Uuid, times: usize, mut hook: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        if times == 0 {
            return;
        }
        let hook: Hook = Box::new(move || Box::pin(hook()));
        BETWEEN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .insert(member, (times, hook));
    }

    pub(crate) async fn run_between(member: Uuid) {
        let taken = BETWEEN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .and_then(|map| map.remove(&member));
        let Some((times, mut hook)) = taken else {
            return;
        };
        hook().await;
        if times > 1 {
            BETWEEN
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_or_insert_with(HashMap::new)
                .insert(member, (times - 1, hook));
        }
    }
}

// --- restore (spec M5) -----------------------------------------------------------------

/// Restore's refusals and failures, worded for the console (spec M11).
pub const CANT_RESTORE: &str = "this can't be restored";
pub const HELD_GONE: &str = "the member deleted the held copy; nothing to restore";
pub const OCCUPIED: &str = "the author has a post there now; nothing was restored";
pub const OVER_QUOTA: &str = "the member's pod is over quota; nothing was restored";
pub const RESTORE_FAILED: &str = "restore failed; try again";

/// What a restore did.
#[derive(Debug, Clone)]
pub struct Restored {
    pub action_id: Uuid,
}

/// Why a restore's steps stopped.
enum RestoreStop {
    Occupied,
    OverQuota,
    Failed(String),
}

impl RestoreStop {
    fn detail(&self) -> String {
        match self {
            RestoreStop::Occupied => OCCUPIED.into(),
            RestoreStop::OverQuota => OVER_QUOTA.into(),
            RestoreStop::Failed(detail) => detail.clone(),
        }
    }
}

/// What a removal can be restored from, checked before anything is
/// written (spec M5's refusals).
pub struct Restorable {
    pub removal: db::ActionRow,
    pub user: User,
    pub target: Target,
    pub held_iri: String,
}

/// Check a removal can be restored: a `done` `remove_post` with no live
/// reversal, whose member is still here and whose held copy is there and
/// still names this action.
pub async fn restorable(state: &AppState, action_id: Uuid) -> Result<Restorable, ActionError> {
    let Some(removal) = db::action(&state.pool, action_id).await? else {
        return Err(ActionError::NotFound);
    };
    if removal.action != ActionKind::RemovePost.as_str() || removal.outcome != "done" {
        return Err(ActionError::refused(CANT_RESTORE));
    }
    if db::has_live_reversal(&state.pool, action_id).await? {
        return Err(ActionError::refused(CANT_RESTORE));
    }
    let (Some(target_id), Some(subject), Some(held_iri)) = (
        removal.target_id,
        removal.subject_iri.clone(),
        removal.held_iri.clone(),
    ) else {
        return Err(ActionError::refused(CANT_RESTORE));
    };
    let Some(user) = brolly_identity::db::find_by_id(&state.pool, target_id)
        .await
        .map_err(|_| ActionError::Failed(RESTORE_FAILED.into()))?
    else {
        return Err(ActionError::refused(CANT_RESTORE));
    };
    let target = classify(state, &subject).await?;
    if target.user().id != user.id {
        return Err(ActionError::refused(CANT_RESTORE));
    }
    let pod = state
        .stores
        .pod(user.id)
        .map_err(|e| ActionError::Failed(e.to_string()))?;
    let read = pod.read_store();
    if read
        .meta(&held_iri)
        .map_err(|e| ActionError::Failed(e.to_string()))?
        .is_none()
    {
        return Err(ActionError::refused(HELD_GONE));
    }
    if hold::literal(&read, &held_iri, hold::HELD_BY).as_deref() != Some(&action_id.to_string()) {
        return Err(ActionError::refused(CANT_RESTORE));
    }
    Ok(Restorable {
        removal,
        user,
        target,
        held_iri,
    })
}

/// The held content a restore would put back, as JSON, for the
/// confirmation page.
pub fn held_content(state: &AppState, restorable: &Restorable) -> Option<Value> {
    let pod = state.stores.pod(restorable.user.id).ok()?;
    let read = pod.read_store();
    match &restorable.target {
        Target::Note { iri, .. } => read_as(&read, &restorable.held_iri, iri),
        Target::Record { .. } => brolly_atproto::ingest::read(&read, &restorable.held_iri),
    }
}

/// A held RDF copy decoded as the original it was copied from.
fn read_as(r: &impl PodRead, held: &str, original: &str) -> Option<Value> {
    let quads: Vec<Quad> = graph_as(r, held, held);
    if quads.is_empty() {
        return None;
    }
    brolly_domain::faithful::decode(&quads, &NamedNode::new_unchecked(original)).ok()
}

/// Restore a removed post (spec M5), in a task of its own, awaited.
pub async fn restore_post(
    state: &AppState,
    moderator: &User,
    action_id: Uuid,
    why: &str,
) -> Result<Restored, ActionError> {
    let (state, moderator, why) = (state.clone(), moderator.clone(), why.to_string());
    tokio::spawn(async move { restore_post_now(&state, &moderator, action_id, &why).await })
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "a restore's task did not finish");
            Err(ActionError::Failed(RESTORE_FAILED.into()))
        })
}

async fn restore_post_now(
    state: &AppState,
    moderator: &User,
    action_id: Uuid,
    why: &str,
) -> Result<Restored, ActionError> {
    let why = reason(why)?;
    let restorable = restorable(state, action_id).await?;
    if exists(state, &restorable.target)? {
        return Err(ActionError::refused(OCCUPIED));
    }
    let mut new = NewAction::by(
        moderator,
        ActionKind::RestorePost,
        Some(&restorable.user),
        &why,
    );
    new.subject_iri = Some(restorable.target.iri().to_string());
    new.held_iri = Some(restorable.held_iri.clone());
    new.reverses = Some(action_id);
    new.outcome = Outcome::Pending;
    let restore_id = {
        let mut conn = state.pool.acquire().await?;
        match db::insert_action(&mut conn, &new).await {
            Ok(id) => id,
            // The one-reversal index: someone restored it first.
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
                return Err(ActionError::refused(CANT_RESTORE));
            }
            Err(e) => return Err(e.into()),
        }
    };
    let finished = if crate::pod::within_quota(state, &restorable.user, 0).await {
        restore_steps(state, &restorable, action_id).await
    } else {
        Err(RestoreStop::OverQuota)
    };
    match finished {
        Ok(()) => {
            db::set_outcome(&state.pool, restore_id, Outcome::Done, None).await?;
            announce_warning(state, restore_id).await;
            tracing::info!(moderator = %moderator.username, member = %restorable.user.username, iri = restorable.target.iri(), action = %restore_id, "removed post restored");
            Ok(Restored {
                action_id: restore_id,
            })
        }
        Err(stop) => {
            let detail = stop.detail();
            tracing::warn!(action = %restore_id, error = %detail, "a restore did not complete; the held copy stays");
            if let Err(e) =
                db::set_outcome(&state.pool, restore_id, Outcome::Failed, Some(&detail)).await
            {
                tracing::error!(error = %e, action = %restore_id, "recording a failed restore failed");
            }
            Err(match stop {
                RestoreStop::Occupied => ActionError::refused(OCCUPIED),
                RestoreStop::OverQuota => ActionError::refused(OVER_QUOTA),
                RestoreStop::Failed(_) => ActionError::Failed(RESTORE_FAILED.into()),
            })
        }
    }
}

/// Every held resource `action` wrote: (held IRI, original IRI).
fn held_by(r: &impl PodRead, root: &str, action: &str) -> Vec<(String, String)> {
    let held_prefix = format!("{root}{}", hold::HELD);
    let mut found: Vec<(String, String)> = r
        .quads_for_pattern(
            None,
            Some(NamedNode::new_unchecked(hold::HELD_BY).as_ref()),
            Some(
                oxigraph_model::Literal::new_simple_literal(action)
                    .as_ref()
                    .into(),
            ),
            None,
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.subject {
            oxigraph_model::NamedOrBlankNode::NamedNode(n) => Some(n.into_string()),
            _ => None,
        })
        .filter(|held| held.starts_with(&held_prefix))
        .filter_map(|held| {
            let from = hold::literal(r, &held, hold::HELD_FROM)?;
            Some((held, from))
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

async fn restore_steps(
    state: &AppState,
    restorable: &Restorable,
    removal: Uuid,
) -> Result<(), RestoreStop> {
    let user = restorable.user.clone();
    let root = crate::social::root_of(state, &user);
    let pod = state
        .stores
        .pod(user.id)
        .map_err(|e| RestoreStop::Failed(e.to_string()))?;
    let action = removal.to_string();
    match &restorable.target {
        Target::Note { iri, .. } => {
            let outbox = webid::outbox(&user.username, &state.base_domain);
            let actor = webid::actor(&user.username, &state.base_domain);
            let (iri, root_c, action_c) = (iri.clone(), root.clone(), action.clone());
            let serial = state.member_locks.lock(user.id).await;
            let create = crate::member_locks::finish_holding(serial, async move {
                tokio::task::spawn_blocking(move || {
                    pod.write(|w| put_note_back(w, &root_c, &outbox, &actor, &iri, &action_c))
                })
                .await
            })
            .await
            .map_err(|e| RestoreStop::Failed(e.to_string()))?
            .map_err(|e| RestoreStop::Failed(e.to_string()))?
            .map_err(|e| match e {
                StoreError::Invalid(why) if why == OCCUPIED => RestoreStop::Occupied,
                e => RestoreStop::Failed(e.to_string()),
            })?;
            // The index and reply pointers, as the Create made them.
            let social = brolly_activitypub::processor::Social {
                replies: state.mastodon_tier_1,
                tags: state.mastodon_tier_1,
                votes: state.mastodon_tier_2,
            };
            if let Err(e) = brolly_activitypub::processor::process_instance_with(
                state.stores.instance(),
                &create,
                social,
            ) {
                tracing::warn!(error = %e, "re-indexing a restored note failed");
            }
            Ok(())
        }
        Target::Record {
            collection, rkey, ..
        } => {
            // 1. Blobs back, re-marked, under the lock; released.
            let held_record = restorable.held_iri.clone();
            let record = brolly_atproto::ingest::read(&pod.read_store(), &held_record)
                .ok_or_else(|| RestoreStop::Failed("the held record doesn't read".into()))?;
            {
                let (pod, root, action) = (pod.clone(), root.clone(), action.clone());
                let serial = state.member_locks.lock(user.id).await;
                crate::member_locks::finish_holding(serial, async move {
                    tokio::task::spawn_blocking(move || {
                        pod.write(|w| {
                            for (held, from) in held_by(&*w, &root, &action) {
                                if held.starts_with(&format!("{root}{}media/", hold::HELD)) {
                                    media_back(w, &held, &from)?;
                                }
                            }
                            Ok(())
                        })
                    })
                    .await
                })
                .await
                .map_err(|e| RestoreStop::Failed(e.to_string()))?
                .map_err(|e| RestoreStop::Failed(e.to_string()))?
                .map_err(|e| RestoreStop::Failed(e.to_string()))?;
            }
            // 2. The create commit, on whichever write path the switch names.
            let write = brolly_atproto::repo::PlannedWrite::create(
                collection,
                Some(rkey),
                &record,
                brolly_atproto::record::Validate::Optimistic,
            )
            .map_err(|e| RestoreStop::Failed(format!("the record doesn't plan: {e}")))?;
            let incoming = record.to_string().len();
            if !crate::pod::within_quota(state, &user, incoming).await {
                return Err(RestoreStop::OverQuota);
            }
            if let Err(response) = crate::xrpc::commit_write(
                state,
                &user,
                vec![write],
                crate::xrpc::HeadSwap::Plain,
                incoming,
            )
            .await
            {
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
                    .await
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .unwrap_or_default();
                return Err(RestoreStop::Failed(format!(
                    "the create commit failed: {status} {body}"
                )));
            }
            // 3. The held copies go.
            let serial = state.member_locks.lock(user.id).await;
            crate::member_locks::finish_holding(serial, async move {
                tokio::task::spawn_blocking(move || {
                    pod.write(|w| {
                        for (held, _) in held_by(&*w, &root, &action) {
                            w.remove(&held)?;
                        }
                        Ok(())
                    })
                })
                .await
            })
            .await
            .map_err(|e| RestoreStop::Failed(e.to_string()))?
            .map_err(|e| RestoreStop::Failed(e.to_string()))?
            .map_err(|e| RestoreStop::Failed(e.to_string()))?;
            Ok(())
        }
    }
}

/// The note restore's one pod write (spec M5): refuse an occupied path;
/// media back, re-marked; the carrier back and its outbox entry with its
/// held received time, delivering to no one; the note and its `.acl`; then
/// the held copies go. Answers the `Create` to index.
fn put_note_back(
    w: &mut PodWrite<'_>,
    root: &str,
    outbox: &str,
    actor: &str,
    note: &str,
    action: &str,
) -> Result<Value, StoreError> {
    if w.meta(note)?.is_some() {
        return Err(StoreError::Invalid(OCCUPIED.into()));
    }
    let held = held_by(&*w, root, action);
    let in_hold =
        |kind: &str, held: &str| held.starts_with(&format!("{root}{}{kind}/", hold::HELD));
    for (h, from) in &held {
        if in_hold("media", h) {
            media_back(w, h, from)?;
        }
    }
    let mut create = None;
    for (h, from) in &held {
        if in_hold("activities", h) {
            let Some(activity) = read_as(&*w, h, from) else {
                continue;
            };
            let received = hold::literal(&*w, h, hold::HELD_RECEIVED)
                .filter(|r| !r.is_empty())
                .unwrap_or_else(crate::social::now_stamp);
            brolly_activitypub::inbox::deliver(w, outbox, &activity, &received)
                .map_err(|e| StoreError::Backend(e.to_string()))?;
            acl_back(w, h, from)?;
            if activity["type"] == "Create" {
                create = Some(activity);
            }
        }
    }
    // Tier 2 (spec T3): the edit history back beside the note.
    for (h, from) in &held {
        if in_hold("edits", h) {
            let quads = graph_as(&*w, h, from);
            w.put(from, Content::Rdf(&quads))?;
            acl_back(w, h, from)?;
        }
    }
    let mut found = false;
    for (h, from) in &held {
        if in_hold("notes", h) && from == note {
            let quads = graph_as(&*w, h, from);
            w.put(from, Content::Rdf(&quads))?;
            acl_back(w, h, from)?;
            found = true;
        }
    }
    if !found {
        return Err(StoreError::Invalid("the held note is gone".into()));
    }
    // What is there now, which may be the member's edit; the carrier's own
    // copy when the edit doesn't decode as a note.
    let restored_note = brolly_store::collection::read_record(&*w, note)
        .or_else(|| create.as_ref().map(|c: &Value| c["object"].clone()))
        .unwrap_or_else(|| json!({"id": note}));
    for (h, _) in &held {
        w.remove(h)?;
    }
    // A carrierless note gets a synthesized Create for the instance's index.
    Ok(match create {
        Some(mut create) => {
            // Index what is there now, which may be the member's edit.
            create["object"] = restored_note;
            create
        }
        None => json!({
            "type": "Create",
            "id": format!("{}activities/{}", root, Uuid::new_v4()),
            "actor": actor,
            "to": restored_note.get("to").cloned().unwrap_or_else(|| json!([])),
            "cc": restored_note.get("cc").cloned().unwrap_or_else(|| json!([])),
            "published": restored_note.get("published").cloned().unwrap_or(Value::Null),
            "object": restored_note,
        }),
    })
}

/// A held `.acl` back onto the original.
fn acl_back(w: &mut PodWrite<'_>, held: &str, from: &str) -> Result<(), StoreError> {
    let (held_acl, from_acl) = (format!("{held}.acl"), format!("{from}.acl"));
    if w.meta(&held_acl)?.is_none() {
        return Ok(());
    }
    let quads = graph_as(&*w, &held_acl, &from_acl);
    w.put(&from_acl, Content::Auxiliary(&quads))?;
    Ok(())
}

/// Held media back at its original place, its `.acl` back, and its
/// description with the upload mark re-made from the held predicates. A
/// file already there (the member's) is left alone.
fn media_back(w: &mut PodWrite<'_>, held: &str, from: &str) -> Result<(), StoreError> {
    let Some(blob) = w.meta(held)?.and_then(|m| m.blob) else {
        return Ok(());
    };
    if w.meta(from)?.is_some() {
        return Ok(());
    }
    w.put(from, Content::Binary(blob))?;
    acl_back(w, held, from)?;
    let alt = hold::literal(&*w, held, brolly_domain::vocab::BROLLY_ALT_TEXT);
    let via =
        hold::literal(&*w, held, hold::HELD_UPLOADED_VIA).and_then(|via| match via.as_str() {
            brolly_domain::vocab::BROLLY_VIA_ATPROTO => Some(brolly_store::media::Via::ATProto),
            brolly_domain::vocab::BROLLY_VIA_MASTODON => Some(brolly_store::media::Via::Mastodon),
            _ => None,
        });
    let mark = via.map(|via| brolly_store::media::Mark {
        via,
        uploaded_at: hold::literal(&*w, held, hold::HELD_UPLOADED_AT).and_then(|at| {
            time::OffsetDateTime::parse(&at, &time::format_description::well_known::Rfc3339).ok()
        }),
    });
    let quads = brolly_store::media::description(&*w, from, alt.as_deref(), mark.as_ref())?;
    if !quads.is_empty() {
        w.set_description(from, &quads)?;
    }
    Ok(())
}

// --- limits (spec M6) ---------------------------------------------------------------

/// How long the limited set is trusted before it is read again.
pub const LIMITED_TTL: std::time::Duration = std::time::Duration::from_secs(30);

/// The limited accounts (spec M6): cached for [`LIMITED_TTL`]. A miss reads
/// under the cache's lock, so concurrent misses wait for one query. Empty
/// with moderation off, and when the read fails (logged, not cached).
pub async fn limited(state: &AppState) -> std::sync::Arc<std::collections::HashSet<Uuid>> {
    if !state.instance_moderation {
        return std::sync::Arc::default();
    }
    let mut slot = state.limited_cache.lock().await;
    if let Some((at, set)) = slot.as_ref()
        && at.elapsed() < LIMITED_TTL
    {
        return std::sync::Arc::clone(set);
    }
    match db::limited_ids(&state.pool).await {
        Ok(ids) => {
            let set = std::sync::Arc::new(ids.into_iter().collect());
            *slot = Some((std::time::Instant::now(), std::sync::Arc::clone(&set)));
            set
        }
        Err(e) => {
            tracing::error!(error = %e, "reading the limited accounts failed; none are filtered");
            std::sync::Arc::default()
        }
    }
}

async fn forget_limited(state: &AppState) {
    *state.limited_cache.lock().await = None;
}

/// Limit `target` (spec M6): the limit and a `done` `limit` row in one
/// transaction; the cache cleared after it commits; the report resolved
/// `actioned` when one is named.
pub async fn limit_account(
    state: &AppState,
    moderator: &User,
    target: &User,
    why: &str,
    report_id: Option<Uuid>,
) -> Result<Uuid, ActionError> {
    let why = reason(why)?;
    let mut tx = state.pool.begin().await?;
    if !db::limit(&mut tx, target.id, Some(moderator.id)).await? {
        return Err(ActionError::refused("this account is already limited"));
    }
    let mut new = NewAction::by(moderator, ActionKind::Limit, Some(target), &why);
    new.report_id = report_id;
    let id = db::insert_action(&mut tx, &new).await?;
    tx.commit().await?;
    announce_warning(state, id).await;
    forget_limited(state).await;
    if let Some(report) = report_id {
        mark_actioned(state, moderator, report).await?;
    }
    tracing::info!(moderator = %moderator.username, member = %target.username, "account limited");
    Ok(id)
}

/// Lift `target`'s limit: a `done` `unlimit` row reversing the latest
/// limit, in the same transaction; the cache cleared after it commits.
pub async fn unlimit_account(
    state: &AppState,
    moderator: &User,
    target: &User,
    why: &str,
) -> Result<Uuid, ActionError> {
    let why = reason(why)?;
    let reverses = db::latest_limit(&state.pool, target.id).await?;
    let mut tx = state.pool.begin().await?;
    if !db::unlimit(&mut tx, target.id).await? {
        return Err(ActionError::refused("this account isn't limited"));
    }
    let mut new = NewAction::by(moderator, ActionKind::Unlimit, Some(target), &why);
    new.reverses = match reverses {
        Some(limit) if !db::has_live_reversal(&state.pool, limit).await? => Some(limit),
        _ => None,
    };
    let id = db::insert_action(&mut tx, &new).await?;
    tx.commit().await?;
    announce_warning(state, id).await;
    forget_limited(state).await;
    tracing::info!(moderator = %moderator.username, member = %target.username, "account unlimited");
    Ok(id)
}

/// Log a suspension made by the console's disable (spec D7): a `done`
/// `suspend`, and with a report, the report resolved `actioned`. The account
/// is already disabled; a failure here is logged, not undone.
pub async fn log_suspension(
    state: &AppState,
    moderator: &User,
    target: &User,
    why: &str,
    report_id: Option<Uuid>,
) {
    let result: Result<(), sqlx::Error> = async {
        // A report id that names nothing is dropped, not an error.
        let report = match report_id {
            Some(id) => db::report(&state.pool, id).await?.map(|_| id),
            None => None,
        };
        let mut new = NewAction::by(moderator, ActionKind::Suspend, Some(target), why);
        new.report_id = report;
        let mut conn = state.pool.acquire().await?;
        db::insert_action(&mut conn, &new).await?;
        drop(conn);
        if let Some(id) = report {
            mark_actioned(state, moderator, id).await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::error!(error = %e, member = %target.username, "logging a suspension failed");
    }
}

/// Log an enable (spec D7): a `done` `unsuspend` reversing the latest
/// suspension, when there is one not already reversed.
pub async fn log_unsuspension(state: &AppState, moderator: &User, target: &User, why: &str) {
    let result: Result<(), sqlx::Error> = async {
        let mut new = NewAction::by(moderator, ActionKind::Unsuspend, Some(target), why);
        new.reverses = match db::latest_suspension(&state.pool, target.id).await? {
            Some(id) if !db::has_live_reversal(&state.pool, id).await? => Some(id),
            _ => None,
        };
        let mut conn = state.pool.acquire().await?;
        let id = db::insert_action(&mut conn, &new).await?;
        drop(conn);
        announce_warning(state, id).await;
        Ok(())
    }
    .await;
    if let Err(e) = result {
        tracing::error!(error = %e, member = %target.username, "logging an unsuspension failed");
    }
}

/// The `pending` `delete_account` row written before an account deletion
/// starts (spec M1). Its `target_name` outlives the account.
pub async fn begin_account_deletion(
    state: &AppState,
    moderator: &User,
    target: &User,
    why: &str,
) -> Result<Uuid, sqlx::Error> {
    let mut new = NewAction::by(moderator, ActionKind::DeleteAccount, Some(target), why);
    new.outcome = Outcome::Pending;
    let mut conn = state.pool.acquire().await?;
    db::insert_action(&mut conn, &new).await
}

/// Settle the deletion's row: `done` or `failed`.
pub async fn finish_account_deletion(state: &AppState, id: Uuid, deleted: bool) {
    let (outcome, error) = if deleted {
        (Outcome::Done, None)
    } else {
        (Outcome::Failed, Some("the account could not be deleted"))
    };
    if let Err(e) = db::set_outcome(&state.pool, id, outcome, error).await {
        tracing::error!(error = %e, action = %id, "settling an account deletion's log row failed");
    }
}

/// How many of each kind of notice are shown (spec M7).
const NOTICES: i64 = 50;

/// A time as notification ids carry it: RFC 3339, UTC, nine fraction
/// digits, so it sorts as text among the existing ids.
/// A warning the member will see is announced on the bus (spec S2), as
/// the notification id [`notices_for`] gives it.
pub(crate) async fn announce_warning(state: &AppState, action_id: Uuid) {
    if !(state.mastodon_streaming || state.mastodon_push) {
        return;
    }
    let Ok(Some(row)) = db::action(&state.pool, action_id).await else {
        return;
    };
    let warns = matches!(
        row.action.as_str(),
        "remove_post" | "restore_post" | "limit" | "unlimit" | "unsuspend"
    );
    if let (true, "done", Some(target)) = (warns, row.outcome.as_str(), row.target_id) {
        crate::social::emit(
            state,
            crate::social::Event::Notice {
                recipient: target,
                notification_id: format!(
                    "{}|moderation_warning|{}",
                    notice_time(row.created_at),
                    row.id
                ),
            },
        );
    }
}

/// A report filed is announced to every admin (spec S2, M7).
pub(crate) async fn announce_report(state: &AppState, report_id: Uuid, created_at: time::OffsetDateTime) {
    if !(state.mastodon_streaming || state.mastodon_push) || !state.instance_moderation {
        return;
    }
    let admins: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM users WHERE role = 'admin' AND status = 'active'",
    )
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default();
    let notification_id = format!("{}|admin.report|{report_id}", notice_time(created_at));
    for admin in admins {
        crate::social::emit(
            state,
            crate::social::Event::Notice {
                recipient: admin,
                notification_id: notification_id.clone(),
            },
        );
    }
}

fn notice_time(t: time::OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    brolly_mastodon::settings::fixed_width(
        &t.format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
    )
}

fn millis(t: time::OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        t.date(),
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    )
}

/// A note IRI's Mastodon status id, for `status_ids`.
fn status_id_of(iri: &str, user: Uuid) -> Option<String> {
    let note_id = brolly_mastodon::status_id::note_id_from_iri(iri)?;
    brolly_mastodon::status_id::encode(note_id, user)
}

/// What `viewer` is told (spec M7): a `moderation_warning` for each `done`
/// removal, restore, limit, unlimit or unsuspend of them, and for an admin
/// an `admin.report` for each open report whose reporter and target both
/// still exist. Newest 50 of each.
pub(crate) async fn notices_for(
    state: &AppState,
    viewer: &User,
) -> Result<Vec<crate::mastodon_api::Notification>, sqlx::Error> {
    let mut out = Vec::new();
    for row in db::warnings_for(&state.pool, viewer.id, NOTICES).await? {
        let time = notice_time(row.created_at);
        let action = match row.action.as_str() {
            "remove_post" => "delete_statuses",
            "limit" => "silence",
            _ => "none",
        };
        let status_ids: Vec<String> = if row.action == "remove_post" {
            row.subject_iri
                .as_deref()
                .and_then(|iri| status_id_of(iri, viewer.id))
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        out.push(crate::mastodon_api::Notification {
            id: format!("{time}|moderation_warning|{}", row.id),
            kind: "moderation_warning",
            time,
            username: viewer.username.clone(),
            status: None,
            extra: Some(json!({
                "moderation_warning": {
                    "id": row.id.to_string(),
                    "action": action,
                    "text": row.reason,
                    "status_ids": status_ids,
                    "created_at": millis(row.created_at),
                    "appeal": Value::Null,
                }
            })),
        });
    }
    if viewer.is_admin() {
        for report in db::open_reports(&state.pool, None, NOTICES).await? {
            // No reporter or no target: nothing Mastodon can show (M7).
            let (Some(reporter), Some(target_id), Some(target)) = (
                report.reporter_name.clone(),
                report.target_id,
                report.target_name.clone(),
            ) else {
                continue;
            };
            if report.reporter_id.is_none() {
                continue;
            }
            let time = notice_time(report.created_at);
            let status_ids: Vec<String> = report
                .status_iris
                .iter()
                .filter_map(|iri| status_id_of(iri, target_id))
                .collect();
            out.push(crate::mastodon_api::Notification {
                id: format!("{time}|admin.report|{}", report.id),
                kind: "admin.report",
                time,
                username: reporter,
                status: None,
                extra: Some(json!({
                    "target": target,
                    "report": {
                        "id": report.id.to_string(),
                        "action_taken": false,
                        "action_taken_at": Value::Null,
                        "category": report.category,
                        "comment": report.comment,
                        "forwarded": report.forward,
                        "created_at": millis(report.created_at),
                        "status_ids": status_ids,
                        "rule_ids": [],
                    }
                })),
            });
        }
    }
    Ok(out)
}

/// Who a viewer doesn't see on the instance's public places (spec M6): a
/// limited account they don't follow, unless it is them.
pub struct LimitFilter {
    limited: std::sync::Arc<std::collections::HashSet<Uuid>>,
    /// The limited accounts' actor IRIs.
    actors: std::collections::HashSet<String>,
    viewer: Option<String>,
    following: std::collections::HashSet<String>,
}

impl LimitFilter {
    /// Filters nothing: moderation off.
    pub fn none() -> Self {
        LimitFilter {
            limited: std::sync::Arc::default(),
            actors: Default::default(),
            viewer: None,
            following: Default::default(),
        }
    }

    /// Is the account behind `actor` hidden from this viewer?
    pub fn hides(&self, actor: &str) -> bool {
        self.actors.contains(actor)
            && self.viewer.as_deref() != Some(actor)
            && !self.following.contains(actor)
    }

    /// Is `user` limited at all?
    pub fn is_limited(&self, user: Uuid) -> bool {
        self.limited.contains(&user)
    }

    /// Does this filter hide anything?
    pub fn is_empty(&self) -> bool {
        self.actors.is_empty()
    }
}

/// The viewer's [`LimitFilter`]: the limited set, their actors, and the
/// viewer's following read once.
pub async fn limit_filter(state: &AppState, viewer: Option<&User>) -> LimitFilter {
    if !state.instance_moderation {
        return LimitFilter::none();
    }
    let limited = limited(state).await;
    if limited.is_empty() {
        return LimitFilter::none();
    }
    let ids: Vec<Uuid> = limited.iter().copied().collect();
    let actors = sqlx::query_scalar::<_, String>("SELECT username FROM users WHERE id = ANY($1)")
        .bind(&ids)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_else(|e| {
            tracing::error!(error = %e, "reading the limited accounts' names failed");
            Vec::new()
        })
        .into_iter()
        .map(|username| webid::actor(&username, &state.base_domain))
        .collect();
    let following = match viewer {
        Some(viewer) => match state.stores.pod(viewer.id) {
            Ok(pod) => brolly_activitypub::follows::following(
                &pod.read_store(),
                &webid::actor(&viewer.username, &state.base_domain),
            )
            .into_iter()
            .collect(),
            Err(_) => Default::default(),
        },
        None => Default::default(),
    };
    LimitFilter {
        limited,
        actors,
        viewer: viewer.map(|v| webid::actor(&v.username, &state.base_domain)),
        following,
    }
}
