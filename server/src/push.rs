//! Mastodon Web Push (spec 2026-12-18, T14): subscriptions, the instance's
//! VAPID key, RFC 8291 encryption and the push worker.
//!
//! A subscription belongs to one Mastodon access token (Mastodon's model);
//! Postgres holds it (D14), and revoking the token deletes it (R7). The
//! worker listens on the bus (S2), resolves each event to the notification
//! the member would see through the REST path's own checks (R9), and sends
//! it, encrypted (RFC 8291, `aes128gcm`) and signed (RFC 8292, VAPID), to
//! the member's push service through the hardened client.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use brolly_identity::Via;
use brolly_identity::db::{self, User};
use brolly_identity::webid;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::mastodon_api::{authenticated, error, not_found, wrong_host};
use crate::social::Event;

/// Mastodon Web Push (spec 2026-12-18, T14). Only main.rs reads it, into
/// AppState::mastodon_push, and only together with MASTODON_TIER_1.
pub const MASTODON_PUSH: bool = false;

/// The alert kinds a subscription chooses among (Mastodon's).
pub const ALERTS: [&str; 10] = [
    "mention",
    "status",
    "reblog",
    "follow",
    "follow_request",
    "favourite",
    "poll",
    "update",
    "admin.sign_up",
    "admin.report",
];
const POLICIES: [&str; 4] = ["all", "followed", "follower", "none"];
/// The record size RFC 8291 pushes are cut into: one record, 4096.
const RECORD_SIZE: u32 = 4096;
/// The largest payload sent.
const MAX_PAYLOAD: usize = 3072;
/// Consecutive failures before a subscription goes.
pub const MAX_FAILURES: i32 = 50;
/// Pushes in flight at once.
const IN_FLIGHT: usize = 8;
/// Pushes per second to one push service's origin.
const PER_ORIGIN_PER_SECOND: usize = 20;
/// A member's queue.
const QUEUE: usize = 256;
/// The wait before the one retry of a push that failed.
const RETRY_AFTER: Duration = Duration::from_secs(30);

/// The least wait before a retry, in milliseconds: [`RETRY_AFTER`], lowered
/// only by tests.
pub static RETRY_FLOOR_MILLIS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(RETRY_AFTER.as_millis() as u64);

/// The push transport's test seam (spec T14): tests install a recording
/// client through `AppState::push_client`. Compiled only with `test-hooks`.
#[cfg(feature = "test-hooks")]
pub mod seam {
    /// What a push service answered: the status and any `Retry-After`
    /// seconds.
    pub type Answer = Result<(u16, Option<u64>), String>;

    /// One POST to a push endpoint.
    pub trait Client: Send + Sync {
        fn send<'a>(
            &'a self,
            url: &'a str,
            headers: Vec<(String, String)>,
            body: Vec<u8>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Answer> + Send + 'a>>;
    }
}

// --- the VAPID key (D15) --------------------------------------------------------------

/// The instance's VAPID key pair.
#[derive(Clone)]
pub struct Vapid {
    key: p256::ecdsa::SigningKey,
    /// Uncompressed SEC1, 65 bytes.
    public: Vec<u8>,
}

impl Vapid {
    /// The public key as clients take it: base64url, uncompressed.
    pub fn public_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(&self.public)
    }
}

fn uncompressed(public: &p256::PublicKey) -> Vec<u8> {
    use p256::elliptic_curve::sec1::ToSec1Point as _;
    public.to_sec1_point(false).as_bytes().to_vec()
}

fn random_secret() -> p256::SecretKey {
    loop {
        let bytes: [u8; 32] = rand::random();
        if let Ok(secret) = p256::SecretKey::from_bytes(&bytes.into()) {
            return secret;
        }
    }
}

