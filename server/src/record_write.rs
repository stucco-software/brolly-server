//! One sequence for every record write (stage 4c, H2–H4).
//!
//! The repo is a projection of the pod (ADR 0022), so a record write is one
//! pod write: the records and the new repo head commit in a single
//! `Pod::write`. The commit is then announced in one Postgres transaction
//! that also moves the mirror and clears the member's dirty row. Until
//! [`ONE_WRITE_PATH`] is flipped (Decision G), only XRPC reaches this, and
//! only when `AppState::one_write_path` is set; the old repo-first path in
//! `xrpc.rs` serves everyone else.
//!
//! The steps, numbered as in the spec (H3):
//! 1. resolve and precheck: the XRPC handler, and `commit_write`'s quota;
//! 2. the member lock, and one task that holds it to the end;
//! 3. one snapshot: the pod head, the mirror, and the base (H1's current
//!    head), relocating an unrelocated pod first (H10);
//! 4. the commit, signed against the base (`repo::apply`);
//! 5. the dirty mark (H4);
//! 6. one `Pod::write`. The pod head must be exactly what step 3 read,
//!    otherwise `HeadMoved`. Then the records, their ACLs, the owner's
//!    profile triples, and the new head;
//! 7. on `HeadMoved`, back to step 3, up to `WRITE_ATTEMPTS` times in all;
//! 8. `clear_dirty_in` and `announce_in` in one transaction, then the
//!    broadcast.
//!
//! ATProto contributes the gate, `repo::apply`, the record resources and
//! the head; it never takes the member lock. This module does (H2).

use std::sync::Arc;

use atrium_repo::Cid;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use brolly_atproto::blocks::PodBlocks;
use brolly_atproto::books::{self, Announced};
use brolly_atproto::firehose::{Action, NewCommit, NewOp};
use brolly_atproto::head::{self, Current, PodHead};
use brolly_atproto::ingest::{self, IngestError};
use brolly_atproto::keys::SigningKey;
use brolly_atproto::relocate::{self, RelocateError};
use brolly_atproto::repo::{self, Applied, PlannedWrite, RepoError};
use brolly_atproto::tid::Tid;
use brolly_atproto::{data_model, state};
use brolly_identity::db::{self, User};
use brolly_identity::{routing, webid};
use brolly_store::StoreError;
use brolly_store::resources::{Pod, PodRead, PodWrite};
use serde_json::Value;

use crate::AppState;
use crate::xrpc::{self, WRITE_ATTEMPTS};

/// The switch (Decision G): XRPC record writes go through this sequence
/// when it is on. Plan (b) flips it once, after Solid writes go through it
/// too and the full suite passes with it on (`BROLLY_TEST_ONE_WRITE_PATH=1`).
/// Only `main.rs` reads it, into `AppState::one_write_path`.
pub const ONE_WRITE_PATH: bool = false;

/// A write as it landed: the applied batch and the commit it replaced.
#[derive(Debug, Clone)]
pub struct Written {
    pub applied: Applied,
    pub prev_cid: String,
}

/// Who is writing (H2: "the acting agent, and whether it is the owner").
/// XRPC writes are the owner's alone (Decision F). Plan (b) adds the Solid
/// grantee, whose writes never reach the WebID (H7, Decision K).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Author {
    Owner,
}

/// One batch for the sequence (H2's entry point). Plan (b) adds per-op LDP
/// preconditions beside `writes`, and a Solid entry that builds one.
pub(crate) struct Batch {
    pub(crate) author: Author,
    pub(crate) writes: Vec<PlannedWrite>,
    pub(crate) swap_commit: Option<String>,
}

