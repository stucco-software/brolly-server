//! The XRPC surface: `com.atproto.repo.*`, `com.atproto.sync.*`, and the
//! `com.atproto.server.*` session endpoints.
//!
//! Served on the **apex**, with the repo named by a `repo` parameter, because
//! that is the shape a PDS has and the endpoint the PLC document advertises
//! (`atproto_pds` → `https://<base>`). Member subdomains keep `/xrpc/`
//! reserved rather than served (ADR 0009), so nothing there can shadow it.
//!
//! Errors use XRPC's own shape — `{"error": "...", "message": "..."}` with the
//! error name in PascalCase — not ours. A client that gets a differently-shaped
//! body cannot tell an expected failure from a broken server, which is the same
//! reasoning that made every `/api/` path answer Mastodon's error shape.

use axum::Router;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, body::Bytes};
use brolly_atproto::blocks::PodBlocks;
use brolly_atproto::firehose::{self, CommitEvent};
use brolly_atproto::keys::SigningKey;
use brolly_atproto::tid::Tid;
use brolly_atproto::{head, ingest, legacy, repo, service_auth, state};
use brolly_identity::db::{self, DbError, User};
use brolly_identity::dpop;
use brolly_identity::{extract, webid};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::session_token;

/// XRPC's error body.
pub(crate) fn xrpc_error(status: StatusCode, error: &str, message: &str) -> Response {
    (status, Json(json!({"error": error, "message": message}))).into_response()
}

pub(crate) fn invalid_request(message: &str) -> Response {
    xrpc_error(StatusCode::BAD_REQUEST, "InvalidRequest", message)
}

pub(crate) fn not_found(message: &str) -> Response {
    xrpc_error(StatusCode::NOT_FOUND, "RecordNotFound", message)
}

fn auth_required(state: &AppState) -> Response {
    with_bearer_challenge(
        state,
        xrpc_error(
            StatusCode::UNAUTHORIZED,
            "AuthenticationRequired",
            "this method requires authentication",
        ),
    )
}

/// The draft's own discovery challenge on a 401 (stage 2, D): a client
/// starting from a hostname is told where the authorization server is, by the
/// protected-resource document chunk 3 landed. Appended rather than inserted,
/// so an RFC 9449 challenge already on the answer keeps the lead.
fn with_bearer_challenge(state: &AppState, mut response: Response) -> Response {
    let challenge = format!(
        "Bearer resource_metadata=\"https://{}/.well-known/oauth-protected-resource\"",
        state.base_domain
    );
    // Unreachable in practice: a configured base domain is header-safe. A
    // 401 without the challenge still beats a 200.
    if let Ok(value) = header::HeaderValue::from_str(&challenge) {
        response
            .headers_mut()
            .append(header::WWW_AUTHENTICATE, value);
    }
    response
}

/// RFC 9449's DPoP challenge for a presented-but-refused DPoP credential
/// (stage 2, D), with the fresh nonce the retry needs. Beside it, the draft's
/// discovery challenge — a client whose credential was refused may also need
/// to find the authorization server, and RFC 7235 allows one challenge per
/// scheme, so the two coexist. The body stays coarse — the machine-readable
/// detail is in the header, per RFC 9449 — so the response is shaped exactly
/// like any other auth-required answer apart from the headers.
fn dpop_challenge(state: &AppState, error: &str, description: &str) -> Response {
    let mut response = xrpc_error(
        StatusCode::UNAUTHORIZED,
        "AuthenticationRequired",
        "this method requires authentication",
    );
    // A description is a quoted string: any quote inside it is exchanged
    // rather than escaped, so an error message cannot break the challenge
    // apart — and `from_str` refuses anything a header cannot carry.
    let challenge = format!(
        "DPoP error=\"{error}\", error_description=\"{}\"",
        description.replace('"', "'")
    );
    // Unreachable in practice: the descriptions above are header-safe. The
    // nonce and the discovery challenge still teach the retry.
    if let Ok(value) = header::HeaderValue::from_str(&challenge) {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
    let mut response = with_bearer_challenge(state, response);
    let nonce = dpop::current_nonce(&state.dpop_nonce_secret, now());
    // Unreachable in practice: base64url is always a legal header value. A
    // 401 without the nonce still beats a 200.
    if let Ok(nonce) = header::HeaderValue::from_str(&nonce) {
        response
            .headers_mut()
            .insert(header::HeaderName::from_static("dpop-nonce"), nonce);
    }
    response
}

/// An authenticated answer is private to the requester (stage 2, D):
/// `Cache-Control: private` so no shared cache stores it, and `Vary:
/// Authorization` so none that could varies it by anything but the credential
/// that earned it — one member's authorized response must not reach another
/// from a cache.
pub(crate) fn private(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private"),
    );
    response.headers_mut().insert(
        header::VARY,
        header::HeaderValue::from_static("Authorization"),
    );
    response
}

/// The reference's own wire shape for a missing scope (stage 2, D):
/// `@atproto/oauth-scopes` throws `ScopeMissingError` (403, exposed) with
/// exactly this message. Not a 401 — the credential is authenticated; it is
/// the *grant* that is missing — and not an invented name or message either:
/// the client's recovery is keyed on the name, and a different one is a
/// protocol fork.
fn scope_missing(scope: &str) -> Response {
    xrpc_error(
        StatusCode::FORBIDDEN,
        "ScopeMissingError",
        &format!("Missing required scope \"{scope}\""),
    )
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// The lexicon's own name for a refresh token that is unknown or spent (2, A).
fn invalid_token(state: &AppState) -> Response {
    with_bearer_challenge(
        state,
        xrpc_error(
            StatusCode::UNAUTHORIZED,
            "InvalidToken",
            "this session token is invalid",
        ),
    )
}

/// The lexicon's own name for a refresh token past its expiry (2, A) — a
/// different answer than an invalid one, because a client's recovery differs:
/// re-login, not a retry.
fn expired_token(state: &AppState) -> Response {
    with_bearer_challenge(
        state,
        xrpc_error(
            StatusCode::UNAUTHORIZED,
            "ExpiredToken",
            "this session token has expired",
        ),
    )
}

fn internal_error() -> Response {
    xrpc_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError",
        "something went wrong serving this request",
    )
}

/// The lexicon's own error for a write whose compare-and-set did not hold
/// (1, C) — the shape `putRecord`/`applyWrites` define in atrium-api's
/// generated types: `error: "InvalidSwap"` with a message.
pub(crate) fn invalid_swap(message: &str) -> Response {
    xrpc_error(StatusCode::BAD_REQUEST, "InvalidSwap", message)
}

/// A write the spec's size limits refuse (1, B).
fn payload_too_large(message: &str) -> Response {
    xrpc_error(StatusCode::PAYLOAD_TOO_LARGE, "PayloadTooLarge", message)
}

/// A write whose compare-and-set lost the head after every retry (1, C).
///
/// The server-side retry makes this invisible to clients in the ordinary
/// race; what reaches here is a write that kept losing for three attempts
/// straight, which is contention a client should see rather have swallowed.
pub(crate) fn write_conflict() -> Response {
    xrpc_error(
        StatusCode::CONFLICT,
        "ConcurrentWrite",
        "the repository moved while this write was in flight",
    )
}

/// The write's dirty mark could not be recorded (stage 4c, H4): Postgres is
/// down, and so would the announcement be, so nothing is committed. A
/// `Retry-After` of a couple of seconds: an outage is not over sooner, and
/// nothing landed, so the same write is safe to send again.
pub(crate) fn unrecorded() -> Response {
    let mut response = xrpc_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "InternalServerError",
        "the write could not be recorded; try again",
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        axum::http::HeaderValue::from_static(UNRECORDED_RETRY_AFTER),
    );
    response
}

/// Seconds a client waits before resending a write [`unrecorded`] refused.
const UNRECORDED_RETRY_AFTER: &str = "2";

/// Apex-only, matching the endpoint the PLC document publishes.
pub(crate) fn wrong_host(state: &AppState, headers: &HeaderMap) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    extract::subdomain_user(host, &state.base_domain).is_some()
}

/// How a caller authenticated, narrowed to what the session surface asks
/// (2, B): the privilege matrix reads provenance, not identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallerKind {
    /// The dashboard's session cookie: a primary-password login, in a browser.
    Cookie,
    /// An ATProtocol OAuth token, DPoP-bound, carrying the scopes it was
    /// granted — what the scope gate reads (stage 2, D).
    Oauth { scopes: Vec<String> },
    /// A legacy session token through the primary password.
    PrimaryPassword,
    /// A legacy session token through an app password, carrying the one fact
    /// the privilege matrix reads: that password's `privileged` flag.
    AppPassword { privileged: bool },
}

/// The scopes an authenticated method asserts it needs (stage 2, D).
///
/// `atproto` is the base scope every token the profile issues carries;
/// `transition:generic` is the one write authority — repo writes and
/// `getServiceAuth` — is granted by.
const SCOPE_ATPROTO: &str = "atproto";
const SCOPE_TRANSITION_GENERIC: &str = "transition:generic";
const SCOPE_TRANSITION_CHAT: &str = "transition:chat.bsky";

impl CallerKind {
    /// The management half of the privilege matrix (2, B): app-password
    /// management is a primary-password action — the HTTP API spec's own
    /// sentence about what app passwords may not do — and a browser session
    /// cookie is one. OAuth tokens never manage app passwords: the profile's
    /// `transition:generic` explicitly excludes account management.
    pub(crate) fn may_manage_app_passwords(&self) -> bool {
        matches!(self, CallerKind::Cookie | CallerKind::PrimaryPassword)
    }

    /// The email half (2, B): primary sessions see the email fields, an
    /// app-password session only when its app password is privileged, and an
    /// OAuth token never — nothing in its grant says it may.
    fn may_see_email(&self) -> bool {
        match self {
            CallerKind::Cookie | CallerKind::PrimaryPassword => true,
            CallerKind::AppPassword { privileged } => *privileged,
            CallerKind::Oauth { .. } => false,
        }
    }

    /// The scope gate (stage 2, D): an OAuth token holds only the scopes it
    /// was granted; the cookie and legacy arms predate scopes and carry the
    /// full authority of a primary-password login.
    /// The chat half: direct messages need a full session, a privileged app
    /// password, or an OAuth grant of `transition:chat.bsky` — the
    /// reference's `isPrivilegedMethod` gate.
    fn may_use_chat(&self) -> bool {
        match self {
            CallerKind::Cookie | CallerKind::PrimaryPassword => true,
            CallerKind::AppPassword { privileged } => *privileged,
            CallerKind::Oauth { scopes } => scopes.iter().any(|s| s == SCOPE_TRANSITION_CHAT),
        }
    }

    fn has_scope(&self, scope: &str) -> bool {
        match self {
            CallerKind::Oauth { scopes } => scopes.iter().any(|granted| granted == scope),
            _ => true,
        }
    }
}

/// Who is making this call, and how they authenticated.
pub(crate) struct Caller {
    pub(crate) user: User,
    pub(crate) kind: CallerKind,
}

/// Who is making this call, and how they authenticated — or the refusal that
/// must become the response, ready-built. `Err` carries a `Response` because
/// the refusals have their own shapes (stage 2, D): the nonce and
/// `invalid_dpop_proof` challenges carry headers a generic `auth_required`
/// cannot. Every other refusal is still `auth_required`, built where it is
/// returned so no call site repeats it.
pub(crate) async fn caller(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
) -> Result<Caller, Response> {
    // The Authorization header, when there is one, carries the credential the
    // caller meant (extract's precedence): a DPoP-bound OAuth token, or the
    // legacy pair's access half.
    if let Some(authorization) = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        && let Some(credential) = extract::credential(Some(authorization), None)
    {
        match credential {
            // The DPoP arm is terminal (stage 2, D): a presented-but-refused
            // DPoP credential answers with its own challenge, so it no longer
            // falls to the cookie below — a browser session would only mask
            // what the client needs to fix.
            brolly_identity::Credential::Dpop { token, .. } => {
                return token_caller(state, headers, method, uri, &token).await;
            }
            // The legacy arm (2, A): the access half of an opaque pair, in its
            // own table. A Mastodon token lands here too, fails the lookup,
            // and falls to the cookie below — the refusal a presented-but-
            // unknown credential always got.
            brolly_identity::Credential::Bearer(token) => {
                if let Some(caller) = legacy_caller(state, &token).await {
                    return Ok(caller);
                }
            }
            brolly_identity::Credential::Session(_) => {}
        }
    }
    // The cookie fallback stays last (2, D): the browser dashboard and the
    // tests, as before this grew the token arms.
    let token = session_token(headers).ok_or_else(|| auth_required(state))?;
    let user = db::user_for_session(&state.pool, &token)
        .await
        .ok()
        .flatten()
        .filter(User::is_active)
        .ok_or_else(|| auth_required(state))?;
    Ok(Caller {
        user,
        kind: CallerKind::Cookie,
    })
}

/// The bearer arm of `caller` (2, A): a legacy access token, resolved against
/// its own table with the kind in the lookup — so a refresh token presented
/// here fails the query, not a check after it.
async fn legacy_caller(state: &AppState, token: &str) -> Option<Caller> {
    let grant = legacy::verify_access(&state.pool, token)
        .await
        .ok()
        .flatten()?;
    let user = db::find_by_id(&state.pool, grant.user_id)
        .await
        .ok()
        .flatten()
        .filter(User::is_active)?;
    let kind = match grant.app_password_id {
        None => CallerKind::PrimaryPassword,
        Some(_) => CallerKind::AppPassword {
            privileged: grant.privileged,
        },
    };
    Some(Caller { user, kind })
}

/// The DPoP arm of `caller` (stage 2, D), rebuilt in the order the spec
/// fixes: the proof first, then the grant.
///
/// **The proof is verified and spent before the token's grant is read.** The
/// proof binds to the presented token *string* — the `ath` claim — which the
/// `Authorization` header already carries, so nothing about the grant is
/// needed to check it, and an unknown token's proof is spent anyway:
/// fail-closed, the rule PAR already states. This closes the ordering hole
/// `identity/src/dpop.rs`'s module doc assigns here — a proof replayed
/// against a valid token, after being spent on an unknown one's request,
/// fails on the spend.
async fn token_caller(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    token: &str,
) -> Result<Caller, Response> {
    // 1. The proof, against this very request. A DPoP-bound token without one
    //    is a presented-but-refused credential: RFC 9449's challenge is the
    //    client's recovery.
    let Some(proof) = headers.get("dpop").and_then(|h| h.to_str().ok()) else {
        return Err(dpop_challenge(
            state,
            "invalid_dpop_proof",
            "a DPoP-bound token requires a DPoP proof on every request",
        ));
    };
    // 2. The request's own `htm`/`htu` (stage 2, D): the method and URL the
    //    client actually used — `https://{base}{path}` — not a hardcoded
    //    pair. The hardcoded `POST …/xrpc/` this replaces could never have
    //    matched `getServiceAuth`, a GET.
    let url = format!("https://{}{}", state.base_domain, uri.path());
    let at = now();
    // The ATProtocol profile requires nonces (stage 2, C): the current and
    // previous bucket's values are the ones a proof may carry.
    let accepted = dpop::accepted_nonces(&state.dpop_nonce_secret, at);
    let unspent = match dpop::verify(
        proof,
        method.as_str(),
        &url,
        Some(token),
        at,
        Some(&accepted),
    ) {
        Ok(unspent) => unspent,
        // The one refusal with its own error name (stage 2, C): the
        // client's recovery is a retry with the fresh nonce.
        Err(dpop::DpopError::NonceRequired) => {
            return Err(dpop_challenge(
                state,
                "use_dpop_nonce",
                "retry with a proof carrying this nonce in its nonce claim",
            ));
        }
        Err(e) => {
            tracing::warn!(error = %e, "an ATProtocol DPoP proof was refused");
            return Err(dpop_challenge(state, "invalid_dpop_proof", &e.to_string()));
        }
    };
    // 3. Spent before the grant is read (stage 2, D) — the ordering that
    //    closes the replay hole: whatever the grant lookup below says, this
    //    proof is dead. The spent proof's thumbprint is what the key binding
    //    below checks, so nothing needs the grant first.
    let spent = match unspent.spend(&state.pool, at).await {
        Ok(spent) => spent,
        Err(dpop::DpopError::Replayed) => {
            tracing::warn!("an ATProtocol DPoP proof was replayed");
            return Err(dpop_challenge(
                state,
                "invalid_dpop_proof",
                "this proof has already been used",
            ));
        }
        Err(dpop::DpopError::Storage(storage)) => {
            // Fail closed: a proof that cannot be recorded as spent must
            // not authorize anything.
            tracing::error!(error = %storage, "recording a DPoP proof failed");
            return Err(internal_error());
        }
        Err(e) => {
            tracing::warn!(error = %e, "an ATProtocol DPoP proof was refused");
            return Err(dpop_challenge(state, "invalid_dpop_proof", &e.to_string()));
        }
    };
    // 4. Only now the grant (stage 2, D): the token's own row, the key it was
    //    issued to, and the member it speaks for.
    let grant = brolly_atproto::oauth::verify_token(&state.pool, "access", token)
        .await
        .ok()
        .flatten();
    let Some(grant) = grant else {
        // The proof was spent above; the token is simply not one this server
        // issued, or no longer one it honors.
        return Err(auth_required(state));
    };
    if spent.thumbprint != grant.dpop_jkt {
        tracing::warn!("an ATProtocol token was presented by a key it was not issued to");
        return Err(dpop_challenge(
            state,
            "invalid_dpop_proof",
            "the proof's key is not the key this token was issued to",
        ));
    }
    let user = db::find_by_id(&state.pool, grant.user_id)
        .await
        .ok()
        .flatten()
        .filter(User::is_active);
    let Some(user) = user else {
        return Err(auth_required(state));
    };
    Ok(Caller {
        user,
        kind: CallerKind::Oauth {
            scopes: grant
                .scope
                .split(' ')
                .filter(|scope| !scope.is_empty())
                .map(str::to_string)
                .collect(),
        },
    })
}

