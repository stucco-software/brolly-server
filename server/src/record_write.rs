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
//! 4. the commit, signed against the base (`repo::apply`), and, when the
//!    pod is behind its mirror, the catch-up's diff of the two heads (H10);
//! 5. the dirty mark (H4);
//! 6. one `Pod::write`. The pod head must be exactly what step 3 read,
//!    otherwise `HeadMoved`. Then the catch-up, the records, their ACLs,
//!    the owner's profile triples, and the new head;
//! 7. on `HeadMoved`, back to step 3, up to `WRITE_ATTEMPTS` times in all
//!    (never with `swapCommit`). A refused write deletes the dirty row only
//!    when nothing is unannounced and the pod is not behind;
//! 8. `clear_dirty_in` and `announce_in` in one transaction, then the
//!    broadcast.
//!
//! ATProto contributes the gate, `repo::apply`, the record resources and
//! the head; it never takes the member lock. This module does (H2).

use std::collections::HashSet;
use std::sync::Arc;

use atrium_repo::Cid;
use axum::http::StatusCode;
use axum::response::Response;
use brolly_atproto::blocks::PodBlocks;
use brolly_atproto::books::{self, Announced};
use brolly_atproto::firehose::{Action, NewCommit, NewOp};
use brolly_atproto::head::{self, Current, PodHead};
use brolly_atproto::ingest::{self, IngestError};
use brolly_atproto::keys::SigningKey;
use brolly_atproto::profile;
use brolly_atproto::relocate::{self, RelocateError};
use brolly_atproto::repo::{self, Applied, Change, PlannedWrite, RepoError};
use brolly_atproto::tid::Tid;
use brolly_atproto::{data_model, resync, state};
use brolly_identity::db::{self, User};
use brolly_identity::{routing, webid};
use brolly_store::StoreError;
use brolly_store::reserved::Class;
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
    /// Each written record resource's new version, by repo path, read inside
    /// step 6's transaction (4c-b, R11): what a Solid write answers as its
    /// `ETag`.
    pub versions: std::collections::HashMap<String, String>,
}

/// Who is writing (H2: "the acting agent, and whether it is the owner").
/// XRPC writes are the owner's alone (Decision F). Plan (b) adds the Solid
/// grantee, whose writes never reach the WebID (H7, Decision K).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Author {
    Owner,
    /// One profile's projected write (part e, P2): the record Brolly
    /// builds from the WebID. Its `profile/self` is never re-read into the
    /// WebID (Decision D).
    Projection,
    /// A Solid agent the member granted Write (or Append, for a POST) on
    /// a collection (H7). Signed and announced as the member's; never read
    /// back into the WebID (Decision K), and attaches only blobs the repo
    /// already references (4c-b, R6).
    Grantee,
}

/// A Solid write to a record position, or a POST to a collection (H6).
/// Resolved on each attempt's snapshot ([`resolve_solid`]), so a PATCH is
/// re-applied to the winner of a race, never written over it.
pub(crate) struct SolidOp {
    pub(crate) method: SolidMethod,
    pub(crate) collection: String,
    /// `None` for a POST, which names its record under the lock.
    pub(crate) rkey: Option<String>,
    pub(crate) slug: Option<String>,
    pub(crate) body: SolidBody,
    /// `If-Match` and `If-None-Match`: on the record, or for a POST on the
    /// collection container (R11).
    pub(crate) preconditions: brolly_solid::conditional::Preconditions,
    pub(crate) agent: Author,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SolidMethod {
    Put,
    Post,
    Patch,
    Delete,
}

pub(crate) enum SolidBody {
    /// A PUT's body, already admitted (H5).
    Value(Value),
    /// A POST's body, admitted once its name is known: Turtle's `<>` is the
    /// record it names (R11).
    Bytes {
        content_type: String,
        bytes: axum::body::Bytes,
    },
    /// A PATCH, applied to each attempt's record graph.
    Patch(brolly_solid::patch::Prepared),
    /// A DELETE.
    None,
}

/// What a batch writes: the request's planned writes, or (one profile,
/// part e, P2) a builder run under the lock on each attempt's snapshot.
pub(crate) enum Writes {
    Planned(Vec<PlannedWrite>),
    Built(xrpc::Build),
    /// A Solid record write (4c-b), resolved on each attempt's snapshot.
    Solid(SolidOp),
}

/// How a batch ended, when nothing refused it.
#[derive(Debug, Clone)]
pub(crate) enum Outcome {
    /// Boxed: a `Written` holds several `Cid`s (96 bytes each), and
    /// `clippy::large_enum_variant` refuses the unboxed enum.
    Written(Box<Written>),
    /// The builder answered "unchanged": no commit, no mark, nothing announced.
    Unchanged,
    /// The member was dirty before the first attempt; nothing was written.
    Deferred,
    /// A Solid DELETE of a resource at a record position the repo lacks (a
    /// leftover from before relocation): removed in one pod write with no
    /// commit, no event and no dirty row (H6, R4).
    RemovedUncommitted,
}

/// An ended batch and the pending mark its build saw (`None` for planned
/// writes, and for a member with no pending row).
#[derive(Debug, Clone)]
pub(crate) struct Ran {
    pub(crate) outcome: Outcome,
    pub(crate) seen: xrpc::Seen,
    /// A Solid write's record: its name and whether this write made it.
    pub(crate) named: Option<Named>,
}

/// What a Solid write named, once resolved.
#[derive(Debug, Clone)]
pub(crate) struct Named {
    pub(crate) rkey: String,
    pub(crate) created: bool,
}

/// One batch for the sequence (H2's entry point). Plan (b) adds per-op LDP
/// preconditions beside `writes`, and a Solid entry that builds one.
pub(crate) struct Batch {
    pub(crate) author: Author,
    pub(crate) writes: Writes,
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
    /// The pod has no storage root, so it has nowhere to hold a record. The
    /// pod is truth (ADR 0022), so nothing is committed: an operator's
    /// repair, not a retry, fixes it.
    NoStorageRoot,
    /// What the catch-up needs could not be read (H10): a repo block the
    /// pod head or the mirror names, or a record in it with no `$type`.
    /// The block store answers a missing block and a failed read alike, so
    /// this is a storage fault or corruption; either way no request's. A
    /// transient read failure retries cleanly, hence the 503's "try again
    /// later"; a persistent one is repaired by the recovery pass's resync,
    /// which rebuilds from the mirror alone, or by an operator. The reason
    /// is for the log ([`run`] logs it once, naming the member).
    Unreadable(String),
    /// The pod refused a record's resource as no record's place: the guard
    /// does not reserve it (`NotARecord`), or it is no place in the
    /// namespace (`Malformed`). The gate refuses these first, so reaching
    /// here means the two disagree; it is still the request's path at fault.
    NotARecord(String),
    /// The task died before the outcome was known: it may have landed.
    Unfinished,
    /// Relocation can't run on this pod at all: the stores have no guard,
    /// or the pod's storage root isn't the member's. The server's fault, a
    /// 500 like [`Refused::Internal`], but `relocate::run` has already
    /// logged it, naming the member and why, so [`run`] doesn't again.
    Unrelocatable,
    /// Storage, the database or the pod failed. [`run`] logs it once,
    /// naming the member.
    Internal(String),
    /// A Solid write's `If-Match` or `If-None-Match` didn't hold (412).
    Precondition,
    /// A Solid body that isn't a record (H5): 415 or 422.
    Body(brolly_atproto::record_body::BodyRefusal),
    /// A Solid PATCH that didn't apply to the record (H6).
    Patch(brolly_solid::patch::PatchError),
    /// A Solid DELETE of a place that holds nothing (R4): 404.
    NotFound,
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
        writes: Writes::Planned(writes),
        swap_commit,
    };
    match run(state, user, batch).await.map_err(answer)?.outcome {
        Outcome::Written(written) => Ok(*written),
        // Only a built batch can be unchanged or deferred, and only a Solid
        // one removed without a commit.
        Outcome::Unchanged | Outcome::Deferred | Outcome::RemovedUncommitted => Err(answer(
            Refused::Internal("a planned write built nothing".into()),
        )),
    }
}