/// Why the sequence did not land a write. Each surface answers in its own
/// shape (H8): [`write`] in XRPC's, plan (b)'s Solid entry in LDP's.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The member has no repo row.
    NoRepo,
    /// The member has no signing key.
    NoKey,
    /// `repo::apply` refused: the gate, a `swapRecord`, a size limit.
    Repo(RepoError),
    /// `swapCommit` did not name the base, or the head moved under it.
    SwapCommit,
    /// `HeadMoved` on every attempt.
    Concurrent,
    /// The dirty mark could not be written (H3 step 5).
    Unrecorded,
    /// The relocation did not finish (H10).
    Relocating,
    /// The pod head is behind the mirror; Task 4.2's catch-up replaces this.
    Behind,
    /// The pod refused a record's resource as no record's place: the guard
    /// does not reserve it (`NotARecord`), or it is no place in the
    /// namespace (`Malformed`). The gate refuses these first, so reaching
    /// here means the two disagree; it is still the request's path at fault.
    NotARecord(String),
    /// The task died before the outcome was known: it may have landed.
    Unfinished,
    /// Storage, the database or the pod failed.
    Internal(String),
}

/// The sequence for XRPC's six write routes (H3): the owner's batch, against
/// the head `swapCommit` names if it names one.
pub async fn write(
    state: &AppState,
    user: &User,
    writes: Vec<PlannedWrite>,
    swap_commit: Option<String>,
) -> Result<Written, Response> {
    let batch = Batch {
        author: Author::Owner,
        writes,
        swap_commit,
    };
    run(state, user, batch).await.map_err(answer)
}

/// A refusal in XRPC's shape. What the old path answered, it still answers
/// (H8: "XRPC (unchanged)"); the catching-up 503 is this part's own.
fn answer(refused: Refused) -> Response {
    match refused {
        Refused::NoRepo => xrpc::not_found("this repository does not exist"),
        Refused::NoKey => xrpc::not_found("this repository has no signing key"),
        Refused::Repo(e) => xrpc::write_refused(e),
        Refused::SwapCommit => {
            xrpc::invalid_swap("swapCommit did not match the current repo commit")
        }
        Refused::Concurrent => xrpc::write_conflict(),
        Refused::Unrecorded => xrpc::unrecorded(),
        Refused::Relocating => xrpc::being_moved(),
        Refused::Behind => {
            let mut response = xrpc::xrpc_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "InternalServerError",
                "this repository is catching up; try again shortly",
            );
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_static(BEHIND_RETRY_AFTER),
            );
            response
        }
        Refused::NotARecord(why) => xrpc::invalid_request(&why),
        Refused::Unfinished => xrpc::xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the write did not finish and may have landed: check with getRecord before retrying",
        ),
        Refused::Internal(why) => {
            tracing::error!(%why, "a record write failed");
            xrpc::xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the write could not be completed",
            )
        }
    }
}

/// Seconds a client waits before resending a write refused because the pod
/// is catching up: the recovery pass runs every minute, but nothing landed,
/// so an early retry is safe, as for `xrpc::unrecorded`.
const BEHIND_RETRY_AFTER: &str = "2";

/// Steps 2 to 8 for one batch, whichever surface it came from.
///
/// Step 2: the member's lock, then one task that holds it to the end
/// (stage 4b, H6), so a client that disconnects cannot cancel a write part
/// way through. `committed` carries the write out once its pod write has
/// landed, so a task that dies after that still answers what landed. Its
/// dirty row stays for the recovery pass.
pub(crate) async fn run(state: &AppState, user: &User, batch: Batch) -> Result<Written, Refused> {
    let serial = state.member_locks.lock(user.id).await;
    let (tell, committed) = tokio::sync::oneshot::channel();
    let (state, user) = (state.clone(), user.clone());
    let joined = crate::member_locks::finish_holding(serial, async move {
        attempts(&state, &user, batch, tell).await
    })
    .await;
    settled(joined, committed)
}