/// The instance's VAPID key, made on first use and never rotated (D15):
/// written `ON CONFLICT DO NOTHING`, then read, so two processes agree.
pub async fn vapid(pool: &sqlx::PgPool) -> Result<Vapid, sqlx::Error> {
    let secret = random_secret();
    let public = uncompressed(&secret.public_key());
    sqlx::query(
        "INSERT INTO instance_vapid_key (id, private_key, public_key) VALUES (1, $1, $2) \
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(secret.to_bytes().to_vec())
    .bind(&public)
    .execute(pool)
    .await?;
    let (private, public): (Vec<u8>, Vec<u8>) =
        sqlx::query_as("SELECT private_key, public_key FROM instance_vapid_key WHERE id = 1")
            .fetch_one(pool)
            .await?;
    let bytes: [u8; 32] = private
        .try_into()
        .map_err(|_| sqlx::Error::Protocol("the VAPID key is not 32 bytes".into()))?;
    let key = p256::ecdsa::SigningKey::from_bytes(&bytes.into())
        .map_err(|_| sqlx::Error::Protocol("the VAPID key is not a P-256 scalar".into()))?;
    Ok(Vapid { key, public })
}

/// The VAPID public key clients subscribe with, when push is on.
pub async fn vapid_public(state: &AppState) -> Option<String> {
    if !state.mastodon_push {
        return None;
    }
    match vapid(&state.pool).await {
        Ok(vapid) => Some(vapid.public_b64()),
        Err(e) => {
            tracing::error!(error = %e, "loading the VAPID key failed");
            None
        }
    }
}

// --- RFC 8291 and RFC 8292 -----------------------------------------------------------

fn hkdf_expand(salt: &[u8], ikm: &[u8], info: &[u8], len: usize) -> Vec<u8> {
    let hk = hkdf::Hkdf::<sha2::Sha256>::new(Some(salt), ikm);
    let mut out = vec![0u8; len];
    // Lengths here are 12, 16 and 32: always within HKDF's limit.
    let _ = hk.expand(info, &mut out);
    out
}

/// The content key and nonce RFC 8291 derives.
fn keys(
    ecdh: &[u8],
    auth: &[u8],
    ua_public: &[u8],
    as_public: &[u8],
    salt: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let ikm = hkdf_expand(auth, ecdh, &key_info, 32);
    let cek = hkdf_expand(salt, &ikm, b"Content-Encoding: aes128gcm\0", 16);
    let nonce = hkdf_expand(salt, &ikm, b"Content-Encoding: nonce\0", 12);
    (cek, nonce)
}

fn aes128gcm(cek: &[u8], nonce: &[u8], data: &[u8], open: bool) -> Option<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    let cipher = aes_gcm::Aes128Gcm::new_from_slice(cek).ok()?;
    let nonce = aes_gcm::Nonce::try_from(nonce).ok()?;
    if open {
        cipher.decrypt(&nonce, data).ok()
    } else {
        cipher.encrypt(&nonce, data).ok()
    }
}

/// RFC 8291 with a given ephemeral key and salt (the Appendix A vector's
/// entry). One record: the plaintext, the `0x02` delimiter, `rs` 4096.
pub fn encrypt_with(
    ua_public: &[u8],
    auth: &[u8],
    plaintext: &[u8],
    as_secret: &p256::SecretKey,
    salt: [u8; 16],
) -> Option<Vec<u8>> {
    let ua = p256::PublicKey::from_sec1_bytes(ua_public).ok()?;
    let as_public = uncompressed(&as_secret.public_key());
    let shared = p256::ecdh::diffie_hellman(as_secret.to_nonzero_scalar(), ua.as_affine());
    let (cek, nonce) = keys(
        shared.raw_secret_bytes().as_slice(),
        auth,
        ua_public,
        &as_public,
        &salt,
    );
    let mut record = plaintext.to_vec();
    record.push(0x02);
    let sealed = aes128gcm(&cek, &nonce, &record, false)?;
    let mut body = salt.to_vec();
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(as_public.len() as u8);
    body.extend_from_slice(&as_public);
    body.extend_from_slice(&sealed);
    Some(body)
}

/// RFC 8291: `plaintext` for the subscriber whose key is `ua_public` and
/// auth secret `auth`, under a fresh ephemeral key and salt.
pub fn encrypt(ua_public: &[u8], auth: &[u8], plaintext: &[u8]) -> Option<Vec<u8>> {
    encrypt_with(ua_public, auth, plaintext, &random_secret(), rand::random())
}

/// RFC 8291 from the subscriber's side, for tests and the round trip: the
/// plaintext, or `None`.
pub fn decrypt(ua_secret: &p256::SecretKey, auth: &[u8], body: &[u8]) -> Option<Vec<u8>> {
    let salt = body.get(..16)?;
    let id_len = *body.get(20)? as usize;
    let as_public = body.get(21..21 + id_len)?;
    let sealed = body.get(21 + id_len..)?;
    let peer = p256::PublicKey::from_sec1_bytes(as_public).ok()?;
    let shared = p256::ecdh::diffie_hellman(ua_secret.to_nonzero_scalar(), peer.as_affine());
    let ua_public = uncompressed(&ua_secret.public_key());
    let (cek, nonce) = keys(
        shared.raw_secret_bytes().as_slice(),
        auth,
        &ua_public,
        as_public,
        salt,
    );
    let mut record = aes128gcm(&cek, &nonce, sealed, true)?;
    // Strip the padding back to the delimiter.
    while record.last() == Some(&0) {
        record.pop();
    }
    (record.pop() == Some(0x02)).then_some(record)
}

/// The origin an endpoint's VAPID `aud` names.
fn origin_of(endpoint: &str) -> Option<String> {
    let url = url::Url::parse(endpoint).ok()?;
    Some(url.origin().ascii_serialization())
}