/// A refusal in XRPC's shape. What the old path answered, it still answers
/// (H8: "XRPC (unchanged)"); the unreadable-repo 503 is this part's own.
/// A pure mapping: each refusal is logged once, where the member is known
/// ([`run`], [`attempts`], or where it was found).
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
        Refused::NoStorageRoot => xrpc::xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            NO_STORAGE_ROOT,
        ),
        Refused::Unreadable(_) => xrpc::xrpc_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "InternalServerError",
            "this repository could not be read; try again later",
        ),
        Refused::NotARecord(why) => xrpc::invalid_request(&why),
        Refused::Unfinished => xrpc::xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the write did not finish and may have landed: check with getRecord before retrying",
        ),
        // A Solid op's refusals: no XRPC write reaches them.
        Refused::Precondition | Refused::Body(_) | Refused::Patch(_) | Refused::NotFound => {
            xrpc::xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the write could not be completed",
            )
        }
        Refused::Unrelocatable | Refused::Internal(_) => xrpc::xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the write could not be completed",
        ),
    }
}

/// [`Refused::NoStorageRoot`]'s wire text, in one place: the one message the
/// tests compare against, so an accidental change to it shows up there.
const NO_STORAGE_ROOT: &str = "this repository's pod has no storage root, so it has nowhere to hold records; contact this server's operator";

/// Steps 2 to 8 for one batch, whichever surface it came from.
///
/// Step 2: the member's lock, then one task that holds it to the end
/// (stage 4b, H6), so a client that disconnects cannot cancel a write part
/// way through. `committed` carries the write out once its pod write has
/// landed, so a task that dies after that still answers what landed. Its
/// dirty row stays for the recovery pass.
///
/// A refusal settles the dirty row before the lock goes (H3 step 7,
/// [`after_refusal`]). Not an unfinished pod write: nobody knows what it
/// left, so its row stays for the pass to judge.
pub(crate) async fn run(state: &AppState, user: &User, batch: Batch) -> Result<Ran, Refused> {
    let serial = state.member_locks.lock(user.id).await;
    let (tell, committed) = tokio::sync::oneshot::channel();
    let (task_state, task_user) = (state.clone(), user.clone());
    let joined = crate::member_locks::finish_holding(serial, async move {
        let answer = attempts(&task_state, &task_user, batch, tell).await;
        if let Err(refused) = &answer
            && !matches!(refused, Refused::Unfinished)
        {
            after_refusal(&task_state, &task_user).await;
        }
        answer
    })
    .await;
    let outcome = settled(user, joined, committed);
    if let Err(refused) = &outcome {
        log_refusal(user, refused);
    }
    outcome
}

/// The refusals no step logged where it found them, logged once, naming the
/// member. The others are logged where they were found (the dirty mark,
/// relocation, the pod's missing storage root, an unfinished task), or are
/// the request's own and not the server's to log.
fn log_refusal(user: &User, refused: &Refused) {
    match refused {
        Refused::Internal(why) => tracing::error!(
            user = %user.id,
            username = %user.username,
            %why,
            "a record write failed"
        ),
        Refused::Unreadable(why) => tracing::error!(
            user = %user.id,
            username = %user.username,
            %why,
            "something the catch-up needs could not be read (a storage fault or repo corruption); the write is refused, and the recovery pass's resync may repair the pod"
        ),
        _ => {}
    }
}

/// The answer to a write whose task has ended (H6), as `xrpc::settle` gives
/// the old path's. A task that failed (it panicked) after its pod write
/// landed still answers what landed: a 500 there would invite a retry of a
/// write already in the repo, and its dirty row stays for the recovery pass
/// to announce it. A task that failed before anything is known to have
/// landed is [`Refused::Unfinished`].
fn settled<T>(
    user: &User,
    joined: Result<Result<T, Refused>, tokio::task::JoinError>,
    mut committed: tokio::sync::oneshot::Receiver<T>,
) -> Result<T, Refused> {
    let failure = match joined {
        Ok(answer) => return answer,
        Err(failure) => failure,
    };
    if let Ok(written) = committed.try_recv() {
        tracing::error!(
            user = %user.id,
            username = %user.username,
            error = %failure,
            "a landed record write did not finish announcing; its dirty row stays for the recovery pass"
        );
        return Ok(written);
    }
    tracing::error!(
        user = %user.id,
        username = %user.username,
        error = %failure,
        "a record write's task did not finish; it may have landed"
    );
    Err(Refused::Unfinished)
}

/// Steps 3 to 8, from step 3 again on `HeadMoved` (H3 step 7).
async fn attempts(
    state: &AppState,
    user: &User,
    batch: Batch,
    tell: tokio::sync::oneshot::Sender<Ran>,
) -> Result<Ran, Refused> {
    let pod = state
        .stores
        .pod(user.id)
        .map_err(|e| Refused::Internal(format!("the pod did not open: {e}")))?;
    let places = Places::of(user, &state.base_domain);
    // One profile (part e, P2 step 1): a projected write reads the dirty
    // row once, under the lock, before its first attempt. A HeadMoved
    // retry would otherwise see the mark its own first attempt made.
    if matches!(batch.writes, Writes::Built(_)) {
        match books::is_dirty(&state.pool, user.id).await {
            Ok(true) => {
                return Ok(Ran {
                    outcome: Outcome::Deferred,
                    seen: None,
                    named: None,
                });
            }
            Ok(false) => {}
            Err(e) => {
                return Err(Refused::Internal(format!(
                    "the dirty row did not read: {e}"
                )));
            }
        }
    }
    for _ in 0..WRITE_ATTEMPTS {
        // 3. One snapshot.
        let base = snapshot(state, user, &pod).await?;
        // 4. The commit, against the base.
        if let Some(expected) = &batch.swap_commit
            && base.current.root != *expected
        {
            return Err(Refused::SwapCommit);
        }
        // One profile (P2 steps 2–4): built on this attempt's snapshot, so
        // a HeadMoved retry rebuilds from the new one. A retry that builds
        // `None` after an earlier attempt marked the member dirty answers
        // `Unchanged` and leaves that row for the pass (practically
        // unreachable: the competing writer would have to land exactly the
        // projection).
        let mut named = None;
        let (writes, seen) = match &batch.writes {
            Writes::Planned(writes) => (writes.clone(), None),
            Writes::Built(build) => match build_in(state, user, &base, *build).await? {
                (seen, None) => {
                    return Ok(Ran {
                        outcome: Outcome::Unchanged,
                        seen,
                        named: None,
                    });
                }
                (seen, Some(write)) => (vec![write], seen),
            },
            // 4c-b: the Solid op on this attempt's snapshot (H6).
            Writes::Solid(op) => {
                match resolve_solid(state, user, &pod, &places, &base, op).await? {
                    Resolution::Write {
                        write,
                        rkey,
                        created,
                    } => {
                        named = Some(Named { rkey, created });
                        (vec![write], None)
                    }
                    // R4: before step 5, so no dirty row; under the lock this
                    // task already holds, never taking it again.
                    Resolution::Remove { rkey, resource } => {
                        match remove_uncommitted(Arc::clone(&pod), &places, resource, &base).await?
                        {
                            PodOutcome::Written(_) => {
                                return Ok(Ran {
                                    outcome: Outcome::RemovedUncommitted,
                                    seen: None,
                                    named: Some(Named {
                                        rkey,
                                        created: false,
                                    }),
                                });
                            }
                            PodOutcome::HeadMoved => continue,
                        }
                    }
                }
            }
        };
        // Media (stage 4d, P7): every blob ref names a blob the pod holds
        // for it, checked under the lock, before anything is committed.
        if state.media_sync {
            crate::media::verify_writes(state, user, &writes, batch.author)
                .await
                .map_err(|e| match e {
                    crate::media::VerifyError::Refused(e) => Refused::Repo(e),
                    crate::media::VerifyError::Internal(why) => Refused::Internal(why),
                })?;
        }
        let Prepared {
            applied,
            catch_up,
            ops,
        } = prepare(state, user, &base, writes, batch.author).await?;
        // 5. The dirty mark, before the pod is touched (H4).
        if let Err(e) = books::mark_dirty(&state.pool, user.id).await {
            tracing::error!(error = %e, user = %user.id, "marking a member dirty failed; the write is refused");
            return Err(Refused::Unrecorded);
        }
        #[cfg(feature = "test-hooks")]
        seam::run(user.id).await;
        // 6. One pod write.
        let plan = PodPlan {
            profile_sync: state.profile_sync,
            media_sync: state.media_sync,
            expected: base.pod_head.clone(),
            catch_up,
            ops,
            root: applied.commit.to_string(),
            rev: applied.rev.clone(),
        };
        let landed = land(Arc::clone(&pod), places.clone(), plan, user).await;
        // Logged once, here, naming the member. The relocation route logs in
        // `relocate::run`.
        if let Err(Refused::NoStorageRoot) = &landed {
            tracing::error!(
                user = %user.id,
                username = %user.username,
                "a record write found its pod with no storage root; nothing was committed, and an operator must repair the pod"
            );
        }
        let versions = match landed? {
            PodOutcome::Written(versions) => versions,
            // 7. A client that named the head bought exactly that answer.
            PodOutcome::HeadMoved if batch.swap_commit.is_some() => {
                return Err(Refused::SwapCommit);
            }
            PodOutcome::HeadMoved => continue,
        };
        let written = Written {
            applied,
            prev_cid: base.current.root.clone(),
            versions,
        };
        let ran = Ran {
            outcome: Outcome::Written(Box::new(written.clone())),
            seen,
            named,
        };
        let _ = tell.send(ran.clone());
        // 8. Announce.
        announce(state, user, &base.current.rev, &written).await;
        return Ok(ran);
    }
    Err(Refused::Concurrent)
}