/// Resolve a `repo` parameter — a DID or a handle — to a member.
///
/// Both are accepted because both appear in the wild, but they are not
/// equivalent: the DID is the identity and the handle is a rented alias for it
/// (D11), so a handle lookup is a convenience and a DID lookup is the truth.
///
/// **Every branch filters `is_active`, and none of them is redundant.** A
/// disabled account must be unreachable by *any* spelling of its address, and
/// the four branches are four separate lookups — dropping the filter from one
/// leaves a way in. This is the whole of moderation on the ATProto read path:
/// `getRecord`, `describeRepo` and `sync.getRepo` are unauthenticated, so
/// nothing downstream of here would catch it. The two write callers filter
/// their *caller* rather than their target, which is a different question.
async fn resolve_repo(state: &AppState, repo: &str) -> Option<User> {
    resolve_user(state, repo, true).await
}

/// Resolve a repo identifier to its member.
///
/// The one place every identifier form is accepted, and the one place the
/// `is_active` filter is decided: every repo surface refuses a takendown
/// member's data (`resolve_repo`), except `sync.getRepoStatus` — whose entire
/// job is to *report* the takedown to a crawler that already indexed the repo
/// (stage 3, A), and which therefore resolves without the filter.
async fn resolve_user(state: &AppState, repo: &str, active_only: bool) -> Option<User> {
    let found = |user: Option<User>| match active_only {
        true => user.filter(User::is_active),
        false => user,
    };

    // **DID forms first.** A handle check runs `strip_suffix(".<base>")`, and
    // `did:web:alice.brolly.test` ends in the base domain too — so ordering the
    // handle branch first silently turns every did:web into the nonsense
    // username `did:web:alice` and resolves nothing.
    if let Some(did) = repo.strip_prefix("did:plc:") {
        let row: Option<(uuid::Uuid,)> = sqlx::query_as("SELECT id FROM users WHERE did_plc = $1")
            .bind(format!("did:plc:{did}"))
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();
        return match row {
            Some((id,)) => found(db::find_by_id(&state.pool, id).await.ok().flatten()),
            None => None,
        };
    }

    // `did:web` is routing-only (D11), so it is resolved structurally from the
    // host rather than looked up.
    if let Some(host) = repo.strip_prefix("did:web:") {
        return match extract::subdomain_user(host, &state.base_domain) {
            Some(username) => found(
                db::find_by_username(&state.pool, &username)
                    .await
                    .ok()
                    .flatten(),
            ),
            None => None,
        };
    }

    // A handle: `alice.brolly.test`.
    if let Some(handle) = repo.strip_suffix(&format!(".{}", state.base_domain)) {
        return found(
            db::find_by_username(&state.pool, handle)
                .await
                .ok()
                .flatten(),
        );
    }
    // A custom handle (spec 2026-12-18, T15, R13).
    if repo.contains('.')
        && let Ok(Some(user)) = db::find_by_atproto_handle(&state.pool, repo).await
    {
        return found(Some(user));
    }

    // A bare username, which clients send more often than the spec suggests.
    found(db::find_by_username(&state.pool, repo).await.ok().flatten())
}

/// A member's repo, its blocks, and its signing key.
struct RepoHandle {
    user: User,
    blocks_for: std::sync::Arc<brolly_store::StoreManager>,
    /// The head this handle was opened at: the current head or the mirror,
    /// as the caller asked (stage 4c, H9).
    root: atrium_repo::Cid,
    /// That head's rev: the floor the new commit's rev must clear, and half
    /// of what the compare-and-set checks (1, C).
    rev: Tid,
    /// The pod head is absent, older than the mirror, or (for a reader that
    /// fell back) unreadable (stage 4c, H1). Until the recovery pass (stage
    /// 4c, Chunk 2) acts on it, it is only logged. A [`HeadSource::Mirror`]
    /// handle reports `false` because it never checked the pod, not because
    /// the pod is current.
    pod_behind: bool,
}

impl RepoHandle {
    /// `None` rather than a panic: this runs per request, and a member whose
    /// block directory cannot be opened should get a 500 rather than take the
    /// server down with them.
    ///
    /// `Option` rather than `Result<_, Response>` because a `Response` is a
    /// large `Err` variant to carry on every call, and the caller already knows
    /// which error it wants — [`storage_unavailable`].
    fn blocks(&self) -> Option<PodBlocks> {
        match self.blocks_for.repo_blocks(self.user.id) {
            Ok(blobs) => Some(PodBlocks::new(blobs)),
            Err(e) => {
                tracing::error!(error = %e, user = %self.user.id, "repo blocks unavailable");
                None
            }
        }
    }
}

fn storage_unavailable() -> Response {
    xrpc_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError",
        "repository storage is unavailable",
    )
}

/// The repository's move to `/~/at/` did not finish (stage 4c, H10), so the
/// write was refused before anything committed.
pub(crate) fn being_moved() -> Response {
    xrpc_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "InternalServerError",
        "this repository is being moved; try again shortly",
    )
}

/// Relocate an unrelocated pod before the old path writes to it (stage 4c,
/// H10), under the member lock the write already holds: `commit_write` runs
/// this inside its `finish_holding` task, so the lock is held until the
/// relocation completes even if the client goes. Otherwise the write's new
/// collection would get the default ACL under `/~/at/`, and relocation,
/// which never overwrites an ACL, would lose the member's customised one.
/// A failure (an unreadable repo record, a failed write, a pod head ahead)
/// refuses the write (503) before anything commits or is marked dirty; the
/// pass retries the relocation. A store with no guard installed is a
/// misconfiguration, not a move in progress: 500. A pod with nothing to lay
/// out (no repo, no storage root) is let through, as before Rollout 3.
async fn relocate_first(state: &AppState, user: &User) -> Result<(), Response> {
    let marked = state
        .stores
        .pod(user.id)
        .and_then(|pod| pod.read(|r| head::relocated(r)));
    match marked {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "the pod's layout can't be read before a write");
            return Err(storage_unavailable());
        }
    }
    match brolly_atproto::relocate::run(
        &state.pool,
        &state.stores,
        user,
        &state.base_domain,
        state.layout_cutover_ms,
    )
    .await
    {
        Ok(_) => Ok(()),
        // Nothing to lay out: no repo, or a pod with no storage root (or
        // another's). The write is answered as it was before Rollout 3, by
        // `perform_write` and the pod copy, rather than refused for ever.
        Err(
            e @ (brolly_atproto::relocate::RelocateError::NoRepo(_)
            | brolly_atproto::relocate::RelocateError::Store(brolly_store::StoreError::NoRoot)
            | brolly_atproto::relocate::RelocateError::NotThePodsRoot { .. }),
        ) => {
            tracing::warn!(
                error = %e,
                user = %user.id,
                username = %user.username,
                "a pod with nothing to relocate; the write goes ahead in the old layout"
            );
            Ok(())
        }
        Err(brolly_atproto::relocate::RelocateError::Store(brolly_store::StoreError::NoGuard)) => {
            tracing::error!(user = %user.id, "the stores have no ATProto guard installed; open them with open_stores");
            Err(storage_unavailable())
        }
        // `run` logged the failure, naming the member.
        Err(_) => Err(being_moved()),
    }
}

/// Which head a reader or a writer opens the repo at (stage 4c, H9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadSource {
    /// The current head: whichever of the pod head and the mirror has the
    /// higher rev (H1), with no fallback. Used by every write's base, so no
    /// write can fork the repo from a pod head that is ahead (Rollout 1), and
    /// none bases itself on a head it couldn't read: an unreadable pod head
    /// is a 500.
    Current,
    /// The current head, as [`HeadSource::Current`], for the `repo.*`
    /// readers, so a client reads back its own write. When the pod head
    /// can't be read, the reader serves the mirror's head instead and logs a
    /// warning: the mirror's head is an old answer but never a wrong one (a
    /// valid signed commit whose blocks exist).
    CurrentOrMirror,
    /// The mirror alone, `atproto_repos`. Used by the `sync.*` readers that
    /// relays and AppViews hit, which then never open the member's pod. It
    /// lags the pod only inside H4's window, and what it names is a valid
    /// signed commit whose blocks exist, so a lagging answer is old, never
    /// wrong.
    Mirror,
}

/// A member's pod head, read in one snapshot (a torn read could pair one
/// commit's root with the next one's rev). A root that isn't a CID is as
/// unreadable as a missing rev.
fn read_pod_head(
    state: &AppState,
    user: &User,
) -> Result<Option<head::PodHead>, brolly_store::StoreError> {
    let pod_head = state.stores.pod(user.id)?.read(|r| head::read(r))?;
    if let Some(pod_head) = &pod_head
        && pod_head.root.parse::<atrium_repo::Cid>().is_err()
    {
        return Err(brolly_store::StoreError::Invalid(format!(
            "the pod head's root {} is not a CID",
            pod_head.root
        )));
    }
    Ok(pod_head)
}

/// Open a member's repo at the head `source` names. No repo is a 404; a
/// database that can't say whether there is one is a 500. A pod that can't
/// be opened, or a pod head that doesn't parse, is a 500 for
/// [`HeadSource::Current`] (a write must never base itself on a head it
/// couldn't read) and the mirror's head for [`HeadSource::CurrentOrMirror`]
/// (a reader's old answer is never a wrong one). Answered on the wire by
/// [`WriteError::into_response`] ([`open_repo`]).
async fn open_handle(
    state: &AppState,
    user: User,
    source: HeadSource,
) -> Result<RepoHandle, WriteError> {
    let mirror = match state::load(&state.pool, user.id).await {
        Ok(Some(mirror)) => mirror,
        Ok(None) => return Err(WriteError::NoRepo),
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "the repo mirror could not be read");
            return Err(WriteError::Storage);
        }
    };
    let at = match source {
        HeadSource::Mirror => head::Current {
            root: mirror.root_cid,
            rev: mirror.rev,
            pod_behind: false,
        },
        HeadSource::Current | HeadSource::CurrentOrMirror => match read_pod_head(state, &user) {
            Ok(pod_head) => head::current(pod_head.as_ref(), &mirror),
            Err(e) if source == HeadSource::CurrentOrMirror => {
                tracing::warn!(
                    error = %e,
                    user = %user.id,
                    "the pod head could not be read; serving the mirror's head"
                );
                head::Current {
                    root: mirror.root_cid,
                    rev: mirror.rev,
                    pod_behind: true,
                }
            }
            Err(e) => {
                tracing::error!(error = %e, user = %user.id, "the pod head could not be read");
                return Err(WriteError::Storage);
            }
        },
    };
    let Ok(root) = at.root.parse() else {
        return Err(WriteError::RootUnreadable);
    };
    Ok(RepoHandle {
        user,
        blocks_for: std::sync::Arc::clone(&state.stores),
        root,
        rev: at.rev,
        pod_behind: at.pod_behind,
    })
}

/// [`open_handle`], answered as an XRPC error: what every reader calls.
async fn open_repo(
    state: &AppState,
    user: User,
    source: HeadSource,
) -> Result<RepoHandle, Response> {
    open_handle(state, user, source)
        .await
        .map_err(WriteError::into_response)
}

/// The member's signing key, typed: no key, a key store that couldn't say
/// (one-profile SPEC CONFLICT 4), or a key that doesn't parse.
pub(crate) async fn load_signing_key(
    state: &AppState,
    user: &User,
) -> Result<SigningKey, WriteError> {
    let stored = db::load_key(&state.pool, user.id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, user = %user.id, "the key store could not say whether there is a signing key");
            WriteError::KeyStore(e.to_string())
        })?;
    let Some((private, _)) = stored else {
        return Err(WriteError::NoKey);
    };
    SigningKey::from_bytes(&private).map_err(|e| {
        tracing::error!(error = %e, "loading a signing key failed");
        WriteError::KeyUnreadable
    })
}

pub(crate) async fn signing_key(state: &AppState, user: &User) -> Result<SigningKey, Response> {
    load_signing_key(state, user)
        .await
        .map_err(WriteError::into_response)
}

// --- reads --------------------------------------------------------------------

#[derive(Deserialize)]
pub struct GetRecordQuery {
    repo: String,
    collection: String,
    rkey: String,
    /// The version asked for. The repo holds only the current one, so a CID
    /// that is not it is a record this host does not have.
    cid: Option<String>,
}

/// `com.atproto.repo.getRecord`
pub async fn get_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<GetRecordQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Some(user) = resolve_repo(&state, &query.repo).await else {
        return not_found("could not resolve that repository");
    };
    let handle = match open_repo(&state, user, HeadSource::CurrentOrMirror).await {
        Ok(handle) => handle,
        Err(response) => return response,
    };

    let Some(blocks) = handle.blocks() else {
        return storage_unavailable();
    };
    match repo::get_record_entry(blocks, handle.root, &query.collection, &query.rkey).await {
        Ok(Some((cid, _)))
            if query
                .cid
                .as_deref()
                .is_some_and(|asked| asked != cid.to_string()) =>
        {
            not_found("no such record")
        }
        Ok(Some((cid, value))) => Json(json!({
            "uri": ingest::at_uri(
                &did_of(&handle.user, &state),
                &query.collection,
                &query.rkey,
            ),
            "cid": cid.to_string(),
            "value": value,
        }))
        .into_response(),
        Ok(None) => not_found("no such record"),
        Err(e) => invalid_request(&e.to_string()),
    }
}

/// The DID a repo is published under.
///
/// Falls back to `did:web` derived from the host when PLC registration has not
/// happened — D11 keeps `did:web` for routing, and a repo has to be addressable
/// before Phase 8 submits its `did:plc`.
pub(crate) fn did_of(user: &User, state: &AppState) -> String {
    user.did_plc
        .clone()
        .unwrap_or_else(|| format!("did:web:{}.{}", user.username, state.base_domain))
}

#[derive(Deserialize)]
pub struct ResolveHandleQuery {
    handle: String,
}

/// The member a handle names, if it names one here (stage 3, B).
///
/// A handle is a domain name, `{username}.{base}`, and nothing else: the
/// bare username `resolve_repo` tolerates for `repo` is not a handle, and a
/// port is not part of one. Case-insensitive, as DNS is. A takendown member's
/// handle resolves to nothing, as their repo does.
pub(crate) async fn member_by_handle(state: &AppState, handle: &str) -> Option<User> {
    if handle.contains(':') {
        return None;
    }
    // A custom handle (spec 2026-12-18, T15, R13), whatever the switch says.
    let user = match extract::subdomain_user(handle, &state.base_domain) {
        Some(username) => db::find_by_username(&state.pool, &username).await,
        None => db::find_by_atproto_handle(&state.pool, handle).await,
    };
    user.ok().flatten().filter(User::is_active)
}

/// `com.atproto.identity.resolveHandle` (stage 3, B): a member's handle to
/// their DID — `did:plc` once registered, the derived `did:web` before (D11).
///
/// A handle that does not resolve is this endpoint's normal outcome, not a
/// fault, so it is the reference's own `InvalidRequest` and message.
pub async fn resolve_handle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ResolveHandleQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    match member_by_handle(&state, &query.handle).await {
        Some(user) => Json(json!({"did": did_of(&user, &state)})).into_response(),
        None => invalid_request("Unable to resolve handle"),
    }
}

/// `app.bsky.actor.getPreferences` (stage 3, C): the member's preferences,
/// read from the document in their pod.
pub async fn get_preferences(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The reference's own gate: account state, asked for with the full scope.
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    let user = caller.user;
    let Ok(pod) = state.stores.pod(user.id) else {
        return private(storage_unavailable());
    };
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let items = match brolly_atproto::preferences::read(&pod.read_store(), &root) {
        Ok(items) => items,
        Err(e) => {
            // Not `[]`: a client reading none would write its defaults back
            // over the member's settings (stage 4b review).
            let document = brolly_atproto::preferences::document(&root);
            tracing::error!(error = %e, %document, "the member's preferences do not decode");
            return private(xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                &format!(
                    "your preferences document {document} does not decode ({e}); \
                     fix or delete it in your pod before setting preferences again"
                ),
            ));
        }
    };
    private(Json(json!({ "preferences": items })).into_response())
}

/// `app.bsky.actor.putPreferences` (stage 3, C): replace the member's
/// preferences — an LDP write to their pod, not a repo commit, so nothing
/// reaches the firehose.
pub async fn put_preferences(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    let user = caller.user;
    let Ok(input) = serde_json::from_slice::<Value>(&body) else {
        return private(invalid_request(
            "body must be a JSON object with preferences",
        ));
    };
    let items = match brolly_atproto::preferences::validate(&input) {
        Ok(items) => items,
        Err(e) => return private(invalid_request(&e.to_string())),
    };
    // A pod write like any other, so it counts against the member's quota.
    if !crate::pod::within_quota(&state, &user, body.len()).await {
        return private(xrpc_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "the pod is at its quota",
        ));
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return private(storage_unavailable());
    };
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    match pod.write(|w| brolly_atproto::preferences::write(w, &root, items)) {
        Ok(_) => private(StatusCode::OK.into_response()),
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "storing preferences failed");
            private(storage_unavailable())
        }
    }
}

#[derive(Deserialize)]
pub struct SyncQuery {
    did: String,
}

/// `com.atproto.sync.getRepo` — the whole repo as a CAR.
///
/// This is both the sync primitive and the member's data export, which is why
/// it is the same bytes rather than a separate "export" format that could
/// drift from what the network sees.
pub async fn get_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SyncQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Some(user) = resolve_repo(&state, &query.did).await else {
        return not_found("could not resolve that repository");
    };
    let handle = match open_repo(&state, user, HeadSource::Mirror).await {
        Ok(handle) => handle,
        Err(response) => return response,
    };

    let Some(blocks) = handle.blocks() else {
        return storage_unavailable();
    };
    match repo::export_car(blocks, handle.root).await {
        Ok(car) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/vnd.ipld.car")],
            car,
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "CAR export failed");
            xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "could not export the repository",
            )
        }
    }
}

/// Set a page's `cursor` only when there is a next page.
///
/// The lexicons declare `cursor` an optional *string*: absent means "last
/// page", and a strict validator (the reference's own) refuses `null` where a
/// string is declared — so the last page leaves the key out rather than
/// sending one.
fn with_cursor(page: &mut Value, cursor: Option<String>) {
    if let Some(cursor) = cursor {
        page["cursor"] = json!(cursor);
    }
}