/// An RFC 8292 VAPID JWT for `endpoint`'s origin, good for 12 hours from
/// `now` (seconds).
pub fn vapid_jwt(vapid: &Vapid, endpoint: &str, subject: &str, now: i64) -> Option<String> {
    use p256::ecdsa::signature::Signer as _;
    let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = URL_SAFE_NO_PAD.encode(
        json!({"aud": origin_of(endpoint)?, "exp": now + 12 * 3600, "sub": subject}).to_string(),
    );
    let signed = format!("{header}.{claims}");
    let signature: p256::ecdsa::Signature = vapid.key.sign(signed.as_bytes());
    Some(format!(
        "{signed}.{}",
        URL_SAFE_NO_PAD.encode(signature.to_bytes())
    ))
}

/// The `Authorization` header for a push.
pub fn vapid_header(vapid: &Vapid, jwt: &str) -> String {
    format!("vapid t={jwt}, k={}", vapid.public_b64())
}

// --- subscriptions (T14) ------------------------------------------------------------

/// What a subscription body asks for.
struct Asked {
    endpoint: Option<String>,
    p256dh: Option<String>,
    auth: Option<String>,
    alerts: Map<String, Value>,
    policy: String,
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(s.as_str(), "true" | "1" | "on"),
        _ => false,
    }
}

fn asked(headers: &HeaderMap, body: &[u8]) -> Asked {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|c| c.contains("json"));
    let mut alerts = Map::new();
    for kind in ALERTS {
        alerts.insert(kind.to_string(), Value::Bool(false));
    }
    if json {
        let value: Value = serde_json::from_slice(body).unwrap_or_default();
        let s = &value["subscription"];
        if let Some(asked) = value["data"]["alerts"].as_object() {
            for (k, v) in asked {
                if alerts.contains_key(k) {
                    alerts.insert(k.clone(), Value::Bool(truthy(v)));
                }
            }
        }
        return Asked {
            endpoint: s["endpoint"].as_str().map(str::to_string),
            p256dh: s["keys"]["p256dh"].as_str().map(str::to_string),
            auth: s["keys"]["auth"].as_str().map(str::to_string),
            alerts,
            policy: value["data"]["policy"]
                .as_str()
                .unwrap_or("all")
                .to_string(),
        };
    }
    let mut out = Asked {
        endpoint: None,
        p256dh: None,
        auth: None,
        alerts,
        policy: "all".into(),
    };
    for (key, value) in form_urlencoded::parse(body) {
        let value = value.into_owned();
        match key.as_ref() {
            "subscription[endpoint]" => out.endpoint = Some(value),
            "subscription[keys][p256dh]" => out.p256dh = Some(value),
            "subscription[keys][auth]" => out.auth = Some(value),
            "data[policy]" => out.policy = value,
            other => {
                if let Some(kind) = other
                    .strip_prefix("data[alerts][")
                    .and_then(|k| k.strip_suffix(']'))
                    && out.alerts.contains_key(kind)
                {
                    out.alerts
                        .insert(kind.to_string(), Value::Bool(truthy(&Value::String(value))));
                }
            }
        }
    }
    out
}

fn invalid(message: &str) -> Response {
    error(StatusCode::UNPROCESSABLE_ENTITY, message)
}

fn b64(text: &str) -> Option<Vec<u8>> {
    let trimmed = text.trim().trim_end_matches('=');
    URL_SAFE_NO_PAD.decode(trimmed).ok().or_else(|| {
        base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(trimmed)
            .ok()
    })
}

/// Is `endpoint` one the worker may POST to: `https`, a host name (no IP
/// literal), not this instance or its members, at most 2048 bytes?
pub fn endpoint_allowed(endpoint: &str, base_domain: &str) -> bool {
    if endpoint.len() > 2048 {
        return false;
    }
    let Ok(url) = url::Url::parse(endpoint) else {
        return false;
    };
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(url::Host::Domain(host)) = url.host() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let base = base_domain.to_ascii_lowercase();
    !(host.is_empty()
        || host == base
        || host.ends_with(&format!(".{base}"))
        || host == "localhost"
        || host.ends_with(".localhost")
        || !host.contains('.'))
}

/// The member a push route serves and their token's hash: 404 with the
/// switch off, 422 for a Solid DPoP caller (R7), 403 without `push`.
async fn push_member(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
) -> Result<(User, String), Response> {
    if !state.mastodon_push || wrong_host(state, headers) {
        return Err(not_found());
    }
    let (user, grant, via) = authenticated(state, headers, method, uri).await?;
    if via != Via::MastodonBearer {
        return Err(invalid(
            "Validation failed: Push needs a Mastodon app token",
        ));
    }
    if !brolly_mastodon::oauth::has_scope(&grant.scopes, "push") {
        return Err(error(
            StatusCode::FORBIDDEN,
            "This action is outside the authorized scopes",
        ));
    }
    let raw = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());
    let Some(brolly_identity::Credential::Bearer(token)) =
        brolly_identity::extract::credential(raw, None)
    else {
        return Err(crate::mastodon_api::unauthorized());
    };
    Ok((user, db::hash_secret(&token)))
}