/// One profile's projected write on the sequence (part e, P2): the
/// sequence with a builder, as `Author::Projection`, so step 6 never
/// re-reads the record into the WebID.
pub(crate) async fn projected(
    state: &AppState,
    user: &User,
    build: xrpc::Build,
) -> Result<xrpc::Built, xrpc::BuiltError> {
    let batch = Batch {
        author: Author::Projection,
        writes: Writes::Built(build),
        swap_commit: None,
    };
    match run(state, user, batch).await {
        Ok(Ran {
            outcome: Outcome::Written(_),
            seen,
            ..
        }) => Ok(xrpc::Built::Written(seen)),
        Ok(Ran {
            outcome: Outcome::Unchanged,
            seen,
            ..
        }) => Ok(xrpc::Built::Unchanged(seen)),
        Ok(Ran {
            outcome: Outcome::Deferred,
            ..
        }) => Ok(xrpc::Built::Deferred),
        Ok(Ran {
            outcome: Outcome::RemovedUncommitted,
            ..
        }) => Err(xrpc::BuiltError::Failed(
            "a projected write removed without a commit".into(),
        )),
        Err(Refused::NoRepo | Refused::NoKey) => Err(xrpc::BuiltError::NoRepo),
        Err(Refused::Repo(RepoError::InvalidRecord(why))) => Err(xrpc::BuiltError::Invalid(why)),
        Err(other) => Err(xrpc::BuiltError::Failed(format!("{other:?}"))),
    }
}

/// A Solid write that landed (4c-b, H8's Solid column).
#[derive(Debug, Clone)]
pub(crate) struct SolidWritten {
    pub(crate) rkey: String,
    /// The record resource's new version, or `None` once removed.
    pub(crate) etag: Option<String>,
    /// This write made the record: 201, not 204.
    pub(crate) created: bool,
    /// False for H6's no-commit DELETE of a leftover.
    pub(crate) committed: bool,
}

/// The sequence for a Solid write to a record position, or a POST to a
/// collection (H3, H6): the member's commit, signed and announced as the
/// member's whoever wrote (H7), answered in LDP's shape (H8). The caller has
/// already checked the member is active, WAC and the quota.
pub(crate) async fn solid(
    state: &AppState,
    user: &User,
    op: SolidOp,
) -> Result<SolidWritten, Response> {
    let collection = op.collection.clone();
    let batch = Batch {
        author: op.agent,
        writes: Writes::Solid(op),
        swap_commit: None,
    };
    let ran = run(state, user, batch).await.map_err(solid_answer)?;
    let Some(named) = ran.named else {
        return Err(solid_answer(Refused::Internal(
            "a Solid write named no record".into(),
        )));
    };
    match ran.outcome {
        Outcome::Written(written) => {
            let path = format!("{collection}/{}", named.rkey);
            Ok(SolidWritten {
                etag: written.versions.get(&path).cloned(),
                rkey: named.rkey,
                created: named.created,
                committed: true,
            })
        }
        Outcome::RemovedUncommitted => Ok(SolidWritten {
            rkey: named.rkey,
            etag: None,
            created: false,
            committed: false,
        }),
        Outcome::Unchanged | Outcome::Deferred => Err(solid_answer(Refused::Internal(
            "a Solid write built nothing".into(),
        ))),
    }
}

/// A refusal in LDP's shape (H8's Solid column, 4c-b Task 2.2). A pure
/// mapping, like [`answer`]: [`run`] logs what is the server's.
pub(crate) fn solid_answer(refused: Refused) -> Response {
    use axum::response::IntoResponse;
    let plain = |status: StatusCode, body: String| (status, body).into_response();
    match refused {
        Refused::Repo(RepoError::TooLarge(why)) => plain(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("the write is too large: {why}"),
        ),
        Refused::Repo(RepoError::Blob(why)) => plain(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{}: {why}", why.error()),
        ),
        Refused::Repo(RepoError::Lexicon(_) | RepoError::Signing(_) | RepoError::Repo(_)) => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the write could not be completed".into(),
        ),
        Refused::Repo(e) => plain(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
        Refused::NotARecord(why) => plain(StatusCode::UNPROCESSABLE_ENTITY, why),
        Refused::Body(why) if why.is_unsupported_type() => {
            plain(StatusCode::UNSUPPORTED_MEDIA_TYPE, why.to_string())
        }
        Refused::Body(why) => plain(StatusCode::UNPROCESSABLE_ENTITY, why.to_string()),
        Refused::Patch(e) => crate::pod::patch_error(e, true, ""),
        Refused::Precondition => plain(
            StatusCode::PRECONDITION_FAILED,
            "precondition failed".into(),
        ),
        Refused::NotFound => plain(StatusCode::NOT_FOUND, "not found".into()),
        Refused::Concurrent => plain(
            StatusCode::CONFLICT,
            "the repository kept changing under this write; try again".into(),
        ),
        Refused::Relocating | Refused::Unreadable(_) | Refused::Unrecorded => plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "the repository can't take a write right now; try again later".into(),
        ),
        Refused::NoStorageRoot => plain(StatusCode::INTERNAL_SERVER_ERROR, NO_STORAGE_ROOT.into()),
        Refused::Unfinished => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the write did not finish and may have landed; GET it to check before retrying".into(),
        ),
        // `SwapCommit` is XRPC's alone: a Solid write names no commit.
        Refused::SwapCommit
        | Refused::NoRepo
        | Refused::NoKey
        | Refused::Internal(_)
        | Refused::Unrelocatable => plain(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the write could not be completed".into(),
        ),
    }
}

/// What a Solid op resolved to on one attempt's snapshot.
enum Resolution {
    /// One planned write, naming `rkey`; `created` when the base lacks it.
    Write {
        write: PlannedWrite,
        rkey: String,
        created: bool,
    },
    /// H6's no-commit DELETE: the place holds a resource the base lacks.
    Remove { rkey: String, resource: String },
}

