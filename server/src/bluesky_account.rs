//! bsky.app's Settings → Account (spec 2026-12-18, T15): custom handles,
//! and clear answers for the account methods the dashboard owns.

/// The Bluesky account items (spec 2026-12-18, T15). Only main.rs reads it,
/// into AppState::bluesky_account. It gates `updateHandle` and the account
/// methods' answers alone: every read path honours a custom handle whatever
/// it says (R13).
pub const BLUESKY_ACCOUNT: bool = false;

/// The handle resolver's test seam (spec T15): tests install a map through
/// `AppState::handle_resolver`. Compiled only with `test-hooks`.
#[cfg(feature = "test-hooks")]
pub mod seam {
    /// A fake PLC directory's answer, when it gives one.
    pub type Submission<'a> = std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<Result<(), String>>> + Send + 'a>,
    >;

    /// Resolves a handle's DID by DNS TXT and by HTTPS.
    pub trait Resolve: Send + Sync {
        /// The TXT records at `name`.
        fn txt<'a>(
            &'a self,
            name: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<String>> + Send + 'a>>;
        /// The body of `https://{domain}/.well-known/atproto-did`.
        fn well_known<'a>(
            &'a self,
            domain: &'a str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>>;
        /// A fake PLC directory: `Some` answers a submission in its place
        /// (`Err` is a refusal); `None`, the default, leaves it to the
        /// instance's PLC client.
        fn submit<'a>(
            &'a self,
            _did: &'a str,
            _operation: &'a serde_json::Value,
        ) -> Submission<'a> {
            Box::pin(async { None })
        }
    }
}

use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use brolly_atproto::{firehose, identity, keys, plc};
use brolly_identity::db::{self, User};
use serde_json::{Value, json};

use crate::AppState;
use crate::xrpc::{caller, private, xrpc_error};

/// A member's Bluesky handle (R13): their custom one, else `username.base`.
/// Every surface that names the handle asks here, whatever the switch says.
pub fn handle_for(user: &User, base_domain: &str) -> String {
    user.atproto_handle
        .clone()
        .unwrap_or_else(|| format!("{}.{}", user.username, base_domain))
}

/// The account methods the dashboard owns: answered, never forwarded.
const DASHBOARD_METHODS: &[&str] = &[
    "com.atproto.server.requestEmailUpdate",
    "com.atproto.server.updateEmail",
    "com.atproto.server.requestEmailConfirmation",
    "com.atproto.server.confirmEmail",
    "com.atproto.server.requestPasswordReset",
    "com.atproto.server.resetPassword",
    "com.atproto.server.deactivateAccount",
    "com.atproto.server.activateAccount",
    "com.atproto.server.requestAccountDelete",
    "com.atproto.server.deleteAccount",
];

const UPDATE_HANDLE: &str = "com.atproto.identity.updateHandle";
const INVITE_CODES: &str = "com.atproto.server.getAccountInviteCodes";
const ACCOUNT_STATUS: &str = "com.atproto.server.checkAccountStatus";

/// Whether [`answer`] answers `nsid` (when the switch is on).
pub fn answers(nsid: &str) -> bool {
    DASHBOARD_METHODS.contains(&nsid)
        || [UPDATE_HANDLE, INVITE_CODES, ACCOUNT_STATUS].contains(&nsid)
}

/// The answer to one of [`answers`]' methods (spec T15).
pub async fn answer(
    state: &AppState,
    nsid: &str,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    body: Body,
) -> Response {
    if DASHBOARD_METHODS.contains(&nsid) {
        return xrpc_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            &format!(
                "Manage this from your account page: https://{}/account",
                state.base_domain
            ),
        );
    }
    let caller = match caller(state, headers, method, uri).await {
        Ok(caller) => caller,
        Err(response) => return response,
    };
    match nsid {
        INVITE_CODES => private(Json(json!({"codes": []})).into_response()),
        ACCOUNT_STATUS => private(account_status(state, &caller.user).await),
        _ => {
            if *method != Method::POST {
                return xrpc_error(
                    StatusCode::BAD_REQUEST,
                    "InvalidRequest",
                    "updateHandle is a procedure",
                );
            }
            if !caller.kind.may_manage_app_passwords() {
                return private(xrpc_error(
                    StatusCode::BAD_REQUEST,
                    "InvalidToken",
                    "Bad token method",
                ));
            }
            let Ok(bytes) = axum::body::to_bytes(body, 16 * 1024).await else {
                return private(invalid_handle("Handle is not valid"));
            };
            let handle = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v["handle"].as_str().map(str::to_string));
            let Some(handle) = handle else {
                return private(xrpc_error(
                    StatusCode::BAD_REQUEST,
                    "InvalidRequest",
                    "Input must have the property \"handle\"",
                ));
            };
            private(update_handle(state, &caller.user, &handle).await)
        }
    }
}