#[derive(sqlx::FromRow)]
struct Row {
    token_hash: String,
    endpoint: String,
    p256dh: Vec<u8>,
    auth: Vec<u8>,
    alerts: Value,
    policy: String,
    failures: i32,
}

async fn subscription_json(state: &AppState, row: &Row) -> Value {
    json!({
        "id": row.token_hash.get(..16).unwrap_or(&row.token_hash),
        "endpoint": row.endpoint,
        "standard": true,
        "alerts": row.alerts,
        "server_key": vapid_public(state).await,
        "policy": row.policy,
    })
}

async fn row_of(state: &AppState, token_hash: &str) -> Result<Option<Row>, sqlx::Error> {
    sqlx::query_as::<_, Row>(
        "SELECT token_hash, endpoint, p256dh, auth, alerts, policy, failures \
         FROM push_subscriptions WHERE token_hash = $1",
    )
    .bind(token_hash)
    .fetch_optional(&state.pool)
    .await
}

fn failed() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Try again.",
    )
}

/// `POST /api/v1/push/subscription` (spec T14): this token's one
/// subscription, replacing any it had.
pub async fn subscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    let (user, token_hash) = match push_member(&state, &headers, &method, &uri).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let asked = asked(&headers, &body);
    let Some(endpoint) = asked
        .endpoint
        .filter(|e| endpoint_allowed(e, &state.base_domain))
    else {
        return invalid("Validation failed: Endpoint is invalid");
    };
    let Some(p256dh) = asked
        .p256dh
        .as_deref()
        .and_then(b64)
        .filter(|k| k.len() == 65 && p256::PublicKey::from_sec1_bytes(k).is_ok())
    else {
        return invalid("Validation failed: Key p256dh is invalid");
    };
    let Some(auth) = asked
        .auth
        .as_deref()
        .and_then(b64)
        .filter(|a| a.len() == 16)
    else {
        return invalid("Validation failed: Key auth is invalid");
    };
    if !POLICIES.contains(&asked.policy.as_str()) {
        return invalid("Validation failed: Policy is invalid");
    }
    let written = sqlx::query(
        "INSERT INTO push_subscriptions (token_hash, user_id, endpoint, p256dh, auth, alerts, policy) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (token_hash) DO UPDATE SET endpoint = EXCLUDED.endpoint, \
           p256dh = EXCLUDED.p256dh, auth = EXCLUDED.auth, alerts = EXCLUDED.alerts, \
           policy = EXCLUDED.policy, failures = 0, updated_at = now()",
    )
    .bind(&token_hash)
    .bind(user.id)
    .bind(&endpoint)
    .bind(&p256dh)
    .bind(&auth)
    .bind(Value::Object(asked.alerts))
    .bind(&asked.policy)
    .execute(&state.pool)
    .await;
    if let Err(e) = written {
        tracing::error!(error = %e, "storing a push subscription failed");
        return failed();
    }
    match row_of(&state, &token_hash).await {
        Ok(Some(row)) => Json(subscription_json(&state, &row).await).into_response(),
        _ => failed(),
    }
}

/// `GET /api/v1/push/subscription` (spec T14).
pub async fn current(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    let (_, token_hash) = match push_member(&state, &headers, &method, &uri).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    match row_of(&state, &token_hash).await {
        Ok(Some(row)) => Json(subscription_json(&state, &row).await).into_response(),
        Ok(None) => not_found(),
        Err(_) => failed(),
    }
}

/// `PUT /api/v1/push/subscription` (spec T14): `data` only.
pub async fn change(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    let (_, token_hash) = match push_member(&state, &headers, &method, &uri).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let asked = asked(&headers, &body);
    if !POLICIES.contains(&asked.policy.as_str()) {
        return invalid("Validation failed: Policy is invalid");
    }
    let changed = sqlx::query(
        "UPDATE push_subscriptions SET alerts = $2, policy = $3, updated_at = now() \
         WHERE token_hash = $1",
    )
    .bind(&token_hash)
    .bind(Value::Object(asked.alerts))
    .bind(&asked.policy)
    .execute(&state.pool)
    .await;
    match changed {
        Ok(done) if done.rows_affected() == 0 => not_found(),
        Ok(_) => match row_of(&state, &token_hash).await {
            Ok(Some(row)) => Json(subscription_json(&state, &row).await).into_response(),
            _ => failed(),
        },
        Err(_) => failed(),
    }
}