/// Resolve a Solid op against this attempt's snapshot (4c-b, Task 2.1): its
/// preconditions, a POST's name, a PATCH applied to the record as the base
/// holds it, and the planned write. A HeadMoved retry resolves again from
/// its own snapshot.
async fn resolve_solid(
    state: &AppState,
    user: &User,
    pod: &Pod,
    places: &Places,
    base: &Snapshot,
    op: &SolidOp,
) -> Result<Resolution, Refused> {
    use brolly_solid::conditional::Method;
    let root: Cid = base
        .current
        .root
        .parse()
        .map_err(|e| Refused::Internal(format!("the base root is not a CID: {e}")))?;
    let collection = op.collection.as_str();
    let in_base = |rkey: String| async move {
        repo::get_record_entry(repo_blocks(state, user)?, root, collection, &rkey)
            .await
            .map_err(|e| match e {
                RepoError::BadPath(_) | RepoError::InvalidRecord(_) => Refused::Repo(e),
                other => Refused::Unreadable(other.to_string()),
            })
    };
    let version_of = |resource: &str| {
        pod.read(|r| r.meta(resource))
            .map(|meta| meta.map(|m| m.version))
            .map_err(|e| Refused::Internal(format!("the pod did not read: {e}")))
    };
    let validate = brolly_atproto::record::Validate::Optimistic;
    if op.method == SolidMethod::Post {
        let container = brolly_atproto::layout::collection_container(&places.root, collection);
        op.preconditions
            .check_write(Method::Post, version_of(&container)?.as_deref())
            .map_err(|_| Refused::Precondition)?;
        // H6: a usable Slug free in the base and in the pod (an adopted
        // file there is taken); otherwise a TID past the base's rev.
        let mut rkey = None;
        if let Some(slug) = op.slug.as_deref()
            && repo::usable_rkey(collection, slug)
            && in_base(slug.to_string()).await?.is_none()
            && version_of(&ingest::resource_iri(&places.root, collection, slug))?.is_none()
        {
            rkey = Some(slug.to_string());
        }
        let rkey = match rkey {
            Some(rkey) => rkey,
            None => {
                repo::check_mintable_in(collection).map_err(|e| {
                    Refused::Repo(RepoError::InvalidRecord(format!(
                        "{e}. A POST to this collection needs a Slug naming a key its lexicon allows; for a literal:self collection, PUT …/{collection}/self"
                    )))
                })?;
                brolly_atproto::tid::mint_after(&base.current.rev)
                    .as_str()
                    .to_string()
            }
        };
        let resource = ingest::resource_iri(&places.root, collection, &rkey);
        let value = match &op.body {
            SolidBody::Bytes {
                content_type,
                bytes,
            } => {
                brolly_atproto::record_body::admit_bytes(content_type, bytes, &resource, collection)
                    .map_err(Refused::Body)?
            }
            SolidBody::Value(value) => value.clone(),
            _ => return Err(Refused::Internal("a POST with no body".into())),
        };
        let write = PlannedWrite::create(collection, Some(&rkey), &value, validate)
            .map_err(Refused::Repo)?;
        return Ok(Resolution::Write {
            write,
            rkey,
            created: true,
        });
    }
    let rkey = op
        .rkey
        .clone()
        .ok_or_else(|| Refused::Internal("a record write with no rkey".into()))?;
    let resource = ingest::resource_iri(&places.root, collection, &rkey);
    let entry = in_base(rkey.clone()).await?;
    // The record's version in the pod; a pod behind its mirror may lack a
    // record the base holds, which still exists for `If-None-Match: *`
    // (R11) and matches no tag.
    let current = match version_of(&resource)? {
        Some(version) => Some(version),
        None if entry.is_some() => Some(String::new()),
        None => None,
    };
    let method = match op.method {
        SolidMethod::Put => Method::Put,
        SolidMethod::Patch => Method::Patch,
        SolidMethod::Delete | SolidMethod::Post => Method::Delete,
    };
    op.preconditions
        .check_write(method, current.as_deref())
        .map_err(|_| Refused::Precondition)?;
    let created = entry.is_none();
    match (&op.method, &op.body) {
        (SolidMethod::Put, SolidBody::Value(value)) => {
            let write =
                PlannedWrite::put(collection, &rkey, value, repo::RecordSwap::Any, validate)
                    .map_err(Refused::Repo)?;
            Ok(Resolution::Write {
                write,
                rkey,
                created,
            })
        }
        (SolidMethod::Patch, SolidBody::Patch(prepared)) => {
            // H6: the record as the base holds it, or the empty graph.
            let graph = match &entry {
                Some((_, value)) => ingest::record_quads(value, &resource)
                    .map_err(|e| Refused::Unreadable(format!("{resource}: {e}")))?,
                None => Vec::new(),
            };
            let solved = prepared
                .solve_on(&graph, &resource)
                .map_err(Refused::Patch)?
                .into_iter()
                .map(|q| {
                    oxigraph_model::Quad::new(
                        q.subject,
                        q.predicate,
                        q.object,
                        oxigraph_model::GraphName::DefaultGraph,
                    )
                })
                .collect();
            let value = brolly_atproto::record_body::admit_graph(solved, &resource, collection)
                .map_err(Refused::Body)?;
            let write =
                PlannedWrite::put(collection, &rkey, &value, repo::RecordSwap::Any, validate)
                    .map_err(Refused::Repo)?;
            Ok(Resolution::Write {
                write,
                rkey,
                created,
            })
        }
        (SolidMethod::Delete, _) => {
            if entry.is_some() {
                let write = PlannedWrite::delete(collection, &rkey).map_err(Refused::Repo)?;
                return Ok(Resolution::Write {
                    write,
                    rkey,
                    created: false,
                });
            }
            if current.is_some() {
                return Ok(Resolution::Remove { rkey, resource });
            }
            Err(Refused::NotFound)
        }
        _ => Err(Refused::Internal(
            "a Solid op whose method and body disagree".into(),
        )),
    }
}

/// H6's no-commit DELETE (R4): one `Pod::write`, under the lock the task
/// already holds, that removes the resource only while the pod head is what
/// the snapshot read. `HeadMoved` sends the caller to its next attempt.
async fn remove_uncommitted(
    pod: Arc<Pod>,
    places: &Places,
    resource: String,
    base: &Snapshot,
) -> Result<PodOutcome, Refused> {
    let (root, expected) = (places.root.clone(), base.pod_head.clone());
    let done = tokio::task::spawn_blocking(move || {
        let mut moved = false;
        let written = pod.write(|w| {
            if PodSeen::read(&*w)?.key() != expected {
                moved = true;
                return Err(StoreError::Invalid("the pod head moved".into()));
            }
            ingest::remove_resource(w, &root, &resource)
                .map_err(|e| StoreError::Invalid(e.to_string()))?;
            Ok(())
        });
        match (written, moved) {
            (_, true) => Ok(PodOutcome::HeadMoved),
            (Ok(()), false) => Ok(PodOutcome::Written(std::collections::HashMap::new())),
            (Err(e), false) => Err(Refused::Internal(format!(
                "a leftover at a record position did not come out: {e}"
            ))),
        }
    })
    .await;
    done.unwrap_or(Err(Refused::Unfinished))
}

/// P2 steps 2–4 on the sequence: the pending mark, the WebID, and the
/// record at the snapshot's head, then the builder.
async fn build_in(
    state: &AppState,
    user: &User,
    base: &Snapshot,
    build: xrpc::Build,
) -> Result<(xrpc::Seen, Option<PlannedWrite>), Refused> {
    let root: Cid = base
        .current
        .root
        .parse()
        .map_err(|e| Refused::Internal(format!("the base root is not a CID: {e}")))?;
    let reading = xrpc::read_current(state, user, repo_blocks(state, user)?, root)
        .await
        .map_err(Refused::Internal)?;
    let write = reading.build(build).map_err(Refused::Repo)?;
    Ok((reading.seen, write))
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
/// with no head is relocated already; it is behind its mirror, and step 4's
/// catch-up rebuilds it from the empty repo.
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
        RelocateError::Store(StoreError::NoGuard) | RelocateError::NotThePodsRoot { .. } => {
            Refused::Unrelocatable
        }
        RelocateError::Store(StoreError::NoRoot) => Refused::NoStorageRoot,
        _ => Refused::Relocating,
    }
}

/// H10's catch-up, when the base came from the mirror.
#[derive(Default)]
struct CatchUp {
    /// The keys whose record differs between the pod head and the base.
    ops: Vec<PodOp>,
    /// With no pod head to diff from: every path the base holds. Step 6
    /// first removes each record resource under `/~/at/` not among them.
    prune_except: Option<HashSet<String>>,
}

/// What step 4 made: the signed commit, and the pod's half of it.
struct Prepared {
    applied: Applied,
    /// Empty unless the pod is behind.
    catch_up: CatchUp,
    /// The write's own resource changes, in op order.
    ops: Vec<PodOp>,
}

/// Step 4: load the key and run `repo::apply` against the base. Block files
/// are written here; an orphan from a lost race is harmless. `apply` checks
/// `swapRecord` and create-on-occupied against the base's MST, which step 6
/// makes sound by refusing a head that moved. The catch-up's MST walk also
/// runs here, outside the transaction (H10).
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
    let catch_up = if base.current.pod_behind {
        catch_up(state, user, base, root).await?
    } else {
        CatchUp::default()
    };
    Ok(Prepared {
        applied,
        catch_up,
        ops,
    })
}

