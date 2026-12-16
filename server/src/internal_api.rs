//! The service API: what an app in front of the instance (`FrontEnd`) needs
//! to run the account lifecycle — create, check a username, find by WebID,
//! check a password, delete, sign a just-made account in (ADR 0024) — and to
//! provision an agent's WebID for the `client_credentials` grant (ADR 0023).
//!
//! Under `/internal/v1/`, not `/api/`, which the Mastodon catch-all owns.
//! Apex-only (ADR 0009), and mounted only when `BROLLY_SERVICE_TOKEN` is set.
//! Every call carries `Authorization: Bearer <token>`. The header is parsed by
//! `extract::credential` in `brolly-identity`, the one place that parses
//! credentials (`tests/architecture.rs`); here the token is only hashed and
//! compared. No `Subject` is made: the caller is the front end, not a member.

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::{BytesRejection, JsonRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use brolly_identity::db::{self, DbError, User};
use brolly_identity::subject::Credential;
use brolly_identity::{extract, routing, webid};
use brolly_store::StoreError;
use brolly_store::resources::{Content, PodRead};
use serde::Deserialize;
use serde_json::json;

use crate::AppState;
use crate::admin::{AgentAccountError, create_agent_account};
use crate::auth::{
    Admission, RegistrationError, create_member, is_reserved_username, validate_username,
};
use crate::provision::AccountError;
use crate::ratelimit::{Gate, too_many};
use crate::solid_oidc::{LinkError, verify_webid};
use brolly_solid::oidc::store as solid_store;

/// How long a reset link works, and how soon another can be minted.
const RESET_TTL: time::Duration = time::Duration::hours(1);
const RESET_COOLDOWN: time::Duration = time::Duration::minutes(5);

/// How long a sign-in link works, and how new its account must be (ADR 0024):
/// the link is the first login of an account the front end just made.
const SIGN_IN_TTL: time::Duration = time::Duration::minutes(1);
const SIGN_IN_MAX_ACCOUNT_AGE: time::Duration = time::Duration::minutes(15);

/// The routes, guarded. Mounted by `app()` only when a token is configured.
pub fn routes(state: AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/internal/v1/accounts",
            post(create_account).get(find_account),
        )
        .route("/internal/v1/accounts/{username}", delete(delete_account))
        .route(
            "/internal/v1/accounts/{username}/verify-password",
            post(verify_password),
        )
        .route(
            "/internal/v1/accounts/{username}/files/{*path}",
            get(get_file)
                .put(put_file)
                .delete(delete_file)
                .layer(DefaultBodyLimit::max(MAX_FILE_BYTES)),
        )
        .route(
            "/internal/v1/accounts/{username}/acl/{*path}",
            put(put_acl).layer(DefaultBodyLimit::max(MAX_FILE_BYTES)),
        )
        .route(
            "/internal/v1/usernames/{username}",
            get(username_availability),
        )
        .route(
            "/internal/v1/accounts/{username}/sign-in-links",
            post(issue_sign_in_link),
        )
        .route("/internal/v1/password-resets", post(issue_password_reset))
        .route("/internal/v1/agents", post(create_agent))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_service,
        ))
        // Outermost, so a member's subdomain answers 404 before the token is
        // looked at: the API does not exist there.
        .layer(axum::middleware::from_fn_with_state(
            state,
            crate::solid_oidc::apex_only,
        ))
}

/// The front end's token, or 401.
async fn require_service(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());
    // Comparing hashes, not tokens: the stored value is the hash, and a
    // timing difference in comparing two SHA-256 digests says nothing useful
    // about the token.
    let presented = match extract::credential(authorization, None) {
        Some(Credential::Bearer(token)) => Some(db::hash_secret(&token)),
        _ => None,
    };
    match (presented, state.front_end.service_token_hash.as_deref()) {
        (Some(presented), Some(expected)) if presented == expected => next.run(request).await,
        _ => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(json!({ "error": "unauthorized" })),
        )
            .into_response(),
    }
}

/// What the front end learns about an account.
fn account(user: &User, base_domain: &str) -> serde_json::Value {
    json!({
        "username": user.username,
        "email": user.email,
        "webId": webid::webid(&user.username, base_domain),
        "storage": routing::storage_root(&user.username, base_domain),
    })
}

fn validation(field: &str, reason: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "error": "validation", "field": field, "reason": reason })),
    )
        .into_response()
}

/// A body axum could not read (not JSON, wrong content type, a field
/// missing) answers in the API's own shape, not axum's plain text, so the
/// front end can always parse the error.
fn unreadable(rejection: JsonRejection) -> Response {
    validation("body", &rejection.body_text())
}