/// The answer to a write whose task has ended (H6), as `xrpc::settle` gives
/// the old path's. A task that failed (it panicked) after its pod write
/// landed still answers what landed: a 500 there would invite a retry of a
/// write already in the repo, and its dirty row stays for the recovery pass
/// to announce it. A task that failed before anything is known to have
/// landed is [`Refused::Unfinished`].
fn settled<T>(
    joined: Result<Result<T, Refused>, tokio::task::JoinError>,
    mut committed: tokio::sync::oneshot::Receiver<T>,
) -> Result<T, Refused> {
    let failure = match joined {
        Ok(answer) => return answer,
        Err(failure) => failure,
    };
    if let Ok(written) = committed.try_recv() {
        tracing::error!(
            error = %failure,
            "a landed record write did not finish announcing; its dirty row stays for the recovery pass"
        );
        return Ok(written);
    }
    tracing::error!(error = %failure, "a record write's task did not finish; it may have landed");
    Err(Refused::Unfinished)
}

/// Steps 3 to 8, from step 3 again on `HeadMoved` (H3 step 7).
async fn attempts(
    state: &AppState,
    user: &User,
    batch: Batch,
    tell: tokio::sync::oneshot::Sender<Written>,
) -> Result<Written, Refused> {
    let pod = state
        .stores
        .pod(user.id)
        .map_err(|e| Refused::Internal(format!("the pod did not open: {e}")))?;
    let places = Places::of(user, &state.base_domain);
    for _ in 0..WRITE_ATTEMPTS {
        // 3. One snapshot.
        let base = snapshot(state, user, &pod).await?;
        // 4. The commit, against the base.
        if let Some(expected) = &batch.swap_commit
            && base.current.root != *expected
        {
            return Err(Refused::SwapCommit);
        }
        if base.current.pod_behind {
            return Err(Refused::Behind);
        }
        let Prepared { applied, ops } =
            prepare(state, user, &base, batch.writes.clone(), batch.author).await?;
        // 5. The dirty mark, before the pod is touched (H4).
        if let Err(e) = books::mark_dirty(&state.pool, user.id).await {
            tracing::error!(error = %e, user = %user.id, "marking a member dirty failed; the write is refused");
            return Err(Refused::Unrecorded);
        }
        // 6. One pod write.
        let plan = PodPlan {
            expected: base.pod_head.clone(),
            ops,
            root: applied.commit.to_string(),
            rev: applied.rev.clone(),
        };
        match land(Arc::clone(&pod), places.clone(), plan).await? {
            PodOutcome::Written => {}
            // 7. A client that named the head bought exactly that answer.
            PodOutcome::HeadMoved if batch.swap_commit.is_some() => {
                return Err(Refused::SwapCommit);
            }
            PodOutcome::HeadMoved => continue,
        }
        let written = Written {
            applied,
            prev_cid: base.current.root.clone(),
        };
        let _ = tell.send(written.clone());
        // 8. Announce.
        announce(state, user, &base.current.rev, &written).await;
        return Ok(written);
    }
    Err(Refused::Concurrent)
}

/// The pod head graph as step 6 compares it: the head's root and rev, if
/// there is one, and the layout mark, which can be there without them (a
/// head graph lost after the pod was relocated).
type HeadSeen = (Option<(String, Tid)>, bool);

/// One read of the pod head graph. The mark is read on its own
/// (`head::relocated`): `head::read` is `None` whenever `brolly:root` is
/// gone, mark or no mark.
struct PodSeen {
    head: Option<PodHead>,
    relocated: bool,
}

impl PodSeen {
    fn read(r: &impl PodRead) -> Result<Self, StoreError> {
        Ok(PodSeen {
            head: head::read(r)?,
            relocated: head::relocated(r)?,
        })
    }

    fn key(&self) -> HeadSeen {
        (
            self.head.as_ref().map(|h| (h.root.clone(), h.rev.clone())),
            self.relocated,
        )
    }
}

/// What step 3 read: the pod head graph exactly as it was, and the base.
/// The mirror half of the base is not in step 6's `HeadMoved` key: every
/// writer that moves the mirror (the old path's `announce_in`, the pass's
/// `sync_in`, this sequence's step 8) holds the member lock, which this
/// write holds from step 2 to the end.
struct Snapshot {
    pod_head: HeadSeen,
    current: Current,
}