/// `DELETE /api/v1/push/subscription` (spec T14).
pub async fn unsubscribe(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    let (_, token_hash) = match push_member(&state, &headers, &method, &uri).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    match sqlx::query("DELETE FROM push_subscriptions WHERE token_hash = $1")
        .bind(&token_hash)
        .execute(&state.pool)
        .await
    {
        Ok(_) => Json(json!({})).into_response(),
        Err(_) => failed(),
    }
}

// --- the worker (R8) ----------------------------------------------------------------

/// Start the push worker: subscribed to the bus before this returns, so
/// nothing published after is missed. Its receive loop does no network
/// I/O (R8): each event goes to its member's bounded queue, drained in
/// order by that member's task, sends limited by a shared pool.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    let mut events = state.events.subscribe();
    tokio::spawn(async move {
        let shared = Arc::new(Shared {
            permits: tokio::sync::Semaphore::new(IN_FLIGHT),
            origins: std::sync::Mutex::new(HashMap::new()),
            jwts: std::sync::Mutex::new(HashMap::new()),
        });
        let mut queues: HashMap<uuid::Uuid, tokio::sync::mpsc::Sender<Event>> = HashMap::new();
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "the push worker fell behind; those pushes are lost");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            };
            let member = match &event {
                Event::Delivered { recipient, .. }
                | Event::Followed { recipient, .. }
                | Event::Notice { recipient, .. } => *recipient,
                _ => continue,
            };
            let queue = queues
                .entry(member)
                .or_insert_with(|| start_member(state.clone(), shared.clone(), member));
            match queue.try_send(event) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(%member, "a member's push queue is full; a push is dropped");
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(event)) => {
                    let queue = start_member(state.clone(), shared.clone(), member);
                    let _ = queue.try_send(event);
                    queues.insert(member, queue);
                }
            }
        }
    })
}

/// What every member's task shares: the send permits, the per-origin rate
/// windows and the VAPID JWTs by origin.
struct Shared {
    permits: tokio::sync::Semaphore,
    origins: std::sync::Mutex<HashMap<String, (Instant, usize)>>,
    jwts: std::sync::Mutex<HashMap<String, (i64, String)>>,
}

fn start_member(
    state: AppState,
    shared: Arc<Shared>,
    member: uuid::Uuid,
) -> tokio::sync::mpsc::Sender<Event> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(QUEUE);
    tokio::spawn(async move {
        // A quiet member's task ends; the next event starts another.
        while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(120), rx.recv()).await
        {
            push_event(&state, &shared, member, &event).await;
        }
    });
    tx
}

/// The notification an event is, as the member would see it (R9).
async fn notification_of(
    state: &AppState,
    user: &User,
    event: &Event,
) -> Option<crate::mastodon_api::Notification> {
    match event {
        Event::Delivered {
            activity,
            kind,
            received,
            ..
        } => {
            use crate::social::Kind;
            let activity_type = match kind {
                Kind::Create => "Create",
                Kind::Like => "Like",
                Kind::Announce => "Announce",
                Kind::Update => "Update",
                Kind::Vote | Kind::Other => return None,
            };
            let found = crate::mastodon_api::notification_from_entry(
                state,
                user,
                activity,
                activity_type,
                received,
            )
            .await;
            if found.is_some() || *kind != Kind::Update {
                return found;
            }
            // An edit of a note the member boosted (T3, R4).
            let owner = crate::social::owner_of_iri(state, activity).await?;
            let note = {
                let pod = state.stores.pod(owner.id).ok()?;
                let record = brolly_store::collection::read_record(&pod.read_store(), activity)?;
                record["object"]["id"]
                    .as_str()
                    .or(record["object"].as_str())?
                    .to_string()
            };
            crate::mastodon_api::notifications_for(state, user, &|k| k == "update")
                .await
                .ok()?
                .into_iter()
                .find(|n| n.status.as_deref() == Some(note.as_str()))
        }
        Event::Followed {
            follower, pending, ..
        } => crate::mastodon_api::notification_for_follow(state, user, follower, *pending).await,
        Event::Notice {
            notification_id, ..
        } => crate::mastodon_api::notifications_for(state, user, &|_| true)
            .await
            .ok()?
            .into_iter()
            .find(|n| n.id == *notification_id),
        _ => None,
    }
}

/// Mastodon's English title for a notification.
fn title_of(kind: &str, name: &str) -> String {
    match kind {
        "mention" => format!("{name} mentioned you"),
        "status" => format!("{name} just posted"),
        "reblog" => format!("{name} boosted your post"),
        "follow" => format!("{name} followed you"),
        "follow_request" => format!("{name} requested to follow you"),
        "favourite" => format!("{name} favourited your post"),
        "poll" => "A poll has ended".to_string(),
        "update" => format!("{name} edited a post"),
        "admin.report" => "New report".to_string(),
        "admin.sign_up" => format!("{name} signed up"),
        _ => format!("New notification from {name}"),
    }
}