fn conflict(error: &str) -> Response {
    (StatusCode::CONFLICT, Json(json!({ "error": error }))).into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": "not_found" }))).into_response()
}

fn server_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "server_error" })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub struct NewAccount {
    username: String,
    email: String,
    password: String,
}

/// `POST /internal/v1/accounts`
///
/// No invite (`Admission::Service`) and no `Signup` gate: the front end holds
/// the token, runs its own door, and sends every signup from the same few
/// addresses.
async fn create_account(
    State(state): State<AppState>,
    body: Result<Json<NewAccount>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => return unreadable(rejection),
    };
    let email = body.email.trim();
    if email.is_empty() {
        return validation("email", "An email is required.");
    }
    match create_member(
        &state,
        &body.username,
        Some(email),
        &body.password,
        Admission::Service,
    )
    .await
    {
        Ok(user) => (
            StatusCode::CREATED,
            Json(account(&user, &state.base_domain)),
        )
            .into_response(),
        Err(RegistrationError::Username(reason)) => validation("username", &reason),
        Err(RegistrationError::PasswordShort) => {
            validation("password", "Use at least 12 characters.")
        }
        Err(RegistrationError::UsernameTaken) => conflict("username_taken"),
        Err(RegistrationError::EmailTaken) => conflict("email_taken"),
        // `Admission::Service` never asks for an invite, so this is a bug.
        Err(RegistrationError::InviteInvalid) | Err(RegistrationError::ServerError) => {
            server_error()
        }
    }
}

/// `GET /internal/v1/usernames/{username}`
async fn username_availability(
    State(state): State<AppState>,
    Path(username): Path<String>,
) -> Response {
    let body = if validate_username(&username).is_err() {
        let reason = if is_reserved_username(&username) {
            "reserved"
        } else {
            "invalid"
        };
        json!({ "available": false, "reason": reason })
    } else {
        match db::find_by_username(&state.pool, &username).await {
            Ok(Some(_)) => json!({ "available": false, "reason": "taken" }),
            Ok(None) => json!({ "available": true }),
            Err(e) => {
                tracing::error!(error = %e, "username lookup failed");
                return server_error();
            }
        }
    };
    Json(body).into_response()
}

#[derive(Deserialize)]
pub struct ByWebId {
    #[serde(rename = "webId")]
    web_id: String,
}

/// The username a WebID of this instance names, or `None` for anything that
/// is not exactly `webid::webid(username, base)`.
fn username_for_webid(web_id: &str, base_domain: &str) -> Option<String> {
    let url = url::Url::parse(web_id).ok()?;
    let username = extract::subdomain_user(url.host_str()?, base_domain)?;
    (webid::webid(&username, base_domain) == web_id).then_some(username)
}

/// `GET /internal/v1/accounts?webId=`
async fn find_account(State(state): State<AppState>, Query(query): Query<ByWebId>) -> Response {
    let Some(username) = username_for_webid(&query.web_id, &state.base_domain) else {
        return not_found();
    };
    match db::find_by_username(&state.pool, &username).await {
        Ok(Some(user)) => Json(account(&user, &state.base_domain)).into_response(),
        Ok(None) => not_found(),
        Err(e) => {
            tracing::error!(error = %e, "account lookup failed");
            server_error()
        }
    }
}

#[derive(Deserialize)]
pub struct PasswordCheck {
    password: String,
}

/// `POST /internal/v1/accounts/{username}/verify-password`
///
/// The front end's delete page asks for the password; this is that check.
/// Unknown members and wrong passwords answer alike (`db::authenticate`).
async fn verify_password(
    State(state): State<AppState>,
    Path(username): Path<String>,
    body: Result<Json<PasswordCheck>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => return unreadable(rejection),
    };
    if let Err(wait) = state.limiter.check(
        Gate::ServicePassword,
        &format!("user:{}", username.to_lowercase()),
    ) {
        return too_many(wait);
    }
    match db::authenticate(&state.pool, &username, &body.password).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(DbError::BadCredentials) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "bad_credentials" })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "password check failed");
            server_error()
        }
    }
}

/// `DELETE /internal/v1/accounts/{username}`
async fn delete_account(State(state): State<AppState>, Path(username): Path<String>) -> Response {
    let user = match db::find_by_username(&state.pool, &username).await {
        Ok(Some(user)) => user,
        Ok(None) => return not_found(),
        Err(e) => {
            tracing::error!(error = %e, "account lookup failed before deletion");
            return server_error();
        }
    };
    match crate::provision::delete_account(&state.pool, &state.stores, &state.commits, &user).await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => server_error(),
    }
}