/// One snapshot of the pod head graph (plan note 9).
fn look(pod: &Pod) -> Result<PodSeen, Refused> {
    pod.read(|r| PodSeen::read(r))
        .map_err(|e| Refused::Internal(format!("the pod head did not read: {e}")))
}

/// Step 3. A pod not yet relocated (no layout mark) is relocated here, under
/// the lock step 2 holds (`MemberLocks` is not re-entrant, so
/// `relocate::run` never takes it), and the head is read again. A marked pod
/// with no head is relocated already; it is behind its mirror, and
/// Task 4.2's catch-up rebuilds it.
async fn snapshot(state: &AppState, user: &User, pod: &Pod) -> Result<Snapshot, Refused> {
    let mut found = look(pod)?;
    if !found.relocated {
        relocate::run(
            &state.pool,
            &state.stores,
            user,
            &state.base_domain,
            state.layout_cutover_ms,
        )
        .await
        .map_err(relocation_refused)?;
        found = look(pod)?;
        if !found.relocated {
            tracing::error!(user = %user.id, "a relocation finished without the layout mark");
            return Err(Refused::Relocating);
        }
    }
    let mirror = match state::load(&state.pool, user.id).await {
        Ok(Some(mirror)) => mirror,
        Ok(None) => return Err(Refused::NoRepo),
        Err(e) => {
            return Err(Refused::Internal(format!(
                "the repo mirror did not load: {e}"
            )));
        }
    };
    Ok(Snapshot {
        current: head::current(found.head.as_ref(), &mirror),
        pod_head: found.key(),
    })
}

/// A relocation that stopped (`relocate::run` logged it, naming the
/// member). No repo is the old path's 404; a store with no guard is a
/// misconfiguration, not a move in progress; a pod with no storage root
/// (or another's) has nowhere to put a record, and the sequence's pod write
/// can't land without one. Anything else is a move that will be retried.
fn relocation_refused(e: RelocateError) -> Refused {
    match e {
        RelocateError::NoRepo(_) => Refused::NoRepo,
        RelocateError::Store(StoreError::NoGuard) => Refused::Internal(
            "the stores have no ATProto guard installed; open them with open_stores".into(),
        ),
        e @ (RelocateError::Store(StoreError::NoRoot) | RelocateError::NotThePodsRoot { .. }) => {
            Refused::Internal(format!("the pod has nowhere to lay records out: {e}"))
        }
        _ => Refused::Relocating,
    }
}

/// What step 4 made: the signed commit, and its resource changes.
struct Prepared {
    applied: Applied,
    /// The write's own resource changes, in op order.
    ops: Vec<PodOp>,
}

/// Step 4: load the key and run `repo::apply` against the base. Block files
/// are written here; an orphan from a lost race is harmless. `apply` checks
/// `swapRecord` and create-on-occupied against the base's MST, which step 6
/// makes sound by refusing a head that moved.
async fn prepare(
    state: &AppState,
    user: &User,
    base: &Snapshot,
    writes: Vec<PlannedWrite>,
    author: Author,
) -> Result<Prepared, Refused> {
    let root: Cid = base
        .current
        .root
        .parse()
        .map_err(|e| Refused::Internal(format!("the base root is not a CID: {e}")))?;
    let key = signing_key(state, user).await?;
    let applied = repo::apply(
        repo_blocks(state, user)?,
        root,
        &key,
        writes,
        &base.current.rev,
    )
    .await
    .map_err(Refused::Repo)?;
    let ops = own_ops(&applied, author)?;
    Ok(Prepared { applied, ops })
}

fn repo_blocks(state: &AppState, user: &User) -> Result<PodBlocks, Refused> {
    state
        .stores
        .repo_blocks(user.id)
        .map(PodBlocks::new)
        .map_err(|e| Refused::Internal(format!("the repo blocks did not open: {e}")))
}