/// The payload Mastodon sends (spec T14), at most 3 KB.
fn payload_of(rendered: &Value, preferred_locale: &str) -> Vec<u8> {
    let kind = rendered["type"].as_str().unwrap_or_default();
    let account = &rendered["account"];
    let name = account["display_name"]
        .as_str()
        .filter(|n| !n.is_empty())
        .or(account["username"].as_str())
        .unwrap_or_default();
    let mut body: String = rendered["status"]["content"]
        .as_str()
        .map(brolly_mastodon::filter::plain)
        .unwrap_or_default();
    if body.chars().count() > 140 {
        body = body.chars().take(139).collect::<String>() + "…";
    }
    loop {
        let mut payload = json!({
            "access_token": "",
            "preferred_locale": preferred_locale,
            "notification_id": rendered["id"],
            "notification_type": kind,
            "title": title_of(kind, name),
            "body": body,
        });
        // A member without an avatar has none to show; null is no icon.
        if let Some(icon) = account["avatar"].as_str() {
            payload["icon"] = json!(icon);
        }
        let payload = payload.to_string().into_bytes();
        if payload.len() <= MAX_PAYLOAD || body.is_empty() {
            return payload;
        }
        let keep = body.chars().count() / 2;
        body = body.chars().take(keep).collect();
    }
}

async fn subscriptions_of(state: &AppState, member: uuid::Uuid) -> Vec<Row> {
    sqlx::query_as::<_, Row>(
        "SELECT p.token_hash, p.endpoint, p.p256dh, p.auth, p.alerts, p.policy, p.failures \
         FROM push_subscriptions p JOIN mastodon_tokens t ON t.token_hash = p.token_hash \
         WHERE p.user_id = $1 AND t.revoked_at IS NULL",
    )
    .bind(member)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default()
}

/// One event, pushed to each of the member's subscriptions that wants it.
async fn push_event(state: &AppState, shared: &Arc<Shared>, member: uuid::Uuid, event: &Event) {
    let subscriptions = subscriptions_of(state, member).await;
    if subscriptions.is_empty() {
        return;
    }
    let Ok(Some(user)) = db::find_by_id(&state.pool, member).await else {
        return;
    };
    if !user.is_active() {
        return;
    }
    let Some(notification) = notification_of(state, &user, event).await else {
        return;
    };
    let mut renderer = crate::social::Renderer::new(state, Some(&user)).in_context("notifications");
    let Some(rendered) =
        crate::mastodon_api::render_notification(&mut renderer, &notification).await
    else {
        return;
    };
    let kind = notification.kind;
    let actor = webid::actor(&notification.username, &state.base_domain);
    let me = webid::actor(&user.username, &state.base_domain);
    let (follows_them, they_follow) = match state.stores.pod(user.id) {
        Ok(pod) => {
            use brolly_activitypub::follows::{self, Role};
            let read = pod.read_store();
            (
                follows::edge(&read, &me, Role::Following, &actor).is_some(),
                follows::edge(&read, &me, Role::Follower, &actor).is_some(),
            )
        }
        Err(_) => (false, false),
    };
    let payload = payload_of(&rendered, "en");
    for subscription in subscriptions {
        if !subscription.alerts[kind].as_bool().unwrap_or(false) {
            continue;
        }
        let allowed = match subscription.policy.as_str() {
            "all" => true,
            "followed" => follows_them || actor == me,
            "follower" => they_follow || actor == me,
            _ => false,
        };
        if allowed {
            send(state, shared, &subscription, &payload).await;
        }
    }
}

/// The VAPID JWT for an origin, cached until an hour before it expires.
async fn jwt_for(
    state: &AppState,
    shared: &Shared,
    vapid: &Vapid,
    endpoint: &str,
) -> Option<String> {
    let origin = origin_of(endpoint)?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    if let Ok(jwts) = shared.jwts.lock()
        && let Some((exp, jwt)) = jwts.get(&origin)
        && *exp - 3600 > now
    {
        return Some(jwt.clone());
    }
    let subject = subject_of(state).await;
    let jwt = vapid_jwt(vapid, endpoint, &subject, now)?;
    if let Ok(mut jwts) = shared.jwts.lock() {
        jwts.insert(origin, (now + 12 * 3600, jwt.clone()));
    }
    Some(jwt)
}

/// `mailto:` the first admin's address, or the instance's URL.
async fn subject_of(state: &AppState) -> String {
    let email: Option<String> = sqlx::query_scalar(
        "SELECT email FROM users WHERE role = 'admin' AND email IS NOT NULL \
         ORDER BY created_at LIMIT 1",
    )
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    match email {
        Some(email) => format!("mailto:{email}"),
        None => format!("https://{}", state.base_domain),
    }
}