#[derive(Deserialize)]
pub struct ResetRequest {
    email: String,
}

/// `POST /internal/v1/password-resets`
///
/// The front end emails the link; brolly sends no mail (spec D5). An unknown
/// or disabled email and a request inside the cooldown both answer `204`, so
/// the answer never says which addresses have accounts and the front end's
/// form cannot flood an inbox.
async fn issue_password_reset(
    State(state): State<AppState>,
    body: Result<Json<ResetRequest>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => return unreadable(rejection),
    };
    let user = match db::find_by_email(&state.pool, body.email.trim()).await {
        Ok(Some(user)) if user.status == "active" => user,
        Ok(_) => return StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "email lookup failed for a password reset");
            return server_error();
        }
    };
    match db::issue_password_reset(&state.pool, user.id, RESET_TTL, RESET_COOLDOWN).await {
        Ok(Some((token, expires_at))) => {
            let mut reset_url =
                match url::Url::parse(&format!("https://{}/reset", state.base_domain)) {
                    Ok(url) => url,
                    Err(e) => {
                        tracing::error!(error = %e, "the reset URL does not parse");
                        return server_error();
                    }
                };
            reset_url.query_pairs_mut().append_pair("token", &token);
            let expires_at = expires_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default();
            (
                StatusCode::CREATED,
                Json(json!({ "resetUrl": reset_url.as_str(), "expiresAt": expires_at })),
            )
                .into_response()
        }
        Ok(None) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "minting a reset link failed");
            server_error()
        }
    }
}

#[derive(Deserialize, Default)]
pub struct SignInRequest {
    /// Where the browser goes once signed in: an absolute `http(s)` URL (the
    /// front end's own page, which then starts its login) or a path here.
    next: Option<String>,
}

/// A sign-in link's `next`: a path on this host, or an absolute `http(s)` URL
/// with no credentials in it. The front end names it, holding the token.
fn sign_in_next(next: &str) -> Result<String, &'static str> {
    if next.len() > 2048 {
        return Err("next is too long.");
    }
    if next.starts_with('/') && !next.starts_with("//") {
        return if next.chars().any(|c| c.is_ascii_control() || c == '\\') {
            Err("next must be a path on this instance or an http(s) URL.")
        } else {
            Ok(next.to_string())
        };
    }
    match url::Url::parse(next) {
        Ok(url)
            if matches!(url.scheme(), "https" | "http")
                && url.username().is_empty()
                && url.password().is_none()
                && url.host().is_some() =>
        {
            Ok(url.into())
        }
        _ => Err("next must be a path on this instance or an http(s) URL."),
    }
}

/// `POST /internal/v1/accounts/{username}/sign-in-links`
///
/// A one-minute, single-use link that signs a just-made account in (ADR 0024):
/// the front end creates the account, mints this, and sends the browser to it,
/// so the member's first login needs no second password. Only for an account
/// made in the last fifteen minutes (`409 account_not_new` otherwise): the
/// service token makes accounts, and this keeps it from becoming a way into
/// anyone's established one.
async fn issue_sign_in_link(
    State(state): State<AppState>,
    Path(username): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    // The body is optional: none at all means no `next`.
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        SignInRequest::default()
    } else {
        match serde_json::from_slice::<SignInRequest>(&body) {
            Ok(body) => body,
            Err(e) => return validation("body", &e.to_string()),
        }
    };
    let next = match body.next.as_deref().map(sign_in_next).transpose() {
        Ok(next) => next,
        Err(reason) => return validation("next", reason),
    };
    let user = match db::find_by_username(&state.pool, &username).await {
        Ok(Some(user)) if user.status == "active" => user,
        Ok(_) => return not_found(),
        Err(e) => {
            tracing::error!(error = %e, "account lookup failed for a sign-in link");
            return server_error();
        }
    };
    match db::issue_sign_in_link(
        &state.pool,
        user.id,
        next.as_deref(),
        SIGN_IN_TTL,
        SIGN_IN_MAX_ACCOUNT_AGE,
    )
    .await
    {
        Ok(Some((token, expires_at))) => {
            let mut link = match url::Url::parse(&format!("https://{}/sign-in", state.base_domain))
            {
                Ok(url) => url,
                Err(e) => {
                    tracing::error!(error = %e, "the sign-in URL does not parse");
                    return server_error();
                }
            };
            link.query_pairs_mut().append_pair("token", &token);
            let expires_at = expires_at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_default();
            (
                StatusCode::CREATED,
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({ "signInUrl": link.as_str(), "expiresAt": expires_at })),
            )
                .into_response()
        }
        Ok(None) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": "account_not_new",
                "reason": "Sign-in links are only for an account made in the last fifteen minutes."
            })),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "minting a sign-in link failed");
            server_error()
        }
    }
}