async fn signing_key(state: &AppState, user: &User) -> Result<SigningKey, Refused> {
    let stored = db::load_key(&state.pool, user.id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .map_err(|e| Refused::Internal(format!("the signing key did not load: {e}")))?;
    let Some((private, _)) = stored else {
        return Err(Refused::NoKey);
    };
    SigningKey::from_bytes(&private)
        .map_err(|e| Refused::Internal(format!("the signing key is unreadable: {e}")))
}

/// The one record whose owner-authored writes also assert onto the WebID
/// (H7, Decision K).
const PROFILE_SELF: &str = "app.bsky.actor.profile/self";

/// One resource change inside step 6, named by its repo path.
enum PodOp {
    /// Put the record JSON as `collection/rkey`'s resource. `canonical` also
    /// asserts the owner's profile triples (H7).
    Put {
        path: String,
        value: Value,
        canonical: bool,
    },
    /// Remove `collection/rkey`'s resource.
    Remove { path: String },
}

/// The pod's half of the commit: each op's committed record (stage 4a, H1),
/// never the request's.
fn own_ops(applied: &Applied, author: Author) -> Result<Vec<PodOp>, Refused> {
    applied
        .ops
        .iter()
        .map(|op| match (op.action, op.record.as_ref()) {
            (Action::Delete, _) => Ok(PodOp::Remove {
                path: op.path.clone(),
            }),
            (_, Some(record)) => Ok(PodOp::Put {
                path: op.path.clone(),
                value: data_model::to_json(record),
                canonical: author == Author::Owner && op.path == PROFILE_SELF,
            }),
            (_, None) => Err(Refused::Internal(format!(
                "{}: a create or update landed without its record",
                op.path
            ))),
        })
        .collect()
}

/// Where a member's records and profile live.
#[derive(Clone)]
struct Places {
    /// The storage root, `https://{member}.{base}/~/`: `resource_iri` and
    /// `remove_resource` both take it, and find `/~/at/` under it (H0).
    root: String,
    webid: String,
    profile: String,
}

impl Places {
    fn of(user: &User, base_domain: &str) -> Self {
        Places {
            root: routing::storage_root(&user.username, base_domain),
            webid: webid::webid(&user.username, base_domain),
            profile: webid::profile_document(&user.username, base_domain),
        }
    }
}

/// Everything step 6 writes.
struct PodPlan {
    /// The pod head graph exactly as step 3 read it.
    expected: HeadSeen,
    /// In order: catch-up first (Task 4.2), then the write's own ops.
    ops: Vec<PodOp>,
    /// The new head.
    root: String,
    rev: Tid,
}

/// How step 6 ended, when nothing failed.
#[derive(Debug, PartialEq, Eq)]
enum PodOutcome {
    Written,
    HeadMoved,
}

/// Step 6, off the async runtime: `Pod::write` is synchronous, and a
/// catch-up can be large.
async fn land(pod: Arc<Pod>, places: Places, plan: PodPlan) -> Result<PodOutcome, Refused> {
    match tokio::task::spawn_blocking(move || land_in_pod(&pod, &places, &plan)).await {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::error!(error = %e, "a record write's pod transaction did not finish");
            Err(Refused::Unfinished)
        }
    }
}

/// Why step 6's closure aborted its transaction.
enum Abort {
    HeadMoved,
    Refused(IngestError),
}