/// Wait for this origin's next slot in its per-second window.
async fn pace(shared: &Shared, endpoint: &str) {
    let Some(origin) = origin_of(endpoint) else {
        return;
    };
    loop {
        let wait = {
            let Ok(mut origins) = shared.origins.lock() else {
                return;
            };
            let entry = origins.entry(origin.clone()).or_insert((Instant::now(), 0));
            if entry.0.elapsed() >= Duration::from_secs(1) {
                *entry = (Instant::now(), 0);
            }
            if entry.1 < PER_ORIGIN_PER_SECOND {
                entry.1 += 1;
                None
            } else {
                Some(Duration::from_secs(1).saturating_sub(entry.0.elapsed()))
            }
        };
        match wait {
            None => return,
            Some(wait) => tokio::time::sleep(wait).await,
        }
    }
}

/// POST one push; settle the subscription by the answer (spec T14). A
/// failure that may pass is retried once, later, without holding a permit.
async fn send(state: &AppState, shared: &Arc<Shared>, subscription: &Row, payload: &[u8]) {
    let Some(wait) = attempt(state, shared, subscription, payload).await else {
        return;
    };
    let (state, shared) = (state.clone(), shared.clone());
    let subscription = Row {
        token_hash: subscription.token_hash.clone(),
        endpoint: subscription.endpoint.clone(),
        p256dh: subscription.p256dh.clone(),
        auth: subscription.auth.clone(),
        alerts: subscription.alerts.clone(),
        policy: subscription.policy.clone(),
        failures: subscription.failures,
    };
    let payload = payload.to_vec();
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        let _ = attempt(&state, &shared, &subscription, &payload).await;
    });
}

/// One try: `Some(wait)` when a failure that may pass deserves its one
/// retry, after `wait`.
async fn attempt(
    state: &AppState,
    shared: &Shared,
    subscription: &Row,
    payload: &[u8],
) -> Option<Duration> {
    // The host is checked again at send time.
    if !endpoint_allowed(&subscription.endpoint, &state.base_domain) {
        let _ = delete_subscription(state, &subscription.token_hash).await;
        return None;
    }
    let vapid = vapid(&state.pool).await.ok()?;
    let Some(body) = encrypt(&subscription.p256dh, &subscription.auth, payload) else {
        tracing::warn!("a push could not be encrypted for its subscription");
        return None;
    };
    let jwt = jwt_for(state, shared, &vapid, &subscription.endpoint).await?;
    let headers = vec![
        ("TTL".to_string(), "172800".to_string()),
        ("Urgency".to_string(), "normal".to_string()),
        ("Content-Encoding".to_string(), "aes128gcm".to_string()),
        (
            "Content-Type".to_string(),
            "application/octet-stream".to_string(),
        ),
        ("Authorization".to_string(), vapid_header(&vapid, &jwt)),
    ];
    pace(shared, &subscription.endpoint).await;
    let answer = {
        let _permit = shared.permits.acquire().await.ok()?;
        post(state, &subscription.endpoint, headers, body).await
    };
    match answer {
        Ok((200..=299, _)) => {
            let _ = sqlx::query("UPDATE push_subscriptions SET failures = 0 WHERE token_hash = $1")
                .bind(&subscription.token_hash)
                .execute(&state.pool)
                .await;
            None
        }
        Ok((404 | 410, _)) => {
            let _ = delete_subscription(state, &subscription.token_hash).await;
            None
        }
        Ok((413, _)) => {
            tracing::warn!("a push service refused a push as too large; it is dropped");
            None
        }
        Ok((status, retry_after)) if status == 429 || status >= 500 => {
            failure(state, subscription, retry_after).await
        }
        Ok((status, _)) => {
            tracing::warn!(status, "a push service refused a push; it is dropped");
            None
        }
        Err(why) => {
            tracing::debug!(%why, "a push did not reach its service");
            failure(state, subscription, None).await
        }
    }
}

/// Count a failure; past [`MAX_FAILURES`] the subscription goes. The wait
/// before a retry otherwise: 30 s, or a longer `Retry-After`.
async fn failure(
    state: &AppState,
    subscription: &Row,
    retry_after: Option<u64>,
) -> Option<Duration> {
    let failures: Option<i32> = sqlx::query_scalar(
        "UPDATE push_subscriptions SET failures = failures + 1 WHERE token_hash = $1 \
         RETURNING failures",
    )
    .bind(&subscription.token_hash)
    .fetch_optional(&state.pool)
    .await
    .ok()
    .flatten();
    if failures? >= MAX_FAILURES {
        let _ = delete_subscription(state, &subscription.token_hash).await;
        return None;
    }
    let floor =
        Duration::from_millis(RETRY_FLOOR_MILLIS.load(std::sync::atomic::Ordering::Relaxed));
    Some(
        retry_after
            .map(Duration::from_secs)
            .unwrap_or(floor)
            .max(floor),
    )
}