#[derive(Deserialize)]
pub struct NewAgent {
    username: String,
    #[serde(rename = "webId")]
    web_id: String,
}

/// `POST /internal/v1/agents` (ADR 0023)
///
/// The console's three agent steps in one call: the service account, the
/// WebID's link, and a credential pair. Each is the console's own function —
/// `create_agent_account`, `verify_webid` and the link write `link_webid`
/// makes, `issue_client_credentials` — so the two surfaces cannot disagree
/// about what an agent is. The secret rides this response once and never a
/// log line; every answer is `no-store`, as the console's are.
async fn create_agent(
    State(state): State<AppState>,
    body: Result<Json<NewAgent>, JsonRejection>,
) -> Response {
    let mut response = provision_agent(&state, body).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    headers.insert(header::PRAGMA, header::HeaderValue::from_static("no-cache"));
    response
}

async fn provision_agent(
    state: &AppState,
    body: Result<Json<NewAgent>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => return unreadable(rejection),
    };
    let username = body.username.trim();
    let web_id = body.web_id.trim();

    // Everything that can refuse without the network or a write, first.
    if let Err(reason) = validate_username(username) {
        return validation("username", reason);
    }
    match db::find_by_username(&state.pool, username).await {
        Ok(Some(_)) => return conflict("username_taken"),
        Ok(None) => {}
        Err(e) => {
            tracing::error!(error = %e, "username lookup failed before an agent");
            return server_error();
        }
    }
    match solid_store::webid_link_owner(&state.pool, web_id).await {
        Ok(Some(_)) => return conflict("webid_linked"),
        Ok(None) => {}
        Err(e) => {
            tracing::error!(error = %e, "link lookup failed before an agent");
            return server_error();
        }
    }

    // The WebID vouches for this issuer before any account exists, so a
    // refusal leaves nothing behind.
    match verify_webid(state.webid_documents.as_ref(), &state.base_domain, web_id).await {
        Ok(()) => {}
        Err(e @ (LinkError::NotAnHttpsUrl | LinkError::LocalWebid)) => {
            return validation("webId", &e.to_string());
        }
        Err(e @ (LinkError::Dereference(_) | LinkError::NotOurIssuer)) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "error": "webid_unverified", "reason": e.to_string() })),
            )
                .into_response();
        }
        Err(LinkError::Db(e)) => {
            tracing::error!(error = %e, "verifying a WebID touched the database and failed");
            return server_error();
        }
    }

    let user = match create_agent_account(state, username, None).await {
        Ok((user, _password)) => user,
        Err(AgentAccountError::Handle(reason)) => return validation("username", reason),
        Err(AgentAccountError::Account(AccountError::UsernameTaken)) => {
            return conflict("username_taken");
        }
        Err(AgentAccountError::Account(e)) => {
            tracing::error!(error = %e, "an agent's account could not be created");
            return server_error();
        }
    };

    // From here a refusal undoes the account, so a retry starts clean.
    match solid_store::link_webid(&state.pool, user.id, web_id).await {
        Ok(solid_store::Linked::Now | solid_store::Linked::Already) => {}
        Ok(solid_store::Linked::AnotherAccount) => {
            undo(state, &user).await;
            return conflict("webid_linked");
        }
        Err(e) => {
            tracing::error!(error = %e, "an agent's WebID could not be linked");
            undo(state, &user).await;
            return server_error();
        }
    }
    match solid_store::issue_client_credentials(&state.pool, web_id).await {
        Ok((client_id, client_secret)) => {
            // The id is public; the secret never rides a log line.
            tracing::info!(
                username,
                webid = web_id,
                credential = %client_id,
                "agent provisioned by the service"
            );
            (
                StatusCode::CREATED,
                Json(json!({
                    "username": user.username,
                    "webId": web_id,
                    "clientId": client_id,
                    "clientSecret": client_secret,
                })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "an agent's credentials could not be minted");
            undo(state, &user).await;
            server_error()
        }
    }
}

/// The most one file may hold: 10 MiB, over which the answer is `413`.
const MAX_FILE_BYTES: usize = brolly_domain::media::MAX_UPLOAD_BYTES;

/// The types the service may write: images, JSON for the feed document, and
/// Turtle for the pod's RDF records (stored as a document, not a blob).
const FILE_TYPES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "application/json",
    "text/turtle",
];