#[derive(Deserialize)]
pub struct ListRecordsQuery {
    repo: String,
    collection: String,
    limit: Option<u32>,
    cursor: Option<String>,
    reverse: Option<bool>,
}

/// `com.atproto.repo.listRecords` (stage 3, A): a collection's records, in
/// `rkey` order, paged by cursor.
pub async fn list_records(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListRecordsQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Some(user) = resolve_repo(&state, &query.repo).await else {
        return not_found("could not resolve that repository");
    };
    let handle = match open_repo(&state, user, HeadSource::CurrentOrMirror).await {
        Ok(handle) => handle,
        Err(response) => return response,
    };
    // 1–100, the lexicon's own bounds; the default 50 is the reference's.
    let limit = match query.limit.unwrap_or(50) {
        1..=100 => query.limit.unwrap_or(50),
        _ => {
            return invalid_request("limit must be between 1 and 100");
        }
    };

    let Some(mut blocks) = handle.blocks() else {
        return storage_unavailable();
    };
    let did = did_of(&handle.user, &state);
    match repo::list_records(
        &mut blocks,
        handle.root,
        &query.collection,
        query.cursor.as_deref(),
        limit as usize,
        query.reverse.unwrap_or(false),
    )
    .await
    {
        Ok((records, cursor)) => {
            let mut page = json!({
                "records": records.iter().map(|record| json!({
                    "uri": ingest::at_uri(&did, &query.collection, &record.rkey),
                    "cid": record.cid.to_string(),
                    "value": record.value,
                })).collect::<Vec<_>>(),
            });
            with_cursor(&mut page, cursor);
            Json(page).into_response()
        }
        // A collection the grammar refuses is the caller's; anything else is
        // ours, and a 400 would tell the client to fix a request that was fine.
        Err(repo::RepoError::BadPath(e)) => invalid_request(&e),
        Err(e) => {
            tracing::error!(error = %e, "listing records failed");
            xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "could not read the repository",
            )
        }
    }
}

/// A real `com.atproto.repo.describeRepo` (stage 3, A): the collections the
/// repo actually holds, not the placeholder it always answered with.
#[derive(Deserialize)]
pub struct DescribeRepoQuery {
    repo: String,
}

pub async fn describe_repo(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DescribeRepoQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Some(user) = resolve_repo(&state, &query.repo).await else {
        return not_found("could not resolve that repository");
    };
    let did = did_of(&user, &state);
    let handle_name = crate::bluesky_account::handle_for(&user, &state.base_domain);

    let collections = match open_repo(&state, user, HeadSource::CurrentOrMirror).await {
        Ok(handle) => match handle.blocks() {
            // A walk that fails is a fault to surface, not an empty repo to
            // describe: an empty `collections` is a claim about the data.
            Some(mut blocks) => match repo::collections(&mut blocks, handle.root).await {
                Ok(collections) => collections,
                Err(e) => {
                    tracing::error!(error = %e, "listing a repo's collections failed");
                    return xrpc_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "InternalServerError",
                        "could not read the repository",
                    );
                }
            },
            None => return storage_unavailable(),
        },
        // A member with no repo yet: the honest description is the empty one,
        // not a 404 — the member resolves, and their repo simply holds nothing.
        Err(response) if response.status() == StatusCode::NOT_FOUND => Vec::new(),
        // The database could not be read: a fault to surface, not an empty
        // repo to describe.
        Err(response) => return response,
    };

    Json(json!({
        "handle": handle_name,
        "did": did,
        "didDoc": {
            "id": did,
            "alsoKnownAs": [format!("at://{handle_name}")],
        },
        "collections": collections,
        // The handle resolves to this DID on this host, which is what a
        // consumer checks before trusting the pairing.
        "handleIsCorrect": true,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct GetBlocksQuery {
    did: String,
    cids: Vec<String>,
}

/// `com.atproto.sync.getBlocks` (stage 3, A): the requested blocks that exist,
/// framed as a CAR with the repo's current root in its header.
pub async fn get_blocks(
    State(state): State<AppState>,
    headers: HeaderMap,
    // axum-extra's `Query`, not axum's: the lexicon's `cids` is a repeated
    // parameter (`cids=a&cids=b`), and `serde_urlencoded` cannot gather a
    // repeated key into a `Vec`. `serde_html_form` can.
    axum_extra::extract::Query(query): axum_extra::extract::Query<GetBlocksQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Some(user) = resolve_repo(&state, &query.did).await else {
        return not_found("could not resolve that repository");
    };
    let handle = match open_repo(&state, user, HeadSource::Mirror).await {
        Ok(handle) => handle,
        Err(response) => return response,
    };
    let Some(mut blocks) = handle.blocks() else {
        return storage_unavailable();
    };

    let mut cids = Vec::with_capacity(query.cids.len());
    for cid in &query.cids {
        match cid.parse() {
            Ok(cid) => cids.push(cid),
            Err(_) => return invalid_request("cids must be CIDs"),
        }
    }
    match repo::blocks_car(&mut blocks, handle.root, &cids).await {
        Ok(car) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/vnd.ipld.car")],
            car,
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "block CAR failed");
            xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "could not read the requested blocks",
            )
        }
    }
}

#[derive(Deserialize)]
pub struct SyncGetRecordQuery {
    did: String,
    collection: String,
    rkey: String,
}

/// `com.atproto.sync.getRecord`: one record with the blocks that prove it —
/// or prove its absence — against the current signed commit, as a CAR.
pub async fn sync_get_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SyncGetRecordQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Some(user) = resolve_repo(&state, &query.did).await else {
        return not_found("could not resolve that repository");
    };
    let handle = match open_repo(&state, user, HeadSource::Mirror).await {
        Ok(handle) => handle,
        Err(response) => return response,
    };
    let Some(blocks) = handle.blocks() else {
        return storage_unavailable();
    };
    match repo::record_proof_car(blocks, handle.root, &query.collection, &query.rkey).await {
        Ok(car) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/vnd.ipld.car")],
            car,
        )
            .into_response(),
        Err(repo::RepoError::BadPath(e)) => invalid_request(&e),
        Err(e) => {
            tracing::error!(error = %e, "record proof CAR failed");
            xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "could not read the record's proof",
            )
        }
    }
}

/// `/xrpc/_health`: the reference's liveness answer, `{version}`.
pub async fn health() -> Response {
    Json(json!({ "version": env!("CARGO_PKG_VERSION") })).into_response()
}

/// `com.atproto.sync.getLatestCommit` (stage 3, A): the repo's current root
/// and rev, off the mirror (stage 4c, H9): relays poll it, and it never
/// opens the pod.
pub async fn get_latest_commit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SyncQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Some(user) = resolve_repo(&state, &query.did).await else {
        return not_found("could not resolve that repository");
    };
    let handle = match open_repo(&state, user, HeadSource::Mirror).await {
        Ok(handle) => handle,
        Err(response) => return response,
    };
    // The lexicon names the head `cid`, not `commit`.
    Json(json!({
        "cid": handle.root.to_string(),
        "rev": handle.rev.as_str(),
    }))
    .into_response()
}

/// `com.atproto.sync.getRepoStatus` (stage 3, A): what happened to a repo a
/// crawler has already indexed. A takendown account is *reported*, not hidden
/// — the caller filter enforces takedowns everywhere it matters, and this is
/// the one endpoint whose job is to tell the network what happened.
pub async fn get_repo_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SyncQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    // No `is_active` filter: a takendown member still has a status, and it is
    // this one.
    let Some(user) = resolve_user(&state, &query.did, false).await else {
        return xrpc_error(
            StatusCode::BAD_REQUEST,
            "RepoNotFound",
            "could not find the repo",
        );
    };
    let active = user.is_active();
    let mut doc = json!({
        "did": did_of(&user, &state),
        "active": active,
    });
    if active {
        // The lexicon's `rev`: the repo's current rev, given only while
        // active. A member with no repo yet has none to give.
        if let Ok(Some(current)) = state::load(&state.pool, user.id).await {
            doc["rev"] = json!(current.rev.as_str());
        }
    } else {
        doc["status"] = json!("takendown");
    }
    Json(doc).into_response()
}

/// One row of `sync.listRepos` (stage 3, A): the member's DID, the repo's
/// head, and the rev the head carries.
#[derive(sqlx::FromRow)]
struct ListedRepo {
    did: String,
    head: String,
    rev: String,
    active: bool,
}

#[derive(Deserialize)]
pub struct ListReposQuery {
    limit: Option<u32>,
    cursor: Option<String>,
}

/// `com.atproto.sync.listRepos` (stage 3, A): every member with a repo,
/// ordered by DID — the enumeration a relay crawls with. The derived
/// `did:web` sorts beside the `did:plc`s because the DID expression is what
/// both order and cursor are computed on, in one place.
pub async fn list_repos(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListReposQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    // 1–1000, the lexicon's own bounds; the default 500 is the reference's.
    let limit = query.limit.unwrap_or(500);
    if !(1..=1000).contains(&limit) {
        return invalid_request("limit must be between 1 and 1000");
    }
    // The empty string sorts before every DID, so "no cursor" is the same
    // comparison as any other — one query shape, no special case. Both the
    // order and the cursor comparison are `COLLATE "C"`: byte order, the same
    // on every deployment whatever the database's locale.
    let cursor = query.cursor.unwrap_or_default();
    let base = state.base_domain.clone();

    let rows: Result<Vec<ListedRepo>, _> = sqlx::query_as(
        "SELECT COALESCE(u.did_plc, 'did:web:' || u.username || '.' || $3) COLLATE \"C\" AS did, \
                r.root_cid AS head, r.rev, u.status = 'active' AS active \
         FROM users u JOIN atproto_repos r ON r.user_id = u.id \
         WHERE COALESCE(u.did_plc, 'did:web:' || u.username || '.' || $3) COLLATE \"C\" > $1 \
         ORDER BY did LIMIT $2",
    )
    .bind(cursor)
    .bind((limit + 1) as i64)
    .bind(&base)
    .fetch_all(&state.pool)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "listing repos failed");
            return xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "could not list the repositories",
            );
        }
    };

    // limit + 1 fetched: the extra row is only the "there is more" signal.
    let more = rows.len() > limit as usize;
    let page: Vec<ListedRepo> = rows.into_iter().take(limit as usize).collect();
    let cursor = more
        .then(|| page.last().map(|repo| repo.did.clone()))
        .flatten();

    // A takendown member stays listed, reported as such — the same answer
    // `getRepoStatus` gives, so a relay that enumerates learns what a relay
    // that asks would.
    let mut body = json!({
        "repos": page.iter().map(|repo| {
            let mut entry = json!({
                "did": repo.did,
                "head": repo.head,
                "rev": repo.rev,
                "active": repo.active,
            });
            if !repo.active {
                entry["status"] = json!("takendown");
            }
            entry
        }).collect::<Vec<_>>(),
    });
    with_cursor(&mut body, cursor);
    Json(body).into_response()
}

// --- writes -------------------------------------------------------------------

/// Why the old path's write did not land, typed (one-profile spec, P2) so
/// `commit_built` can tell a permanent refusal from a transient one, and
/// a member with no repo from a store that couldn't say. `commit_write`
/// answers each exactly as before ([`WriteError::into_response`]).
#[derive(Debug)]
pub(crate) enum WriteError {
    /// The member has no repo row.
    NoRepo,
    /// The mirror, the pod head or the repo blocks could not be read.
    Storage,
    /// The head's root is not a CID.
    RootUnreadable,
    /// The member has no signing key.
    NoKey,
    /// The key store could not say whether there is a key. Answered as
    /// [`WriteError::NoKey`] (as before), but transient to `commit_built`.
    KeyStore(String),
    /// The stored key does not parse.
    KeyUnreadable,
    /// `swapCommit` named another head, or the head moved under it.
    SwapCommit,
    /// `repo::apply` refused.
    Refused(brolly_atproto::repo::RepoError),
    /// The dirty mark could not be written.
    Unrecorded,
    /// The head moved on every attempt.
    Concurrent,
    /// The advance failed after the mark: the write may have landed.
    MayHaveLanded,
    /// What a projected write reads could not be read: the pending row,
    /// the WebID or the record (one profile, P2); or what the media check
    /// reads, the blob index or the pod (stage 4d, P7).
    Unreadable(String),
}

impl WriteError {
    /// The XRPC answer `commit_write` gave before these were typed.
    pub(crate) fn into_response(self) -> Response {
        match self {
            WriteError::NoRepo => not_found("this repository does not exist"),
            WriteError::Storage => storage_unavailable(),
            WriteError::RootUnreadable => xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the stored repo root is unreadable",
            ),
            // A key store that couldn't say is answered as no key, as it
            // was before these were typed; `load_signing_key` logged it,
            // naming the member.
            WriteError::NoKey | WriteError::KeyStore(_) => {
                not_found("this repository has no signing key")
            }
            WriteError::KeyUnreadable => xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "signing key unavailable",
            ),
            WriteError::SwapCommit => {
                invalid_swap("swapCommit did not match the current repo commit")
            }
            WriteError::Refused(e) => write_refused(e),
            WriteError::Unrecorded => unrecorded(),
            WriteError::Concurrent => write_conflict(),
            WriteError::MayHaveLanded => xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the write did not finish and may have landed: check with getRecord before retrying",
            ),
            WriteError::Unreadable(why) => {
                tracing::error!(%why, "a write could not read what it builds from or checks against");
                storage_unavailable()
            }
        }
    }

    /// What `commit_built` makes of a refusal: no repo and no key are one
    /// outcome (P2); a record the gate refuses is permanent; the rest is
    /// transient.
    fn into_built(self) -> BuiltError {
        match self {
            WriteError::NoRepo | WriteError::NoKey => BuiltError::NoRepo,
            // Transient (SPEC CONFLICT 4): a retry may find the key.
            WriteError::KeyStore(why) => BuiltError::Failed(format!(
                "the key store could not say whether there is a signing key: {why}"
            )),
            WriteError::Refused(brolly_atproto::repo::RepoError::InvalidRecord(why)) => {
                BuiltError::Invalid(why)
            }
            other => BuiltError::Failed(format!("{other:?}")),
        }
    }
}

/// How many attempts a plain write gets before its conflict is surfaced (1, C).
pub(crate) const WRITE_ATTEMPTS: usize = 3;

/// What a write named as the head it must land against (1, C).
#[derive(Debug, Clone)]
pub(crate) enum HeadSwap {
    /// A plain write: the client named no prior state, so the server retries
    /// the whole write when the head moves first — optimistic concurrency,
    /// the reference PDS's own behaviour, and the difference between two tabs
    /// writing at once and a spurious failure in bsky.app.
    Plain,
    /// A swap write: the head must be exactly this commit. No retry, ever —
    /// the client bought exactly that answer.
    AtCommit(String),
}

/// A write as it landed: the applied batch and the head it replaced, which
/// is everything the announcement, the pod copy and the response need.
#[derive(Clone)]
struct Landed {
    applied: brolly_atproto::repo::Applied,
    /// The commit CID the head held before this write moved it.
    prev_cid: String,
    /// That head's rev. With `prev_cid`, the commit's base: the pod copy
    /// moves the pod head only from exactly this base (stage 4c, H4).
    prev_rev: Tid,
}

/// Perform a write against the head: open, apply, compare-and-set — and for
/// a plain write, do it all again from the new head when the head moved
/// first (1, C).
///
/// A retry re-signs against a root the client never saw, but the client
/// never *named* a root — it asked for a write, and got the commit that
/// landed. A swap write never retries: the client named the exact prior
/// state, and the mismatch is the answer `InvalidSwap`.
async fn perform_write(
    state: &AppState,
    user: &User,
    source: &Source,
    head: HeadSwap,
) -> Result<Performed, WriteError> {
    for attempt in 0..WRITE_ATTEMPTS {
        let handle = open_handle(state, user.clone(), HeadSource::Current).await?;
        if handle.pod_behind {
            tracing::debug!(
                user = %user.id,
                "the pod head is behind its mirror (or absent); catch-up brings it up"
            );
        }
        if let HeadSwap::AtCommit(expected) = &head
            && handle.root.to_string() != *expected
        {
            return Err(WriteError::SwapCommit);
        }

        let key = load_signing_key(state, user).await?;
        let Some(blocks) = handle.blocks() else {
            return Err(WriteError::Storage);
        };
        let (writes, seen) = match source {
            Source::Planned(writes) => (writes.clone(), None),
            // One profile (P2 steps 2–4), on this attempt's head: a retry
            // after a lost race rebuilds. A retry that builds `None` after an
            // earlier attempt marked the member dirty answers `Unchanged` and
            // leaves that row for the pass (practically unreachable under the
            // lock: the race lost is the compare-and-set, and the winner
            // would have to commit exactly the projection).
            Source::Built(build) => {
                let Some(reading_blocks) = handle.blocks() else {
                    return Err(WriteError::Storage);
                };
                let reading = read_current(state, user, reading_blocks, handle.root)
                    .await
                    .map_err(WriteError::Unreadable)?;
                match reading.build(*build).map_err(WriteError::Refused)? {
                    None => return Ok(Performed::Unchanged(reading.seen)),
                    Some(write) => {
                        #[cfg(feature = "test-hooks")]
                        crate::record_write::seam::run_after_build(user.id).await;
                        (vec![write], reading.seen)
                    }
                }
            }
        };
        // Media (stage 4d, P7): every blob ref names a blob the pod holds
        // for it, checked under the lock, before anything is committed.
        if state.media_sync {
            crate::media::verify_writes(state, user, &writes, crate::record_write::Author::Owner)
                .await
                .map_err(|e| match e {
                    crate::media::VerifyError::Refused(e) => WriteError::Refused(e),
                    crate::media::VerifyError::Internal(why) => WriteError::Unreadable(why),
                })?;
        }
        let applied = brolly_atproto::repo::apply(blocks, handle.root, &key, writes, &handle.rev)
            .await
            .map_err(WriteError::Refused)?;

        // The books (stage 4c, H4): the member is marked dirty before the
        // commit, so a commit whose announcement or pod copy is then lost is
        // one the recovery pass finds. Here rather than before the loop, so a
        // write the gate or `apply` refuses leaves no row; one refused after
        // this (a lost race) leaves its row, which the pass deletes.
        // Idempotent across the retries.
        if let Err(e) = brolly_atproto::books::mark_dirty(&state.pool, user.id).await {
            tracing::error!(error = %e, user = %user.id, "marking a write dirty failed; refusing it");
            return Err(WriteError::Unrecorded);
        }

        // Compare-and-set: the head moves only from the root this write read,
        // and only forward in rev (1, C).
        match state::advance(
            &state.pool,
            user.id,
            &handle.root.to_string(),
            &applied.commit.to_string(),
            &applied.rev,
        )
        .await
        {
            Ok(_) => {
                return Ok(Performed::Landed(
                    Box::new(Landed {
                        applied,
                        prev_cid: handle.root.to_string(),
                        prev_rev: handle.rev.clone(),
                    }),
                    seen,
                ));
            }
            Err(state::AdvanceError::Conflict) => {
                if matches!(head, HeadSwap::Plain) && attempt + 1 < WRITE_ATTEMPTS {
                    // Re-read the head, re-apply the ops to the new root,
                    // re-sign — minted past the new head's rev (1, C).
                    continue;
                }
                return Err(if matches!(head, HeadSwap::Plain) {
                    WriteError::Concurrent
                } else {
                    WriteError::SwapCommit
                });
            }
            // The advance may have committed with only its acknowledgement
            // lost; the member is marked dirty, so the recovery pass repairs
            // whichever it was (stage 4c, H4). The client can't know either,
            // so it is told what `settle` tells a write that may have landed.
            Err(e) => {
                tracing::error!(error = %e, user = %user.id, "advancing the repo failed after a write");
                return Err(WriteError::MayHaveLanded);
            }
        }
    }
    Err(WriteError::Concurrent)
}