fn invalid_handle(message: &str) -> Response {
    xrpc_error(StatusCode::BAD_REQUEST, "InvalidHandle", message)
}

fn not_available() -> Response {
    xrpc_error(
        StatusCode::BAD_REQUEST,
        "HandleNotAvailable",
        "Handle already taken",
    )
}

/// Top-level domains a handle may not end in (the ATProto handle spec).
const DISALLOWED_TLDS: &[&str] = &[
    "local",
    "arpa",
    "internal",
    "onion",
    "alt",
    "invalid",
    "localhost",
    "test",
    "example",
];

/// The ATProto handle syntax, less the disallowed TLDs.
fn valid_syntax(handle: &str) -> bool {
    brolly_atproto::lexicon::formats::check("handle", handle)
        && handle
            .rsplit('.')
            .next()
            .is_some_and(|tld| !DISALLOWED_TLDS.contains(&tld))
}

/// `com.atproto.identity.updateHandle` (spec T15, D17, R12).
async fn update_handle(state: &AppState, user: &User, requested: &str) -> Response {
    let handle = requested.trim().trim_end_matches('.').to_ascii_lowercase();
    let default = format!("{}.{}", user.username, state.base_domain).to_ascii_lowercase();
    let custom = handle != default;
    if custom {
        if handle == state.base_domain || handle.ends_with(&format!(".{}", state.base_domain)) {
            return invalid_handle("Handle must be your default handle or a domain you control");
        }
        if !valid_syntax(&handle) {
            return invalid_handle("Handle is not valid");
        }
    }
    let Some(did) = user.did_plc.clone() else {
        return xrpc_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "Your identity can't change handles yet",
        );
    };
    let current = handle_for(user, &state.base_domain).to_ascii_lowercase();
    if current == handle {
        return Json(json!({})).into_response();
    }
    if let Err(_wait) = state
        .limiter
        .check(crate::ratelimit::Gate::HandleChange, &user.id.to_string())
    {
        return xrpc_error(
            StatusCode::TOO_MANY_REQUESTS,
            "RateLimitExceeded",
            "Too many handle changes; try again tomorrow",
        );
    }
    if custom {
        match db::find_by_atproto_handle(&state.pool, &handle).await {
            Ok(Some(other)) if other.id != user.id => return not_available(),
            Ok(_) => {}
            Err(e) => {
                tracing::error!(error = %e, "looking up a handle failed");
                return failed();
            }
        }
        // 1. Verify, outside the lock (R12).
        if !resolves_to(state, &handle, &did).await {
            return invalid_handle(
                "Handle does not resolve to your DID; check the DNS record or the \
                 .well-known/atproto-did file",
            );
        }
        // 2. Reserve: a losing race is HandleNotAvailable.
        let reserved = sqlx::query(
            "UPDATE users SET atproto_handle_pending = $2 WHERE id = $1 AND NOT EXISTS \
             (SELECT 1 FROM users WHERE id <> $1 AND (lower(atproto_handle) = $2 \
              OR lower(atproto_handle_pending) = $2))",
        )
        .bind(user.id)
        .bind(&handle)
        .execute(&state.pool)
        .await;
        match reserved {
            Ok(done) if done.rows_affected() == 1 => {}
            Ok(_) => return not_available(),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => return not_available(),
            Err(e) => {
                tracing::error!(error = %e, "reserving a handle failed");
                return failed();
            }
        }
    }
    // 3. The PLC operation, under the member lock (chained on `prev`).
    let event = {
        let _lock = state.member_locks.lock(user.id).await;
        match change_identity(state, user, &did, &handle).await {
            Ok(event) => event,
            Err(response) => {
                release(state, user).await;
                return response;
            }
        }
    };
    // 4. The column, then `#identity`.
    let stored = sqlx::query(
        "UPDATE users SET atproto_handle = $2, atproto_handle_pending = NULL WHERE id = $1",
    )
    .bind(user.id)
    .bind(custom.then_some(handle.as_str()))
    .execute(&state.pool)
    .await;
    if let Err(e) = stored {
        // The PLC has it; the minute pass repairs the column from the log.
        tracing::error!(error = %e, user = %user.id, "a handle change reached the PLC and not the column");
    }
    if let Some(event) = event {
        let _ = state.commits.send(firehose::Event::Identity(event));
    }
    Json(json!({})).into_response()
}

fn failed() -> Response {
    xrpc_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "InternalServerError",
        "the handle could not be changed",
    )
}