/// One `Pod::write`. Any refusal aborts all of it: `Pod::write` commits only
/// when its closure returns `Ok`, the way `ingest::in_one_write` relies on.
fn land_in_pod(pod: &Pod, places: &Places, plan: &PodPlan) -> Result<PodOutcome, Refused> {
    let mut aborted = None;
    let written = pod.write(|w| {
        if PodSeen::read(&*w)?.key() != plan.expected {
            aborted = Some(Abort::HeadMoved);
            return Err(StoreError::Invalid(
                "the pod head moved since the snapshot".into(),
            ));
        }
        for op in &plan.ops {
            if let Err(e) = apply_op(w, places, op) {
                let reason = e.to_string();
                aborted = Some(Abort::Refused(e));
                return Err(StoreError::Invalid(reason));
            }
        }
        head::write(w, &plan.root, &plan.rev)
    });
    match (written, aborted) {
        (Ok(()), _) => Ok(PodOutcome::Written),
        (Err(_), Some(Abort::HeadMoved)) => Ok(PodOutcome::HeadMoved),
        (Err(_), Some(Abort::Refused(e))) => Err(pod_refused(e)),
        // A failed commit has not landed (the store's commit is atomic), so
        // this is a refusal, not "may have landed".
        (Err(e), None) => Err(Refused::Internal(format!("the pod write failed: {e}"))),
    }
}

/// A record resource the pod refused, in the sequence's terms. The
/// request's path, when the guard says it is no record's place: 400. A
/// record position the plain writers were asked to touch is this server's
/// bug, and a missing guard its misconfiguration: both 500.
fn pod_refused(e: IngestError) -> Refused {
    match e {
        IngestError::Store(StoreError::NotARecord(_) | StoreError::Malformed(_))
        | IngestError::NotARecordResource(_)
        | IngestError::NoType => Refused::NotARecord(e.to_string()),
        IngestError::Store(StoreError::NoGuard) => Refused::Internal(
            "the stores have no ATProto guard installed; open them with open_stores".into(),
        ),
        IngestError::Store(StoreError::Reserved(resource)) => Refused::Internal(format!(
            "a plain write reached the record position {resource}: a bug"
        )),
        other => Refused::Internal(format!("the pod refused a record: {other}")),
    }
}

/// One record resource. `write_resource` and `ingest` create a new
/// collection's `.acl`, and `/~/at/.acl` when `/~/at/` has none (H0).
fn apply_op(w: &mut PodWrite<'_>, places: &Places, op: &PodOp) -> Result<(), IngestError> {
    let path = match op {
        PodOp::Put { path, .. } | PodOp::Remove { path } => path,
    };
    let (collection, rkey) = path
        .split_once('/')
        .ok_or_else(|| IngestError::NotARecordResource(path.clone()))?;
    let resource = ingest::resource_iri(&places.root, collection, rkey);
    match op {
        PodOp::Put {
            value,
            canonical: true,
            ..
        } => {
            ingest::ingest(w, value, &resource, &places.webid, &places.profile)?;
        }
        PodOp::Put { value, .. } => {
            ingest::write_resource(w, value, &resource, &places.webid)?;
        }
        PodOp::Remove { .. } => {
            ingest::remove_resource(w, &places.root, &resource)?;
        }
    }
    Ok(())
}

/// Step 8 (H4): one transaction deletes the dirty row, whose marker this
/// write's pod write already made unnecessary, then appends a `#commit` if
/// the commit follows what was announced (a `#sync` at the new head
/// otherwise) and moves the mirror forward. The clear goes first, so the
/// log append is the transaction's last statement (the books' lock order).
/// Then the broadcast. A failure is logged and leaves the row, and the
/// recovery pass announces what is missing. The write has landed either way.
async fn announce(state: &AppState, user: &User, base_rev: &Tid, written: &Written) {
    let applied = &written.applied;
    let did = xrpc::did_of(user, state);
    let commit_cid = applied.commit.to_string();
    let prev_data = applied.prev_data.to_string();
    let commit = NewCommit {
        did: &did,
        commit_cid: &commit_cid,
        prev_cid: Some(&written.prev_cid),
        rev: &applied.rev,
        since_rev: Some(&applied.since_rev),
        prev_data: Some(&prev_data),
        ops: applied
            .ops
            .iter()
            .map(|op| NewOp {
                action: op.action,
                path: op.path.clone(),
                record_cid: op.record_cid.as_ref().map(Cid::to_string),
                prev_cid: op.prev_cid.as_ref().map(Cid::to_string),
            })
            .collect(),
    };
    match announced(state, user, base_rev, &commit).await {
        // `send` fails only when nobody is listening, which is normal.
        Ok(announced) => {
            let _ = state.commits.send(announced.into_event());
        }
        // Under the member's lock neither refusal should happen: nothing
        // else moves this member's books while the write holds it. Nothing
        // was appended or cleared, so the row stays and the pass's `#sync`
        // at the head is the announcement.
        Err(e @ (books::Error::Stale { .. } | books::Error::BaseMismatch { .. })) => {
            tracing::error!(
                error = %e,
                user = %user.id,
                rev = applied.rev.as_str(),
                "the books refused a landed write's announcement, an invariant breach; the member stays dirty and the recovery pass announces the head"
            )
        }
        Err(e @ books::Error::NoRepo) => tracing::warn!(
            error = %e,
            user = %user.id,
            rev = applied.rev.as_str(),
            "the member's repo is gone; nothing to announce"
        ),
        Err(e @ books::Error::Db(_)) => tracing::error!(
            error = %e,
            user = %user.id,
            rev = applied.rev.as_str(),
            "announcing a landed record write failed; its dirty row stays for the recovery pass"
        ),
    }
}