/// The container the service writes under, relative to the storage root.
const FILE_ROOT: &str = "bt/";

/// Is `path` (relative to the storage root, no leading slash) one the service
/// may write: under `bt/`, plain segments, no auxiliary resource, no container?
fn valid_file_path(path: &str, container_ok: bool) -> Result<(), &'static str> {
    if !path.starts_with(FILE_ROOT) {
        return Err("The path must start with bt/.");
    }
    let mut named = path;
    if let Some(container) = path.strip_suffix('/') {
        if !container_ok {
            return Err("The path must name a file, not a container.");
        }
        named = container;
    }
    for segment in named.split('/') {
        if segment.is_empty() {
            return Err("The path cannot contain an empty segment.");
        }
        if segment == "." || segment == ".." {
            return Err("The path cannot contain a dot segment.");
        }
        if !segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err("Path segments may use only letters, digits, '.', '_' and '-'.");
        }
        if segment.ends_with(".acl") || segment.ends_with(".meta") {
            return Err("The path cannot name an auxiliary resource.");
        }
    }
    Ok(())
}

/// Where a file lives, and who the service writes as: the member, who holds
/// every mode in their own storage (so the write needs no grant of its own,
/// and an ACL under `bt/` cannot refuse it).
struct FileTarget {
    user: User,
    base: String,
    /// `/~/bt/...`, the path the LDP functions take.
    path: String,
    root: String,
    subject: brolly_identity::Subject,
}

/// The account and path a file route names, or the response that refuses it.
async fn file_target(
    state: &AppState,
    username: &str,
    path: &str,
) -> Result<FileTarget, Box<Response>> {
    target_for(state, username, path, false).await
}

/// [`file_target`], optionally accepting a container path (trailing slash).
async fn target_for(
    state: &AppState,
    username: &str,
    path: &str,
    container_ok: bool,
) -> Result<FileTarget, Box<Response>> {
    let user = match db::find_by_username(&state.pool, username).await {
        Ok(Some(user)) => user,
        Ok(None) => return Err(Box::new(not_found())),
        Err(e) => {
            tracing::error!(error = %e, "account lookup failed before a file write");
            return Err(Box::new(server_error()));
        }
    };
    if let Err(reason) = valid_file_path(path, container_ok) {
        return Err(Box::new(validation("path", reason)));
    }
    let subject = brolly_identity::Subject::local(
        user.id,
        user.did_plc.clone().unwrap_or_default(),
        webid::webid(&user.username, &state.base_domain),
        brolly_identity::Scope::parse(""),
        brolly_identity::Via::ServiceAuth,
    );
    Ok(FileTarget {
        base: format!("https://{}.{}", user.username, state.base_domain),
        path: format!("/~/{path}"),
        root: routing::storage_root(&user.username, &state.base_domain),
        subject,
        user,
    })
}