/// A refused write, as the lexicon spells the refusal (1, B).
pub(crate) fn write_refused(e: brolly_atproto::repo::RepoError) -> Response {
    match e {
        brolly_atproto::repo::RepoError::InvalidSwap(_) => invalid_swap(&e.to_string()),
        brolly_atproto::repo::RepoError::TooLarge(_) => payload_too_large(&e.to_string()),
        brolly_atproto::repo::RepoError::Signing(m) => {
            tracing::error!(error = %m, "signing a commit failed");
            xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the commit could not be signed",
            )
        }
        brolly_atproto::repo::RepoError::Lexicon(m) => {
            tracing::error!(error = %m, "a vendored lexicon could not judge a record");
            xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the record could not be validated",
            )
        }
        // A blob ref the member may not write (stage 4d, P7): the
        // reference's three named 400s.
        brolly_atproto::repo::RepoError::Blob(why) => {
            xrpc_error(StatusCode::BAD_REQUEST, why.error(), &why.to_string())
        }
        _ => invalid_request(&e.to_string()),
    }
}

/// Announce a landed commit through the books and hand the event to attached
/// consumers (stage 4c, H4). `true` when it took the `#commit` branch — the
/// commit followed the announced history — and the transaction committed.
///
/// `announce_in` reads the mirror `FOR UPDATE`: a `#commit` when
/// `announced_rev` equals this write's base, otherwise one `#sync` at this
/// commit, so a write can't paper over an earlier lost announcement. The
/// event and `announced_rev` commit together, before the broadcast: a
/// consumer that misses the broadcast resumes from the log, but an event
/// broadcast and never logged is invisible to anyone who reconnects. The
/// append is the transaction's last statement and it commits at once, so the
/// log's append lock is held no longer than that.
///
/// The broadcast is the **fast path**, not the correctness mechanism (1, G):
/// the notify riding the transaction is what the shared listener turns into a
/// rebroadcast; the duplicate is absorbed by the consumer's seq dedupe.
///
/// A failure here does not fail the write. The commit already landed, and
/// refusing a successful write because its announcement failed would be the
/// worse outcome: the log is repairable, a rejected write the client
/// believes failed is not. The member stays dirty, and the recovery pass
/// announces what landed with one `#sync` at the head.
///
/// The books' refusals are failures here too, never retried. Under the
/// member's lock neither should happen. `Stale`: `state::advance` just
/// moved the mirror to exactly this commit, past every rev announced (only
/// the books move `announced_rev`, always with the mirror and under the
/// same lock), so it means something outside this process moved the books.
/// `BaseMismatch`: the head's rev the write read should be the rev in its
/// base commit's own block (the commit's `since`), so it means the head's
/// rev and its root disagree. Either way nothing was appended and the
/// mirror is ahead of `announced_rev`, so the row stays and the pass's
/// `#sync` at the head is the announcement.
async fn announce(state: &AppState, user: &User, landed: &Landed) -> bool {
    let did = did_of(user, state);
    let applied = &landed.applied;
    let commit_cid = applied.commit.to_string();
    let prev_data = applied.prev_data.to_string();
    let commit = brolly_atproto::firehose::NewCommit {
        did: &did,
        commit_cid: &commit_cid,
        prev_cid: Some(&landed.prev_cid),
        rev: &applied.rev,
        since_rev: Some(&applied.since_rev),
        prev_data: Some(&prev_data),
        ops: applied
            .ops
            .iter()
            .map(|op| brolly_atproto::firehose::NewOp {
                action: op.action,
                path: op.path.clone(),
                record_cid: op.record_cid.as_ref().map(atrium_repo::Cid::to_string),
                prev_cid: op.prev_cid.as_ref().map(atrium_repo::Cid::to_string),
            })
            .collect(),
    };
    let announced = async {
        let mut tx = state.pool.begin().await?;
        let announced =
            brolly_atproto::books::announce_in(&mut tx, user.id, &landed.prev_rev, &commit).await?;
        tx.commit().await?;
        Ok::<_, brolly_atproto::books::Error>(announced)
    }
    .await;
    match announced {
        Ok(announced) => {
            let in_order = matches!(announced, brolly_atproto::books::Announced::Commit(_));
            // `send` fails only when nobody is listening, which is normal.
            let _ = state.commits.send(announced.into_event());
            in_order
        }
        // Told apart for the operator: a refusal is the books' invariant
        // breached (something moved them, or a head's rev and root disagree),
        // which the pass papers over but someone should look at; the rest is
        // an outage, or a member deleted mid-write.
        Err(
            e @ (brolly_atproto::books::Error::Stale { .. }
            | brolly_atproto::books::Error::BaseMismatch { .. }),
        ) => {
            tracing::error!(
                error = %e,
                user = %user.id,
                rev = applied.rev.as_str(),
                "the books refused the announcement, an invariant breach; the member stays dirty and the recovery pass announces the head"
            );
            false
        }
        Err(e @ brolly_atproto::books::Error::NoRepo) => {
            tracing::warn!(
                error = %e,
                user = %user.id,
                rev = applied.rev.as_str(),
                "the member's repo is gone; nothing to announce"
            );
            false
        }
        Err(e @ brolly_atproto::books::Error::Db(_)) => {
            tracing::error!(
                error = %e,
                user = %user.id,
                rev = applied.rev.as_str(),
                "announcing a commit failed; the member stays dirty and the recovery pass announces it"
            );
            false
        }
    }
}

/// And into the pod: each op is its resource, `/~/at/{collection}/{rkey}`
/// (stage 4b, H1–H3; stage 4c, H0), written and removed through the store
/// guard's record writers, all of them in **one** `Pod::write` (stage 4c,
/// Rollout 1), so the pod head can never claim ops that didn't land.
///
/// A create or update puts the committed record (stage 4a, H1) as the
/// resource, with the collection's ACL if its container is new, and the
/// canonical triples in the profile document. A delete removes the
/// resource, its own `.acl`/`.meta` and its containment. A resource the
/// pod no longer holds (a lost copy) is no error.
///
/// The copy lands only on a pod head at the commit's base
/// (`landed.prev_cid`, `landed.prev_rev`) (H4), read first inside the same
/// write. An absent or older head means the pod is already behind: the
/// copy lands **nothing**, records or head, and the dirty row stays for the
/// recovery pass, whose resync rewrites the pod whole (H10). Landing the
/// records anyway would leave the pod holding something neither its head
/// nor the mirror names (a record created while behind, then deleted by a
/// copy that failed), which the one write path's catch-up, a diff of the
/// two heads, could never see. Best effort until the one write path: the
/// repo is what the network syncs, so a failure is logged and leaves the
/// pod behind, which the recovery pass repairs (stage 4c, H4).
///
/// Answers whether the copy landed: the commit's records and the pod head
/// together, which is all or nothing.
///
/// `projection`: a projected write's copy (one profile, part e, P2): its
/// record is put without the canonical step, so it never reaches the WebID.
async fn ingest_written(state: &AppState, user: &User, landed: &Landed, projection: bool) -> bool {
    let pod = match state.stores.pod(user.id) {
        Ok(pod) => pod,
        Err(e) => {
            tracing::error!(
                error = %e,
                user = %user.id,
                "the pod is unavailable after a repo write"
            );
            return false;
        }
    };
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let webid = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);
    // Media (stage 4d, P7): the landing grants the uploads it names.
    let media = state.media_sync;
    let applied = &landed.applied;
    let commit = applied.commit.to_string();
    // The op the copy is on, so a failure names where it stopped. `None`
    // past the loop: the head, or the commit itself.
    let mut at_op: Option<&str> = None;
    let copied = ingest::in_one_write(&pod, |w| {
        // An unreadable pod head is an error here, which aborts the copy.
        // Under the member lock it can't happen: `open_repo` read this same
        // head moments earlier with `HeadSource::Current`, and a head it
        // couldn't read would have refused the write.
        let at_base = head::read(&*w)?.is_some_and(|pod_head| {
            pod_head.root == landed.prev_cid && pod_head.rev == landed.prev_rev
        });
        if !at_base {
            return Ok(false);
        }
        for op in &applied.ops {
            at_op = Some(op.path.as_str());
            let Some((collection, rkey)) = op.path.split_once('/') else {
                return Err(ingest::IngestError::NotARecordResource(op.path.clone()));
            };
            let resource = ingest::resource_iri(&root, collection, rkey);
            match (op.action, op.record.as_ref()) {
                (brolly_atproto::firehose::Action::Delete, _) => {
                    ingest::remove_resource(w, &root, &resource)?;
                }
                (_, Some(committed)) => {
                    let record = brolly_atproto::data_model::to_json(committed);
                    // One profile (part e, P3): with the switch on, the
                    // owner's profile/self replaces the WebID's name and bio
                    // rather than adding beside them. A projected write's
                    // record is the WebID's own copy (P2, Decision D).
                    if projection {
                        ingest::write_resource(w, &record, &resource, &webid, media)?;
                    } else if state.profile_sync && op.path == brolly_atproto::profile::SELF_PATH {
                        ingest::ingest_profile(w, &record, &resource, &webid, &document, media)?;
                    } else {
                        ingest::ingest(w, &record, &resource, &webid, &document, media)?;
                    }
                }
                // Unreachable through the `PlannedWrite` constructors; refused
                // rather than skipped, so the head never claims it.
                (_, None) => {
                    return Err(ingest::IngestError::Store(
                        brolly_store::StoreError::Invalid(format!(
                            "{resource}: a create or update landed without its record"
                        )),
                    ));
                }
            }
        }
        at_op = None;
        head::write(w, &commit, &applied.rev)?;
        Ok(true)
    });
    match copied {
        Ok(true) => true,
        Ok(false) => {
            tracing::warn!(
                user = %user.id,
                rev = applied.rev.as_str(),
                "the pod head was not at this commit's base: the pod is behind, so the copy lands nothing and the recovery pass catches it up"
            );
            false
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                user = %user.id,
                rev = applied.rev.as_str(),
                op = at_op.unwrap_or("(the pod head, or the commit)"),
                ops = applied.ops.len(),
                "the pod copy did not follow a repo write: its records and head are behind the repo"
            );
            false
        }
    }
}

/// The write endpoints' shared answer: auth, the target check, and then the
/// write itself — landed, announced, and ingested.
///
/// One write at a time per member, end to end (stage 4b, H6): the member's
/// lock is held from before the commit until the pod copy is written, so
/// the pod sees one member's writes in commit order. The compare-and-set
/// inside `perform_write` stays; with the lock it guards `swapCommit`'s and
/// `swapRecord`'s checks. Quota first (H8), then the member's lock (H6).
///
/// When the switch is on (`AppState::one_write_path`, stage 4c), the write
/// goes through `record_write`'s one sequence instead, which takes the
/// member's lock itself. Either way the answer is the applied batch.
pub(crate) async fn commit_write(
    state: &AppState,
    user: &User,
    writes: Vec<brolly_atproto::repo::PlannedWrite>,
    head: HeadSwap,
    incoming: usize,
) -> Result<brolly_atproto::repo::Applied, Response> {
    // Records are pod data, so a write that adds one counts against the
    // member's quota, measured with the request body's size, as
    // putPreferences is (stage 4b, H8). Deletes are never refused. Before
    // the lock: a refusal waits on nobody.
    if writes.iter().any(|write| !write.is_delete())
        && !crate::pod::within_quota(state, user, incoming).await
    {
        return Err(xrpc_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "the pod is at its quota",
        ));
    }
    // Stage 4c: the one sequence, when the switch is on (Decision G). It
    // takes the member's lock itself (H3 step 2), and relocates first.
    if state.one_write_path {
        let swap_commit = match head {
            HeadSwap::AtCommit(cid) => Some(cid),
            HeadSwap::Plain => None,
        };
        return crate::record_write::write(state, user, writes, swap_commit)
            .await
            .map(|written| written.applied);
    }
    let serial = state.member_locks.lock(user.id).await;
    // From here the write runs in its own task, holding the member's lock
    // to the end (H6): the commit, its announcement and its pod copy. A
    // client that disconnects drops this handler's future; were the commit
    // in that future, a disconnect after Postgres committed the head but
    // before the future resumed would lose the announcement and the pod
    // copy. The handler still waits, so the response follows the pod copy.
    // `committed` carries the landed write out as soon as the head has
    // moved, so a task that fails after that still answers what landed.
    let (tell, committed) = tokio::sync::oneshot::channel();
    let (state, user) = (state.clone(), user.clone());
    let joined = crate::member_locks::finish_holding(serial, async move {
        // An unrelocated pod moves to /~/at/ first (stage 4c, H10).
        relocate_first(&state, &user).await?;
        let landed = match perform_write(&state, &user, &Source::Planned(writes), head).await {
            Ok(Performed::Landed(landed, _)) => *landed,
            // A planned write never builds "unchanged".
            Ok(Performed::Unchanged(_)) => {
                return Err(
                    WriteError::Unreadable("a planned write built nothing".into()).into_response(),
                );
            }
            Err(e) => return Err(e.into_response()),
        };
        let _ = tell.send(landed.clone());
        // Media (stage 4d, P7): the index follows the head, right after it
        // moved, in its own transaction.
        if state.media_sync {
            crate::media::index_landed(&state, &user, &landed.applied, &landed.prev_rev).await;
        }
        let in_order = announce(&state, &user, &landed).await;
        let copied = ingest_written(&state, &user, &landed, false).await;
        // The old path announces before its pod copy, so its row comes off
        // only after both, in its own statement, and only when the
        // announcement was the commit's own #commit and the copy moved the
        // pod head (H4). A #sync, a lost or refused announcement or a pod
        // left behind keep it for the recovery pass. Still under the
        // member's lock, so no later write of theirs can have marked the
        // row this clears.
        if in_order
            && copied
            && let Err(e) = brolly_atproto::books::clear_dirty(&state.pool, user.id).await
        {
            tracing::warn!(
                error = %e,
                user = %user.id,
                "clearing a write's dirty mark failed; the recovery pass clears it"
            );
        }
        Ok(landed)
    })
    .await;
    settle(joined, committed).map(|landed| landed.applied)
}

/// The answer to a write whose task has ended (H6).
///
/// A task that failed — it panicked — after the head moved still answers
/// the commit that landed, because a 500 there would invite the client to
/// retry a write that is already in the repo: the announcement or the pod
/// copy may be missing, which is logged, and the recovery pass repairs
/// both (stage 4c, H4). A task that failed before anything
/// is known to have landed answers 500, saying the write may have landed and
/// to check with getRecord before retrying.
// The same `Result<_, Response>` `commit_write` returns; the lint fires
// here only because this one is not `async`.
#[allow(clippy::result_large_err)]
fn settle<T>(
    joined: Result<Result<T, Response>, tokio::task::JoinError>,
    mut committed: tokio::sync::oneshot::Receiver<T>,
) -> Result<T, Response> {
    let failure = match joined {
        Ok(answer) => return answer,
        Err(failure) => failure,
    };
    if let Ok(landed) = committed.try_recv() {
        tracing::error!(
            error = %failure,
            "a committed write's follow-through did not finish: its announcement or pod copy may be missing; the recovery pass repairs them"
        );
        return Ok(landed);
    }
    tracing::error!(error = %failure, "a write's task did not finish; it may have committed");
    Err(xrpc_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError",
        "the write did not finish and may have landed: check with getRecord before retrying",
    ))
}

// --- one profile's projected write (stage 4c, part e, P2) ------------------------

/// What a projected write's builder is shown, under the member lock: the
/// WebID's profile, and the current `profile/self` record and its CID at
/// the commit's base.
pub(crate) struct Current<'a> {
    pub(crate) profile: &'a brolly_solid::profile::Profile,
    pub(crate) record: Option<&'a Value>,
    pub(crate) cid: Option<atrium_repo::Cid>,
    /// With media on (stage 4d, P8), the blob refs the WebID's profile
    /// pictures project to; `None` with it off, which leaves the record's
    /// `avatar` and `banner` as they are.
    pub(crate) media: Option<&'a ProjectedMedia>,
}

/// The record's `avatar` and `banner` as the WebID projects them (P8): a
/// blob ref, or `None` to remove the field.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProjectedMedia {
    pub(crate) avatar: Option<Value>,
    pub(crate) banner: Option<Value>,
}

/// Builds the write from what is current. `Ok(None)` is "unchanged"; an
/// error is the lexicon gate refusing the record (SPEC CONFLICT 1).
pub(crate) type Build =
    fn(
        Current<'_>,
    ) -> Result<Option<brolly_atproto::repo::PlannedWrite>, brolly_atproto::repo::RepoError>;