async fn release(state: &AppState, user: &User) {
    let _ = sqlx::query("UPDATE users SET atproto_handle_pending = NULL WHERE id = $1")
        .bind(user.id)
        .execute(&state.pool)
        .await;
}

/// Build, submit and (once accepted) log the handle's PLC operation (R12):
/// a refused submission never becomes the chain head.
async fn change_identity(
    state: &AppState,
    user: &User,
    did: &str,
    handle: &str,
) -> Result<Option<firehose::IdentityEvent>, Response> {
    let head = match identity::head(&state.pool, user.id).await {
        Ok(Some(head)) => head,
        Ok(None) => {
            return Err(xrpc_error(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "Your identity can't change handles yet",
            ));
        }
        Err(e) => {
            tracing::error!(error = %e, "reading the PLC head failed");
            return Err(failed());
        }
    };
    let rotation = match db::load_key(&state.pool, user.id, keys::ATPROTO_ROTATION).await {
        Ok(Some((private, _))) => match keys::SigningKey::from_bytes(&private) {
            Ok(key) => key,
            Err(e) => {
                tracing::error!(error = %e, "the rotation key does not load");
                return Err(failed());
            }
        },
        _ => {
            return Err(xrpc_error(
                StatusCode::BAD_REQUEST,
                "InvalidRequest",
                "Your identity can't change handles yet",
            ));
        }
    };
    let operation =
        plc::update_handle(&head.operation, &head.cid, handle, &rotation).map_err(|e| {
            tracing::error!(error = %e, "building the handle operation failed");
            failed()
        })?;
    let submitted = submit(state, did, &operation).await.map_err(|why| {
        tracing::warn!(%why, %did, "the PLC directory did not take a handle change");
        xrpc_error(
            StatusCode::BAD_GATEWAY,
            "UpstreamFailure",
            "The PLC directory did not accept the change; try again later",
        )
    })?;
    let (cid, event) = identity::record_operation(&state.pool, Some(user.id), did, &operation)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "logging the handle operation failed");
            failed()
        })?;
    if submitted && let Err(e) = identity::mark_submitted(&state.pool, &cid).await {
        tracing::error!(error = %e, "marking the handle operation submitted failed");
    }
    Ok(event)
}

/// Submit to the PLC directory: `Ok(true)` accepted, `Ok(false)` no
/// directory configured (logged unsubmitted, as genesis is), `Err` refused
/// or unreachable.
async fn submit(state: &AppState, did: &str, operation: &plc::Operation) -> Result<bool, String> {
    #[cfg(feature = "test-hooks")]
    if let Some(resolver) = &state.handle_resolver {
        let json = serde_json::to_value(operation).map_err(|e| e.to_string())?;
        if let Some(answer) = resolver.submit(did, &json).await {
            return answer.map(|()| true);
        }
    }
    match &state.plc_client {
        Some(client) => plc::submit(client, did, operation)
            .await
            .map(|()| true)
            .map_err(|e| e.to_string()),
        None => Ok(false),
    }
}

/// Whether `handle` names `did`: DNS TXT `_atproto.{handle}` first, then
/// `https://{handle}/.well-known/atproto-did`, 5 s each.
async fn resolves_to(state: &AppState, handle: &str, did: &str) -> bool {
    let wanted = format!("did={did}");
    let txt = txt_records(state, &format!("_atproto.{handle}")).await;
    if txt.iter().any(|record| record.trim() == wanted) {
        return true;
    }
    well_known(state, handle)
        .await
        .is_some_and(|body| body.trim() == did)
}