async fn announced(
    state: &AppState,
    user: &User,
    base_rev: &Tid,
    commit: &NewCommit<'_>,
) -> Result<Announced, books::Error> {
    let mut tx = state.pool.begin().await?;
    books::clear_dirty_in(&mut tx, user.id).await?;
    let announced = books::announce_in(&mut tx, user.id, base_rev, commit).await?;
    tx.commit().await?;
    Ok(announced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use brolly_store::StoreManager;

    const BASE: &str = "brolly.test";

    /// A guarded pod (as `main` opens stores) laid out for alice.
    fn alices_pod() -> (tempfile::TempDir, StoreManager, Arc<Pod>, Places) {
        let dir = tempfile::tempdir().unwrap();
        let stores = crate::open_stores(dir.path(), 8, 60).unwrap();
        let pod = stores.pod(uuid::Uuid::new_v4()).unwrap();
        crate::provision::pod(&pod, "alice", BASE).unwrap();
        let places = Places {
            root: routing::storage_root("alice", BASE),
            webid: webid::webid("alice", BASE),
            profile: webid::profile_document("alice", BASE),
        };
        (dir, stores, pod, places)
    }

    fn a_put(path: &str) -> PodOp {
        PodOp::Put {
            path: path.to_string(),
            value: serde_json::json!({"$type": "com.example.thing", "x": 1}),
            canonical: false,
        }
    }

    fn rev() -> Tid {
        Tid::new("3kaaaaaaaaaaa".to_string()).unwrap()
    }

    async fn status_and_error(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn a_path_the_guard_does_not_reserve_is_the_requests_400_and_nothing_lands() {
        // Controller note (Chunk 3): where `put_record` runs before the
        // commit, `NotARecord` answers 400 InvalidRequest. An rkey naming an
        // auxiliary is one: the gate refuses it first, so only a gate and a
        // guard that disagree reach here, and the whole pod write aborts.
        let (_dir, _stores, pod, places) = alices_pod();
        let plan = PodPlan {
            expected: (None, false),
            ops: vec![
                a_put("com.example.thing/fine"),
                a_put("com.example.thing/foo.acl"),
            ],
            root: "bafyreiexample".into(),
            rev: rev(),
        };
        let refused = land_in_pod(&pod, &places, &plan).unwrap_err();
        assert!(matches!(refused, Refused::NotARecord(_)), "{refused:?}");
        let (status, body) = status_and_error(answer(refused)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "InvalidRequest");
        let fine = ingest::resource_iri(&places.root, "com.example.thing", "fine");
        assert!(
            pod.read(|r| r.meta(&fine)).unwrap().is_none(),
            "nothing landed"
        );
        assert_eq!(pod.read(|r| head::read(r)).unwrap(), None, "no head moved");
    }

    #[tokio::test]
    async fn the_pods_refusals_answer_in_xrpcs_shape() {
        // Controller note (Chunk 3): `NotARecord` and `Malformed` are the
        // request's 400; `NoGuard` and a plain put's `Reserved` are 500.
        for (e, expected) in [
            (
                IngestError::Store(StoreError::NotARecord("x".into())),
                StatusCode::BAD_REQUEST,
            ),
            (
                IngestError::Store(StoreError::Malformed("x".into())),
                StatusCode::BAD_REQUEST,
            ),
            (
                IngestError::Store(StoreError::NoGuard),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                IngestError::Store(StoreError::Reserved("x".into())),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            let shown = e.to_string();
            let (status, body) = status_and_error(answer(pod_refused(e))).await;
            assert_eq!(status, expected, "{shown}");
            let name = if expected == StatusCode::BAD_REQUEST {
                "InvalidRequest"
            } else {
                "InternalServerError"
            };
            assert_eq!(body["error"], name, "{shown}");
        }
    }

    #[test]
    fn a_head_that_moved_since_the_snapshot_aborts_the_whole_write() {
        // H3 step 6: the pod head is exactly what step 3 read, or nothing
        // lands, and the sequence goes back to step 3.
        let (_dir, _stores, pod, places) = alices_pod();
        pod.write(|w| head::write(w, "bafyreimoved", &rev()))
            .unwrap();
        let plan = PodPlan {
            expected: (None, false),
            ops: vec![a_put("com.example.thing/fine")],
            root: "bafyreinew".into(),
            rev: Tid::new("3kbbbbbbbbbbb".to_string()).unwrap(),
        };
        assert_eq!(
            land_in_pod(&pod, &places, &plan).unwrap(),
            PodOutcome::HeadMoved
        );
        let fine = ingest::resource_iri(&places.root, "com.example.thing", "fine");
        assert!(
            pod.read(|r| r.meta(&fine)).unwrap().is_none(),
            "nothing landed"
        );
        assert_eq!(
            pod.read(|r| head::read(r)).unwrap().map(|h| h.root),
            Some("bafyreimoved".to_string())
        );
    }

    fn fails() -> Result<u32, Refused> {
        panic!("the task failed part way through")
    }

    /// A task that holds a member's lock, as `run` spawns one, and fails
    /// after telling (`tell_first`) or before.
    async fn a_task_that_panics(tell_first: bool) -> Result<u32, Refused> {
        let locks = crate::member_locks::MemberLocks::default();
        let serial = locks.lock(uuid::Uuid::new_v4()).await;
        let (tell, committed) = tokio::sync::oneshot::channel();
        let joined = crate::member_locks::finish_holding(serial, async move {
            if tell_first {
                let _ = tell.send(7);
            }
            fails()
        })
        .await;
        settled(joined, committed)
    }

    #[tokio::test]
    async fn a_task_that_fails_after_its_pod_write_answers_what_landed() {
        // H6: the write is in the pod and the repo; a 500 would invite a
        // retry of it.
        assert_eq!(a_task_that_panics(true).await.unwrap(), 7);
    }

    #[tokio::test]
    async fn a_task_that_fails_before_its_pod_write_may_have_landed() {
        let refused = a_task_that_panics(false).await.unwrap_err();
        assert!(matches!(refused, Refused::Unfinished), "{refused:?}");
    }

    #[tokio::test]
    async fn a_finished_task_answers_for_itself() {
        let (_tell, committed) = tokio::sync::oneshot::channel::<u32>();
        assert_eq!(settled(Ok(Ok(3)), committed).unwrap(), 3);
    }

    #[tokio::test]
    async fn catching_up_asks_the_client_to_retry_shortly() {
        let response = answer(Refused::Behind);
        assert_eq!(
            response.headers().get(header::RETRY_AFTER).unwrap(),
            BEHIND_RETRY_AFTER
        );
        let (status, body) = status_and_error(response).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "InternalServerError");
    }
}