/// The pending row's `marked_at` as a projected write read it, before it
/// read the WebID (P4). `None`: there was no row.
pub(crate) type Seen = Option<time::OffsetDateTime>;

/// How a projected write ended, when nothing refused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Built {
    Unchanged(Seen),
    Written(Seen),
    /// The member is dirty: nothing was written (P3, "Why publish defers").
    Deferred,
}

/// Why a projected write did not land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BuiltError {
    /// No repo row, or no signing key.
    NoRepo,
    /// The record no longer validates: no retry fixes it.
    Invalid(String),
    /// Anything else; a retry may.
    Failed(String),
}

/// P2 steps 2 and 3: the pending mark, then the WebID, then the record and
/// its CID at `root`.
pub(crate) struct Reading {
    pub(crate) seen: Seen,
    profile: brolly_solid::profile::Profile,
    media: Option<ProjectedMedia>,
    record: Option<(atrium_repo::Cid, Value)>,
}

impl Reading {
    /// P2 step 4.
    pub(crate) fn build(
        &self,
        build: Build,
    ) -> Result<Option<brolly_atproto::repo::PlannedWrite>, brolly_atproto::repo::RepoError> {
        build(Current {
            profile: &self.profile,
            record: self.record.as_ref().map(|(_, value)| value),
            cid: self.record.as_ref().map(|(cid, _)| *cid),
            media: self.media.as_ref(),
        })
    }
}

/// Read what a projected write builds from, in P2's order. Both write
/// paths call it under the member lock.
pub(crate) async fn read_current(
    state: &AppState,
    user: &User,
    blocks: PodBlocks,
    root: atrium_repo::Cid,
) -> Result<Reading, String> {
    let seen = brolly_atproto::profile_pending::marked_at(&state.pool, user.id)
        .await
        .map_err(|e| format!("the pending row did not read: {e}"))?;
    let id = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);
    let storage = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let (profile, media) = state
        .stores
        .pod(user.id)
        .and_then(|pod| {
            pod.read(|r| {
                let profile = brolly_solid::profile::read(r, &id, &document);
                // Media (stage 4d, P8), in the same snapshot as the profile.
                let media = if state.media_sync {
                    let targets = brolly_atproto::profile::media_targets(r, &id, &document)?;
                    let project = |target: Option<String>, field: &str| {
                        target.and_then(|t| {
                            let held = |target: &str| {
                                state.instance_moderation
                                    && brolly_solid::hold::is_held_iri(r, &storage, target)
                            };
                            match brolly_atproto::profile::media_ref_unless(r, &t, &storage, &held) {
                                Ok(blob) => Some(blob.to_value()),
                                Err(why) => {
                                    tracing::info!(user = %user.id, field, target = %t, reason = ?why, "a profile picture is not projected to Bluesky");
                                    None
                                }
                            }
                        })
                    };
                    Some(ProjectedMedia {
                        avatar: project(targets.avatar, "avatar"),
                        banner: project(targets.banner, "banner"),
                    })
                } else {
                    None
                };
                Ok((profile, media))
            })
        })
        .map_err(|e| format!("the WebID did not read: {e}"))?;
    let record = brolly_atproto::repo::get_record_entry(
        blocks,
        root,
        brolly_atproto::profile::COLLECTION,
        brolly_atproto::profile::RKEY,
    )
    .await
    .map_err(|e| format!("the profile record did not read: {e}"))?;
    Ok(Reading {
        seen,
        profile,
        media,
        record,
    })
}

/// What the old path writes: the request's writes, or a builder run on
/// each attempt's head.
enum Source {
    Planned(Vec<brolly_atproto::repo::PlannedWrite>),
    Built(Build),
}

/// How `perform_write` ended, when nothing refused it.
enum Performed {
    /// Boxed for `clippy::large_enum_variant`, as `record_write::Outcome`.
    Landed(Box<Landed>, Seen),
    Unchanged(Seen),
}

/// A projected write of `profile/self` (P2): one entry, both write paths.
/// It takes the member lock as `commit_write` does; under it the dirty row
/// is read once (after `relocate_first` on the old path), then on every
/// attempt the pending mark, the WebID and the record, then `build`. No
/// quota check: the record copies data the pod already holds. The copy's
/// canonical step is off, so the record is never re-read into the WebID.
pub(crate) async fn commit_built(
    state: &AppState,
    user: &User,
    build: Build,
) -> Result<Built, BuiltError> {
    if state.one_write_path {
        return crate::record_write::projected(state, user, build).await;
    }
    let serial = state.member_locks.lock(user.id).await;
    let (tell, mut committed) = tokio::sync::oneshot::channel::<Seen>();
    let (state, user) = (state.clone(), user.clone());
    let joined = crate::member_locks::finish_holding(serial, async move {
        if relocate_first(&state, &user).await.is_err() {
            return Err(BuiltError::Failed(
                "the pod could not be relocated first".into(),
            ));
        }
        match brolly_atproto::books::is_dirty(&state.pool, user.id).await {
            Ok(true) => return Ok(Built::Deferred),
            Ok(false) => {}
            Err(e) => {
                return Err(BuiltError::Failed(format!(
                    "the dirty row did not read: {e}"
                )));
            }
        }
        let (landed, seen) =
            match perform_write(&state, &user, &Source::Built(build), HeadSwap::Plain).await {
                Ok(Performed::Unchanged(seen)) => return Ok(Built::Unchanged(seen)),
                Ok(Performed::Landed(landed, seen)) => (*landed, seen),
                Err(e) => return Err(e.into_built()),
            };
        let _ = tell.send(seen);
        // Media (stage 4d, P7): as commit_write's index step.
        if state.media_sync {
            crate::media::index_landed(&state, &user, &landed.applied, &landed.prev_rev).await;
        }
        let in_order = announce(&state, &user, &landed).await;
        let copied = ingest_written(&state, &user, &landed, true).await;
        // As commit_write clears its row.
        if in_order
            && copied
            && let Err(e) = brolly_atproto::books::clear_dirty(&state.pool, user.id).await
        {
            tracing::warn!(error = %e, user = %user.id, "clearing a projected write's dirty mark failed; the recovery pass clears it");
        }
        Ok(Built::Written(seen))
    })
    .await;
    match joined {
        Ok(answer) => answer,
        Err(failure) => match committed.try_recv() {
            Ok(seen) => {
                tracing::error!(error = %failure, "a committed projected write's follow-through did not finish; the recovery pass repairs it");
                Ok(Built::Written(seen))
            }
            Err(_) => Err(BuiltError::Failed(format!(
                "the projected write's task did not finish: {failure}"
            ))),
        },
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRecord {
    repo: Option<String>,
    collection: String,
    rkey: Option<String>,
    record: Value,
    swap_commit: Option<String>,
    /// The lexicons' `validate`: true refuses an unknown lexicon; absent or
    /// false still validates a known one (stage 4a, Decision E).
    validate: Option<bool>,
}

/// `com.atproto.repo.createRecord`.
///
/// Creates, never replaces: an occupied path is `InvalidSwap` before
/// anything is signed. The rkey is minted as a TID when the caller supplies
/// none; a supplied one is validated against the lexicon's grammar (1, B).
///
/// Writes land in **both** places, and that is the point: the repo is what the
/// network syncs, and the pod is what every other protocol reads (D7's faithful
/// layer). A record in one and not the other is a member whose data exists for
/// some readers and not others.
async fn create_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The scope gate (stage 2, D): repo writes assert `transition:generic`.
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    let user = caller.user;
    let Ok(input) = serde_json::from_slice::<CreateRecord>(&body) else {
        return private(invalid_request(
            "body must be a JSON object with collection and record",
        ));
    };
    if let Some(target) = input.repo.as_deref()
        && resolve_repo(&state, target).await.map(|u| u.id) != Some(user.id)
    {
        return private(xrpc_error(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "you can only write to your own repository",
        ));
    }

    let write = match brolly_atproto::repo::PlannedWrite::create(
        &input.collection,
        input.rkey.as_deref(),
        &input.record,
        brolly_atproto::record::Validate::from_param(input.validate),
    ) {
        Ok(write) => write,
        Err(e) => return private(write_refused(e)),
    };
    let head = match input.swap_commit {
        // A swap write never retries (1, C).
        Some(cid) => HeadSwap::AtCommit(cid),
        None => HeadSwap::Plain,
    };

    let applied = match commit_write(&state, &user, vec![write], head, body.len()).await {
        Ok(applied) => applied,
        Err(response) => return private(response),
    };
    private(write_response(&state, &user, &applied))
}

/// The create/put answer: the lexicon's `uri`, `cid`, and the commit that
/// landed the write, from whichever path landed it.
fn write_response(
    state: &AppState,
    user: &User,
    applied: &brolly_atproto::repo::Applied,
) -> Response {
    let Some(op) = applied.ops.first() else {
        return xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the write landed without an op",
        );
    };
    let Some((collection, rkey)) = op.path.split_once('/') else {
        return xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the write landed without a path",
        );
    };
    Json(json!({
        "uri": ingest::at_uri(&did_of(user, state), collection, rkey),
        "cid": op.record_cid.map(|cid| cid.to_string()),
        "validationStatus": op.status.map(|s| s.as_str()),
        "commit": {
            "cid": applied.commit.to_string(),
            "rev": applied.rev.as_str(),
        },
    }))
    .into_response()
}

/// A nullable-and-optional field, kept distinguishable (1, B).
///
/// `putRecord`'s `swapRecord` is deliberately both: absent means no
/// requirement, `null` means "must not exist", a CID means "must be at
/// exactly this". Plain `Option<Option<T>>` collapses the first two — serde
/// maps `null` straight to the outer `None` — so the field is deserialized
/// with the inner option preserved and defaulted only when absent.
fn double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PutRecord {
    repo: Option<String>,
    collection: String,
    rkey: String,
    record: Value,
    /// Nullable *and* optional, deliberately (1, B).
    #[serde(default, deserialize_with = "double_option")]
    swap_record: Option<Option<String>>,
    swap_commit: Option<String>,
    /// The lexicons' `validate`: true refuses an unknown lexicon; absent or
    /// false still validates a known one (stage 4a, Decision E).
    validate: Option<bool>,
}

/// `com.atproto.repo.putRecord`: upsert, as the lexicon defines it — absent
/// creates, present replaces — with compare-and-set on both the record and
/// the head when the client names either (1, B).
async fn put_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The scope gate (stage 2, D): repo writes assert `transition:generic`.
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    let user = caller.user;
    let Ok(input) = serde_json::from_slice::<PutRecord>(&body) else {
        return private(invalid_request(
            "body must be a JSON object with collection, rkey and record",
        ));
    };
    if let Some(target) = input.repo.as_deref()
        && resolve_repo(&state, target).await.map(|u| u.id) != Some(user.id)
    {
        return private(xrpc_error(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "you can only write to your own repository",
        ));
    }

    let swap = match brolly_atproto::repo::RecordSwap::parse(
        input.swap_record.as_ref().map(|swap| swap.as_deref()),
    ) {
        Ok(swap) => swap,
        Err(e) => return private(write_refused(e)),
    };
    let write = match brolly_atproto::repo::PlannedWrite::put(
        &input.collection,
        &input.rkey,
        &input.record,
        swap,
        brolly_atproto::record::Validate::from_param(input.validate),
    ) {
        Ok(write) => write,
        Err(e) => return private(write_refused(e)),
    };
    let head = match input.swap_commit {
        Some(cid) => HeadSwap::AtCommit(cid),
        None => HeadSwap::Plain,
    };

    let applied = match commit_write(&state, &user, vec![write], head, body.len()).await {
        Ok(applied) => applied,
        Err(response) => return private(response),
    };
    private(write_response(&state, &user, &applied))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwapRecord {
    repo: Option<String>,
    collection: String,
    rkey: String,
    record: Value,
    /// Required, and may be `null`: `null` is "must not exist", a CID is
    /// "must be at exactly this" (1, B).
    #[serde(default, deserialize_with = "double_option")]
    swap_record: Option<Option<String>>,
    /// Required: the head must be exactly this commit (1, B).
    swap_commit: Option<String>,
    /// The lexicons' `validate`: true refuses an unknown lexicon; absent or
    /// false still validates a known one (stage 4a, Decision E).
    validate: Option<bool>,
}

/// `com.atproto.repo.swapRecord` — brolly's strict route over the same
/// compare-and-set `putRecord` expresses with optional parameters (1, B).
///
/// Both swap parameters are required here, because a client that has synced
/// the repo knows both — the record it read and the commit it read it at —
/// and a route that demands them cannot be sent half a compare-and-set by
/// mistake. No retry, ever; every refusal is `InvalidSwap`.
async fn swap_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The scope gate (stage 2, D): repo writes assert `transition:generic`.
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    let user = caller.user;
    let Ok(input) = serde_json::from_slice::<SwapRecord>(&body) else {
        return private(invalid_request(
            "body must be a JSON object with collection, rkey, record, swapRecord and swapCommit",
        ));
    };
    let (Some(swap_record), Some(swap_commit)) = (input.swap_record, input.swap_commit) else {
        return private(invalid_request(
            "both swapRecord and swapCommit are required",
        ));
    };
    if let Some(target) = input.repo.as_deref()
        && resolve_repo(&state, target).await.map(|u| u.id) != Some(user.id)
    {
        return private(xrpc_error(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "you can only write to your own repository",
        ));
    }

    let swap = match brolly_atproto::repo::RecordSwap::parse(Some(swap_record.as_deref())) {
        Ok(swap) => swap,
        Err(e) => return private(write_refused(e)),
    };
    let write = match brolly_atproto::repo::PlannedWrite::put(
        &input.collection,
        &input.rkey,
        &input.record,
        swap,
        brolly_atproto::record::Validate::from_param(input.validate),
    ) {
        Ok(write) => write,
        Err(e) => return private(write_refused(e)),
    };

    let applied = match commit_write(
        &state,
        &user,
        vec![write],
        HeadSwap::AtCommit(swap_commit),
        body.len(),
    )
    .await
    {
        Ok(applied) => applied,
        Err(response) => return private(response),
    };
    private(write_response(&state, &user, &applied))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SwapCommit {
    repo: Option<String>,
    collection: String,
    rkey: String,
    record: Value,
    /// Required: the head must be exactly this commit (1, B).
    commit_cid: String,
    /// The lexicons' `validate`: true refuses an unknown lexicon; absent or
    /// false still validates a known one (stage 4a, Decision E).
    validate: Option<bool>,
}

/// `com.atproto.repo.swapCommit` — a write against the head *only if* the
/// head is exactly that commit (1, B).
///
/// This is the compare-and-set C's retry half needs to be reachable by a
/// client that has synced the repo: it names the commit it read, and if the
/// head has moved, `InvalidSwap` is the whole answer. No retry, ever.
async fn swap_commit(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The scope gate (stage 2, D): repo writes assert `transition:generic`.
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    let user = caller.user;
    let Ok(input) = serde_json::from_slice::<SwapCommit>(&body) else {
        return private(invalid_request(
            "body must be a JSON object with collection, rkey, record and commitCid",
        ));
    };
    if let Some(target) = input.repo.as_deref()
        && resolve_repo(&state, target).await.map(|u| u.id) != Some(user.id)
    {
        return private(xrpc_error(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "you can only write to your own repository",
        ));
    }

    let write = match brolly_atproto::repo::PlannedWrite::put(
        &input.collection,
        &input.rkey,
        &input.record,
        brolly_atproto::repo::RecordSwap::Any,
        brolly_atproto::record::Validate::from_param(input.validate),
    ) {
        Ok(write) => write,
        Err(e) => return private(write_refused(e)),
    };

    let applied = match commit_write(
        &state,
        &user,
        vec![write],
        HeadSwap::AtCommit(input.commit_cid),
        body.len(),
    )
    .await
    {
        Ok(applied) => applied,
        Err(response) => return private(response),
    };
    private(write_response(&state, &user, &applied))
}