async fn txt_records(state: &AppState, name: &str) -> Vec<String> {
    #[cfg(feature = "test-hooks")]
    if let Some(resolver) = &state.handle_resolver {
        return resolver.txt(name).await;
    }
    #[cfg(not(feature = "test-hooks"))]
    let _ = state;
    let Ok(builder) = hickory_resolver::TokioResolver::builder_tokio() else {
        return Vec::new();
    };
    let Ok(resolver) = builder.build() else {
        return Vec::new();
    };
    let lookup = tokio::time::timeout(
        Duration::from_secs(5),
        resolver.txt_lookup(format!("{name}.")),
    )
    .await;
    let Ok(Ok(lookup)) = lookup else {
        return Vec::new();
    };
    lookup
        .answers()
        .iter()
        .filter_map(|record| match &record.data {
            hickory_resolver::proto::rr::RData::TXT(txt) => Some(
                txt.txt_data
                    .iter()
                    .map(|part| String::from_utf8_lossy(part).into_owned())
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect()
}

/// The `.well-known/atproto-did` body, through the hardened client (public
/// addresses only, no redirects, https).
async fn well_known(state: &AppState, domain: &str) -> Option<String> {
    #[cfg(feature = "test-hooks")]
    if let Some(resolver) = &state.handle_resolver {
        return resolver.well_known(domain).await;
    }
    #[cfg(not(feature = "test-hooks"))]
    let _ = state;
    let client =
        crate::client_metadata::hardened_http(false, false, Duration::from_secs(5)).ok()?;
    let response = client
        .get(format!("https://{domain}/.well-known/atproto-did"))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = response.bytes().await.ok()?;
    if bytes.len() > 2048 {
        return None;
    }
    String::from_utf8(bytes.to_vec()).ok()
}

/// `com.atproto.server.checkAccountStatus`, read from the books.
async fn account_status(state: &AppState, user: &User) -> Response {
    let repo = brolly_atproto::state::load(&state.pool, user.id)
        .await
        .ok()
        .flatten();
    let (mut blocks_count, mut records) = (0usize, 0usize);
    if let Some(repo) = &repo
        && let Ok(root) = repo.root_cid.parse::<atrium_repo::Cid>()
        && let Ok(store) = state.stores.repo_blocks(user.id)
        && let Ok(again) = state.stores.repo_blocks(user.id)
    {
        use brolly_atproto::blocks::PodBlocks;
        let mut blocks = PodBlocks::new(store);
        records = brolly_atproto::repo::entries(&mut blocks, root)
            .await
            .map(|e| e.len())
            .unwrap_or(0);
        blocks_count = brolly_atproto::repo::reachable(PodBlocks::new(again), root)
            .await
            .map(|b| b.len())
            .unwrap_or(0);
    }
    let blobs: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT cid) FROM atproto_record_blobs WHERE user_id = $1",
    )
    .bind(user.id)
    .fetch_one(&state.pool)
    .await
    .unwrap_or(0);
    Json(json!({
        "activated": user.is_active(),
        "validDid": user.did_plc.is_some(),
        "repoCommit": repo.as_ref().map(|r| r.root_cid.clone()),
        "repoRev": repo.as_ref().map(|r| r.rev.as_str().to_string()),
        "repoBlocks": blocks_count,
        "indexedRecords": records,
        "privateStateValues": 0,
        "expectedBlobs": blobs,
        "importedBlobs": blobs,
    }))
    .into_response()
}

/// The minute pass's handle repair (spec T15, R12): the local PLC log's
/// head names each member's handle; a column that disagrees is set from it,
/// and `#identity` announces the change. One query over every member.
pub async fn repair_handles(state: &AppState) -> usize {
    type Head = (uuid::Uuid, String, Option<String>, String, Value);
    let heads: Vec<Head> = match sqlx::query_as(
        "SELECT DISTINCT ON (o.user_id) o.user_id, u.username, u.atproto_handle, o.did, \
         o.operation FROM atproto_plc_operations o JOIN users u ON u.id = o.user_id \
         ORDER BY o.user_id, o.created_at DESC",
    )
    .fetch_all(&state.pool)
    .await
    {
        Ok(heads) => heads,
        Err(e) => {
            tracing::error!(error = %e, "reading the PLC heads failed");
            return 0;
        }
    };
    let mut repaired = 0;
    for (user_id, username, stored, did, operation) in heads {
        let Some(named) = operation["alsoKnownAs"]
            .as_array()
            .and_then(|aliases| {
                aliases
                    .iter()
                    .find_map(|a| a.as_str().and_then(|a| a.strip_prefix("at://")))
            })
            .map(str::to_ascii_lowercase)
        else {
            continue;
        };
        let default = format!("{username}.{}", state.base_domain).to_ascii_lowercase();
        let wanted = (named != default).then_some(named.clone());
        if wanted == stored.as_deref().map(str::to_ascii_lowercase) {
            continue;
        }
        let event = async {
            let mut tx = state.pool.begin().await?;
            sqlx::query(
                "UPDATE users SET atproto_handle = $2, atproto_handle_pending = NULL WHERE id = $1",
            )
            .bind(user_id)
            .bind(wanted.as_deref())
            .execute(&mut *tx)
            .await?;
            let event = firehose::record_identity(&mut tx, &did, Some(&named)).await?;
            tx.commit().await?;
            Ok::<_, db::DbError>(event)
        }
        .await;
        match event {
            Ok(event) => {
                repaired += 1;
                let _ = state.commits.send(firehose::Event::Identity(event));
            }
            Err(e) => {
                tracing::error!(error = %e, user = %user_id, "repairing a handle from the PLC log failed");
            }
        }
    }
    repaired
}