/// H10's catch-up as step 6's first ops: every key whose record differs
/// between the pod head and the base (the mirror), read now. With no pod
/// head (the mark without `brolly:root`), that is every key the base holds,
/// and step 6 also prunes what the base lacks. Only the old path leaves a
/// pod behind (a failed pod copy, or a copy onto a pod already behind),
/// and after Rollout 7 this goes with it. No canonical triples: catch-up is
/// resync's write, not the member's. With one profile on, though, the
/// owner's `profile/self` lands through `ingest::ingest_profile`
/// ([`catch_up_in`]), so a Bluesky edit an old-path copy skipped reaches
/// the WebID (stage 4c, part e, P3).
///
/// The diff is sound only because a pod behind its mirror either holds
/// exactly what its pod head's MST holds, or has no pod head. Two things
/// leave a pod behind, and each keeps that:
/// - the old path's pod copy, which is one transaction and lands nothing,
///   records or head, unless the pod head is at the commit's base
///   (`xrpc::ingest_written`, H4): a failed or refused copy leaves the pod
///   at its head's MST;
/// - the recovery pass's rebuild, which writes one record per transaction:
///   when any of them fails it drops a pod head older than its target and
///   keeps the layout mark (`resync::reconcile_at`), so a partly rebuilt pod
///   is headless, not described by a head it no longer matches. A head
///   already at the target stays: the records written are its own.
///
/// So the keys between the two heads are all that can differ, and with no
/// pod head nothing is assumed: every record is rewritten and the rest
/// pruned.
///
/// Every changed record is loaded here and written in step 6's one
/// transaction, so both are bounded only by the repo's size. A pod with no
/// head rewrites all of it, inside the request. That is not rare: since
/// Task 4.2, any rebuild the pass couldn't finish leaves the pod headless,
/// so the member's next write, if it comes before the pass's next try,
/// rewrites the whole repo in one transaction. A known size limit, beside
/// the listing-bounds work: bounding it means chunking the catch-up, which
/// gives up step 6's all-or-nothing.
async fn catch_up(
    state: &AppState,
    user: &User,
    base: &Snapshot,
    to: Cid,
) -> Result<CatchUp, Refused> {
    let from =
        match &base.pod_head.0 {
            Some((root, _)) => Some(root.parse::<Cid>().map_err(|e| {
                Refused::Unreadable(format!("the pod head's root is not a CID: {e}"))
            })?),
            None => None,
        };
    let mut blocks = repo_blocks(state, user)?;
    let changes = repo::changes_between(&mut blocks, from, to)
        .await
        .map_err(|e| Refused::Unreadable(e.to_string()))?;
    // From nothing, every change is a put: the base's whole key set.
    let prune_except = from.is_none().then(|| {
        changes
            .iter()
            .filter_map(|change| match change {
                Change::Put { path, .. } => Some(path.clone()),
                Change::Remove { .. } => None,
            })
            .collect::<HashSet<_>>()
    });
    let mut ops = Vec::with_capacity(changes.len());
    for change in changes {
        ops.push(match change {
            Change::Put { path, cid } => PodOp::Put {
                value: repo::record_at(&mut blocks, cid)
                    .await
                    .map_err(|e| Refused::Unreadable(format!("{path}: {e}")))?,
                path,
                canonical: false,
            },
            Change::Remove { path } => PodOp::Remove { path },
        });
    }
    Ok(CatchUp { ops, prune_except })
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
                canonical: author == Author::Owner && op.path == profile::SELF_PATH,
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
    /// One profile's switch (part e, P3): the owner's profile/self lands
    /// through `ingest::ingest_profile` instead of `ingest::ingest`.
    profile_sync: bool,
    /// Media's switch (stage 4d, P7): a record landing grants public read to
    /// the marked uploads it names.
    media_sync: bool,
    /// The pod head graph exactly as step 3 read it.
    expected: HeadSeen,
    /// Written first, as resync would write it (H10).
    catch_up: CatchUp,
    /// Then the write's own ops.
    ops: Vec<PodOp>,
    /// The new head.
    root: String,
    rev: Tid,
}

/// How step 6 ended, when nothing failed.
#[derive(Debug, PartialEq, Eq)]
enum PodOutcome {
    /// Landed, with each written record resource's new version by repo
    /// path, read inside the transaction (R11).
    Written(std::collections::HashMap<String, String>),
    HeadMoved,
}

/// Step 6, off the async runtime: `Pod::write` is synchronous, and a
/// catch-up can be large.
async fn land(
    pod: Arc<Pod>,
    places: Places,
    plan: PodPlan,
    user: &User,
) -> Result<PodOutcome, Refused> {
    match tokio::task::spawn_blocking(move || land_in_pod(&pod, &places, &plan)).await {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::error!(
                user = %user.id,
                username = %user.username,
                error = %e,
                "a record write's pod transaction did not finish; it may have landed"
            );
            Err(Refused::Unfinished)
        }
    }
}

/// Why step 6's closure aborted its transaction.
enum Abort {
    HeadMoved,
    /// The catch-up failed: never the request's fault ([`catch_up_refused`]).
    CatchUp(IngestError),
    Refused(IngestError),
}

/// One `Pod::write`. Any refusal aborts all of it: `Pod::write` commits only
/// when its closure returns `Ok`, the way `ingest::in_one_write` relies on.
fn land_in_pod(pod: &Pod, places: &Places, plan: &PodPlan) -> Result<PodOutcome, Refused> {
    let mut aborted = None;
    let mut versions = std::collections::HashMap::new();
    let written = pod.write(|w| {
        if PodSeen::read(&*w)?.key() != plan.expected {
            aborted = Some(Abort::HeadMoved);
            return Err(StoreError::Invalid(
                "the pod head moved since the snapshot".into(),
            ));
        }
        if let Err(e) = catch_up_in(
            w,
            places,
            &plan.catch_up,
            plan.profile_sync,
            plan.media_sync,
        ) {
            let reason = e.to_string();
            aborted = Some(Abort::CatchUp(e));
            return Err(StoreError::Invalid(reason));
        }
        if let Err(e) = plan
            .ops
            .iter()
            .try_for_each(|op| apply_op(w, places, op, plan.profile_sync, plan.media_sync))
        {
            let reason = e.to_string();
            aborted = Some(Abort::Refused(e));
            return Err(StoreError::Invalid(reason));
        }
        for op in &plan.ops {
            if let PodOp::Put { path, .. } = op
                && let Some((collection, rkey)) = path.split_once('/')
                && let Some(meta) = w.meta(&ingest::resource_iri(&places.root, collection, rkey))?
            {
                versions.insert(path.clone(), meta.version);
            }
        }
        head::write(w, &plan.root, &plan.rev)
    });
    match (written, aborted) {
        (Ok(()), _) => Ok(PodOutcome::Written(versions)),
        (Err(_), Some(Abort::HeadMoved)) => Ok(PodOutcome::HeadMoved),
        (Err(_), Some(Abort::CatchUp(e))) => Err(catch_up_refused(e)),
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
        IngestError::Store(StoreError::NoRoot) => Refused::NoStorageRoot,
        IngestError::Store(StoreError::NoGuard) => Refused::Internal(
            "the stores have no ATProto guard installed; open them with open_stores".into(),
        ),
        IngestError::Store(StoreError::Reserved(resource)) => Refused::Internal(format!(
            "a plain write reached the record position {resource}: a bug"
        )),
        other => Refused::Internal(format!("the pod refused a record: {other}")),
    }
}

/// A catch-up the pod refused. Its records come from the mirror, not the
/// request, so a 400 would blame the wrong party: a record with no `$type`
/// is the repo's own data unreadable as a record ([`Refused::Unreadable`]);
/// anything else is the server's 500. Places the guard would refuse never
/// get here: [`catch_up_in`] skips them.
fn catch_up_refused(e: IngestError) -> Refused {
    match e {
        IngestError::NoType => Refused::Unreadable(format!(
            "a record the catch-up read from the repo has no $type: {e}"
        )),
        // Unreached today: with no storage root nothing classifies as a
        // record's place, so `catch_up_in` skips every key and the write's
        // own record meets this first. Answered the same either way.
        IngestError::Store(StoreError::NoRoot) => Refused::NoStorageRoot,
        other => Refused::Internal(format!("the catch-up did not land: {other}")),
    }
}