#[derive(Deserialize)]
#[serde(tag = "$type", rename_all = "camelCase")]
enum ApplyWrite {
    #[serde(rename = "com.atproto.repo.applyWrites#create")]
    Create {
        collection: String,
        rkey: Option<String>,
        value: Value,
    },
    #[serde(rename = "com.atproto.repo.applyWrites#update")]
    Update {
        collection: String,
        rkey: String,
        value: Value,
    },
    #[serde(rename = "com.atproto.repo.applyWrites#delete")]
    Delete { collection: String, rkey: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApplyWrites {
    repo: Option<String>,
    writes: Vec<ApplyWrite>,
    swap_commit: Option<String>,
    /// The lexicons' `validate`, for the whole batch (stage 4a, Decision E).
    validate: Option<bool>,
}

/// `com.atproto.repo.applyWrites`: a batch applied in **one commit** — one MST
/// revision, one signature, one event with one op per write (1, B).
///
/// Atomic: any invalid op refuses the whole batch before anything is signed.
async fn apply_writes(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The scope gate (stage 2, D): repo writes assert `transition:generic`.
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    let user = caller.user;
    let Ok(input) = serde_json::from_slice::<ApplyWrites>(&body) else {
        return private(invalid_request(
            "body must be a JSON object with a non-empty writes array",
        ));
    };
    if let Some(target) = input.repo.as_deref()
        && resolve_repo(&state, target).await.map(|u| u.id) != Some(user.id)
    {
        return private(xrpc_error(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "you can only write to your own repository",
        ));
    }
    if input.writes.is_empty() {
        return private(invalid_request("writes must not be empty"));
    }
    if input.writes.len() > brolly_atproto::repo::MAX_BATCH_OPS {
        return private(invalid_request(&format!(
            "a batch is capped at {} writes",
            brolly_atproto::repo::MAX_BATCH_OPS
        )));
    }

    // The plan, in the order the batch applies it. Each value passes the same
    // envelope a single write's record does.
    let mut writes = Vec::with_capacity(input.writes.len());
    for write in &input.writes {
        let planned = match write {
            ApplyWrite::Create {
                collection,
                rkey,
                value,
            } => brolly_atproto::repo::PlannedWrite::create(
                collection,
                rkey.as_deref(),
                value,
                brolly_atproto::record::Validate::from_param(input.validate),
            ),
            ApplyWrite::Update {
                collection,
                rkey,
                value,
            } => brolly_atproto::repo::PlannedWrite::update(
                collection,
                rkey,
                value,
                brolly_atproto::record::Validate::from_param(input.validate),
            ),
            ApplyWrite::Delete { collection, rkey } => {
                brolly_atproto::repo::PlannedWrite::delete(collection, rkey)
            }
        };
        match planned {
            Ok(planned) => writes.push(planned),
            Err(e) => return private(write_refused(e)),
        }
    }
    let head = match input.swap_commit {
        Some(cid) => HeadSwap::AtCommit(cid),
        None => HeadSwap::Plain,
    };

    let applied = match commit_write(&state, &user, writes, head, body.len()).await {
        Ok(applied) => applied,
        Err(response) => return private(response),
    };

    // One result per write, in order, in the lexicon's union (H6, Decision G).
    let did = did_of(&user, &state);
    let results: Vec<Value> = applied
        .ops
        .iter()
        .map(|op| {
            let kind = match op.action {
                brolly_atproto::firehose::Action::Create => "createResult",
                brolly_atproto::firehose::Action::Update => "updateResult",
                brolly_atproto::firehose::Action::Delete => {
                    return json!({"$type": "com.atproto.repo.applyWrites#deleteResult"});
                }
            };
            let uri = op
                .path
                .split_once('/')
                .map(|(collection, rkey)| ingest::at_uri(&did, collection, rkey));
            json!({
                "$type": format!("com.atproto.repo.applyWrites#{kind}"),
                "uri": uri,
                "cid": op.record_cid.map(|cid| cid.to_string()),
                "validationStatus": op.status.map(|s| s.as_str()),
            })
        })
        .collect();
    private(
        Json(json!({
            "commit": {
                "cid": applied.commit.to_string(),
                "rev": applied.rev.as_str(),
            },
            "results": results,
        }))
        .into_response(),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteRecord {
    repo: Option<String>,
    collection: String,
    rkey: String,
}

/// `com.atproto.repo.deleteRecord`
async fn delete_record(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The scope gate (stage 2, D): repo writes assert `transition:generic`.
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    let user = caller.user;
    let Ok(input) = serde_json::from_slice::<DeleteRecord>(&body) else {
        return private(invalid_request("body must name a collection and rkey"));
    };
    if let Some(target) = input.repo.as_deref()
        && resolve_repo(&state, target).await.map(|u| u.id) != Some(user.id)
    {
        return private(xrpc_error(
            StatusCode::FORBIDDEN,
            "Forbidden",
            "you can only write to your own repository",
        ));
    }

    let write = match brolly_atproto::repo::PlannedWrite::delete(&input.collection, &input.rkey) {
        Ok(write) => write,
        Err(e) => return private(write_refused(e)),
    };

    // A plain write: no swap was named, so the head's movement is retried
    // through rather than answered (1, C).
    match commit_write(&state, &user, vec![write], HeadSwap::Plain, body.len()).await {
        Ok(_) => private(Json(json!({})).into_response()),
        Err(response) => private(response),
    }
}

/// `com.atproto.server.describeServer`
pub async fn describe_server(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    Json(json!({
        "did": format!("did:web:{}", state.base_domain),
        "availableUserDomains": [format!(".{}", state.base_domain)],
        // Invite-only, said in the field an ATProtocol client reads.
        "inviteCodeRequired": true,
        "links": {},
    }))
    .into_response()
}

// --- sessions (2, A and 2, B) --------------------------------------------------
//
// The legacy session surface: four session endpoints, three app-password
// ones, all apex-only like every other XRPC method. The tokens are the HTTP
// API spec's opaque pair; `adapters/atproto/src/legacy.rs` owns their rows.

/// The lexicon's `datetime` format: RFC 3339, the same wire format the
/// firehose frames its timestamps in.
fn wire_time(at: time::OffsetDateTime) -> String {
    // A Postgres timestamp is always inside RFC 3339's range; the `None` arm
    // exists only because the API returns `Result`.
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// The shape every session answer shares (2, A): the lexicon's required
/// fields, plus the email fields only for a session allowed to see them (2, B).
fn session_view(state: &AppState, user: &User, email_visible: bool) -> Value {
    let mut view = json!({
        "handle": crate::bluesky_account::handle_for(user, &state.base_domain),
        "did": did_of(user, state),
        // `status` is omitted: a disabled member's credentials stop resolving
        // on their next request — the moderation stance every other surface
        // already takes (2, A).
        "active": true,
    });
    if email_visible && let Some(email) = &user.email {
        view["email"] = json!(email);
        view["emailConfirmed"] = json!(user.email_verified);
    }
    view
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateSessionInput {
    identifier: String,
    password: String,
    // `authFactorToken` and `allowTakendown` are accepted and ignored (2,
    // non-goals): there is no mail path to carry a factor, and the flag only
    // *widens* access for taken-down accounts, so ignoring it is the safe
    // direction.
}

/// Resolve a login identifier in every form brolly can name (2, A): `did:plc`
/// (stored), `did:web` (derived from the subdomain), handle, email.
///
/// DID forms first, for the same suffix reason `resolve_repo` orders DID
/// first: a `did:web` handle ends in the base domain too. Unlike
/// `resolve_repo`, no `is_active` filter: a disabled member's *valid*
/// credentials answer `AccountTakedown`, which must not be reachable without
/// them.
async fn login_user(state: &AppState, identifier: &str) -> Option<User> {
    if let Some(did) = identifier.strip_prefix("did:plc:") {
        let row: Option<(uuid::Uuid,)> = sqlx::query_as("SELECT id FROM users WHERE did_plc = $1")
            .bind(format!("did:plc:{did}"))
            .fetch_optional(&state.pool)
            .await
            .ok()
            .flatten();
        let (id,) = row?;
        return db::find_by_id(&state.pool, id).await.ok().flatten();
    }
    // `did:web` is routing-only (D11): resolved structurally, never stored.
    if let Some(host) = identifier.strip_prefix("did:web:") {
        let username = extract::subdomain_user(host, &state.base_domain)?;
        return db::find_by_username(&state.pool, &username)
            .await
            .ok()
            .flatten();
    }
    // A handle: `alice.brolly.test`.
    if let Some(handle) = identifier.strip_suffix(&format!(".{}", state.base_domain))
        && let Some(user) = db::find_by_username(&state.pool, handle)
            .await
            .ok()
            .flatten()
    {
        return Some(user);
    }
    // A custom handle (spec 2026-12-18, T15, R13).
    if !identifier.contains('@')
        && let Some(user) = db::find_by_atproto_handle(&state.pool, identifier)
            .await
            .ok()
            .flatten()
    {
        return Some(user);
    }
    // Email, last: the one identifier form no other surface resolves.
    if identifier.contains('@') {
        return db::find_by_email(&state.pool, identifier)
            .await
            .ok()
            .flatten();
    }
    None
}

/// The legacy session tokens' minter, keyed by the instance secret the DPoP
/// nonces already use (under its own label, `legacy::Minter::new`).
fn session_minter(state: &AppState) -> legacy::Minter {
    legacy::Minter::new(&state.dpop_nonce_secret, &state.base_domain)
}

/// `com.atproto.server.createSession` (2, A).
pub async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let Ok(input) = serde_json::from_slice::<CreateSessionInput>(&body) else {
        return invalid_request("body must name an identifier and a password");
    };
    let Some(user) = login_user(&state, &input.identifier).await else {
        // A login for nobody costs the same one Argon2 run as a wrong
        // password for somebody — the `authenticate` pattern (2, A).
        db::dummy_verify(&input.password);
        return auth_required(&state);
    };

    // The app-password table first — an indexed SHA-256 lookup — then Argon2
    // against the primary hash (2, A).
    let app_password = legacy::find_app_password(&state.pool, user.id, &input.password)
        .await
        .ok()
        .flatten();
    let (app_password_id, email_visible) = match app_password {
        Some((id, privileged)) => (Some(id), privileged),
        None => match db::verify_primary_password(&state.pool, user.id, &input.password).await {
            Ok(Some(true)) => (None, true),
            Ok(_) => return auth_required(&state),
            Err(e) => {
                tracing::error!(error = %e, "the primary password check failed");
                return internal_error();
            }
        },
    };

    // Only now, with the credentials proven, does the account's status answer
    // (2, A): brolly's `disabled` is the spec's `takendown` — the moderation
    // reading of the two — and the lexicon's own error name says so.
    if !user.is_active() {
        return with_bearer_challenge(
            &state,
            xrpc_error(
                StatusCode::UNAUTHORIZED,
                "AccountTakedown",
                "this account has been taken down",
            ),
        );
    }

    // An app password's `privileged` is what `email_visible` holds for one;
    // a primary login has no app password and the flag goes unread.
    let pair = match legacy::issue_pair(
        &state.pool,
        &session_minter(&state),
        &did_of(&user, &state),
        user.id,
        app_password_id,
        email_visible,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            tracing::error!(error = %e, "issuing a legacy session failed");
            return internal_error();
        }
    };
    let mut view = session_view(&state, &user, email_visible);
    view["accessJwt"] = json!(pair.access);
    view["refreshJwt"] = json!(pair.refresh);
    Json(view).into_response()
}

/// `com.atproto.server.getSession` (2, A): the current session, for the bearer
/// access token.
pub async fn get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The scope gate (stage 2, D): `getSession` asserts the base `atproto`
    // scope — the one every token the profile issues carries.
    if !caller.kind.has_scope(SCOPE_ATPROTO) {
        return private(scope_missing(SCOPE_ATPROTO));
    }
    private(
        Json(session_view(
            &state,
            &caller.user,
            caller.kind.may_see_email(),
        ))
        .into_response(),
    )
}

/// The `Bearer` credential of a request, read through the identity-owned
/// parser: `refreshSession` and `deleteSession` authenticate with the refresh
/// half of the pair, which `caller`'s bearer arm — access only (2, A) — does
/// not resolve.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())?;
    match extract::credential(Some(authorization), None)? {
        brolly_identity::Credential::Bearer(token) => Some(token),
        _ => None,
    }
}

/// `com.atproto.server.refreshSession` (2, A): authenticate with the
/// *refresh* token, rotate the pair under the same `session_id`.
pub async fn refresh_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let Some(token) = bearer_token(&headers) else {
        return auth_required(&state);
    };
    let grant = match legacy::inspect_refresh(&state.pool, &token).await {
        Ok(legacy::RefreshToken::Valid(grant)) => grant,
        Ok(legacy::RefreshToken::Expired) => return expired_token(&state),
        Ok(legacy::RefreshToken::Invalid) => return invalid_token(&state),
        Err(e) => {
            tracing::error!(error = %e, "classifying a refresh token failed");
            return internal_error();
        }
    };
    let Ok(Some(user)) = db::find_by_id(&state.pool, grant.user_id).await else {
        return invalid_token(&state);
    };
    // A disabled member's refresh answers the lexicon's own name (2, A), for
    // the same reason `createSession` does.
    if !user.is_active() {
        return with_bearer_challenge(
            &state,
            xrpc_error(
                StatusCode::UNAUTHORIZED,
                "AccountTakedown",
                "this account has been taken down",
            ),
        );
    }
    let pair = match legacy::rotate_pair(
        &state.pool,
        &session_minter(&state),
        &did_of(&user, &state),
        &grant,
    )
    .await
    {
        Ok(Some(pair)) => pair,
        // The classification above is a snapshot; the rotation is the race's
        // arbiter (2, A): `None` means another refresh of the same session
        // won, and a rotated refresh token is an invalid one.
        Ok(None) => return invalid_token(&state),
        Err(e) => {
            tracing::error!(error = %e, "rotating a legacy session failed");
            return internal_error();
        }
    };
    let mut view = session_view(&state, &user, grant.may_see_email());
    view["accessJwt"] = json!(pair.access);
    view["refreshJwt"] = json!(pair.refresh);
    Json(view).into_response()
}

/// `com.atproto.server.deleteSession` (2, A): authenticate with the refresh
/// token, revoke every row sharing its `session_id` — the access token dies
/// with the session, not at expiry.
pub async fn delete_session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let Some(token) = bearer_token(&headers) else {
        return auth_required(&state);
    };
    match legacy::inspect_refresh(&state.pool, &token).await {
        Ok(legacy::RefreshToken::Valid(grant)) => {
            match legacy::revoke_session(&state.pool, grant.session_id).await {
                // Zero rows is still success: the session is revoked, by this
                // request or by the one that raced it.
                Ok(_) => Json(json!({})).into_response(),
                Err(e) => {
                    tracing::error!(error = %e, "revoking a legacy session failed");
                    internal_error()
                }
            }
        }
        Ok(legacy::RefreshToken::Expired) => expired_token(&state),
        Ok(legacy::RefreshToken::Invalid) => invalid_token(&state),
        Err(e) => {
            tracing::error!(error = %e, "classifying a refresh token failed");
            internal_error()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateAppPasswordInput {
    name: String,
    privileged: Option<bool>,
}

/// The privilege answer (2, B): app-password management is a primary-password
/// action — the HTTP API spec's own sentence about what app passwords may not
/// do — and OAuth tokens never manage them at all.
fn app_password_management_forbidden() -> Response {
    xrpc_error(
        StatusCode::FORBIDDEN,
        "Forbidden",
        "app passwords are managed with your primary password",
    )
}

/// `com.atproto.server.createAppPassword` (2, B): the one response the
/// plaintext ever appears in.
pub async fn create_app_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if !caller.kind.may_manage_app_passwords() {
        return private(app_password_management_forbidden());
    }
    let Ok(input) = serde_json::from_slice::<CreateAppPasswordInput>(&body) else {
        return private(invalid_request("body must name the app password"));
    };
    let name = input.name.trim();
    if name.is_empty() {
        return private(invalid_request("the name must not be empty"));
    }
    match legacy::create_app_password(
        &state.pool,
        caller.user.id,
        name,
        input.privileged.unwrap_or(false),
    )
    .await
    {
        Ok((row, password)) => private(
            Json(json!({
                "name": row.name,
                "password": password,
                "createdAt": wire_time(row.created_at),
                "privileged": row.privileged,
            }))
            .into_response(),
        ),
        Err(DbError::AppPasswordNameTaken) => private(invalid_request(
            "you already have an app password with that name",
        )),
        Err(e) => {
            tracing::error!(error = %e, "creating an app password failed");
            private(internal_error())
        }
    }
}

/// `com.atproto.server.listAppPasswords` (2, B): the list without the
/// password — the lexicon's list schema omits the field, and the stored hash
/// could not return one anyway.
pub async fn list_app_passwords(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if !caller.kind.may_manage_app_passwords() {
        return private(app_password_management_forbidden());
    }
    match legacy::list_app_passwords(&state.pool, caller.user.id).await {
        Ok(rows) => private(
            Json(json!({
                "passwords": rows
                    .iter()
                    .map(|row| json!({
                        "name": row.name,
                        "createdAt": wire_time(row.created_at),
                        "privileged": row.privileged,
                    }))
                    .collect::<Vec<_>>(),
            }))
            .into_response(),
        ),
        Err(e) => {
            tracing::error!(error = %e, "listing app passwords failed");
            private(internal_error())
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RevokeAppPasswordInput {
    name: String,
}

/// `com.atproto.server.revokeAppPassword` (2, B): the row dies, and the
/// `ON DELETE CASCADE` kills its sessions *immediately* — the property an
/// opaque-token server has that the reference's self-asserting JWTs do not.
pub async fn revoke_app_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    if !caller.kind.may_manage_app_passwords() {
        return private(app_password_management_forbidden());
    }
    let Ok(input) = serde_json::from_slice::<RevokeAppPasswordInput>(&body) else {
        return private(invalid_request("body must name the app password"));
    };
    match legacy::revoke_app_password(&state.pool, caller.user.id, &input.name).await {
        // The lexicon defines no error for an unknown name, and a password
        // that is not there is the state it asks for.
        Ok(_) => private(Json(json!({})).into_response()),
        Err(e) => {
            tracing::error!(error = %e, "revoking an app password failed");
            private(internal_error())
        }
    }
}

// --- getServiceAuth (stage 2, D) ------------------------------------------------

#[derive(Deserialize)]
pub struct GetServiceAuthQuery {
    /// The service being called: a DID, optionally `did#serviceId` naming one
    /// of its services.
    aud: String,
    /// The one method the token authorizes. Optional: absent means the token
    /// carries no `lxm`, and the verifier decides what that authorizes.
    lxm: Option<String>,
    /// The token's `exp`, as a Unix timestamp. Optional: 60 s out by default.
    exp: Option<i64>,
}

/// `com.atproto.server.getServiceAuth` (stage 2, D): a short-lived service
/// token signed with the member's `atproto_signing` key — the key the PLC
/// document publishes, the identity that signs commits — scoped to one
/// audience and, when `lxm` names it, one method.
///
/// The consumer is stage 3's `atproto-proxy` forwarding; the endpoint is the
/// lexicon's shape and nothing more.
pub async fn get_service_auth(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<GetServiceAuthQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    let caller = match caller(&state, &headers, &method, &uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    // The write scope (stage 2, D): minting a token that speaks for the
    // member's repo is write authority, and `getServiceAuth` asserts the same
    // scope a repo write does.
    if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
        return private(scope_missing(SCOPE_TRANSITION_GENERIC));
    }
    // `aud` and `lxm` are validated with atrium's own grammars, the way stage
    // 1 validated NSIDs: a DID — its `#serviceId` fragment is not DID syntax,
    // and survives into the token's `aud` — and an NSID.
    if !service_auth::valid_audience(&query.aud) {
        return private(invalid_request(
            "aud must be a DID, optionally did#serviceId",
        ));
    }
    if let Some(lxm) = query.lxm.as_deref()
        && !service_auth::valid_method(lxm)
    {
        return private(invalid_request("lxm must be an NSID"));
    }
    // `exp`: the lexicon's own window — not in the past, not further out than
    // five minutes; absent means the 60 s lifetime `service_auth.rs` already
    // commits to. With media on and a method named, an hour (stage 4d, P5):
    // bsky.app asks 30 minutes for the video service.
    let (bound, message) = if state.media_sync && query.lxm.is_some() {
        (
            service_auth::MAX_EXP_SECONDS_WITH_METHOD,
            "exp must be in the future and at most an hour out",
        )
    } else {
        // Today's bound and today's text, byte for byte, with the switch off.
        (
            service_auth::MAX_EXP_SECONDS,
            "exp must be in the future and at most five minutes out",
        )
    };
    let at = now();
    let exp = match query.exp {
        Some(exp) if exp <= at || exp > at + bound => {
            return private(xrpc_error(
                StatusCode::BAD_REQUEST,
                "BadExpiration",
                message,
            ));
        }
        Some(exp) => exp,
        None => at + service_auth::TTL_SECONDS,
    };
    let key = match signing_key(&state, &caller.user).await {
        Ok(key) => key,
        Err(response) => return private(response),
    };
    match service_auth::issue(
        &key,
        &did_of(&caller.user, &state),
        &query.aud,
        query.lxm.as_deref(),
        exp,
        at,
    ) {
        Ok(token) => private(Json(json!({"token": token})).into_response()),
        Err(e) => {
            tracing::error!(error = %e, "issuing a service auth token failed");
            private(internal_error())
        }
    }
}

// --- firehose ---------------------------------------------------------------------

#[derive(Deserialize, Default)]
pub struct SubscribeQuery {
    /// Where to resume from (1, F). The cursor is the last event processed,
    /// exclusive.
    ///
    /// The event-stream spec's three cases: absent means the current position
    /// — live only; `0` means the whole retained window from its oldest row;
    /// and a cursor inside the window is backfilled from and then tailed. (This
    /// handler used to treat an absent cursor as `0` — backfilling the entire
    /// log to whoever asked for nothing — which the spec's text rules out, so
    /// the meaning changed here rather than the spec's.)
    cursor: Option<i64>,
}

/// `com.atproto.sync.subscribeRepos` — the commit stream.
///
/// Attach live first, then backfill, then tail (1, F) — the order is the
/// correctness claim, argued on `stream_commits`.
///
/// Ungated (ADR 0016): consumers connect *to* us, so there is nothing
/// outbound to suppress, and a PDS nobody can subscribe to is one nobody
/// can read.
///
/// Note the extractor ordering hazard here, which bit twice already in this
/// codebase (`Form` on the Mastodon consent decision and on revoke): extractors
/// run **before** the handler body, so `WebSocketUpgrade` answers 400 to a
/// non-websocket request before `wrong_host` can answer 404.
///
/// That is tolerable *only* because the 400 is identical on the apex and on a
/// subdomain, so it distinguishes nothing — unlike the `Form` case, where the
/// rejection revealed that a path existed where it should not. A real
/// handshake reaches the body and is refused there, and the test drives it that
/// way rather than with a bare GET.
pub async fn subscribe_repos(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SubscribeQuery>,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    ws.on_upgrade(move |socket| stream_commits(state, query.cursor, socket))
}

/// A commit event as a wire frame: the CAR diff slice built at emission time
/// from the log's pointers plus the member's blocks (1, D, D5), then the
/// frame around it.
///
/// `None` is a skip, not an empty frame. A member whose blocks cannot be
/// reached — deleted, disabled, or with storage that will not open — cannot
/// have a diff built, and emitting the event with empty blocks would pretend
/// a diff no consumer could invert. The event is skipped with an error log;
/// the cursor moves past it, and a consumer that wants that repo's history
/// resyncs it by other means. (The *reason* a member's events stop being
/// frameable is the `#account` event, which says so on the wire (1, E) — not
/// this function's silence.)
///
/// The member is resolved through the same resolver every other repo read
/// uses — `did:plc` from the table, `did:web` structurally — with its
/// `is_active` filter: the firehose is an unauthenticated read path, and this
/// is the moderation stance that path already takes everywhere else.
async fn frame_commit(state: &AppState, event: &CommitEvent) -> Option<Vec<u8>> {
    let Some(user) = resolve_repo(state, &event.did).await else {
        tracing::error!(
            did = %event.did,
            seq = event.seq,
            "the member behind a logged commit cannot be resolved; skipping its event"
        );
        return None;
    };
    let Ok(blobs) = state.stores.repo_blocks(user.id) else {
        tracing::error!(
            did = %event.did,
            seq = event.seq,
            "the member's repo blocks cannot be opened; skipping its event"
        );
        return None;
    };
    let mut blocks = PodBlocks::new(blobs);
    let car = match repo::event_diff_car(&mut blocks, event).await {
        Ok(car) => car,
        Err(e) => {
            tracing::error!(
                did = %event.did,
                seq = event.seq,
                error = %e,
                "the CAR diff slice for a logged commit cannot be built; skipping its event"
            );
            return None;
        }
    };
    match brolly_atproto::firehose::frame(event, &car) {
        Ok(frame) => Some(frame),
        Err(e) => {
            tracing::error!(
                did = %event.did,
                seq = event.seq,
                error = %e,
                "framing a logged commit failed; skipping its event"
            );
            None
        }
    }
}

/// A `#sync` event as a wire frame (stage 4c, H4): its `blocks` are a CAR
/// holding the one commit block the reset lands on, read from the member's
/// blocks when the frame is built — the log holds the pointer, never the
/// block (D5). `None` is a skip for the same reasons as [`frame_commit`]'s:
/// a member who can't be resolved, or whose commit block can't be read, has
/// no frame a consumer could act on.
///
/// A skipped `#sync` is an unrepaired gap that only an operator can see:
/// `announced_rev` already moved when the row was appended, so the books
/// count it as announced and the recovery pass won't log another. That is
/// why every skip logs at `error`.
async fn frame_sync(state: &AppState, event: &firehose::SyncEvent) -> Option<Vec<u8>> {
    let Some(user) = resolve_repo(state, &event.did).await else {
        tracing::error!(
            did = %event.did,
            seq = event.seq,
            "the member behind a logged sync cannot be resolved; skipping its event"
        );
        return None;
    };
    let Ok(blobs) = state.stores.repo_blocks(user.id) else {
        tracing::error!(
            did = %event.did,
            seq = event.seq,
            "the member's repo blocks cannot be opened; skipping its event"
        );
        return None;
    };
    let Ok(commit) = event.commit_cid.parse::<atrium_repo::Cid>() else {
        tracing::error!(
            did = %event.did,
            seq = event.seq,
            commit = %event.commit_cid,
            "a logged sync's commit CID does not parse; skipping its event"
        );
        return None;
    };
    let mut blocks = PodBlocks::new(blobs);
    let car = match repo::commit_car(&mut blocks, commit).await {
        Ok(car) => car,
        Err(e) => {
            tracing::error!(
                did = %event.did,
                seq = event.seq,
                error = %e,
                "the commit block of a logged sync cannot be read; skipping its event"
            );
            return None;
        }
    };
    match firehose::sync_frame(event, &car) {
        Ok(frame) => Some(frame),
        Err(e) => {
            tracing::error!(
                did = %event.did,
                seq = event.seq,
                error = %e,
                "framing a logged sync failed; skipping its event"
            );
            None
        }
    }
}

/// One logged event as a wire frame, dispatched on its kind (1, E).
///
/// `#commit` and `#sync` are the kinds that need the member — their blocks
/// are read at emission time from the member's storage (D5) — so each has
/// its own path with its own failure handling. `#identity` and `#account`
/// are self-contained: the DID is the subject, and they must *not* resolve
/// the member, because an `#account` event's whole job is to be emittable
/// about a member who is already gone.
async fn frame_event(state: &AppState, event: &firehose::Event) -> Option<Vec<u8>> {
    match event {
        firehose::Event::Commit(commit) => frame_commit(state, commit).await,
        firehose::Event::Identity(identity) => match firehose::identity_frame(identity) {
            Ok(frame) => Some(frame),
            Err(e) => {
                tracing::error!(
                    did = %identity.did,
                    seq = identity.seq,
                    error = %e,
                    "framing a logged identity event failed; skipping its event"
                );
                None
            }
        },
        firehose::Event::Account(account) => match firehose::account_frame(account) {
            Ok(frame) => Some(frame),
            Err(e) => {
                tracing::error!(
                    did = %account.did,
                    seq = account.seq,
                    error = %e,
                    "framing a logged account event failed; skipping its event"
                );
                None
            }
        },
        firehose::Event::Sync(sync) => frame_sync(state, sync).await,
    }
}

/// One subscriber's stream: attach live, backfill, then tail (1, F).
///
/// The order is the whole design. The old order — drain the table, then
/// subscribe — had a gap an event fit through exactly once per connection:
/// anything committed after the last page was read but before the channel was
/// subscribed was in neither. Subscribing *first* makes the gap structurally
/// impossible — every event is in the table (committed before the last page
/// read) or in the broadcast's bounded ring (sent after the subscription was
/// taken), and what the overlap leaves in both is absorbed by the seq dedupe
/// below.
///
/// The ring is the bounded buffer the spec asks for, and the lexicon already
/// names what falling behind it means: `ConsumerTooSlow`, an error frame and a
/// close — the consumer reconnects with its cursor, which is the designed
/// recovery and the reason the error is an answer rather than silence.
async fn stream_commits(
    state: AppState,
    cursor: Option<i64>,
    mut socket: axum::extract::ws::WebSocket,
) {
    use axum::extract::ws::Message;
    use tokio::sync::broadcast::error::RecvError;

    // How much history one page of backfill carries. A consumer far behind
    // makes several passes rather than one unbounded query.
    const PAGE: i64 = 500;

    // Attach live first (1, F) — before any table read below. The broadcast's
    // own ring is the bounded buffer: capacity events can pile up here while
    // the backfill runs, and a consumer that falls further behind is named
    // `ConsumerTooSlow` at the drain below rather than allowed to grow without
    // bound.
    let mut live = state.commits.subscribe();

    let mut position = cursor;
    if let Some(cursor) = cursor {
        // The cursor-ful cases are below. A cursor-less consumer takes the
        // live tail as-is: no table read, and no position filter — which
        // means a rebroadcast the shared listener is still catching up on can
        // arrive as a frame. That is deliberate: the frame is true, recent,
        // and cheaper to absorb than to filter, and the alternative (seeding
        // the position from a head read) would reopen exactly the gap the
        // attach-first order closed (1, F, 1, G).
        // A cursor ahead of the head is a client bug the stream names rather
        // than absorbs (1, F): the lexicon's `FutureCursor`, an error frame,
        // and the close the event-stream spec mandates after one. An empty log
        // has a head of zero for this purpose — a cursor into an empty stream
        // is still ahead of it.
        let head = match firehose::head(&state.pool).await {
            Ok(head) => head.unwrap_or(0),
            Err(e) => {
                tracing::error!(error = %e, "reading the firehose head failed");
                return;
            }
        };
        if cursor > head {
            close_with(
                &mut socket,
                firehose::error_frame(
                    firehose::FUTURE_CURSOR,
                    "the cursor is ahead of the stream's head",
                ),
            )
            .await;
            return;
        }

        // A cursor whose next event may have fallen off the log gets advice
        // rather than silence (1, E, 1, F): `#info {name: "OutdatedCursor"}` —
        // synthesized here, never logged, because it is about *this*
        // connection's cursor — and then the oldest retained row. The boundary
        // is `oldest - 1`: a cursor exactly one below the oldest row is the
        // normal resume position and has missed nothing. (The only way below
        // it today is a bigserial gap — a rolled-back insert consumes a seq —
        // where the advice is over-cautious and harmless; when retention
        // exists, the same advice is exactly right.)
        match firehose::oldest(&state.pool).await {
            Ok(Some(oldest)) if cursor < oldest - 1 => {
                match firehose::info_frame(firehose::OUTDATED_CURSOR) {
                    Ok(frame) => {
                        if socket.send(Message::Binary(frame.into())).await.is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "framing an OutdatedCursor info failed")
                    }
                }
                position = Some(oldest - 1);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!(error = %e, "reading the firehose's oldest row failed");
                return;
            }
        }

        // Backfill, in pages, by seq, so a consumer never sees a newer commit
        // before an older one — which would make `prev` unverifiable on its
        // side.
        loop {
            let events = match firehose::since(&state.pool, position, PAGE).await {
                Ok(events) => events,
                Err(e) => {
                    tracing::error!(error = %e, "firehose backfill failed");
                    return;
                }
            };
            if events.is_empty() {
                break;
            }
            for event in &events {
                // A frame is built at emission time, from the log's pointers plus
                // the member's blocks (D5) — an event that cannot be built is
                // skipped loudly rather than emitted hollow (1, D).
                let Some(frame) = frame_event(&state, event).await else {
                    continue;
                };
                if socket.send(Message::Binary(frame.into())).await.is_err() {
                    // The consumer went away mid-backfill. It has its cursor and
                    // will resume; nothing to clean up.
                    return;
                }
                position = Some(event.seq());
            }
        }
    }

    // Live tail: the buffered overlap first, then everything as it happens. A
    // consumer that stays connected keeps receiving; one that drops resumes
    // from the log, which is why the log exists.
    loop {
        let event = match live.recv().await {
            Ok(event) => event,
            Err(RecvError::Lagged(missed)) => {
                // The consumer fell `missed` events behind the ring's bound.
                // The lexicon names this outcome — `ConsumerTooSlow` — and the
                // designed recovery is the cursor: reconnect and backfill
                // (1, F).
                tracing::warn!(missed, "a firehose consumer fell behind the buffer");
                close_with(
                    &mut socket,
                    firehose::error_frame(
                        firehose::CONSUMER_TOO_SLOW,
                        "the consumer fell behind the buffer; reconnect with a cursor to resume",
                    ),
                )
                .await;
                return;
            }
            // The server is shutting down; there is nothing to close against.
            Err(RecvError::Closed) => return,
        };
        if position.is_some_and(|seen| event.seq() <= seen) {
            // Already delivered — the structural overlap (1, F, 1, G): an event
            // can be in the last backfill page *and* in the ring (it committed
            // while the page was being read), and it is in the ring twice when
            // the writer's fast-path send is rebroadcast by the shared
            // listener. The dedupe absorbs both; with the attach-first order
            // there is no gap left for it to miss, only this overlap to absorb.
            continue;
        }
        let Some(frame) = frame_event(&state, &event).await else {
            continue;
        };
        if socket.send(Message::Binary(frame.into())).await.is_err() {
            return;
        }
        position = Some(event.seq());
    }
}

/// An error frame, then the close the event-stream spec mandates immediately
/// after one.
async fn close_with(socket: &mut axum::extract::ws::WebSocket, frame: Result<Vec<u8>, String>) {
    match frame {
        Ok(frame) => {
            // A send failure here is the consumer already gone — the close is
            // moot either way.
            let _ = socket
                .send(axum::extract::ws::Message::Binary(frame.into()))
                .await;
        }
        Err(e) => tracing::error!(error = %e, "framing a stream error failed"),
    }
}

// --- media (stage 4d) ----------------------------------------------------------

/// The member an inbound service token speaks for (spec P5): a DID `iss`
/// that is exactly an active member's `did_of`, verified against their own
/// signing key's `did:key`. No network fetch (SPEC CONFLICT 2).
async fn inbound_service_caller(state: &AppState, token: &str) -> Result<User, Response> {
    let refuse = |why: service_auth::Inbound| {
        xrpc_error(
            StatusCode::UNAUTHORIZED,
            why.error(),
            "the service token was refused",
        )
    };
    let iss = service_auth::unverified_issuer(token).map_err(refuse)?;
    let user = resolve_user(state, &iss, true)
        .await
        .filter(|user| did_of(user, state) == iss)
        .ok_or_else(|| refuse(service_auth::Inbound::BadJwtIss))?;
    // No key, or one that won't parse: no key of ours signed this. A key
    // store that couldn't answer is ours, not the caller's: 500.
    let key = match load_signing_key(state, &user).await {
        Ok(key) => key,
        Err(WriteError::KeyStore(e)) => {
            tracing::error!(error = %e, user = %user.id, "the key store did not answer for a service token");
            return Err(internal_error());
        }
        Err(_) => return Err(refuse(service_auth::Inbound::BadJwtIss)),
    };
    let service = format!("did:web:{}", state.base_domain);
    let pds = format!("{service}#atproto_pds");
    service_auth::verify_inbound(
        token,
        &key.did_key(),
        &[service.as_str(), pds.as_str()],
        now(),
    )
    .map_err(refuse)?;
    Ok(user)
}

/// `com.atproto.repo.uploadBlob` (stage 4d, P4). With media off, exactly
/// today's 501 through `unknown_method`.
pub async fn upload_blob(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Body,
) -> Response {
    if !state.media_sync {
        return upload_blob_other(State(state), headers, method, uri, body).await;
    }
    if wrong_host(&state, &headers) {
        return not_found("not served here");
    }
    // 1. Auth: a service token (P5), else any caller with transition:generic (D7).
    let user = match bearer_token(&headers).filter(|t| service_auth::is_service_token(t)) {
        Some(token) => match inbound_service_caller(&state, &token).await {
            Ok(user) => user,
            Err(refused) => return private(refused),
        },
        None => match caller(&state, &headers, &method, &uri).await {
            Ok(c) if c.kind.has_scope(SCOPE_TRANSITION_GENERIC) => c.user,
            Ok(_) => return private(scope_missing(SCOPE_TRANSITION_GENERIC)),
            Err(response) => return response,
        },
    };
    // 2. Limits: the instance's blob limit and the pod's quota, as the bytes
    // arrive.
    let limits = crate::upload::Limits {
        size: state.max_blob_bytes,
        quota_room: crate::pod::quota_room(&state, &user).await,
    };
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|h| h.to_str().ok())
        .and_then(|v| v.parse().ok());
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .map(|ct| brolly_domain::syntax::media_type_of(ct).to_string());
    // 3. Type: sniffed first, then declared, then octet-stream; on the blob list.
    let mut kind = String::new();
    let admit = |prefix: &[u8]| {
        let t = brolly_domain::media::sniff(prefix)
            .map(str::to_string)
            .or(declared.clone())
            .unwrap_or_else(|| "application/octet-stream".into());
        if !brolly_domain::media::is_blob_type(&t) {
            return Err(crate::upload::UploadError::Disallowed(t));
        }
        kind = t;
        Ok(())
    };
    let Ok(blobs) = state.stores.blobs(user.id) else {
        return private(storage_unavailable());
    };
    // 4. Stream.
    let staged =
        match crate::upload::stream_blob(body.into_data_stream(), &blobs, limits, length, admit)
            .await
        {
            Ok(staged) => staged,
            Err(e) => return private(upload_blob_refused(e)),
        };
    // 5–6. Queue, then the pod write, under the member lock (never across
    // the stream).
    match crate::media::store_protocol_upload(
        &state,
        &user,
        staged,
        &kind,
        brolly_store::media::Via::ATProto,
    )
    .await
    {
        Ok(stored) => private(
            Json(json!({"blob": {
                "$type": "blob",
                "ref": {"$link": stored.cid},
                "mimeType": kind,
                "size": stored.size,
            }}))
            .into_response(),
        ),
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "an uploadBlob could not be stored");
            private(internal_error())
        }
    }
}