/// `PUT /internal/v1/accounts/{username}/files/{*path}`
///
/// The member's own write, made by the service on their behalf: the same
/// `prepare` and `put_in` an LDP `PUT` of a binary goes through, so metadata,
/// container membership, intermediate containers and the allow-list are
/// identical, and the quota is the one every write is held to.
async fn put_file(
    State(state): State<AppState>,
    Path((username, path)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    request: axum::extract::Request,
) -> Response {
    use axum::extract::FromRequest as _;
    let target = match file_target(&state, &username, &path).await {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bare_type = brolly_domain::syntax::media_type_of(&content_type).to_owned();
    if !FILE_TYPES.contains(&bare_type.as_str()) {
        return validation(
            "content_type",
            &format!("Content-Type must be one of: {}.", FILE_TYPES.join(", ")),
        );
    }
    let (Ok(pod), Ok(blobs)) = (
        state.stores.pod(target.user.id),
        state.stores.blobs(target.user.id),
    ) else {
        return server_error();
    };
    let write = FileWrite {
        pod,
        base: target.base.clone(),
        path: target.path.clone(),
        root: target.root.clone(),
        subject: target.subject.clone(),
        member: webid::webid(&target.user.username, &state.base_domain),
    };

    let stored = if bare_type == "text/turtle" {
        // RDF is parsed whole, as before.
        let bytes = match Bytes::from_request(request, &state).await {
            Ok(bytes) => bytes,
            Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                return too_large();
            }
            Err(rejection) => return validation("body", &rejection.body_text()),
        };
        if bytes.is_empty() {
            return validation("body", "The body cannot be empty.");
        }
        // `put_in` parses RDF and reports a syntax error as a backend failure.
        // Check here so bad Turtle is a 422, not a 500.
        let iri = format!("{}{}", target.base, target.path);
        if brolly_domain::syntax::parse(&bytes, brolly_domain::syntax::ReadFormat::Turtle, &iri)
            .is_err()
        {
            return validation("body", "The body must be valid Turtle.");
        }
        if !crate::pod::within_quota(&state, &target.user, bytes.len()).await {
            return quota_exceeded();
        }
        let attempt = || -> Result<brolly_solid::ldp::Written, brolly_solid::ldp::LdpError> {
            let body = brolly_solid::ldp::prepare(Some(&blobs), &bytes, &content_type)?;
            write.put(&body)
        };
        // Identical bytes released by a delete between the two steps: write
        // them again and retry once (spec 5a, R12).
        match attempt() {
            Err(brolly_solid::ldp::LdpError::BlobMissing) => attempt(),
            other => other,
        }
    } else {
        // A binary streams (stage 4d, P1), bounded by the file limit and the
        // quota as the bytes arrive. Every type on `FILE_TYPES` is storable
        // today; the check keeps the list safe to grow.
        if !brolly_domain::media::is_storable_type(&bare_type) {
            return validation("content_type", "That content type is not allowed.");
        }
        let limits = crate::upload::Limits {
            size: MAX_FILE_BYTES as u64,
            quota_room: crate::pod::quota_room(&state, &target.user).await,
        };
        let declared = headers
            .get(header::CONTENT_LENGTH)
            .and_then(|h| h.to_str().ok())
            .and_then(|v| v.trim().parse().ok());
        let staged = match crate::upload::stream_blob(
            request.into_body().into_data_stream(),
            &blobs,
            limits,
            declared,
            |_| Ok(()),
        )
        .await
        {
            Ok(staged) => staged,
            Err(crate::upload::UploadError::TooLarge { .. }) => return too_large(),
            Err(crate::upload::UploadError::OverQuota) => return quota_exceeded(),
            Err(crate::upload::UploadError::Interrupted(e)) => {
                return validation("body", &format!("Failed to buffer the request body: {e}"));
            }
            Err(crate::upload::UploadError::Idle) => {
                return (
                    StatusCode::REQUEST_TIMEOUT,
                    Json(json!({ "error": "upload_stalled" })),
                )
                    .into_response();
            }
            Err(e) => {
                tracing::error!(error = ?e, "a service file upload could not be staged");
                return server_error();
            }
        };
        if staged.byte_size() == 0 {
            return validation("body", "The body cannot be empty.");
        }
        let recorded = brolly_domain::media::recorded_type(&content_type);
        match crate::upload::with_placement(staged, target.user.id, move |staged| {
            write.put(&brolly_solid::ldp::Body::Binary(
                staged.meta(recorded.clone()),
            ))
        })
        .await
        {
            Ok((_staged, stored)) => stored,
            Err(e) => {
                tracing::error!(error = %e, "a service file write panicked");
                return server_error();
            }
        }
    };
    match stored {
        Ok(brolly_solid::ldp::Written::Created) => (
            StatusCode::CREATED,
            Json(json!({ "url": format!("{}{}", target.base, target.path) })),
        )
            .into_response(),
        Ok(brolly_solid::ldp::Written::Replaced) => StatusCode::NO_CONTENT.into_response(),
        Err(brolly_solid::ldp::LdpError::ContentTypeNotAllowed(_)) => {
            validation("content_type", "That content type is not allowed.")
        }
        Err(brolly_solid::ldp::LdpError::KindChange { .. }) => conflict("kind_change"),
        Err(e) => {
            tracing::error!(error = %e, "service file write failed");
            server_error()
        }
    }
}

/// A file over [`MAX_FILE_BYTES`].
fn too_large() -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(json!({ "error": "too_large", "max_bytes": MAX_FILE_BYTES })),
    )
        .into_response()
}

/// A file the pod has no room for.
fn quota_exceeded() -> Response {
    (
        StatusCode::INSUFFICIENT_STORAGE,
        Json(json!({ "error": "quota_exceeded" })),
    )
        .into_response()
}

/// Everything a service file write needs, owned, so it can run on the
/// blocking pool (stage 4d, P1).
struct FileWrite {
    pod: std::sync::Arc<brolly_store::resources::Pod>,
    base: String,
    path: String,
    root: String,
    subject: brolly_identity::Subject,
    /// The member's WebID, for `bt/.acl`.
    member: String,
}