/// One record resource. `write_resource`, `ingest` and `ingest_profile`
/// create a new collection's `.acl`, and `/~/at/.acl` when `/~/at/` has
/// none (H0). With one profile on, the owner's profile/self replaces the
/// WebID's name and bio (part e, P3).
fn apply_op(
    w: &mut PodWrite<'_>,
    places: &Places,
    op: &PodOp,
    profile_sync: bool,
    media: bool,
) -> Result<(), IngestError> {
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
        } if profile_sync => {
            ingest::ingest_profile(w, value, &resource, &places.webid, &places.profile, media)?;
        }
        PodOp::Put {
            value,
            canonical: true,
            ..
        } => {
            ingest::ingest(w, value, &resource, &places.webid, &places.profile, media)?;
        }
        PodOp::Put { value, .. } => {
            ingest::write_resource(w, value, &resource, &places.webid, media)?;
        }
        PodOp::Remove { .. } => {
            ingest::remove_resource(w, &places.root, &resource)?;
        }
    }
    Ok(())
}

/// H10's catch-up inside step 6, as `resync::reconcile` would leave the
/// pod, so a write and the recovery pass catch a pod up to the same place.
/// From no pod head, first every record resource under `/~/at/` the base
/// lacks is removed. A record with no place under `/~/at/` (a pre-4b rkey
/// naming an auxiliary) is skipped, and a place holding something that
/// isn't that collection's record is kept: either would otherwise refuse
/// the member's own write, or overwrite a file of theirs, for a key the
/// write never named. Both are logged, as reconcile logs them. A record the
/// pod already holds as the base does is not rewritten, so a Solid client
/// sees no ETag change where nothing changed. With one profile on, the
/// owner's profile/self lands through `ingest_profile`, so a Bluesky edit an
/// old-path copy skipped reaches the WebID (part e, P3).
fn catch_up_in(
    w: &mut PodWrite<'_>,
    places: &Places,
    catch_up: &CatchUp,
    profile_sync: bool,
    media: bool,
) -> Result<(), IngestError> {
    if let Some(keep) = &catch_up.prune_except {
        for (path, resource) in resync::record_resources(&*w, &places.root)? {
            // What `remove_resource` would refuse is no record's place.
            if keep.contains(&path) || w.classify(&resource)? != Class::Reserved {
                continue;
            }
            ingest::remove_resource(w, &places.root, &resource)?;
        }
    }
    for op in &catch_up.ops {
        let path = match op {
            PodOp::Put { path, .. } | PodOp::Remove { path } => path,
        };
        let Some((collection, rkey)) = path.split_once('/') else {
            tracing::warn!(%path, "catch-up skips a repo key that names no record");
            continue;
        };
        let resource = ingest::resource_iri(&places.root, collection, rkey);
        if w.classify(&resource)? != Class::Reserved {
            tracing::warn!(%resource, "catch-up skips a record with no place under /~/at/; it stays in the repo");
            continue;
        }
        if w.meta(&resource)?.is_some() && !resync::is_record_resource(&*w, &resource, collection)?
        {
            tracing::warn!(%resource, "catch-up keeps what holds a record's place under /~/at/, and skips the record");
            continue;
        }
        if let PodOp::Put { value, .. } = op
            && ingest::read(&*w, &resource).as_ref() == Some(value)
        {
            continue;
        }
        match op {
            PodOp::Put { path, value, .. } if profile_sync && path == profile::SELF_PATH => {
                ingest::ingest_profile(w, value, &resource, &places.webid, &places.profile, media)?;
            }
            _ => apply_op(w, places, op, profile_sync, media)?,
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
    // Media (stage 4d, P7): the index follows in step 8's own transaction.
    let index = state.media_sync.then_some(&written.applied);
    match announced(state, user, base_rev, &commit, index).await {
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
    index: Option<&Applied>,
) -> Result<Announced, books::Error> {
    let mut tx = state.pool.begin().await?;
    // The index advances only from this write's base: a stamp an earlier
    // lost step 8 left behind stays behind (P7). A failure here fails step 8
    // as a whole, so the member stays dirty and the stamp behind.
    if let Some(applied) = index
        && let brolly_atproto::blob_index::Indexed::Advanced { dereferenced } =
            brolly_atproto::blob_index::apply_in(&mut tx, user.id, base_rev.as_str(), applied)
                .await?
    {
        crate::media::queue_in(
            &mut tx,
            user.id,
            &dereferenced,
            time::OffsetDateTime::now_utc(),
            false,
        )
        .await?;
    }
    books::clear_dirty_in(&mut tx, user.id).await?;
    let announced = books::announce_in(&mut tx, user.id, base_rev, commit).await?;
    tx.commit().await?;
    Ok(announced)
}

/// H3 step 7's rule for the dirty row after a refusal: delete it only when
/// nothing is unannounced (`announced_rev` is the current head's rev) and
/// nothing is missing from the pod (the pod head is not behind the mirror).
/// Otherwise the row stays for the recovery pass.
///
/// Read fresh, under the lock, not from the last snapshot: a refused step 6
/// rolled back its catch-up, so a pod that was behind still is, and a head
/// another writer moved is what counts. The rule holds whoever marked the
/// row, this write or an earlier failure, by the same reasoning the pass
/// uses.
async fn after_refusal(state: &AppState, user: &User) {
    let pod_head = match state
        .stores
        .pod(user.id)
        .and_then(|pod| pod.read(|r| head::read(r)))
    {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(error = %e, user = %user.id, "a refused write could not read its pod head; its dirty row stays");
            return;
        }
    };
    let mirror = match state::load(&state.pool, user.id).await {
        Ok(Some(mirror)) => mirror,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(error = %e, user = %user.id, "a refused write could not read its mirror; its dirty row stays");
            return;
        }
    };
    let current = head::current(pod_head.as_ref(), &mirror);
    if mirror.announced_rev == current.rev
        && !current.pod_behind
        && let Err(e) = books::clear_dirty(&state.pool, user.id).await
    {
        tracing::warn!(error = %e, user = %user.id, "a refused write's dirty row was not deleted; the pass will");
    }
}

/// A seam for tests (the `test-hooks` feature, which only this crate's own
/// dev-dependency on itself enables): something to run between step 5 and
/// step 6 of one member's write, standing in for a writer outside the
/// member lock. Nothing in production moves a pod head without that lock,
/// so this is the only deterministic way to make step 6 meet `HeadMoved`.
/// Keyed by member, so tests running in parallel never see each other's
/// hooks.
#[cfg(feature = "test-hooks")]
pub mod seam {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Mutex, PoisonError};

    use uuid::Uuid;

    type Hook = Box<dyn FnMut() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

    type Hooks = Mutex<BTreeMap<Uuid, (usize, Hook)>>;

    static BEFORE_POD_WRITE: Hooks = Mutex::new(BTreeMap::new());
    static AFTER_BUILD: Hooks = Mutex::new(BTreeMap::new());
    static BEFORE_COMPOSE_WRITE: Hooks = Mutex::new(BTreeMap::new());
    static BEFORE_CLEANUP_WRITE: Hooks = Mutex::new(BTreeMap::new());

    /// Run `hook` in each of `member`'s next `times` cleanup turns, between
    /// the lock's checks and the deleting pod write (stage 4d, P9).
    pub fn before_cleanup_write<F, Fut>(member: Uuid, times: usize, hook: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        arm(&BEFORE_CLEANUP_WRITE, member, times, hook);
    }

    /// The cleanup's seam. The map's lock is never held across the hook.
    pub(crate) async fn run_before_cleanup_write(member: Uuid) {
        fire(&BEFORE_CLEANUP_WRITE, member).await;
    }

    /// Run `hook` before each of `member`'s next `times` outbox writes
    /// (`outbox::deliver`'s `Pod::write`; stage 4d, P8's compose re-check).
    pub fn before_compose_write<F, Fut>(member: Uuid, times: usize, hook: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        arm(&BEFORE_COMPOSE_WRITE, member, times, hook);
    }

    /// The outbox's seam. The map's lock is never held across the hook.
    pub(crate) async fn run_before_compose_write(member: Uuid) {
        fire(&BEFORE_COMPOSE_WRITE, member).await;
    }

    /// Run `hook` before each of `member`'s next `times` step-6 pod writes.
    pub fn before_pod_write<F, Fut>(member: Uuid, times: usize, hook: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        arm(&BEFORE_POD_WRITE, member, times, hook);
    }

    /// The seam itself. The map's lock is never held across the hook.
    pub(super) async fn run(member: Uuid) {
        fire(&BEFORE_POD_WRITE, member).await;
    }

    /// Run `hook` in each of `member`'s next `times` old-path projected
    /// writes, between the build and the commit (one profile, part e: the
    /// race the sequence's `before_pod_write` stands in for).
    pub fn after_build<F, Fut>(member: Uuid, times: usize, hook: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        arm(&AFTER_BUILD, member, times, hook);
    }

    /// The old path's seam. The map's lock is never held across the hook.
    pub(crate) async fn run_after_build(member: Uuid) {
        fire(&AFTER_BUILD, member).await;
    }

    type SyncHook = Box<dyn FnMut() + Send>;

    static AFTER_PLACE: Mutex<BTreeMap<Uuid, (usize, SyncHook)>> = Mutex::new(BTreeMap::new());

    /// Run `hook` in each of `member`'s next `times` streamed writes, between
    /// the first `place` and the first pod write (stage 4d, P1): the one
    /// window where a concurrent release turns into `BlobMissing`.
    /// Synchronous, because it fires on the blocking pool.
    pub fn after_place(member: Uuid, times: usize, hook: impl FnMut() + Send + 'static) {
        if times == 0 {
            return;
        }
        AFTER_PLACE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(member, (times, Box::new(hook)));
    }

    /// The upload helper's seam. The map's lock is never held across the hook.
    pub(crate) fn run_after_place(member: Uuid) {
        let taken = AFTER_PLACE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&member);
        let Some((times, mut hook)) = taken else {
            return;
        };
        hook();
        if times > 1 {
            AFTER_PLACE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(member, (times - 1, hook));
        }
    }

    fn arm<F, Fut>(map: &'static Hooks, member: Uuid, times: usize, mut hook: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        if times == 0 {
            return;
        }
        let hook: Hook = Box::new(move || Box::pin(hook()));
        map.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(member, (times, hook));
    }

    async fn fire(map: &'static Hooks, member: Uuid) {
        let taken = map
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&member);
        let Some((times, mut hook)) = taken else {
            return;
        };
        hook().await;
        if times > 1 {
            map.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(member, (times - 1, hook));
        }
    }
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

    /// A member, for what is logged naming one.
    fn alice() -> User {
        User {
            id: uuid::Uuid::new_v4(),
            username: "alice".into(),
            email: None,
            email_verified: false,
            did_plc: None,
            role: "member".into(),
            status: "active".into(),
            quota_bytes: None,
            atproto_handle: None,
        }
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
            profile_sync: false,
            media_sync: false,
            expected: (None, false),
            catch_up: CatchUp::default(),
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
            (
                IngestError::Store(StoreError::NoRoot),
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

    #[tokio::test]
    async fn no_storage_root_says_so_wherever_step_6_meets_it() {
        // The pod is truth (ADR 0022): a pod that lost its storage root has
        // nowhere to hold a record, whether the write's own record or the
        // catch-up meets it.
        for refused in [
            pod_refused(IngestError::Store(StoreError::NoRoot)),
            catch_up_refused(IngestError::Store(StoreError::NoRoot)),
        ] {
            let (status, body) = status_and_error(answer(refused)).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body["error"], "InternalServerError");
            assert_eq!(
                body["message"],
                "this repository's pod has no storage root, so it has nowhere to hold records; contact this server's operator"
            );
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
            profile_sync: false,
            media_sync: false,
            expected: (None, false),
            catch_up: CatchUp::default(),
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

    #[test]
    fn a_catch_up_leaves_what_resync_would_leave_and_the_write_still_lands() {
        // H10: a write's catch-up and the recovery pass's resync end in the
        // same pod. From no pod head, a record resource the base lacks is
        // pruned; a member's own resource at a record's place is kept, both
        // from the prune and from the base's record for that place; a record
        // with no place under /~/at/ is skipped. None of them refuses the
        // member's own write.
        let (_dir, _stores, pod, places) = alices_pod();
        let at = |rkey: &str| ingest::resource_iri(&places.root, "com.example.thing", rkey);
        let value = serde_json::json!({"$type": "com.example.thing", "x": 1});
        // Not this collection's record: another lexicon's marker.
        let theirs = serde_json::json!({"$type": "com.example.other", "y": 2});
        ingest::in_one_write(&pod, |w| {
            for rkey in ["stale", "rewritten"] {
                ingest::write_resource(w, &value, &at(rkey), &places.webid, false)?;
            }
            for rkey in ["theirs", "also-theirs"] {
                ingest::write_resource(w, &theirs, &at(rkey), &places.webid, false)?;
            }
            Ok(())
        })
        .unwrap();
        let keep = [
            "com.example.thing/rewritten",
            "com.example.thing/theirs",
            "com.example.thing/old.acl",
        ];
        let plan = PodPlan {
            profile_sync: false,
            media_sync: false,
            expected: (None, false),
            catch_up: CatchUp {
                ops: vec![
                    a_put("com.example.thing/rewritten"),
                    a_put("com.example.thing/theirs"),
                    a_put("com.example.thing/old.acl"),
                    PodOp::Remove {
                        path: "com.example.thing/also-theirs".into(),
                    },
                ],
                prune_except: Some(keep.into_iter().map(str::to_string).collect()),
            },
            ops: vec![a_put("com.example.thing/mine")],
            root: "bafyreinew".into(),
            rev: rev(),
        };

        assert!(matches!(
            land_in_pod(&pod, &places, &plan).unwrap(),
            PodOutcome::Written(_)
        ));
        let read = pod.read_store();
        assert!(read.meta(&at("stale")).unwrap().is_none(), "pruned");
        for rkey in ["rewritten", "mine"] {
            assert_eq!(
                ingest::read(&read, &at(rkey)),
                Some(value.clone()),
                "{rkey}"
            );
        }
        for rkey in ["theirs", "also-theirs"] {
            assert_eq!(
                ingest::read(&read, &at(rkey)),
                Some(theirs.clone()),
                "{rkey} is kept, untouched"
            );
        }
        assert!(read.meta(&at("old.acl")).unwrap().is_none(), "skipped");
        assert_eq!(
            head::read(&read).unwrap().map(|h| h.root),
            Some("bafyreinew".to_string())
        );
    }

    #[test]
    fn a_refusal_after_the_catch_up_ran_rolls_the_catch_up_back_too() {
        // H3 step 6, H10: the catch-up and the prune are part of the one pod
        // write, so the write's own op refused after them leaves the pod as
        // it was: the pruned record still there, the caught-up one unwritten,
        // the head unmoved. A pod that was behind still is.
        let (_dir, _stores, pod, places) = alices_pod();
        let at = |rkey: &str| ingest::resource_iri(&places.root, "com.example.thing", rkey);
        let value = serde_json::json!({"$type": "com.example.thing", "x": 1});
        ingest::in_one_write(&pod, |w| {
            ingest::write_resource(w, &value, &at("stale"), &places.webid, false)
        })
        .unwrap();
        let plan = PodPlan {
            profile_sync: false,
            media_sync: false,
            expected: (None, false),
            catch_up: CatchUp {
                ops: vec![a_put("com.example.thing/caught-up")],
                prune_except: Some(HashSet::from(["com.example.thing/caught-up".to_string()])),
            },
            ops: vec![a_put("com.example.thing/foo.acl")],
            root: "bafyreinew".into(),
            rev: rev(),
        };

        let refused = land_in_pod(&pod, &places, &plan).unwrap_err();
        assert!(matches!(refused, Refused::NotARecord(_)), "{refused:?}");
        let read = pod.read_store();
        assert_eq!(
            ingest::read(&read, &at("stale")),
            Some(value),
            "the prune rolled back"
        );
        assert!(
            read.meta(&at("caught-up")).unwrap().is_none(),
            "the catch-up rolled back"
        );
        assert_eq!(head::read(&read).unwrap(), None, "no head moved");
    }

    #[test]
    fn a_prune_reaches_a_collection_the_base_never_held() {
        // H10 from no pod head: the base's key set decides, so a record in
        // a collection the base has no key in at all is removed too.
        let (_dir, _stores, pod, places) = alices_pod();
        let elsewhere = ingest::resource_iri(&places.root, "com.example.elsewhere", "gone");
        let kept = ingest::resource_iri(&places.root, "com.example.thing", "kept");
        ingest::in_one_write(&pod, |w| {
            ingest::write_resource(
                w,
                &serde_json::json!({"$type": "com.example.elsewhere"}),
                &elsewhere,
                &places.webid,
                false,
            )?;
            ingest::write_resource(
                w,
                &serde_json::json!({"$type": "com.example.thing", "x": 1}),
                &kept,
                &places.webid,
                false,
            )
        })
        .unwrap();
        let plan = PodPlan {
            profile_sync: false,
            media_sync: false,
            expected: (None, false),
            catch_up: CatchUp {
                ops: vec![a_put("com.example.thing/kept")],
                prune_except: Some(HashSet::from(["com.example.thing/kept".to_string()])),
            },
            ops: vec![],
            root: "bafyreinew".into(),
            rev: rev(),
        };

        assert!(matches!(
            land_in_pod(&pod, &places, &plan).unwrap(),
            PodOutcome::Written(_)
        ));
        let read = pod.read_store();
        assert!(read.meta(&elsewhere).unwrap().is_none(), "pruned");
        assert!(read.meta(&kept).unwrap().is_some());
    }

    #[test]
    fn a_catch_up_leaves_a_record_the_pod_already_holds_as_it_is() {
        // H10: a catch-up put whose record the pod already holds, as the
        // base does, is not rewritten, so its version (a Solid client's
        // ETag) does not move.
        let (_dir, _stores, pod, places) = alices_pod();
        let same = ingest::resource_iri(&places.root, "com.example.thing", "same");
        ingest::in_one_write(&pod, |w| {
            ingest::write_resource(
                w,
                &serde_json::json!({"$type": "com.example.thing", "x": 1}),
                &same,
                &places.webid,
                false,
            )
        })
        .unwrap();
        let version = pod.read(|r| r.meta(&same)).unwrap().unwrap().version;
        let plan = PodPlan {
            profile_sync: false,
            media_sync: false,
            expected: (None, false),
            catch_up: CatchUp {
                ops: vec![a_put("com.example.thing/same")],
                prune_except: None,
            },
            ops: vec![],
            root: "bafyreinew".into(),
            rev: rev(),
        };

        assert!(matches!(
            land_in_pod(&pod, &places, &plan).unwrap(),
            PodOutcome::Written(_)
        ));
        assert_eq!(
            pod.read(|r| r.meta(&same)).unwrap().unwrap().version,
            version
        );
    }

    #[test]
    fn a_catch_up_whose_record_has_no_type_is_unreadable_not_the_requests_400() {
        let (_dir, _stores, pod, places) = alices_pod();
        let plan = PodPlan {
            profile_sync: false,
            media_sync: false,
            expected: (None, false),
            catch_up: CatchUp {
                ops: vec![PodOp::Put {
                    path: "com.example.thing/untyped".into(),
                    value: serde_json::json!({"x": 1}),
                    canonical: false,
                }],
                prune_except: None,
            },
            ops: vec![a_put("com.example.thing/mine")],
            root: "bafyreinew".into(),
            rev: rev(),
        };
        let refused = land_in_pod(&pod, &places, &plan).unwrap_err();
        assert!(matches!(refused, Refused::Unreadable(_)), "{refused:?}");
    }

    #[cfg(feature = "test-hooks")]
    #[tokio::test]
    async fn a_seam_hook_for_no_writes_never_runs() {
        let member = uuid::Uuid::new_v4();
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&ran);
        seam::before_pod_write(member, 0, move || {
            let seen = Arc::clone(&seen);
            async move { seen.store(true, std::sync::atomic::Ordering::SeqCst) }
        });
        seam::run(member).await;
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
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
        settled(&alice(), joined, committed)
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
        assert_eq!(settled(&alice(), Ok(Ok(3)), committed).unwrap(), 3);
    }

    #[tokio::test]
    async fn a_pod_relocation_cannot_run_on_answers_as_before() {
        // Logged by `relocate::run`, not again by `run`; on the wire, the
        // same 500 as before it had a variant of its own (H8).
        let (status, body) = status_and_error(answer(Refused::Unrelocatable)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["error"], "InternalServerError");
        assert_eq!(body["message"], "the write could not be completed");
    }

    #[tokio::test]
    async fn an_unreadable_repo_is_a_503_and_no_requests_fault() {
        // H10: an unreadable block is no request's fault. No Retry-After:
        // a transient read failure retries cleanly later, and a persistent
        // one waits for the recovery pass or an operator.
        let response = answer(Refused::Unreadable("a block is missing".into()));
        assert!(
            response
                .headers()
                .get(axum::http::header::RETRY_AFTER)
                .is_none()
        );
        let (status, body) = status_and_error(response).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "InternalServerError");
        assert_eq!(
            body["message"],
            "this repository could not be read; try again later"
        );
    }

    #[tokio::test]
    async fn the_sequence_answers_solid_in_ldps_shape() {
        // 4c-b Task 2.2: H8's Solid column, row by row.
        use brolly_atproto::record_body::BodyRefusal;
        let rows: Vec<(Refused, StatusCode)> = vec![
            (
                Refused::Repo(RepoError::InvalidRecord("bad".into())),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Refused::Repo(RepoError::BadPath("bad".into())),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Refused::Repo(RepoError::Blob(
                    brolly_atproto::blob::BlobRefused::NotFound {
                        cid: "bafkrei".into(),
                    },
                )),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Refused::Repo(RepoError::TooLarge("big".into())),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            (
                Refused::NotARecord("x".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (Refused::Precondition, StatusCode::PRECONDITION_FAILED),
            (Refused::Concurrent, StatusCode::CONFLICT),
            (Refused::Relocating, StatusCode::SERVICE_UNAVAILABLE),
            (
                Refused::Unreadable("x".into()),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (Refused::Unrecorded, StatusCode::SERVICE_UNAVAILABLE),
            (Refused::NoStorageRoot, StatusCode::INTERNAL_SERVER_ERROR),
            (Refused::Unfinished, StatusCode::INTERNAL_SERVER_ERROR),
            (Refused::NoRepo, StatusCode::INTERNAL_SERVER_ERROR),
            (Refused::NoKey, StatusCode::INTERNAL_SERVER_ERROR),
            (
                Refused::Internal("x".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (Refused::Unrelocatable, StatusCode::INTERNAL_SERVER_ERROR),
            (Refused::SwapCommit, StatusCode::INTERNAL_SERVER_ERROR),
            (Refused::NotFound, StatusCode::NOT_FOUND),
            (
                Refused::Body(BodyRefusal::JsonLd),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (
                Refused::Body(BodyRefusal::Unsupported("text/plain".into())),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ),
            (
                Refused::Body(BodyRefusal::Malformed("x".into())),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                Refused::Patch(brolly_solid::patch::PatchError::Precondition("x".into())),
                StatusCode::CONFLICT,
            ),
        ];
        for (refused, status) in rows {
            let shown = format!("{refused:?}");
            let response = solid_answer(refused);
            assert_eq!(response.status(), status, "{shown}");
        }
        let body = to_bytes(solid_answer(Refused::Unfinished).into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("GET it to check"));
        let body = to_bytes(
            solid_answer(Refused::Repo(RepoError::Blob(
                brolly_atproto::blob::BlobRefused::NotFound {
                    cid: "bafkrei".into(),
                },
            )))
            .into_body(),
            usize::MAX,
        )
        .await
        .unwrap();
        assert!(String::from_utf8_lossy(&body).contains("BlobNotFound"));
        // XRPC never reaches a Solid refusal: an internal error there.
        for refused in [Refused::Precondition, Refused::NotFound] {
            let (status, body) = status_and_error(answer(refused)).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(body["error"], "InternalServerError");
        }
    }

    #[test]
    fn a_catch_up_lands_the_profile_when_one_profile_is_on() {
        // Part e, P3: the sequence's catch-up applies a Bluesky edit an
        // old-path copy skipped.
        for (profile_sync, expected) in [(true, "Alicia"), (false, "")] {
            let (_dir, _stores, pod, places) = alices_pod();
            let plan = PodPlan {
                profile_sync,
                media_sync: false,
                expected: (None, false),
                catch_up: CatchUp {
                    ops: vec![PodOp::Put {
                        path: profile::SELF_PATH.to_string(),
                        value: serde_json::json!({
                            "$type": "app.bsky.actor.profile",
                            "displayName": "Alicia",
                        }),
                        canonical: false,
                    }],
                    prune_except: None,
                },
                ops: vec![],
                root: "bafyreiexample".into(),
                rev: rev(),
            };
            assert!(matches!(
                land_in_pod(&pod, &places, &plan).unwrap(),
                PodOutcome::Written(_)
            ));
            let seen = pod
                .read(|r| {
                    Ok(brolly_solid::profile::read(
                        r,
                        &places.webid,
                        &places.profile,
                    ))
                })
                .unwrap();
            assert_eq!(seen.display_name, expected, "profile_sync = {profile_sync}");
        }
    }
}