fn upload_blob_refused<E: std::fmt::Display>(e: crate::upload::UploadError<E>) -> Response {
    use crate::upload::UploadError;
    match e {
        UploadError::TooLarge { .. } => payload_too_large("request entity too large"),
        UploadError::OverQuota => invalid_request("the pod is at its quota"),
        UploadError::Disallowed(t) => {
            invalid_request(&format!("{t} is not a type this server stores"))
        }
        UploadError::Idle => xrpc_error(
            StatusCode::REQUEST_TIMEOUT,
            "InvalidRequest",
            "upload stalled",
        ),
        UploadError::Interrupted(e) => {
            tracing::debug!(error = %e, "an uploadBlob was interrupted");
            invalid_request("the upload was interrupted")
        }
        UploadError::Store(e) => {
            tracing::error!(error = %e, "an uploadBlob could not be staged");
            internal_error()
        }
    }
}

/// Today's answer for a method the literal blob routes don't serve: exactly
/// what the wildcard gave it (stage 4d, switch-off safety). One per NSID.
async fn upload_blob_other(
    state: State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Body,
) -> Response {
    unknown_method(
        state,
        Path("com.atproto.repo.uploadBlob".to_string()),
        headers,
        method,
        uri,
        body,
    )
    .await
}

#[derive(Deserialize)]
struct BlobQuery {
    did: String,
    cid: String,
}