impl FileWrite {
    /// The member's own write of `body`, with `bt/`'s ACL made once.
    fn put(
        &self,
        body: &brolly_solid::ldp::Body,
    ) -> Result<brolly_solid::ldp::Written, brolly_solid::ldp::LdpError> {
        let container = format!("{}{FILE_ROOT}", self.root);
        self.pod
            .write(|w| {
                let written = brolly_solid::ldp::put_in(
                    w,
                    &self.base,
                    &self.path,
                    &self.subject,
                    body,
                    &self.root,
                    &brolly_solid::conditional::Preconditions::NONE,
                )
                .map_err(|e| match e {
                    brolly_solid::ldp::LdpError::BlobMissing => StoreError::BlobMissing,
                    e => StoreError::Backend(e.to_string()),
                })?;
                // The put has made `bt/` if it was missing. Its ACL is made
                // once and never overwritten: if the member has one, it stands.
                let acl = format!("{container}.acl");
                if w.meta(&acl)?.is_none() {
                    let grant =
                        crate::provision::public_read_container_acl(&container, &self.member);
                    w.put(&acl, Content::Auxiliary(&grant))?;
                }
                Ok(written)
            })
            .map_err(brolly_solid::ldp::LdpError::from)
    }
}

/// Remove an agent account this call created, after a later step failed.
/// The link and any credentials cascade with it.
async fn undo(state: &AppState, user: &User) {
    if crate::provision::delete_account(&state.pool, &state.stores, &state.commits, user)
        .await
        .is_err()
    {
        tracing::error!(user = %user.id, "an agent account was left behind by a failed provisioning");
    }
}

/// `GET /internal/v1/accounts/{username}/files/{*path}`
///
/// The member's own read, made by the service on their behalf: the same
/// `read` an LDP `GET` goes through, as the member, so it answers with the
/// stored bytes and the stored `Content-Type`.
async fn get_file(
    State(state): State<AppState>,
    Path((username, path)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> Response {
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let target = match target_for(&state, &username, &path, true).await {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let (Ok(pod), blobs) = (
        state.stores.pod(target.user.id),
        state.stores.blobs(target.user.id).ok(),
    ) else {
        return server_error();
    };
    match brolly_solid::ldp::read(
        &pod,
        blobs.as_ref(),
        &target.base,
        &target.path,
        &target.subject,
        accept,
    ) {
        // A binary streams from its open handle, with a single range
        // (stage 4d, P1); RDF is sent whole, as before.
        Ok(outcome) => match outcome.body {
            brolly_solid::ldp::Payload::Bytes(body) => {
                ([(header::CONTENT_TYPE, outcome.media_type)], body).into_response()
            }
            brolly_solid::ldp::Payload::File { file, len } => {
                let etag = brolly_solid::conditional::etag(&outcome.version, outcome.syntax);
                crate::send_file::send_file(
                    file,
                    len,
                    headers.get(header::RANGE).and_then(|h| h.to_str().ok()),
                    headers.get(header::IF_RANGE).and_then(|h| h.to_str().ok()),
                    crate::send_file::RangeRule::IfRange(&etag),
                    &outcome.media_type,
                )
            }
        },
        Err(brolly_solid::ldp::LdpError::NotFound) => not_found(),
        Err(e) => {
            tracing::error!(error = %e, "service file read failed");
            server_error()
        }
    }
}

/// `DELETE /internal/v1/accounts/{username}/files/{*path}`
async fn delete_file(
    State(state): State<AppState>,
    Path((username, path)): Path<(String, String)>,
) -> Response {
    let target = match file_target(&state, &username, &path).await {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let Ok(pod) = state.stores.pod(target.user.id) else {
        return server_error();
    };
    match brolly_solid::ldp::delete(
        &pod,
        &target.base,
        &target.path,
        &target.subject,
        &target.root,
    ) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(brolly_solid::ldp::LdpError::NotFound) => not_found(),
        Err(e) => {
            tracing::error!(error = %e, "service file delete failed");
            server_error()
        }
    }
}

/// `PUT /internal/v1/accounts/{username}/acl/{*path}`
///
/// Stores the Turtle body as the auxiliary ACL of the resource the path names
/// (`<file>.acl`, or `<container>/.acl` for a trailing slash), through the same
/// `put_in` an LDP `PUT` of an ACL goes through. A missing file is `404`; a
/// missing container is made first, as a write under it would.
async fn put_acl(
    State(state): State<AppState>,
    Path((username, path)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let target = match target_for(&state, &username, &path, true).await {
        Ok(target) => target,
        Err(response) => return *response,
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if brolly_domain::syntax::media_type_of(content_type) != "text/turtle" {
        return validation("content_type", "Content-Type must be text/turtle.");
    }
    let bytes = match body {
        Ok(bytes) => bytes,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "too_large", "max_bytes": MAX_FILE_BYTES })),
            )
                .into_response();
        }
        Err(rejection) => return validation("body", &rejection.body_text()),
    };
    if bytes.is_empty() {
        return validation("body", "The body cannot be empty.");
    }
    let Ok(pod) = state.stores.pod(target.user.id) else {
        return server_error();
    };
    // `prepare` does not parse; `put_in` does, and reports a syntax error as a
    // backend failure. Check here so bad Turtle is a 422, not a 500.
    let iri = format!("{}{}.acl", target.base, target.path);
    if brolly_domain::syntax::parse(&bytes, brolly_domain::syntax::ReadFormat::Turtle, &iri)
        .is_err()
    {
        return validation("body", "The body must be valid Turtle.");
    }
    let body = match brolly_solid::ldp::prepare(None, &bytes, "text/turtle") {
        Ok(body) => body,
        Err(_) => return validation("body", "The body must be valid Turtle."),
    };
    let is_container = path.ends_with('/');
    let resource = format!("{}{}", target.base, target.path);
    let acl_path = format!("{}.acl", target.path);
    // The LDP write's own refusal, kept typed so the reserved space's
    // answers aren't flattened into a 500 (stage 4c, H0).
    let mut refused = None;
    let stored = pod.write(|w| {
        if w.meta(&resource)?.is_none() {
            if !is_container {
                return Ok(None);
            }
            w.put(&resource, Content::Container(&[]))?;
        }
        brolly_solid::ldp::put_in(
            w,
            &target.base,
            &acl_path,
            &target.subject,
            &body,
            &target.root,
            &brolly_solid::conditional::Preconditions::NONE,
        )
        .map(Some)
        .map_err(|e| {
            let abort = StoreError::Backend(e.to_string());
            refused = Some(e);
            abort
        })
    });
    acl_write_answer(stored, refused)
}