async fn delete_subscription(state: &AppState, token_hash: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM push_subscriptions WHERE token_hash = $1")
        .bind(token_hash)
        .execute(&state.pool)
        .await
        .map(|_| ())
}

/// The POST, through the test seam when one is installed, else the
/// hardened client (public addresses only, no redirects, 10 s).
async fn post(
    state: &AppState,
    endpoint: &str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
) -> Result<(u16, Option<u64>), String> {
    #[cfg(feature = "test-hooks")]
    if let Some(client) = &state.push_client {
        return client.send(endpoint, headers, body).await;
    }
    #[cfg(not(feature = "test-hooks"))]
    let _ = state;
    let client = crate::client_metadata::hardened_http(false, false, Duration::from_secs(10))
        .map_err(|e| e.to_string())?;
    let mut request = client.post(endpoint).body(body);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let response = request.send().await.map_err(|e| e.to_string())?;
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok());
    Ok((response.status().as_u16(), retry_after))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD.decode(text).unwrap()
    }

    fn secret(text: &str) -> p256::SecretKey {
        let bytes: [u8; 32] = d(text).try_into().unwrap();
        p256::SecretKey::from_bytes(&bytes.into()).unwrap()
    }

    #[test]
    fn rfc_8291_appendix_a_vector() {
        let plaintext = b"When I grow up, I want to be a watermelon";
        let as_secret = secret("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw");
        assert_eq!(
            URL_SAFE_NO_PAD.encode(uncompressed(&as_secret.public_key())),
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8"
        );
        let ua_public = d(
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
        );
        let auth = d("BTBZMqHH6r4Tts7J_aSIgg");
        let salt: [u8; 16] = d("DGv6ra1nlYgDCS1FRnbzlw").try_into().unwrap();
        let body = encrypt_with(&ua_public, &auth, plaintext, &as_secret, salt).unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(&body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
        // And the subscriber reads it back.
        let ua_secret = secret("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94");
        assert_eq!(decrypt(&ua_secret, &auth, &body).unwrap(), plaintext);
    }

    #[test]
    fn a_round_trip_decrypts_with_the_subscribers_key() {
        let ua_secret = random_secret();
        let ua_public = uncompressed(&ua_secret.public_key());
        assert_eq!(ua_public.len(), 65);
        let auth: [u8; 16] = rand::random();
        let body = encrypt(&ua_public, &auth, b"hello").unwrap();
        assert_eq!(&body[16..20], &4096u32.to_be_bytes());
        assert_eq!(body[20], 65);
        assert_eq!(decrypt(&ua_secret, &auth, &body).unwrap(), b"hello");
        // The wrong auth secret reads nothing.
        assert!(decrypt(&ua_secret, &[0u8; 16], &body).is_none());
    }

    #[test]
    fn the_vapid_jwt_has_aud_exp_sub_and_verifies() {
        use p256::ecdsa::signature::Verifier as _;
        let secret = random_secret();
        let vapid = Vapid {
            key: p256::ecdsa::SigningKey::from(&secret),
            public: uncompressed(&secret.public_key()),
        };
        let jwt = vapid_jwt(
            &vapid,
            "https://push.example.net/wpush/abc?x=1",
            "mailto:admin@example.org",
            1_000,
        )
        .unwrap();
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let claims: Value = serde_json::from_slice(&d(parts[1])).unwrap();
        assert_eq!(claims["aud"], "https://push.example.net");
        assert_eq!(claims["exp"], 1_000 + 12 * 3600);
        assert_eq!(claims["sub"], "mailto:admin@example.org");
        let signature = p256::ecdsa::Signature::from_slice(&d(parts[2])).unwrap();
        let verifying = p256::ecdsa::VerifyingKey::from_sec1_bytes(&vapid.public).unwrap();
        verifying
            .verify(format!("{}.{}", parts[0], parts[1]).as_bytes(), &signature)
            .unwrap();
        assert!(vapid_header(&vapid, &jwt).starts_with(&format!("vapid t={jwt}, k=")));
    }

    #[test]
    fn endpoints_are_https_host_names_elsewhere() {
        let base = "brolly.test";
        assert!(endpoint_allowed(
            "https://fcm.googleapis.com/fcm/send/x",
            base
        ));
        assert!(!endpoint_allowed("http://fcm.googleapis.com/x", base));
        assert!(!endpoint_allowed("https://10.0.0.1/x", base));
        assert!(!endpoint_allowed("https://[::1]/x", base));
        assert!(!endpoint_allowed("https://brolly.test/x", base));
        assert!(!endpoint_allowed("https://alice.brolly.test/x", base));
        assert!(!endpoint_allowed("https://localhost/x", base));
        assert!(!endpoint_allowed(
            &format!("https://a.example/{}", "x".repeat(2048)),
            base
        ));
    }
}