/// The reference's answer for a blob it won't serve: unknown, or one no
/// record names.
fn blob_not_found() -> Response {
    xrpc_error(StatusCode::BAD_REQUEST, "BlobNotFound", "Blob not found")
}

/// `com.atproto.sync.getBlob` (stage 4d, P6): a blob a record of the repo
/// names, streamed from an open handle with the reference's sandboxing
/// headers and a single Range. With media off, today's 501, query errors
/// included.
pub async fn get_blob(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    RawQuery(raw): RawQuery,
) -> Response {
    if !state.media_sync {
        return get_blob_other(
            State(state),
            headers,
            method,
            uri,
            axum::body::Body::empty(),
        )
        .await;
    }
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Ok(q) = serde_urlencoded::from_str::<BlobQuery>(raw.as_deref().unwrap_or("")) else {
        return invalid_request("did and cid are required");
    };
    let Some(user) = resolve_repo(&state, &q.did).await else {
        return not_found("could not resolve that repository");
    };
    let Some(digest) = brolly_atproto::blob::digest_of(&q.cid) else {
        return invalid_request("cid is not a blob CID");
    };
    match brolly_atproto::blob_index::is_referenced(&state.pool, user.id, &q.cid).await {
        Ok(true) => {}
        Ok(false) => return blob_not_found(),
        Err(e) => {
            tracing::error!(error = %e, "the blob index did not read");
            return internal_error();
        }
    }
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    // The recorded type: the first holder, preferring a marked one in
    // /~/media/.
    let media_type = state.stores.pod(user.id).ok().and_then(|pod| {
        pod.read(|r| {
            use brolly_store::resources::PodRead as _;
            let holders = r.resources_with_digest(&digest)?;
            let preferred = holders
                .iter()
                .find(|iri| {
                    brolly_store::media::in_media(&root, iri)
                        && brolly_store::media::mark(r, iri).ok().flatten().is_some()
                })
                .or(holders.first())
                .cloned();
            Ok(match preferred {
                Some(iri) => r.meta(&iri)?.and_then(|m| m.blob).map(|b| b.media_type),
                None => None,
            })
        })
        .ok()
        .flatten()
    });
    let opened = state
        .stores
        .blobs(user.id)
        .ok()
        .and_then(|b| b.open_blob(&digest).ok().flatten());
    let (Some(media_type), Some((file, len))) = (media_type, opened) else {
        return blob_not_found();
    };
    let bare = brolly_domain::syntax::media_type_of(&media_type).to_string();
    let mut response = crate::send_file::send_file(
        file,
        len,
        headers.get(header::RANGE).and_then(|h| h.to_str().ok()),
        None,
        crate::send_file::RangeRule::Always,
        &bare,
    );
    let h = response.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{}\"", q.cid)) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    response
}

#[derive(Deserialize)]
struct ListBlobsQuery {
    did: String,
    since: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
}

/// `com.atproto.sync.listBlobs` (stage 4d, P6): the CIDs the repo's records
/// name, paged by CID. With media off, today's 501, query errors included.
pub async fn list_blobs(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    RawQuery(raw): RawQuery,
) -> Response {
    if !state.media_sync {
        return list_blobs_other(
            State(state),
            headers,
            method,
            uri,
            axum::body::Body::empty(),
        )
        .await;
    }
    if wrong_host(&state, &headers) {
        return not_found("no such repository on this host");
    }
    let Ok(q) = serde_urlencoded::from_str::<ListBlobsQuery>(raw.as_deref().unwrap_or("")) else {
        return invalid_request("did is required; limit is a number");
    };
    let limit = q.limit.unwrap_or(500);
    if !(1..=1000).contains(&limit) {
        return invalid_request("limit must be between 1 and 1000");
    }
    if let Some(since) = q.since.as_deref()
        && Tid::new(since.to_string()).is_err()
    {
        return invalid_request("since must be a TID");
    }
    let Some(user) = resolve_repo(&state, &q.did).await else {
        return not_found("could not resolve that repository");
    };
    match brolly_atproto::blob_index::list(
        &state.pool,
        user.id,
        q.since.as_deref(),
        q.cursor.as_deref(),
        limit,
    )
    .await
    {
        Ok(cids) => {
            let cursor = cids.last().cloned();
            let mut page = json!({"cids": cids});
            with_cursor(&mut page, cursor);
            Json(page).into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "the blob index did not list");
            internal_error()
        }
    }
}

/// [`upload_blob_other`], for `com.atproto.sync.getBlob`.
async fn get_blob_other(
    state: State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Body,
) -> Response {
    unknown_method(
        state,
        Path("com.atproto.sync.getBlob".to_string()),
        headers,
        method,
        uri,
        body,
    )
    .await
}

/// [`upload_blob_other`], for `com.atproto.sync.listBlobs`.
async fn list_blobs_other(
    state: State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Body,
) -> Response {
    unknown_method(
        state,
        Path("com.atproto.sync.listBlobs".to_string()),
        headers,
        method,
        uri,
        body,
    )
    .await
}

/// Anything under `/xrpc/` we do not implement — forwarded to the AppView
/// when it is the AppView's to answer (stage 3, D), 501 otherwise.
///
/// XRPC names an unimplemented method specifically, so a client can tell "this
/// server does not do that" from "this server is broken".
pub async fn unknown_method(
    State(state): State<AppState>,
    Path(nsid): Path<String>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Body,
) -> Response {
    let not_implemented = || {
        xrpc_error(
            StatusCode::NOT_IMPLEMENTED,
            "MethodNotImplemented",
            &format!("{nsid} is not implemented by this server"),
        )
    };
    // bsky.app's account settings (spec 2026-12-18, T15), when switched on.
    if state.bluesky_account
        && crate::bluesky_account::answers(&nsid)
        && !wrong_host(&state, &headers)
    {
        return crate::bluesky_account::answer(&state, &nsid, &headers, &method, &uri, body).await;
    }
    let Some(appview) = state.appview.clone() else {
        return not_implemented();
    };
    if wrong_host(&state, &headers) {
        return not_implemented();
    }
    // Account management never leaves, whoever the header names: the
    // reference's "Bad token method".
    if crate::appview::is_protected(&nsid) {
        return xrpc_error(StatusCode::BAD_REQUEST, "InvalidToken", "Bad token method");
    }
    let has_credential = headers.contains_key(header::AUTHORIZATION);

    // Where the call goes. With no `atproto-proxy`, only `app.bsky.*` has a
    // default; a named service is resolved through its DID document — but
    // only for an authenticated caller, so an anonymous one cannot make this
    // server fetch documents on its behalf.
    let route = match headers.get("atproto-proxy") {
        None if crate::appview::forwardable(&nsid) => crate::appview::Route::Configured,
        None => return not_implemented(),
        Some(value) => {
            let Some(to) = value
                .to_str()
                .ok()
                .and_then(crate::appview::parse_proxy_header)
            else {
                return xrpc_error(
                    StatusCode::BAD_REQUEST,
                    "InvalidRequest",
                    "the atproto-proxy header must be {did}#{service}",
                );
            };
            let configured = to.did == appview.did() && to.service == "bsky_appview";
            if !configured && !has_credential {
                return auth_required(&state);
            }
            match appview.route(&to).await {
                Ok(route) => route,
                Err(crate::appview::Unresolved) => {
                    return xrpc_error(
                        StatusCode::BAD_REQUEST,
                        "InvalidRequest",
                        "could not resolve proxy did service url",
                    );
                }
            }
        }
    };
    let audience = match &route {
        crate::appview::Route::Configured => appview.did().to_owned(),
        crate::appview::Route::Resolved { did, .. } => did.clone(),
    };
    if crate::appview::is_privileged(&nsid) && !has_credential {
        return auth_required(&state);
    }

    // Credentials only from `Authorization`: the dashboard's cookie is a
    // browser session on this origin, and a cross-site page must not be able
    // to make the member's key vouch for a call they never made. A request
    // with no `Authorization` forwards anonymously, to the configured AppView
    // only; one with a bad credential is refused, not downgraded.
    let token = if has_credential {
        let caller = match caller(&state, &headers, &method, &uri).await {
            Ok(caller) => caller,
            Err(response) => return response,
        };
        if !caller.kind.has_scope(SCOPE_TRANSITION_GENERIC) {
            return private(scope_missing(SCOPE_TRANSITION_GENERIC));
        }
        if crate::appview::is_privileged(&nsid) && !caller.kind.may_use_chat() {
            return private(xrpc_error(
                StatusCode::BAD_REQUEST,
                "InvalidToken",
                "Bad token method",
            ));
        }
        let key = match signing_key(&state, &caller.user).await {
            Ok(key) => key,
            Err(response) => return private(response),
        };
        let at = now();
        match service_auth::issue(
            &key,
            &did_of(&caller.user, &state),
            &audience,
            Some(&nsid),
            at + service_auth::TTL_SECONDS,
            at,
        ) {
            Ok(token) => Some(token),
            Err(e) => {
                tracing::error!(error = %e, "minting a service token for a proxied call failed");
                return private(xrpc_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalServerError",
                    "could not authorize the proxied call",
                ));
            }
        }
    } else {
        None
    };

    let path_and_query = uri
        .path_and_query()
        .map_or(uri.path(), |pq| pq.as_str())
        .to_owned();
    let authenticated = token.is_some();
    let response = appview
        .forward(&route, method, &path_and_query, &headers, body, token)
        .await;
    if authenticated {
        private(response)
    } else {
        response
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/xrpc/com.atproto.repo.getRecord", get(get_record))
        .route("/xrpc/com.atproto.repo.describeRepo", get(describe_repo))
        .route("/xrpc/com.atproto.repo.listRecords", get(list_records))
        .route(
            "/xrpc/com.atproto.identity.resolveHandle",
            get(resolve_handle),
        )
        .route("/xrpc/app.bsky.actor.getPreferences", get(get_preferences))
        .route("/xrpc/app.bsky.actor.putPreferences", post(put_preferences))
        .route("/xrpc/com.atproto.sync.getRepo", get(get_repo))
        .route("/xrpc/com.atproto.sync.getBlocks", get(get_blocks))
        .route("/xrpc/com.atproto.sync.getRecord", get(sync_get_record))
        .route("/xrpc/_health", get(health))
        .route(
            "/xrpc/com.atproto.sync.getLatestCommit",
            get(get_latest_commit),
        )
        .route("/xrpc/com.atproto.sync.getRepoStatus", get(get_repo_status))
        .route("/xrpc/com.atproto.sync.listRepos", get(list_repos))
        .route(
            "/xrpc/com.atproto.sync.subscribeRepos",
            get(subscribe_repos),
        )
        .route(
            "/xrpc/com.atproto.server.describeServer",
            get(describe_server),
        )
        .route("/xrpc/com.atproto.repo.createRecord", post(create_record))
        .route("/xrpc/com.atproto.repo.putRecord", post(put_record))
        .route("/xrpc/com.atproto.repo.deleteRecord", post(delete_record))
        .route("/xrpc/com.atproto.repo.applyWrites", post(apply_writes))
        .route("/xrpc/com.atproto.repo.swapRecord", post(swap_record))
        .route("/xrpc/com.atproto.repo.swapCommit", post(swap_commit))
        // The legacy session surface (2, A and 2, B), apex-only like the rest.
        .route(
            "/xrpc/com.atproto.server.createSession",
            post(create_session),
        )
        .route("/xrpc/com.atproto.server.getSession", get(get_session))
        .route(
            "/xrpc/com.atproto.server.refreshSession",
            post(refresh_session),
        )
        .route(
            "/xrpc/com.atproto.server.deleteSession",
            post(delete_session),
        )
        .route(
            "/xrpc/com.atproto.server.createAppPassword",
            post(create_app_password),
        )
        .route(
            "/xrpc/com.atproto.server.listAppPasswords",
            get(list_app_passwords),
        )
        .route(
            "/xrpc/com.atproto.server.revokeAppPassword",
            post(revoke_app_password),
        )
        .route(
            "/xrpc/com.atproto.server.getServiceAuth",
            get(get_service_auth),
        )
        // Every method the wildcard serves, so a literal route doesn't turn
        // today's 501 into axum's 405 (stage 4d).
        .route(
            "/xrpc/com.atproto.repo.uploadBlob",
            get(upload_blob_other)
                .post(upload_blob)
                .put(upload_blob_other),
        )
        .route(
            "/xrpc/com.atproto.sync.getBlob",
            get(get_blob).post(get_blob_other).put(get_blob_other),
        )
        .route(
            "/xrpc/com.atproto.sync.listBlobs",
            get(list_blobs).post(list_blobs_other).put(list_blobs_other),
        )
        // Last, and a wildcard: literal segments match first.
        .route(
            "/xrpc/{nsid}",
            get(unknown_method).post(unknown_method).put(unknown_method),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real `JoinError`: the task panicked.
    async fn panicked() -> tokio::task::JoinError {
        tokio::spawn(async { panic!("the follow-through panicked") })
            .await
            .unwrap_err()
    }

    #[tokio::test]
    async fn a_follow_through_that_finished_answers_its_own_result() {
        let (_, committed) = tokio::sync::oneshot::channel::<u32>();
        assert_eq!(settle(Ok(Ok(7)), committed).ok(), Some(7));
    }

    #[tokio::test]
    async fn a_failed_follow_through_after_the_commit_answers_the_commit() {
        // The write landed: answering 500 would invite a duplicate retry.
        let (tell, committed) = tokio::sync::oneshot::channel::<u32>();
        tell.send(7).unwrap();
        assert_eq!(settle(Err(panicked().await), committed).ok(), Some(7));
    }

    #[tokio::test]
    async fn a_failure_before_the_commit_is_known_says_to_check_first() {
        let (tell, committed) = tokio::sync::oneshot::channel::<u32>();
        drop(tell);
        let Err(response) = settle(Err(panicked().await), committed) else {
            panic!("nothing is known to have landed");
        };
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("may have landed"), "{message}");
        assert!(message.contains("getRecord"), "{message}");
    }

    async fn status_and_message(response: Response) -> (StatusCode, String, String) {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        (
            status,
            body["error"].as_str().unwrap().to_string(),
            body["message"].as_str().unwrap().to_string(),
        )
    }

    #[tokio::test]
    async fn every_write_error_answers_as_the_old_path_did() {
        // One-profile spec, P2: typed for commit_built, unchanged on the wire.
        let cases = [
            (
                WriteError::NoRepo,
                404,
                "RecordNotFound",
                "this repository does not exist",
            ),
            (
                WriteError::Storage,
                500,
                "InternalServerError",
                "repository storage is unavailable",
            ),
            (
                WriteError::RootUnreadable,
                500,
                "InternalServerError",
                "the stored repo root is unreadable",
            ),
            (
                WriteError::NoKey,
                404,
                "RecordNotFound",
                "this repository has no signing key",
            ),
            (
                WriteError::KeyStore("down".into()),
                404,
                "RecordNotFound",
                "this repository has no signing key",
            ),
            (
                WriteError::KeyUnreadable,
                500,
                "InternalServerError",
                "signing key unavailable",
            ),
            (
                WriteError::SwapCommit,
                400,
                "InvalidSwap",
                "swapCommit did not match the current repo commit",
            ),
            (
                WriteError::Unrecorded,
                503,
                "InternalServerError",
                "the write could not be recorded; try again",
            ),
            (
                WriteError::Concurrent,
                409,
                "ConcurrentWrite",
                "the repository moved while this write was in flight",
            ),
            (
                WriteError::MayHaveLanded,
                500,
                "InternalServerError",
                "the write did not finish and may have landed: check with getRecord before retrying",
            ),
            (
                WriteError::Refused(brolly_atproto::repo::RepoError::InvalidRecord("bad".into())),
                400,
                "InvalidRequest",
                "",
            ),
        ];
        for (error, status, code, message) in cases {
            let label = format!("{error:?}");
            let (got_status, got_code, got_message) =
                status_and_message(error.into_response()).await;
            assert_eq!(got_status.as_u16(), status, "{label}");
            assert_eq!(got_code, code, "{label}");
            if !message.is_empty() {
                assert_eq!(got_message, message, "{label}");
            }
        }
    }
}