/// The service ACL write's answer: 204, 404 for no such resource, and the
/// reserved space's refusals (stage 4c, H0) as the guard means them, a 409
/// for a record's place and a 422 for no place, from either the store's
/// error or the LDP write's own. Those two arms are defence in depth: the
/// service writes under `bt/` alone, so [`valid_file_path`] refuses an
/// `at/` path with its own 422 before any write.
fn acl_write_answer<T>(
    stored: Result<Option<T>, StoreError>,
    refused: Option<brolly_solid::ldp::LdpError>,
) -> Response {
    match (stored, refused) {
        (Ok(Some(_)), _) => StatusCode::NO_CONTENT.into_response(),
        (Ok(None), _) => not_found(),
        (Err(StoreError::Reserved(_)), _)
        | (Err(_), Some(brolly_solid::ldp::LdpError::Reserved)) => conflict("reserved"),
        (Err(StoreError::Malformed(_)), _)
        | (Err(_), Some(brolly_solid::ldp::LdpError::Malformed(_))) => {
            validation("path", RESERVED_SPACE)
        }
        (Err(e), _) => {
            tracing::error!(error = %e, "service ACL write failed");
            server_error()
        }
    }
}

/// Why a path in the ATProto namespace is refused (stage 4c, H0). Unreached
/// while the service writes under `bt/` alone ([`valid_file_path`]), and
/// answered as the guard means it should that ever widen.
const RESERVED_SPACE: &str = "The path is no place in the ATProto namespace: /~/at/ holds collections named by NSIDs, \
     and records named by record keys.";

#[cfg(test)]
mod tests {
    use super::*;
    use brolly_solid::ldp::LdpError;

    #[test]
    fn the_reserved_spaces_refusals_are_answered_as_the_guard_means_them() {
        let backend = || Err::<Option<()>, _>(StoreError::Backend("aborted".into()));
        for (answer, status) in [
            (acl_write_answer(Ok(Some(())), None), StatusCode::NO_CONTENT),
            (
                acl_write_answer::<()>(Ok(None), None),
                StatusCode::NOT_FOUND,
            ),
            (
                acl_write_answer::<()>(Err(StoreError::Reserved("r".into())), None),
                StatusCode::CONFLICT,
            ),
            (
                acl_write_answer(backend(), Some(LdpError::Reserved)),
                StatusCode::CONFLICT,
            ),
            (
                acl_write_answer::<()>(Err(StoreError::Malformed("m".into())), None),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                acl_write_answer(backend(), Some(LdpError::Malformed("m".into()))),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                acl_write_answer(backend(), None),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
        ] {
            assert_eq!(answer.status(), status);
        }
    }
}
