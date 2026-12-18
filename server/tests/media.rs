//! Media for both protocols (stage 4d, `docs/specs/2026-12-16-media.md`):
//! every switch-dependent test. Streaming, which no switch governs, is
//! tested beside the surfaces it changed (`pod_http.rs`, `internal_api.rs`,
//! `mastodon_compose.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use brolly_identity::db;
use brolly_server::{AppState, app};
use brolly_store::resources::PodRead;
use http_body_util::BodyExt;
use p256::ecdsa::signature::Signer;
use serde_json::json;
use sha2::{Digest, Sha256};
use tower::ServiceExt;

/// The session cookie's name, from the one place that defines it.
const SESSION_COOKIE: &str = brolly_identity::extract::SESSION_COOKIE;

const BASE: &str = "brolly.test";

const OAUTH_CLIENT: &str = "https://app.example/client-metadata.json";
const OAUTH_REDIRECT: &str = "https://app.example/cb";
const OAUTH_SCOPE: &str = "atproto transition:generic";

fn unix_now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

struct Harness {
    db: brolly_test_support::TestDb,
    _dir: tempfile::TempDir,
    router: axum::Router,
    stores: std::sync::Arc<brolly_store::StoreManager>,
    /// The instance's nonce secret, for the DPoP proofs an OAuth caller
    /// carries.
    nonce_secret: [u8; 64],
    /// The state the router was built from, so a test can call the media
    /// module against the same pool and stores.
    state: AppState,
}

/// The harness with all three switches named.
async fn harness_with(one_write_path: bool, profile_sync: bool, media_sync: bool) -> Harness {
    harness_sized(
        one_write_path,
        profile_sync,
        media_sync,
        brolly_domain::media::DEFAULT_MAX_BLOB_BYTES,
        brolly_domain::media::DEFAULT_POD_QUOTA_BYTES,
    )
    .await
}

/// And with the blob limit and the pod quota, for the tests that pass them.
async fn harness_sized(
    one_write_path: bool,
    profile_sync: bool,
    media_sync: bool,
    max_blob_bytes: u64,
    pod_quota_bytes: u64,
) -> Harness {
    let db = brolly_test_support::postgres().await;
    db::MIGRATOR.run(&db.pool).await.expect("migrations");
    let dir = tempfile::tempdir().unwrap();
    // The guard installed, as `main` installs it (stage 4c, H0).
    let stores = std::sync::Arc::new(brolly_server::open_stores(dir.path(), 8, 60).unwrap());
    let layout_cutover_ms =
        brolly_atproto::layout::cutover(&db.pool, brolly_atproto::layout::now_ms())
            .await
            .unwrap();
    let commits = tokio::sync::broadcast::channel::<brolly_atproto::firehose::Event>(64).0;
    tokio::spawn(brolly_atproto::firehose::listen(
        db.pool.clone(),
        commits.clone(),
    ));
    let nonce_secret = brolly_identity::dpop::load_or_create_nonce_secret(&db.pool)
        .await
        .expect("nonce secret");
    let state = AppState {
        pool: db.pool.clone(),
        base_domain: BASE.into(),
        instance_name: BASE.to_string(),
        instance_description: "A private community server.".to_string(),
        source_url: brolly_server::SOURCE_URL_DEFAULT.to_string(),
        terms_url: None,
        privacy_url: None,
        theme_css: false,
        public_registration: false,
        front_end: brolly_server::FrontEnd::default(),
        limiter: std::sync::Arc::new(brolly_server::ratelimit::Limiter::new()),
        www_redirect: None,
        max_upload_bytes: brolly_domain::media::MAX_UPLOAD_BYTES,
        pod_quota_bytes,
        member_locks: Default::default(),
        one_write_path,
        profile_sync,
        media_sync,
        mastodon_tier_1: brolly_test_support::mastodon_tier_1(),
        instance_moderation: brolly_test_support::instance_moderation(),
        mastodon_tier_2: brolly_test_support::mastodon_tier_2(),
        mastodon_streaming: brolly_test_support::mastodon_streaming(),
        mastodon_push: brolly_test_support::mastodon_push(),
        bluesky_account: brolly_test_support::bluesky_account(),
        events: brolly_server::social::events(),
        streaming: Default::default(),
        push_client: None,
        handle_resolver: None,
        limited_cache: Default::default(),
        directory: Default::default(),
        max_blob_bytes,
        relocations: Default::default(),
        layout_cutover_ms,
        stores: std::sync::Arc::clone(&stores),
        provider_key: std::sync::Arc::new(
            brolly_solid::oidc::store::load_or_create_key(&db.pool)
                .await
                .expect("provider key"),
        ),
        instance_actor: std::sync::Arc::new(
            brolly_identity::instance::load_or_create(&db.pool, brolly_activitypub::keys::generate)
                .await
                .expect("instance actor"),
        ),
        dpop_nonce_secret: nonce_secret,
        plc_client: None,
        appview: None,
        commits,
        // The OAuth caller `upload_blob_with_oauth_and_with_an_app_password`
        // pushes a PAR as, registered as `xrpc.rs` registers it.
        clients: std::sync::Arc::new(
            brolly_server::client_metadata::StaticClients::default()
                .with(
                    OAUTH_CLIENT,
                    &serde_json::json!({
                        "client_id": OAUTH_CLIENT,
                        "redirect_uris": [OAUTH_REDIRECT],
                        "scope": OAUTH_SCOPE,
                        "grant_types": ["authorization_code", "refresh_token"],
                        "response_types": ["code"],
                        "token_endpoint_auth_method": "none",
                        "application_type": "web",
                        "dpop_bound_access_tokens": true,
                    })
                    .to_string(),
                )
                .expect("the test client's metadata validates"),
        ),
        client_jwks: std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
        solid_clients: std::sync::Arc::new(
            brolly_server::client_metadata::StaticClientDocuments::default(),
        ),
        issuer_discovery: std::sync::Arc::new(
            brolly_server::client_metadata::StaticDocuments::default(),
        ),
        issuer_jwks: std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
        webid_documents: std::sync::Arc::new(
            brolly_server::client_metadata::StaticDocuments::default(),
        ),
    };
    let router = app(state.clone(), "server/static");
    Harness {
        db,
        _dir: dir,
        router,
        stores,
        nonce_secret,
        state,
    }
}

#[allow(dead_code)]
struct Reply {
    status: StatusCode,
    body: Vec<u8>,
    content_type: Option<String>,
    headers: axum::http::HeaderMap,
}

#[allow(dead_code)]
impl Reply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "expected JSON, got {}: {e}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

async fn send(h: &Harness, request: Request<Body>) -> Reply {
    let response = h.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    Reply {
        status,
        body,
        content_type,
        headers,
    }
}

#[allow(dead_code)]
async fn get(h: &Harness, uri: &str) -> Reply {
    send(
        h,
        Request::builder()
            .uri(uri)
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[allow(dead_code)]
async fn post_json(h: &Harness, uri: &str, body: serde_json::Value, cookie: Option<&str>) -> Reply {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, BASE)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    send(h, request.body(Body::from(body.to_string())).unwrap()).await
}

/// A member with a pod, a repo, a signing key and a session, their pod laid
/// out as genesis lays it out (stage 4c, H10).
#[allow(dead_code)]
async fn a_member(h: &Harness, username: &str) -> (uuid::Uuid, String) {
    let user = db::create_user(
        &h.db.pool,
        username,
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .unwrap();
    let pod = h.stores.pod(user.id).unwrap();
    brolly_server::provision::pod(&pod, username, BASE).unwrap();

    let (private, public) = brolly_atproto::keys::generate_pair().unwrap();
    db::store_key(
        &h.db.pool,
        user.id,
        brolly_atproto::keys::ATPROTO_SIGNING,
        &private,
        &public,
    )
    .await
    .unwrap();

    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user.id).unwrap());
    let (root, genesis_rev) =
        brolly_atproto::repo::create(blocks, &format!("did:web:{username}.{BASE}"), &key)
            .await
            .unwrap();
    brolly_atproto::state::create(&h.db.pool, user.id, &root.to_string(), &genesis_rev)
        .await
        .unwrap();
    pod.write(|w| brolly_atproto::head::write(w, &root.to_string(), &genesis_rev))
        .unwrap();
    let storage = brolly_identity::routing::storage_root(username, BASE);
    let owner = brolly_identity::webid::webid(username, BASE);
    pod.write(|w| {
        brolly_atproto::layout::ensure_namespace(w, &storage, &owner)?;
        brolly_atproto::head::mark_relocated(w)
    })
    .unwrap();
    brolly_atproto::relocate::record_relocated(&h.db.pool, user.id)
        .await
        .unwrap();
    // With media on, genesis stamps the index at the genesis rev, as
    // `provision::atproto_identity` does (P7).
    if h.state.media_sync {
        brolly_atproto::blob_index::stamp_genesis(&h.db.pool, user.id, genesis_rev.as_str())
            .await
            .unwrap();
    }

    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    (user.id, format!("{SESSION_COOKIE}={session}"))
}

#[tokio::test]
async fn the_harness_follows_the_media_switch_the_environment_names() {
    // P11: the suite runs with the switch either way; production reads the
    // const, in `main.rs` only.
    let h = harness_with(
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
        brolly_test_support::media_sync(),
    )
    .await;
    assert_eq!(h.state.media_sync, brolly_test_support::media_sync());
    assert_eq!(
        h.state.max_blob_bytes,
        brolly_domain::media::DEFAULT_MAX_BLOB_BYTES
    );
}

// --- the cleanup queue (P9) --------------------------------------------------------

async fn a_user(h: &Harness, username: &str) -> uuid::Uuid {
    db::create_user(
        &h.db.pool,
        username,
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .unwrap()
    .id
}

async fn queued(h: &Harness, user: uuid::Uuid, digest: &str) -> (time::OffsetDateTime, bool) {
    sqlx::query_as("SELECT due_at, legacy FROM media_cleanup WHERE user_id = $1 AND digest = $2")
        .bind(user)
        .bind(digest)
        .fetch_one(&h.db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_queue_keeps_the_earlier_due_time_and_sticky_legacy() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let alice = a_user(&h, "alice").await;
    let digest = "a".repeat(64);
    let t = time::OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
    let day = time::Duration::hours(24);
    let pool = &h.db.pool;

    brolly_server::media::queue(pool, alice, std::slice::from_ref(&digest), t + day, false)
        .await
        .unwrap();
    brolly_server::media::queue(pool, alice, std::slice::from_ref(&digest), t, false)
        .await
        .unwrap();
    assert_eq!(queued(&h, alice, &digest).await, (t, false));
    // A later time doesn't push it back.
    brolly_server::media::queue(pool, alice, std::slice::from_ref(&digest), t + day, true)
        .await
        .unwrap();
    assert_eq!(queued(&h, alice, &digest).await, (t, true));
    // Legacy, once set, stays.
    brolly_server::media::queue(pool, alice, std::slice::from_ref(&digest), t, false)
        .await
        .unwrap();
    assert_eq!(queued(&h, alice, &digest).await, (t, true));
}

#[tokio::test]
async fn due_skips_dirty_inactive_and_backfilling_members() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let pool = &h.db.pool;
    let ok = a_user(&h, "alice").await;
    let dirty = a_user(&h, "bob").await;
    let disabled = a_user(&h, "carol").await;
    let backfilling = a_user(&h, "dave").await;
    let digest = "b".repeat(64);
    let now = time::OffsetDateTime::now_utc();
    for user in [ok, dirty, disabled, backfilling] {
        brolly_server::media::queue(pool, user, std::slice::from_ref(&digest), now, false)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO atproto_dirty_repos (user_id) VALUES ($1)")
        .bind(dirty)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(disabled)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO media_backfill (user_id) VALUES ($1)")
        .bind(backfilling)
        .execute(pool)
        .await
        .unwrap();

    let due = brolly_server::media::due(pool, now, 10).await.unwrap();
    let users: Vec<uuid::Uuid> = due.iter().map(|d| d.user_id).collect();
    assert_eq!(users, [ok]);
    // Nothing is due before its time.
    assert!(
        brolly_server::media::due(pool, now - time::Duration::seconds(1), 10)
            .await
            .unwrap()
            .is_empty()
    );
}

// --- getServiceAuth's bound (Task 3.1, P5) -------------------------------------

/// `getServiceAuth` as a browser session calls it.
async fn service_auth_for(h: &Harness, cookie: &str, exp: i64, lxm: Option<&str>) -> Reply {
    let mut query = form_urlencoded::Serializer::new(String::new());
    query.append_pair("aud", &format!("did:web:{BASE}"));
    query.append_pair("exp", &exp.to_string());
    if let Some(lxm) = lxm {
        query.append_pair("lxm", lxm);
    }
    let request = Request::builder()
        .uri(format!(
            "/xrpc/com.atproto.server.getServiceAuth?{}",
            query.finish()
        ))
        .header(header::HOST, BASE)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap();
    send(h, request).await
}

#[tokio::test]
async fn get_service_auth_allows_1800_seconds_with_lxm_when_media_is_on() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = service_auth_for(
        &h,
        &cookie,
        unix_now() + 1800,
        Some("com.atproto.repo.uploadBlob"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert!(reply.json()["token"].is_string());
}

#[tokio::test]
async fn get_service_auth_refuses_3601_seconds_with_lxm() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = service_auth_for(
        &h,
        &cookie,
        unix_now() + 3601,
        Some("com.atproto.repo.uploadBlob"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "BadExpiration");
}

#[tokio::test]
async fn get_service_auth_refuses_301_seconds_without_lxm() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = service_auth_for(&h, &cookie, unix_now() + 301, None).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "BadExpiration");
}

#[tokio::test]
async fn get_service_auth_refuses_1800_seconds_with_lxm_when_media_is_off() {
    // Today's behaviour, today's message, exactly.
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = service_auth_for(
        &h,
        &cookie,
        unix_now() + 1800,
        Some("com.atproto.repo.uploadBlob"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    let body = reply.json();
    assert_eq!(body["error"], "BadExpiration");
    assert_eq!(
        body["message"],
        "exp must be in the future and at most five minutes out"
    );
}

// --- uploadBlob (Task 3.2, P4) -------------------------------------------------

/// The nonce a real client would carry in its proofs' `nonce` claim.
fn nonce(h: &Harness) -> String {
    brolly_identity::dpop::current_nonce(&h.nonce_secret, unix_now())
}

/// A DPoP proof, as a real client produces one (copied from `xrpc.rs`).
fn dpop_proof(
    key: &p256::ecdsa::SigningKey,
    method: &str,
    url: &str,
    ath: Option<&str>,
    nonce: Option<&str>,
) -> String {
    let sec1 = key.verifying_key().to_sec1_bytes();
    let header = json!({
        "alg": "ES256", "typ": "dpop+jwt",
        "jwk": {"kty": "EC", "crv": "P-256",
                "x": B64.encode(&sec1[1..33]), "y": B64.encode(&sec1[33..65])},
    });
    let mut claims = json!({
        "htm": method, "htu": url,
        "jti": uuid::Uuid::new_v4().to_string(),
        "iat": unix_now(),
    });
    if let Some(ath) = ath {
        claims["ath"] = json!(ath);
    }
    if let Some(nonce) = nonce {
        claims["nonce"] = json!(nonce);
    }
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    format!("{signed}.{}", B64.encode(signature.to_bytes()))
}

/// Take `cookie`'s member through ATProto OAuth and return an access token
/// bound to `key`, granted `scope`: PAR, consent, decision, token, each
/// through the router.
async fn atproto_access_token(
    h: &Harness,
    cookie: &str,
    key: &p256::ecdsa::SigningKey,
    scope: &str,
) -> String {
    // A fresh pair per flow: a `code_challenge` is single-use within 24 hours
    // (stage 2, H), and a test may take more than one token.
    let verifier = format!(
        "a-high-entropy-value-for-the-media-oauth-flow-{}",
        uuid::Uuid::new_v4()
    );
    let verifier = verifier.as_str();
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));

    let par = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", OAUTH_CLIENT)
        .append_pair("redirect_uri", OAUTH_REDIRECT)
        .append_pair("response_type", "code")
        .append_pair("scope", scope)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();
    let pushed = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/par")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                dpop_proof(
                    key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/par"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(par))
            .unwrap(),
    )
    .await;
    assert_eq!(pushed.status, StatusCode::CREATED, "par: {}", pushed.text());
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();

    let authorize = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", OAUTH_CLIENT)
        .append_pair("request_uri", &request_uri)
        .finish();
    let consent = send(
        h,
        Request::builder()
            .uri(format!("/oauth/atproto/authorize?{authorize}"))
            .header(header::HOST, BASE)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        consent.status,
        StatusCode::OK,
        "authorize: {}",
        consent.text()
    );
    let html = consent.text();
    let marker = r#"name="request" value=""#;
    let start = html.find(marker).expect("a consent form") + marker.len();
    let request_token = html[start..].split('"').next().unwrap().to_string();

    // Straight through the router: `send` does not keep `Location`.
    let decision = h
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/atproto/authorize")
                .header(header::HOST, BASE)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(
                    form_urlencoded::Serializer::new(String::new())
                        .append_pair("request", &request_token)
                        .append_pair("decision", "allow")
                        .finish(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let location = decision
        .headers()
        .get(header::LOCATION)
        .expect("a redirect back to the client")
        .to_str()
        .unwrap()
        .to_string();
    let code = form_urlencoded::parse(location.split_once('?').unwrap().1.as_bytes())
        .find(|(k, _)| k == "code")
        .map(|(_, v)| v.into_owned())
        .expect("a code");

    let exchange = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", &code)
        .append_pair("redirect_uri", OAUTH_REDIRECT)
        .append_pair("client_id", OAUTH_CLIENT)
        .append_pair("code_verifier", verifier)
        .finish();
    let token = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                dpop_proof(
                    key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(exchange))
            .unwrap(),
    )
    .await;
    assert_eq!(token.status, StatusCode::OK, "token: {}", token.text());
    token.json()["access_token"].as_str().unwrap().to_string()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn digest_of(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// PNG bytes the sniffer knows, long enough to decide on.
fn png() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(std::iter::repeat_n(7u8, 120));
    bytes
}

fn vtt() -> Vec<u8> {
    b"WEBVTT\n\n00:00.000 --> 00:01.000\nA caption long enough to decide on.\n".to_vec()
}

/// An `uploadBlob` with `authorization` (a full header value) or `cookie`.
async fn upload(
    h: &Harness,
    bytes: Vec<u8>,
    content_type: &str,
    authorization: Option<&str>,
    cookie: Option<&str>,
) -> Reply {
    let mut request = Request::builder()
        .method("POST")
        .uri("/xrpc/com.atproto.repo.uploadBlob")
        .header(header::HOST, BASE)
        .header(header::CONTENT_TYPE, content_type);
    if let Some(authorization) = authorization {
        request = request.header(header::AUTHORIZATION, authorization);
    }
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    send(h, request.body(Body::from(bytes)).unwrap()).await
}

/// The files in `user`'s pod holding `digest`.
fn holders(h: &Harness, user: uuid::Uuid, digest: &str) -> Vec<String> {
    h.stores
        .pod(user)
        .unwrap()
        .read(|r| r.resources_with_digest(digest))
        .unwrap()
}

fn mark_of(h: &Harness, user: uuid::Uuid, iri: &str) -> Option<brolly_store::media::Mark> {
    h.stores
        .pod(user)
        .unwrap()
        .read(|r| brolly_store::media::mark(r, iri))
        .unwrap()
}

/// A member's repo signing key.
async fn signing_key_of(h: &Harness, user: uuid::Uuid) -> brolly_atproto::keys::SigningKey {
    let (private, _) = db::load_key(&h.db.pool, user, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .unwrap()
        .unwrap();
    brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap()
}

#[tokio::test]
async fn upload_blob_is_501_with_media_off() {
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = upload(&h, png(), "image/png", None, Some(&cookie)).await;
    assert_eq!(
        reply.status,
        StatusCode::NOT_IMPLEMENTED,
        "{}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({
            "error": "MethodNotImplemented",
            "message": "com.atproto.repo.uploadBlob is not implemented by this server",
        })
    );
    // The literal route keeps every method the wildcard served: a GET is
    // still the 501, not axum's 405.
    let other = get(&h, "/xrpc/com.atproto.repo.uploadBlob").await;
    assert_eq!(
        other.status,
        StatusCode::NOT_IMPLEMENTED,
        "{}",
        other.text()
    );
}

#[tokio::test]
async fn upload_blob_with_a_session_stores_a_marked_owner_only_file() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let digest = digest_of(&bytes);

    let reply = upload(&h, bytes.clone(), "image/png", None, Some(&cookie)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let cid = brolly_atproto::blob::cid_of(&digest).unwrap();
    assert_eq!(
        reply.json(),
        json!({"blob": {
            "$type": "blob",
            "ref": {"$link": cid},
            "mimeType": "image/png",
            "size": bytes.len(),
        }})
    );

    let files = holders(&h, user, &digest);
    assert_eq!(files.len(), 1, "{files:?}");
    let iri = &files[0];
    let root = brolly_identity::routing::storage_root("alice", BASE);
    assert!(brolly_store::media::in_media(&root, iri), "{iri}");
    let mark = mark_of(&h, user, iri).expect("a mark");
    assert_eq!(mark.via, brolly_store::media::Via::ATProto);
    assert!(mark.uploaded_at.is_some());
    let acl = h
        .stores
        .pod(user)
        .unwrap()
        .read(|r| r.meta(&format!("{iri}.acl")))
        .unwrap();
    assert!(acl.is_none(), "no .acl until a record names it (P7)");

    // Owner-only: an anonymous Solid read is refused.
    let path = iri.strip_prefix(&format!("https://alice.{BASE}")).unwrap();
    let anonymous = send(
        &h,
        Request::builder()
            .uri(path)
            .header(header::HOST, format!("alice.{BASE}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn upload_blob_with_oauth_and_with_an_app_password() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let url = format!("https://{BASE}/xrpc/com.atproto.repo.uploadBlob");

    // OAuth, with transition:generic.
    let key = p256::ecdsa::SigningKey::from_slice(&[23u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, OAUTH_SCOPE).await;
    let ath = B64.encode(Sha256::digest(token.as_bytes()));
    let proof = dpop_proof(&key, "POST", &url, Some(&ath), Some(&nonce(&h)));
    let oauth = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/xrpc/com.atproto.repo.uploadBlob")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("DPoP", proof)
            .body(Body::from(png()))
            .unwrap(),
    )
    .await;
    assert_eq!(oauth.status, StatusCode::OK, "{}", oauth.text());

    // OAuth without it: the reference's scope refusal.
    let key = p256::ecdsa::SigningKey::from_slice(&[24u8; 32]).unwrap();
    let token = atproto_access_token(&h, &cookie, &key, "atproto").await;
    let ath = B64.encode(Sha256::digest(token.as_bytes()));
    let proof = dpop_proof(&key, "POST", &url, Some(&ath), Some(&nonce(&h)));
    let refused = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/xrpc/com.atproto.repo.uploadBlob")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "image/png")
            .header(header::AUTHORIZATION, format!("DPoP {token}"))
            .header("DPoP", proof)
            .body(Body::from(vtt()))
            .unwrap(),
    )
    .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.text());
    assert_eq!(refused.json()["error"], "ScopeMissingError");

    // An app password's legacy session.
    sqlx::query("UPDATE users SET email_verified = true WHERE id = $1")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let login = post_json(
        &h,
        "/xrpc/com.atproto.server.createSession",
        json!({"identifier": format!("alice.{BASE}"), "password": "correct-horse-battery"}),
        None,
    )
    .await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.text());
    let primary = login.json()["accessJwt"].as_str().unwrap().to_string();
    let created = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/xrpc/com.atproto.server.createAppPassword")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::AUTHORIZATION, format!("Bearer {primary}"))
            .body(Body::from(json!({"name": "uploader"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(created.status, StatusCode::OK, "{}", created.text());
    let password = created.json()["password"].as_str().unwrap().to_string();
    let app_login = post_json(
        &h,
        "/xrpc/com.atproto.server.createSession",
        json!({"identifier": format!("alice.{BASE}"), "password": password}),
        None,
    )
    .await;
    assert_eq!(app_login.status, StatusCode::OK, "{}", app_login.text());
    let access = app_login.json()["accessJwt"].as_str().unwrap().to_string();
    let app = upload(
        &h,
        vtt(),
        "text/vtt",
        Some(&format!("Bearer {access}")),
        None,
    )
    .await;
    assert_eq!(app.status, StatusCode::OK, "{}", app.text());
}

#[tokio::test]
async fn the_same_bytes_uploaded_twice_are_one_file() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let digest = digest_of(&bytes);

    let first = upload(&h, bytes.clone(), "image/png", None, Some(&cookie)).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    let files = holders(&h, user, &digest);
    assert_eq!(files.len(), 1);
    let before = mark_of(&h, user, &files[0]).unwrap().uploaded_at.unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let second = upload(&h, bytes, "image/png", None, Some(&cookie)).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    assert_eq!(first.json()["blob"]["ref"], second.json()["blob"]["ref"]);
    assert_eq!(holders(&h, user, &digest), files, "still one file");
    let after = mark_of(&h, user, &files[0]).unwrap().uploaded_at.unwrap();
    assert!(
        after > before,
        "uploadedAt moved forward: {before} -> {after}"
    );
}

#[tokio::test]
async fn a_sniffed_type_wins_over_the_declared_one() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = upload(&h, png(), "application/octet-stream", None, Some(&cookie)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["blob"]["mimeType"], "image/png");
}

#[tokio::test]
async fn a_type_off_the_blob_list_is_invalid_request() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let mut bytes = b"MZ".to_vec();
    bytes.extend(std::iter::repeat_n(0u8, 200));
    let digest = digest_of(&bytes);
    let reply = upload(&h, bytes, "application/x-msdownload", None, Some(&cookie)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "InvalidRequest");
    assert!(holders(&h, user, &digest).is_empty(), "nothing is stored");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM media_cleanup WHERE user_id = $1")
        .bind(user)
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "nothing is queued");
}

#[tokio::test]
async fn a_vtt_caption_uploads_as_text_vtt() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = vtt();
    let reply = upload(&h, bytes.clone(), "text/vtt", None, Some(&cookie)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(reply.json()["blob"]["mimeType"], "text/vtt");
    assert_eq!(holders(&h, user, &digest_of(&bytes)).len(), 1);
}

#[tokio::test]
async fn upload_blob_over_the_blob_limit_is_413_payload_too_large() {
    let h = harness_sized(
        brolly_test_support::one_write_path(),
        true,
        true,
        1000,
        brolly_domain::media::DEFAULT_POD_QUOTA_BYTES,
    )
    .await;
    let (_, cookie) = a_member(&h, "alice").await;
    let mut bytes = png();
    bytes.resize(1001, 7);
    let reply = upload(&h, bytes, "image/png", None, Some(&cookie)).await;
    assert_eq!(
        reply.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "{}",
        reply.text()
    );
    assert_eq!(reply.json()["error"], "PayloadTooLarge");

    // Exactly at the limit is fine.
    let mut bytes = png();
    bytes.resize(1000, 8);
    let reply = upload(&h, bytes, "image/png", None, Some(&cookie)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
}

#[tokio::test]
async fn upload_blob_counts_against_the_quota() {
    // A quota of one byte: the provisioned pod is already past it.
    let h = harness_sized(
        brolly_test_support::one_write_path(),
        true,
        true,
        brolly_domain::media::DEFAULT_MAX_BLOB_BYTES,
        1,
    )
    .await;
    let (_, cookie) = a_member(&h, "alice").await;
    let reply = upload(&h, png(), "image/png", None, Some(&cookie)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "InvalidRequest");
    assert_eq!(reply.json()["message"], "the pod is at its quota");
}

#[tokio::test]
async fn upload_blob_queues_its_digest_for_a_day() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let reply = upload(&h, bytes.clone(), "image/png", None, Some(&cookie)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let (due_at, legacy) = queued(&h, user, &digest_of(&bytes)).await;
    let expected = time::OffsetDateTime::now_utc() + time::Duration::hours(24);
    assert!(
        (due_at - expected).abs() < time::Duration::minutes(1),
        "{due_at} vs {expected}"
    );
    assert!(!legacy);
}

#[tokio::test]
async fn a_service_token_from_our_own_get_service_auth_uploads_without_a_session() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let minted = service_auth_for(
        &h,
        &cookie,
        unix_now() + 1800,
        Some("com.atproto.repo.uploadBlob"),
    )
    .await;
    assert_eq!(minted.status, StatusCode::OK, "{}", minted.text());
    let token = minted.json()["token"].as_str().unwrap().to_string();

    let bytes = png();
    let reply = upload(
        &h,
        bytes.clone(),
        "image/png",
        Some(&format!("Bearer {token}")),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    assert_eq!(holders(&h, user, &digest_of(&bytes)).len(), 1);
}

#[tokio::test]
async fn each_bad_service_token_is_401_with_its_name() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let key = signing_key_of(&h, user).await;
    let foreign = brolly_atproto::keys::SigningKey::generate();
    let member = format!("did:web:alice.{BASE}");
    let service = format!("did:web:{BASE}");
    let upload_blob = "com.atproto.repo.uploadBlob";
    let at = unix_now();
    let mint =
        |key: &brolly_atproto::keys::SigningKey, iss: &str, aud: &str, lxm: &str, exp: i64| {
            brolly_atproto::service_auth::issue(key, iss, aud, Some(lxm), exp, at - 120).unwrap()
        };
    let cases = [
        (
            mint(&foreign, &member, &service, upload_blob, at + 60),
            "BadJwtSignature",
        ),
        (
            mint(&key, &member, &service, upload_blob, at - 1),
            "JwtExpired",
        ),
        (
            mint(&key, &member, &member, upload_blob, at + 60),
            "BadJwtAudience",
        ),
        (
            mint(
                &key,
                &member,
                &service,
                "app.bsky.feed.getTimeline",
                at + 60,
            ),
            "BadJwtLexiconMethod",
        ),
        (
            mint(
                &key,
                &format!("did:web:mallory.{BASE}"),
                &service,
                upload_blob,
                at + 60,
            ),
            "BadJwtIss",
        ),
    ];
    for (token, name) in cases {
        let reply = upload(
            &h,
            png(),
            "image/png",
            Some(&format!("Bearer {token}")),
            None,
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::UNAUTHORIZED,
            "{name}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["error"], name, "{}", reply.text());
    }
}

// --- getBlob and listBlobs (Task 3.3, P6) --------------------------------------

/// `unknown_method`'s 501 for `nsid`, exactly.
fn not_implemented(reply: &Reply, nsid: &str) {
    assert_eq!(
        reply.status,
        StatusCode::NOT_IMPLEMENTED,
        "{}",
        reply.text()
    );
    assert_eq!(
        reply.json(),
        json!({
            "error": "MethodNotImplemented",
            "message": format!("{nsid} is not implemented by this server"),
        })
    );
}

async fn call(h: &Harness, method: &str, uri: &str) -> Reply {
    send(
        h,
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn get_blob_and_list_blobs_are_501_with_media_off() {
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    a_member(&h, "alice").await;
    let cid = brolly_atproto::blob::cid_of(&digest_of(&png())).unwrap();
    for uri in [
        format!("/xrpc/com.atproto.sync.getBlob?did=alice.{BASE}&cid={cid}"),
        "/xrpc/com.atproto.sync.getBlob".to_string(),
        "/xrpc/com.atproto.sync.getBlob?cid=nonsense".to_string(),
    ] {
        not_implemented(&get(&h, &uri).await, "com.atproto.sync.getBlob");
    }
    for uri in [
        format!("/xrpc/com.atproto.sync.listBlobs?did=alice.{BASE}"),
        "/xrpc/com.atproto.sync.listBlobs".to_string(),
        "/xrpc/com.atproto.sync.listBlobs?limit=0".to_string(),
    ] {
        not_implemented(&get(&h, &uri).await, "com.atproto.sync.listBlobs");
    }
}

#[tokio::test]
async fn the_blob_routes_answer_every_other_method_as_the_wildcard_did() {
    for media in [false, true] {
        let h = harness_with(brolly_test_support::one_write_path(), true, media).await;
        for (method, nsid) in [
            ("GET", "com.atproto.repo.uploadBlob"),
            ("PUT", "com.atproto.repo.uploadBlob"),
            ("POST", "com.atproto.sync.getBlob"),
            ("PUT", "com.atproto.sync.getBlob"),
            ("POST", "com.atproto.sync.listBlobs"),
            ("PUT", "com.atproto.sync.listBlobs"),
        ] {
            let reply = call(&h, method, &format!("/xrpc/{nsid}")).await;
            not_implemented(&reply, nsid);
        }
    }
}

#[tokio::test]
async fn an_unreferenced_upload_is_blob_not_found() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let uploaded = upload(&h, png(), "image/png", None, Some(&cookie)).await;
    assert_eq!(uploaded.status, StatusCode::OK, "{}", uploaded.text());
    let cid = uploaded.json()["blob"]["ref"]["$link"]
        .as_str()
        .unwrap()
        .to_string();

    let reply = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getBlob?did=alice.{BASE}&cid={cid}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"error": "BlobNotFound", "message": "Blob not found"})
    );
}

#[tokio::test]
async fn get_blob_of_an_unknown_or_inactive_repo_answers_as_get_repo() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    a_member(&h, "alice").await;
    sqlx::query("UPDATE users SET status = 'disabled' WHERE username = 'alice'")
        .execute(&h.db.pool)
        .await
        .unwrap();
    let cid = brolly_atproto::blob::cid_of(&digest_of(&png())).unwrap();
    for did in [format!("alice.{BASE}"), format!("nobody.{BASE}")] {
        let repo = get(&h, &format!("/xrpc/com.atproto.sync.getRepo?did={did}")).await;
        assert_eq!(repo.status, StatusCode::NOT_FOUND, "{}", repo.text());
        let blob = get(
            &h,
            &format!("/xrpc/com.atproto.sync.getBlob?did={did}&cid={cid}"),
        )
        .await;
        assert_eq!(blob.status, repo.status, "{did}: {}", blob.text());
        assert_eq!(blob.json(), repo.json(), "{did}");
        let list = get(&h, &format!("/xrpc/com.atproto.sync.listBlobs?did={did}")).await;
        assert_eq!(list.status, repo.status, "{did}: {}", list.text());
        assert_eq!(list.json(), repo.json(), "{did}");
    }
}

#[tokio::test]
async fn a_malformed_cid_is_invalid_request() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    a_member(&h, "alice").await;
    // Not a CID; a dag-cbor CID (a record's, not a blob's); and no cid.
    let record_cid = "bafyreie5737gdxlw5i64vzichcalba3z2v5n6icifvx5xytvske7mr3hpm";
    for query in [
        format!("did=alice.{BASE}&cid=nonsense"),
        format!("did=alice.{BASE}&cid={record_cid}"),
        format!("did=alice.{BASE}"),
    ] {
        let reply = get(&h, &format!("/xrpc/com.atproto.sync.getBlob?{query}")).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{query}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["error"], "InvalidRequest", "{query}");
    }
}

#[tokio::test]
async fn list_blobs_validates_limit_and_since() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    a_member(&h, "alice").await;
    let base = format!("/xrpc/com.atproto.sync.listBlobs?did=alice.{BASE}");
    for query in ["&limit=0", "&limit=1001", "&limit=many", "&since=yesterday"] {
        let reply = get(&h, &format!("{base}{query}")).await;
        assert_eq!(
            reply.status,
            StatusCode::BAD_REQUEST,
            "{query}: {}",
            reply.text()
        );
        assert_eq!(reply.json()["error"], "InvalidRequest", "{query}");
    }
    for query in ["", "&limit=1", "&limit=1000", "&since=3kaaaaaaaaaaa"] {
        let reply = get(&h, &format!("{base}{query}")).await;
        assert_eq!(reply.status, StatusCode::OK, "{query}: {}", reply.text());
        // Nothing is referenced yet: an empty page, and no cursor.
        assert_eq!(reply.json(), json!({"cids": []}), "{query}");
    }
}

// --- references (Chunk 4, P7) --------------------------------------------------

/// A request to alice's pod, as `cookie` or anonymously, with an optional
/// typed body.
async fn pod(
    h: &Harness,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<(&str, Vec<u8>)>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, format!("alice.{BASE}"));
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let body = match body {
        Some((content_type, bytes)) => {
            request = request.header(header::CONTENT_TYPE, content_type);
            Body::from(bytes)
        }
        None => Body::empty(),
    };
    send(h, request.body(body).unwrap()).await
}

/// A file's path on alice's host.
fn path_in_pod(iri: &str) -> String {
    iri.strip_prefix(&format!("https://alice.{BASE}"))
        .unwrap_or_else(|| panic!("{iri} is not in alice's pod"))
        .to_string()
}

/// `uploadBlob` as `cookie`, asserting it landed: the blob ref and the file.
async fn uploaded(
    h: &Harness,
    user: uuid::Uuid,
    cookie: &str,
    bytes: Vec<u8>,
) -> (serde_json::Value, String) {
    let digest = digest_of(&bytes);
    let reply = upload(h, bytes, "image/png", None, Some(cookie)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    let root = brolly_identity::routing::storage_root("alice", BASE);
    let iri = holders(h, user, &digest)
        .into_iter()
        .find(|iri| brolly_store::media::in_media(&root, iri))
        .expect("the upload's file");
    (reply.json()["blob"].clone(), iri)
}

/// A post whose embed names `blobs`.
fn post_with(blobs: &[serde_json::Value]) -> serde_json::Value {
    let images: Vec<serde_json::Value> = blobs
        .iter()
        .map(|blob| json!({"image": blob, "alt": ""}))
        .collect();
    json!({
        "$type": "app.bsky.feed.post",
        "text": "a picture",
        "createdAt": "2026-12-16T00:00:00.000Z",
        "embed": {"$type": "app.bsky.embed.images", "images": images},
    })
}

/// `createRecord` as `cookie`; the reply, unasserted.
async fn create_record(
    h: &Harness,
    cookie: &str,
    collection: &str,
    rkey: &str,
    record: serde_json::Value,
) -> Reply {
    post_json(
        h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"repo": format!("alice.{BASE}"), "collection": collection, "rkey": rkey, "record": record}),
        Some(cookie),
    )
    .await
}

/// A post naming `blobs`, asserting it landed.
async fn post(h: &Harness, cookie: &str, rkey: &str, blobs: &[serde_json::Value]) -> Reply {
    let reply = create_record(h, cookie, "app.bsky.feed.post", rkey, post_with(blobs)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    reply
}

/// Whether an anonymous Solid read of `path` is served.
async fn anonymous_reads(h: &Harness, path: &str) -> bool {
    pod(h, "GET", path, None, None).await.status == StatusCode::OK
}

/// A Turtle `.meta` carrying the mark, as a Solid app could write it.
fn mark_turtle(iri: &str, via: &str, at: &str) -> Vec<u8> {
    format!(
        "<{iri}> <{}> <{via}> ; <{}> \"{at}\"^^<http://www.w3.org/2001/XMLSchema#dateTime> .",
        brolly_domain::vocab::BROLLY_UPLOADED_VIA,
        brolly_domain::vocab::BROLLY_UPLOADED_AT,
    )
    .into_bytes()
}

#[tokio::test]
async fn a_record_naming_an_upload_makes_it_publicly_readable() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, iri) = uploaded(&h, user, &cookie, png()).await;
    let path = path_in_pod(&iri);
    assert!(!anonymous_reads(&h, &path).await, "private until named");

    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    assert!(anonymous_reads(&h, &path).await, "public once named (D12)");
}

#[tokio::test]
async fn an_existing_acl_on_the_upload_is_never_rewritten() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, iri) = uploaded(&h, user, &cookie, png()).await;
    let path = path_in_pod(&iri);
    let acl = format!(
        "@prefix acl: <http://www.w3.org/ns/auth/acl#> .
<#owner> a acl:Authorization ; acl:agent <https://alice.{BASE}/profile#me> ;
    acl:accessTo <{iri}> ; acl:mode acl:Read, acl:Write, acl:Control ."
    );
    let put = pod(
        &h,
        "PUT",
        &format!("{path}.acl"),
        Some(&cookie),
        Some(("text/turtle", acl.into_bytes())),
    )
    .await;
    assert!(put.status.is_success(), "{}: {}", put.status, put.text());
    let before = pod(&h, "GET", &format!("{path}.acl"), Some(&cookie), None).await;

    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    let after = pod(&h, "GET", &format!("{path}.acl"), Some(&cookie), None).await;
    assert_eq!(after.body, before.body, "the member's .acl is theirs");
    assert!(!anonymous_reads(&h, &path).await);
}

#[tokio::test]
async fn an_unmarked_file_with_the_same_digest_is_never_granted() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, _) = uploaded(&h, user, &cookie, png()).await;
    let put = pod(
        &h,
        "PUT",
        "/~/photos/a.png",
        Some(&cookie),
        Some(("image/png", png())),
    )
    .await;
    assert!(put.status.is_success(), "{}: {}", put.status, put.text());

    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    assert!(!anonymous_reads(&h, "/~/photos/a.png").await);
}

#[tokio::test]
async fn with_media_off_a_record_naming_a_file_a_solid_app_marked_grants_nothing() {
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let path = format!("/~/media/{}", brolly_mastodon::status_id::mint_note_id());
    let iri = format!("https://alice.{BASE}{path}");
    let put = pod(
        &h,
        "PUT",
        &path,
        Some(&cookie),
        Some(("image/png", bytes.clone())),
    )
    .await;
    assert!(put.status.is_success(), "{}: {}", put.status, put.text());
    let meta = pod(
        &h,
        "PUT",
        &format!("{path}.meta"),
        Some(&cookie),
        Some((
            "text/turtle",
            mark_turtle(
                &iri,
                brolly_domain::vocab::BROLLY_VIA_ATPROTO,
                "2026-12-01T00:00:00.000Z",
            ),
        )),
    )
    .await;
    assert!(meta.status.is_success(), "{}: {}", meta.status, meta.text());

    let blob = json!({
        "$type": "blob",
        "ref": {"$link": brolly_atproto::blob::cid_of(&digest_of(&bytes)).unwrap()},
        "mimeType": "image/png",
        "size": bytes.len(),
    });
    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    assert!(!anonymous_reads(&h, &path).await);
}

/// The instance's commits, as the firehose has them.
async fn commits(pool: &sqlx::PgPool) -> Vec<brolly_atproto::firehose::CommitEvent> {
    brolly_atproto::firehose::since(pool, None, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event {
            brolly_atproto::firehose::Event::Commit(commit) => Some(commit),
            _ => None,
        })
        .collect()
}

/// PNG bytes distinct per `seed`.
fn png_of(seed: u8) -> Vec<u8> {
    let mut bytes = png();
    bytes.push(seed);
    bytes
}

/// The member's index rows.
async fn index_rows(h: &Harness, user: uuid::Uuid) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT record_path, cid FROM atproto_record_blobs WHERE user_id = $1 ORDER BY 1, 2",
    )
    .bind(user)
    .fetch_all(&h.db.pool)
    .await
    .unwrap()
}

fn cid_in(blob: &serde_json::Value) -> String {
    blob["ref"]["$link"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn upload_post_read_round_trip() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let (blob, iri) = uploaded(&h, user, &cookie, bytes.clone()).await;
    let cid = cid_in(&blob);
    let before = commits(&h.db.pool).await.len();
    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    assert_eq!(
        commits(&h.db.pool).await.len(),
        before + 1,
        "on the firehose"
    );

    let got = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getBlob?did=alice.{BASE}&cid={cid}"),
    )
    .await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text());
    assert_eq!(got.body, bytes);
    assert_eq!(got.content_type.as_deref(), Some("image/png"));
    assert_eq!(got.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        got.header("content-security-policy"),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(
        got.header("content-disposition"),
        Some(format!("attachment; filename=\"{cid}\"").as_str())
    );
    assert_eq!(got.header("accept-ranges"), Some("bytes"));

    let listed = get(
        &h,
        &format!("/xrpc/com.atproto.sync.listBlobs?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.text());
    assert_eq!(listed.json()["cids"], json!([cid]));
    assert!(anonymous_reads(&h, &path_in_pod(&iri)).await);
}

#[tokio::test]
async fn get_blob_answers_a_range_and_head() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let (blob, _) = uploaded(&h, user, &cookie, bytes.clone()).await;
    let cid = cid_in(&blob);
    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    let uri = format!("/xrpc/com.atproto.sync.getBlob?did=alice.{BASE}&cid={cid}");

    let ranged = send(
        &h,
        Request::builder()
            .uri(&uri)
            .header(header::HOST, BASE)
            .header(header::RANGE, "bytes=0-3")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(ranged.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged.body, bytes[..4].to_vec());

    let head = call(&h, "HEAD", &uri).await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(
        head.header("content-length"),
        Some(bytes.len().to_string().as_str())
    );
}

#[tokio::test]
async fn a_never_uploaded_cid_is_blob_not_found_and_nothing_lands() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let cid = brolly_atproto::blob::cid_of(&digest_of(&bytes)).unwrap();
    let blob = json!({"$type": "blob", "ref": {"$link": cid}, "mimeType": "image/png", "size": bytes.len()});
    let before = commits(&h.db.pool).await.len();

    let reply = create_record(
        &h,
        &cookie,
        "app.bsky.feed.post",
        "3kaaaaaaaaaaa",
        post_with(&[blob]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({"error": "BlobNotFound", "message": format!("Could not find blob: {cid}")})
    );
    assert_eq!(commits(&h.db.pool).await.len(), before, "no firehose event");
    assert!(index_rows(&h, user).await.is_empty());
}

#[tokio::test]
async fn a_solid_files_cid_that_is_not_the_eligible_depiction_is_blob_not_found() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let put = pod(
        &h,
        "PUT",
        "/~/photos/a.png",
        Some(&cookie),
        Some(("image/png", bytes.clone())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    let blob = json!({
        "$type": "blob",
        "ref": {"$link": brolly_atproto::blob::cid_of(&digest_of(&bytes)).unwrap()},
        "mimeType": "image/png",
        "size": bytes.len(),
    });
    let reply = create_record(
        &h,
        &cookie,
        "app.bsky.feed.post",
        "3kaaaaaaaaaaa",
        post_with(&[blob]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "BlobNotFound");
}

#[tokio::test]
async fn a_ref_with_the_wrong_mime_type_is_invalid_mime_type() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (mut blob, _) = uploaded(&h, user, &cookie, png()).await;
    blob["mimeType"] = json!("image/jpeg");
    let reply = create_record(
        &h,
        &cookie,
        "app.bsky.feed.post",
        "3kaaaaaaaaaaa",
        post_with(&[blob]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(
        reply.json(),
        json!({
            "error": "InvalidMimeType",
            "message": "Referenced Mimetype does not match stored blob. Expected: image/png, Got: image/jpeg",
        })
    );
}

#[tokio::test]
async fn a_ref_with_the_wrong_size_is_invalid_size() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let (mut blob, _) = uploaded(&h, user, &cookie, bytes.clone()).await;
    blob["size"] = json!(bytes.len() + 1);
    let reply = create_record(
        &h,
        &cookie,
        "app.bsky.feed.post",
        "3kaaaaaaaaaaa",
        post_with(&[blob]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "InvalidSize");
}

#[tokio::test]
async fn a_cid_already_referenced_is_accepted_by_c() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, iri) = uploaded(&h, user, &cookie, png()).await;
    post(&h, &cookie, "3kaaaaaaaaaaa", std::slice::from_ref(&blob)).await;
    // Strip the mark, so only the index (c) can vouch for it now.
    h.stores
        .pod(user)
        .unwrap()
        .write(|w| w.set_description(&iri, &[]))
        .unwrap();
    post(&h, &cookie, "3kbbbbbbbbbbb", &[blob]).await;
}

#[tokio::test]
async fn a_3mb_post_image_is_refused_by_the_lexicon() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let mut bytes = png();
    bytes.resize(3 * 1024 * 1024, 7);
    let (blob, _) = uploaded(&h, user, &cookie, bytes).await;
    let reply = create_record(
        &h,
        &cookie,
        "app.bsky.feed.post",
        "3kaaaaaaaaaaa",
        post_with(&[blob]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.text());
    assert_eq!(reply.json()["error"], "InvalidRequest");
    assert!(
        reply.json()["message"]
            .as_str()
            .unwrap()
            .starts_with("Invalid app.bsky.feed.post record: "),
        "{}",
        reply.text()
    );
}

#[tokio::test]
async fn list_blobs_paginates_and_filters_since() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let mut cids = Vec::new();
    let mut first_rev = String::new();
    for (i, rkey) in ["3kaaaaaaaaaaa", "3kbbbbbbbbbbb", "3kccccccccccc"]
        .into_iter()
        .enumerate()
    {
        let (blob, _) = uploaded(&h, user, &cookie, png_of(i as u8)).await;
        cids.push(cid_in(&blob));
        let reply = post(&h, &cookie, rkey, &[blob]).await;
        if i == 0 {
            first_rev = reply.json()["commit"]["rev"].as_str().unwrap().to_string();
        }
    }
    let mut sorted = cids.clone();
    sorted.sort();
    let base = format!("/xrpc/com.atproto.sync.listBlobs?did=alice.{BASE}");

    let page = get(&h, &format!("{base}&limit=2")).await.json();
    assert_eq!(page["cids"], json!(sorted[..2]));
    let cursor = page["cursor"].as_str().expect("a cursor").to_string();
    let next = get(&h, &format!("{base}&limit=2&cursor={cursor}"))
        .await
        .json();
    assert_eq!(next["cids"], json!(sorted[2..]));
    let past = get(&h, &format!("{base}&limit=2&cursor={}", sorted[2]))
        .await
        .json();
    assert_eq!(past["cids"], json!([]));

    let since = get(&h, &format!("{base}&since={first_rev}")).await.json();
    let listed: Vec<String> = serde_json::from_value(since["cids"].clone()).unwrap();
    assert!(!listed.contains(&cids[0]), "{listed:?}");
    assert_eq!(listed.len(), 2);
}

// --- the index kept exact (Task 4.3) -------------------------------------------

/// The stamp and the head's rev.
async fn stamp_and_head(h: &Harness, user: uuid::Uuid) -> (Option<String>, String) {
    let stamp = brolly_atproto::blob_index::stamp(&h.db.pool, user)
        .await
        .unwrap();
    let mirror = brolly_atproto::state::load(&h.db.pool, user)
        .await
        .unwrap()
        .unwrap();
    let pod_head = h
        .stores
        .pod(user)
        .unwrap()
        .read(|r| brolly_atproto::head::read(r))
        .unwrap();
    let current = brolly_atproto::head::current(pod_head.as_ref(), &mirror);
    (stamp, current.rev.as_str().to_string())
}

/// The index as writes left it equals a rebuild's, and is stamped at the head.
async fn index_matches_a_rebuild(h: &Harness, user: uuid::Uuid) {
    let before = index_rows(h, user).await;
    let (stamp, head) = stamp_and_head(h, user).await;
    assert_eq!(stamp.as_deref(), Some(head.as_str()), "stamped at the head");
    brolly_server::media::rebuild_index(&h.db.pool, &h.stores, user)
        .await
        .unwrap();
    assert_eq!(index_rows(h, user).await, before, "writes kept it exact");
}

/// `path` in alice's pod as a PNG anyone may read; its IRI.
async fn public_png(h: &Harness, cookie: &str, path: &str, bytes: Vec<u8>) -> String {
    let put = pod(h, "PUT", path, Some(cookie), Some(("image/png", bytes))).await;
    assert!(put.status.is_success(), "{}: {}", put.status, put.text());
    let iri = format!("https://alice.{BASE}{path}");
    let acl = format!(
        "@prefix acl: <http://www.w3.org/ns/auth/acl#> .
<#owner> a acl:Authorization ; acl:agent <https://alice.{BASE}/profile#me> ;
    acl:accessTo <{iri}> ; acl:mode acl:Read, acl:Write, acl:Control .
<#public> a acl:Authorization ; acl:agentClass <http://xmlns.com/foaf/0.1/Agent> ;
    acl:accessTo <{iri}> ; acl:mode acl:Read ."
    );
    let put = pod(
        h,
        "PUT",
        &format!("{path}.acl"),
        Some(cookie),
        Some(("text/turtle", acl.into_bytes())),
    )
    .await;
    assert!(put.status.is_success(), "{}: {}", put.status, put.text());
    iri
}

/// Point the WebID's `predicate` at `target`, replacing what was there.
fn set_profile_iri(h: &Harness, user: uuid::Uuid, predicate: &str, target: Option<&str>) {
    use oxigraph::model::{
        GraphName, GraphNameRef, NamedNode, NamedNodeRef, NamedOrBlankNodeRef, Quad,
    };
    let webid = brolly_identity::webid::webid("alice", BASE);
    let document = brolly_identity::webid::profile_document("alice", BASE);
    h.stores
        .pod(user)
        .unwrap()
        .write(|w| {
            let old: Vec<Quad> = w
                .quads_for_pattern(
                    Some(NamedOrBlankNodeRef::NamedNode(NamedNodeRef::new_unchecked(
                        &webid,
                    ))),
                    Some(NamedNodeRef::new_unchecked(predicate)),
                    None,
                    Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
                        &document,
                    ))),
                )
                .collect::<Result<_, _>>()
                .unwrap();
            w.remove_quads(&old)?;
            if let Some(target) = target {
                w.insert(&[Quad::new(
                    NamedNode::new_unchecked(&webid),
                    NamedNode::new_unchecked(predicate),
                    NamedNode::new_unchecked(target),
                    GraphName::NamedNode(NamedNode::new_unchecked(&document)),
                )])?;
            }
            Ok(())
        })
        .unwrap();
}

async fn user_of(h: &Harness, user: uuid::Uuid) -> db::User {
    db::find_by_id(&h.db.pool, user).await.unwrap().unwrap()
}

#[tokio::test]
async fn the_index_equals_a_rebuild_after_each_write_kind() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (a, _) = uploaded(&h, user, &cookie, png_of(1)).await;
    let (b, _) = uploaded(&h, user, &cookie, png_of(2)).await;

    // A create with an image.
    post(&h, &cookie, "3kaaaaaaaaaaa", std::slice::from_ref(&a)).await;
    index_matches_a_rebuild(&h, user).await;

    // An update that drops it.
    let put = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({
            "repo": format!("alice.{BASE}"),
            "collection": "app.bsky.feed.post",
            "rkey": "3kaaaaaaaaaaa",
            "record": {"$type": "app.bsky.feed.post", "text": "no picture", "createdAt": "2026-12-16T00:00:00.000Z"},
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    index_matches_a_rebuild(&h, user).await;

    // A delete.
    post(&h, &cookie, "3kbbbbbbbbbbb", std::slice::from_ref(&b)).await;
    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"repo": format!("alice.{BASE}"), "collection": "app.bsky.feed.post", "rkey": "3kbbbbbbbbbbb"}),
        Some(&cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    index_matches_a_rebuild(&h, user).await;

    // applyWrites mixing all three.
    post(&h, &cookie, "3kccccccccccc", std::slice::from_ref(&a)).await;
    let applied = post_json(
        &h,
        "/xrpc/com.atproto.repo.applyWrites",
        json!({
            "repo": format!("alice.{BASE}"),
            "writes": [
                {"$type": "com.atproto.repo.applyWrites#create", "collection": "app.bsky.feed.post", "rkey": "3kddddddddddd", "value": post_with(std::slice::from_ref(&b))},
                {"$type": "com.atproto.repo.applyWrites#update", "collection": "app.bsky.feed.post", "rkey": "3kccccccccccc", "value": post_with(std::slice::from_ref(&b))},
                {"$type": "com.atproto.repo.applyWrites#delete", "collection": "app.bsky.feed.post", "rkey": "3kaaaaaaaaaaa"},
            ],
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(applied.status, StatusCode::OK, "{}", applied.text());
    index_matches_a_rebuild(&h, user).await;

    // One profile's projected write, with a public PNG depiction.
    let avatar = public_png(&h, &cookie, "/~/me.png", png_of(3)).await;
    set_profile_iri(
        &h,
        user,
        brolly_domain::vocab::FOAF_DEPICTION,
        Some(&avatar),
    );
    brolly_server::profile_sync::publish(&h.state, &user_of(&h, user).await)
        .await
        .unwrap();
    index_matches_a_rebuild(&h, user).await;
}

#[tokio::test]
async fn a_dereferenced_upload_is_queued_due_now() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, _) = uploaded(&h, user, &cookie, png()).await;
    post(&h, &cookie, "3kaaaaaaaaaaa", std::slice::from_ref(&blob)).await;
    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"repo": format!("alice.{BASE}"), "collection": "app.bsky.feed.post", "rkey": "3kaaaaaaaaaaa"}),
        Some(&cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    let (due_at, legacy) = queued(&h, user, &digest_of(&png())).await;
    assert!(due_at <= time::OffsetDateTime::now_utc(), "{due_at}");
    assert!(!legacy);
}

#[tokio::test]
async fn a_dirty_row_cleared_over_a_stale_stamp_leaves_it_untrusted() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    // The state an earlier lost step 8 leaves: the stamp behind the head.
    sqlx::query("UPDATE atproto_record_blob_heads SET rev = '2222222222222' WHERE user_id = $1")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let (blob, _) = uploaded(&h, user, &cookie, png()).await;
    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    let (stamp, _) = stamp_and_head(&h, user).await;
    assert_eq!(
        stamp.as_deref(),
        Some("2222222222222"),
        "apply_in was Behind"
    );
    assert!(
        !brolly_server::media::index_exact(&h.db.pool, &h.stores, user)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn an_old_path_index_that_cannot_advance_leaves_the_stamp_behind_and_the_write_200() {
    let h = harness_with(false, true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    sqlx::query("DELETE FROM atproto_record_blob_heads WHERE user_id = $1")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let (blob, _) = uploaded(&h, user, &cookie, png()).await;
    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    assert_eq!(stamp_and_head(&h, user).await.0, None);
    assert!(
        !brolly_server::media::index_exact(&h.db.pool, &h.stores, user)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn admin_blob_index_rebuilds_a_member() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, _) = uploaded(&h, user, &cookie, png()).await;
    post(&h, &cookie, "3kaaaaaaaaaaa", std::slice::from_ref(&blob)).await;
    sqlx::query("DELETE FROM atproto_record_blobs WHERE user_id = $1")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM atproto_record_blob_heads WHERE user_id = $1")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let rebuilt = brolly_server::media::rebuild_index(&h.db.pool, &h.stores, user)
        .await
        .unwrap();
    assert_eq!(
        rebuilt,
        brolly_server::media::Rebuilt::Rebuilt {
            rows: 1,
            dereferenced: 0
        }
    );
    assert_eq!(
        index_rows(&h, user).await,
        vec![(
            "app.bsky.feed.post/3kaaaaaaaaaaa".to_string(),
            cid_in(&blob)
        )]
    );
    let (stamp, head) = stamp_and_head(&h, user).await;
    assert_eq!(stamp, Some(head));
}

// --- the profile, Brolly → Bluesky (Task 5.1, P8) ------------------------------

fn alice_webid() -> String {
    brolly_identity::webid::webid("alice", BASE)
}

/// A Solid `PATCH` of alice's profile document inserting `<webid> predicate <target>`.
async fn patch_profile(h: &Harness, cookie: &str, predicate: &str, object: &str) -> Reply {
    let patch = format!(
        "@prefix solid: <http://www.w3.org/ns/solid/terms#> .
_:p a solid:InsertDeletePatch ;
  solid:inserts {{ <{}> <{predicate}> {object} . }} .",
        alice_webid()
    );
    pod(
        h,
        "PATCH",
        "/profile",
        Some(cookie),
        Some(("text/n3", patch.into_bytes())),
    )
    .await
}

/// alice's `profile/self`, or `None`.
async fn profile_record(h: &Harness) -> Option<serde_json::Value> {
    let r = get(
        h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.actor.profile&rkey=self"
        ),
    )
    .await;
    (r.status == StatusCode::OK).then(|| r.json()["value"].clone())
}

/// Poll alice's `profile/self` for up to two seconds until `done` holds.
async fn profile_record_until(
    h: &Harness,
    done: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    for _ in 0..40 {
        if let Some(record) = profile_record(h).await
            && done(&record)
        {
            return record;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!(
        "profile/self never got there: {:?}",
        profile_record(h).await
    );
}

#[tokio::test]
async fn the_two_target_readers_agree() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let webid = alice_webid();
    let document = brolly_identity::webid::profile_document("alice", BASE);
    {
        use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
        let quad = |p: &str, o: oxigraph::model::Term| {
            Quad::new(
                NamedNode::new_unchecked(&webid),
                NamedNode::new_unchecked(p),
                o,
                GraphName::NamedNode(NamedNode::new_unchecked(&document)),
            )
        };
        let iri = |s: &str| oxigraph::model::Term::NamedNode(NamedNode::new_unchecked(s));
        h.stores
            .pod(user)
            .unwrap()
            .write(|w| {
                w.insert(&[
                    quad(
                        brolly_domain::vocab::FOAF_DEPICTION,
                        oxigraph::model::Term::Literal(Literal::new_simple_literal("a decoy")),
                    ),
                    quad(
                        brolly_domain::vocab::FOAF_DEPICTION,
                        iri("https://alice.brolly.test/~/a.png"),
                    ),
                    quad(
                        brolly_domain::vocab::FOAF_DEPICTION,
                        iri("https://alice.brolly.test/~/b.png"),
                    ),
                    quad(
                        brolly_domain::vocab::AS2_IMAGE,
                        iri("https://alice.brolly.test/~/c.png"),
                    ),
                    quad(
                        brolly_domain::vocab::AS2_IMAGE,
                        iri("https://alice.brolly.test/~/d.png"),
                    ),
                ])
            })
            .unwrap();
    }
    let (targets, media) = h
        .stores
        .pod(user)
        .unwrap()
        .read(|r| {
            Ok((
                brolly_atproto::profile::media_targets(r, &webid, &document)?,
                brolly_solid::profile::media(r, &webid, &document),
            ))
        })
        .unwrap();
    assert_eq!(targets.avatar, media.depiction);
    assert_eq!(targets.banner, media.image);
    assert!(targets.avatar.is_some() && targets.banner.is_some());
}

#[tokio::test]
async fn a_solid_patch_setting_a_public_png_depiction_publishes_an_avatar() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let avatar = public_png(&h, &cookie, "/~/me.png", bytes.clone()).await;
    let r = patch_profile(
        &h,
        &cookie,
        brolly_domain::vocab::FOAF_DEPICTION,
        &format!("<{avatar}>"),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    let record = profile_record_until(&h, |r| r.get("avatar").is_some()).await;
    assert_eq!(
        record["avatar"],
        json!({
            "$type": "blob",
            "ref": {"$link": brolly_atproto::blob::cid_of(&digest_of(&bytes)).unwrap()},
            "mimeType": "image/png",
            "size": bytes.len(),
        })
    );
}

#[tokio::test]
async fn a_private_depiction_publishes_no_avatar_and_logs_why() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let put = pod(
        &h,
        "PUT",
        "/~/private.png",
        Some(&cookie),
        Some(("image/png", png())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    let target = format!("https://alice.{BASE}/~/private.png");
    // A bio change too, so there is a publish to look at.
    let r = patch_profile(
        &h,
        &cookie,
        brolly_domain::vocab::FOAF_DEPICTION,
        &format!("<{target}>"),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    let r = patch_profile(&h, &cookie, brolly_domain::vocab::VCARD_NOTE, "\"A bio\"").await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    let record = profile_record_until(&h, |r| r["description"] == "A bio").await;
    assert!(record.get("avatar").is_none(), "{record}");
}

#[tokio::test]
async fn with_media_off_avatar_and_banner_are_untouched_by_a_publish() {
    // Pinned media off: the behaviour under test is media off (stage 4d).
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let blob = json!({
        "$type": "blob",
        "ref": {"$link": brolly_atproto::blob::cid_of(&"ab".repeat(32)).unwrap()},
        "mimeType": "image/png",
        "size": 10,
    });
    let put = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({
            "repo": format!("alice.{BASE}"),
            "collection": "app.bsky.actor.profile",
            "rkey": "self",
            "record": {"$type": "app.bsky.actor.profile", "displayName": "Old", "avatar": blob, "banner": blob},
        }),
        Some(&cookie),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    let r = patch_profile(&h, &cookie, brolly_domain::vocab::VCARD_NOTE, "\"A bio\"").await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    let record = profile_record_until(&h, |r| r["description"] == "A bio").await;
    assert_eq!(record["avatar"], blob);
    assert_eq!(record["banner"], blob);
}

// --- the profile, Bluesky → WebID (Task 5.2, P8) -------------------------------

/// A Mastodon token for `user`.
async fn mastodon_token(h: &Harness, user: uuid::Uuid) -> String {
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Phanpy",
        &["https://app.example/cb".into()],
        "read write follow",
        None,
    )
    .await
    .unwrap();
    brolly_mastodon::oauth::issue_token(&h.db.pool, &app.app.client_id, user, "read write")
        .await
        .unwrap()
}

/// A Mastodon API request with `token`.
async fn mastodon(h: &Harness, method: &str, uri: &str, token: &str) -> Reply {
    send(
        h,
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// alice's actor document.
async fn actor(h: &Harness) -> serde_json::Value {
    let r = send(
        h,
        Request::builder()
            .uri("/actor")
            .header(header::HOST, format!("alice.{BASE}"))
            .header(header::ACCEPT, "application/activity+json")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r.json()
}

/// The WebID's IRI objects for `predicate`.
fn profile_iris(h: &Harness, user: uuid::Uuid, predicate: &str) -> Vec<String> {
    let webid = alice_webid();
    let document = brolly_identity::webid::profile_document("alice", BASE);
    h.stores
        .pod(user)
        .unwrap()
        .read(|r| {
            Ok(r.quads_for_pattern(
                Some(oxigraph::model::NamedOrBlankNodeRef::NamedNode(
                    oxigraph::model::NamedNodeRef::new_unchecked(&webid),
                )),
                Some(oxigraph::model::NamedNodeRef::new_unchecked(predicate)),
                None,
                Some(oxigraph::model::GraphNameRef::NamedNode(
                    oxigraph::model::NamedNodeRef::new_unchecked(&document),
                )),
            )
            .filter_map(Result::ok)
            .filter_map(|q| match q.object {
                oxigraph::model::Term::NamedNode(n) => Some(n.into_string()),
                _ => None,
            })
            .collect())
        })
        .unwrap()
}

/// `putRecord` of alice's `profile/self`; the reply, unasserted.
async fn put_profile_record(h: &Harness, cookie: &str, record: serde_json::Value) -> Reply {
    post_json(
        h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({
            "repo": format!("alice.{BASE}"),
            "collection": "app.bsky.actor.profile",
            "rkey": "self",
            "record": record,
        }),
        Some(cookie),
    )
    .await
}

#[tokio::test]
async fn a_bluesky_avatar_and_banner_land_on_the_webid_public_and_shown() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (avatar, avatar_iri) = uploaded(&h, user, &cookie, png_of(1)).await;
    let (banner, banner_iri) = uploaded(&h, user, &cookie, png_of(2)).await;
    let put = put_profile_record(
        &h,
        &cookie,
        json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "avatar": avatar, "banner": banner}),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());

    assert_eq!(
        profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION),
        std::slice::from_ref(&avatar_iri)
    );
    assert_eq!(
        profile_iris(&h, user, brolly_domain::vocab::AS2_IMAGE),
        std::slice::from_ref(&banner_iri)
    );
    assert!(anonymous_reads(&h, &path_in_pod(&avatar_iri)).await);
    assert!(anonymous_reads(&h, &path_in_pod(&banner_iri)).await);

    let token = mastodon_token(&h, user).await;
    let account = mastodon(&h, "GET", "/api/v1/accounts/verify_credentials", &token).await;
    assert_eq!(account.status, StatusCode::OK, "{}", account.text());
    assert_eq!(account.json()["avatar"], json!(avatar_iri));
    assert_eq!(actor(&h).await["icon"]["url"], json!(avatar_iri));
}

#[tokio::test]
async fn an_avatar_only_rewrite_carrying_the_old_ref_keeps_a_newer_brolly_avatar() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (a, _) = uploaded(&h, user, &cookie, png_of(1)).await;
    let put = put_profile_record(
        &h,
        &cookie,
        json!({"$type": "app.bsky.actor.profile", "avatar": a}),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    // Brolly sets B, a public PNG, and the projection hasn't landed: set
    // straight on the WebID, so no publish races the rewrite below.
    let b = public_png(&h, &cookie, "/~/b.png", png_of(2)).await;
    set_profile_iri(&h, user, brolly_domain::vocab::FOAF_DEPICTION, Some(&b));
    // A Bluesky app writes back the record it read, with A's ref (2a).
    let put = put_profile_record(
        &h,
        &cookie,
        json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "avatar": a}),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(
        profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION),
        [b]
    );
}

#[tokio::test]
async fn a_name_only_bluesky_edit_keeps_an_ineligible_solid_avatar() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let put = pod(
        &h,
        "PUT",
        "/~/private.png",
        Some(&cookie),
        Some(("image/png", png())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    let target = format!("https://alice.{BASE}/~/private.png");
    let r = patch_profile(
        &h,
        &cookie,
        brolly_domain::vocab::FOAF_DEPICTION,
        &format!("<{target}>"),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    let put = put_profile_record(
        &h,
        &cookie,
        json!({"$type": "app.bsky.actor.profile", "displayName": "Renamed"}),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(
        profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION),
        [target]
    );
}

#[tokio::test]
async fn clearing_the_avatar_in_bluesky_removes_the_triple() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (a, _) = uploaded(&h, user, &cookie, png_of(1)).await;
    let put = put_profile_record(
        &h,
        &cookie,
        json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "avatar": a}),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert_eq!(
        profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION).len(),
        1
    );
    let put = put_profile_record(
        &h,
        &cookie,
        json!({"$type": "app.bsky.actor.profile", "displayName": "Alice"}),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert!(profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION).is_empty());
}

#[tokio::test]
async fn with_media_off_a_bluesky_avatar_never_reaches_the_webid() {
    // Pinned media off: the behaviour under test is media off (stage 4d).
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let avatar = json!({
        "$type": "blob",
        "ref": {"$link": brolly_atproto::blob::cid_of(&"ab".repeat(32)).unwrap()},
        "mimeType": "image/png",
        "size": 10,
    });
    let put = put_profile_record(
        &h,
        &cookie,
        json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "avatar": avatar}),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    assert!(profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION).is_empty());
}

// --- a Solid write to a current target (Task 5.3, P8) --------------------------

#[tokio::test]
async fn replacing_the_bytes_of_the_depiction_republishes_with_the_new_cid() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let first = png_of(1);
    let avatar = public_png(&h, &cookie, "/~/me.png", first.clone()).await;
    let r = patch_profile(
        &h,
        &cookie,
        brolly_domain::vocab::FOAF_DEPICTION,
        &format!("<{avatar}>"),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    let cid_of = |bytes: &[u8]| brolly_atproto::blob::cid_of(&digest_of(bytes)).unwrap();
    let first_cid = cid_of(&first);
    profile_record_until(&h, |r| r["avatar"]["ref"]["$link"] == json!(first_cid)).await;

    let second = png_of(2);
    let put = pod(
        &h,
        "PUT",
        "/~/me.png",
        Some(&cookie),
        Some(("image/png", second.clone())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    let second_cid = cid_of(&second);
    profile_record_until(&h, |r| r["avatar"]["ref"]["$link"] == json!(second_cid)).await;
}

#[tokio::test]
async fn making_the_depictions_acl_public_publishes_an_avatar() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let put = pod(
        &h,
        "PUT",
        "/~/me.png",
        Some(&cookie),
        Some(("image/png", bytes.clone())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    let target = format!("https://alice.{BASE}/~/me.png");
    let r = patch_profile(
        &h,
        &cookie,
        brolly_domain::vocab::FOAF_DEPICTION,
        &format!("<{target}>"),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    // Private so far: nothing to project.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        profile_record(&h)
            .await
            .and_then(|r| r.get("avatar").cloned())
            .is_none()
    );

    // The same ACL `public_png` writes, on its own.
    let acl = format!(
        "@prefix acl: <http://www.w3.org/ns/auth/acl#> .
<#owner> a acl:Authorization ; acl:agent <https://alice.{BASE}/profile#me> ;
    acl:accessTo <{target}> ; acl:mode acl:Read, acl:Write, acl:Control .
<#public> a acl:Authorization ; acl:agentClass <http://xmlns.com/foaf/0.1/Agent> ;
    acl:accessTo <{target}> ; acl:mode acl:Read ."
    );
    let put = pod(
        &h,
        "PUT",
        "/~/me.png.acl",
        Some(&cookie),
        Some(("text/turtle", acl.into_bytes())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    let cid = brolly_atproto::blob::cid_of(&digest_of(&bytes)).unwrap();
    profile_record_until(&h, |r| r["avatar"]["ref"]["$link"] == json!(cid)).await;
}

#[tokio::test]
async fn a_write_to_another_file_publishes_nothing() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (_, cookie) = a_member(&h, "alice").await;
    let avatar = public_png(&h, &cookie, "/~/me.png", png_of(1)).await;
    let r = patch_profile(
        &h,
        &cookie,
        brolly_domain::vocab::FOAF_DEPICTION,
        &format!("<{avatar}>"),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    profile_record_until(&h, |r| r.get("avatar").is_some()).await;
    // Let the detached publish settle, then count.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let before = commits(&h.db.pool).await.len();
    let put = pod(
        &h,
        "PUT",
        "/~/other.png",
        Some(&cookie),
        Some(("image/png", png_of(2))),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(commits(&h.db.pool).await.len(), before);
}

// --- Mastodon and ActivityPub (Task 5.4, P8) -----------------------------------

const BOUNDARY: &str = "----brollymedia";

/// One multipart part: a text field, or a file with its type.
enum Part<'a> {
    Text(&'a str, &'a str),
    File(&'a str, &'a str, Vec<u8>),
}

fn multipart(parts: &[Part<'_>]) -> Vec<u8> {
    let mut body = Vec::new();
    for part in parts {
        match part {
            Part::Text(name, value) => body.extend_from_slice(
                format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes(),
            ),
            Part::File(name, content_type, bytes) => {
                body.extend_from_slice(
                    format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"f\"\r\nContent-Type: {content_type}\r\n\r\n").as_bytes(),
                );
                body.extend_from_slice(bytes);
                body.extend_from_slice(b"\r\n");
            }
        }
    }
    body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
    body
}

/// A Mastodon API request with a body.
async fn mastodon_with(
    h: &Harness,
    method: &str,
    uri: &str,
    token: Option<&str>,
    host: &str,
    content_type: &str,
    body: Vec<u8>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host)
        .header(header::CONTENT_TYPE, content_type);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    send(h, request.body(Body::from(body)).unwrap()).await
}

/// A multipart `update_credentials`.
async fn update_credentials(h: &Harness, token: &str, parts: &[Part<'_>]) -> Reply {
    mastodon_with(
        h,
        "PATCH",
        "/api/v1/accounts/update_credentials",
        Some(token),
        BASE,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        multipart(parts),
    )
    .await
}

/// A Mastodon media upload; its id and IRI.
async fn mastodon_upload(
    h: &Harness,
    token: &str,
    bytes: Vec<u8>,
    alt: Option<&str>,
) -> (String, String) {
    let mut parts = vec![Part::File("file", "image/png", bytes)];
    if let Some(alt) = alt {
        parts.push(Part::Text("description", alt));
    }
    let r = mastodon_with(
        h,
        "POST",
        "/api/v1/media",
        Some(token),
        BASE,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        multipart(&parts),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let json = r.json();
    (
        json["id"].as_str().unwrap().to_string(),
        json["url"].as_str().unwrap().to_string(),
    )
}

/// Whether `iri` has a `.meta` at all.
fn has_meta(h: &Harness, user: uuid::Uuid, iri: &str) -> bool {
    h.stores
        .pod(user)
        .unwrap()
        .read(|r| r.meta(&format!("{iri}.meta")))
        .unwrap()
        .is_some()
}

fn alt_of(h: &Harness, user: uuid::Uuid, iri: &str) -> Option<String> {
    h.stores
        .pod(user)
        .unwrap()
        .read(|r| Ok(brolly_store::media::alt(r, iri)))
        .unwrap()
}

#[tokio::test]
async fn a_mastodon_upload_is_marked_and_queued_with_media_on() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let bytes = png();
    let (_, iri) = mastodon_upload(&h, &token, bytes.clone(), None).await;
    let mark = mark_of(&h, user, &iri).expect("marked");
    assert_eq!(mark.via, brolly_store::media::Via::Mastodon);
    let (due_at, legacy) = queued(&h, user, &digest_of(&bytes)).await;
    assert!(due_at > time::OffsetDateTime::now_utc() + time::Duration::hours(23));
    assert!(!legacy);
}

#[tokio::test]
async fn a_mastodon_upload_has_no_meta_without_alt_with_media_off() {
    // Pinned media off: the behaviour under test is media off (stage 4d).
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let (_, iri) = mastodon_upload(&h, &token, png(), None).await;
    assert!(!has_meta(&h, user, &iri));
    let (_, with_alt) = mastodon_upload(&h, &token, png_of(1), Some("a cat")).await;
    assert_eq!(alt_of(&h, user, &with_alt).as_deref(), Some("a cat"));
    assert!(mark_of(&h, user, &with_alt).is_none());
}

#[tokio::test]
async fn changing_alt_text_keeps_the_mark() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let (id, iri) = mastodon_upload(&h, &token, png(), Some("first")).await;
    let r = mastodon_with(
        &h,
        "PUT",
        &format!("/api/v1/media/{id}"),
        Some(&token),
        BASE,
        "application/x-www-form-urlencoded",
        b"description=second".to_vec(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(alt_of(&h, user, &iri).as_deref(), Some("second"));
    assert_eq!(
        mark_of(&h, user, &iri).map(|m| m.via),
        Some(brolly_store::media::Via::Mastodon)
    );
}

#[tokio::test]
async fn multipart_update_credentials_sets_avatar_and_header_with_text_fields() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let r = update_credentials(
        &h,
        &token,
        &[
            Part::Text("display_name", "Alice Avatar"),
            Part::File("avatar", "image/png", png_of(1)),
            Part::File("header", "image/png", png_of(2)),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let account = r.json();
    assert_eq!(account["display_name"], "Alice Avatar");
    let avatar = account["avatar"].as_str().unwrap().to_string();
    let header = account["header"].as_str().unwrap().to_string();
    assert_eq!(account["header_static"], json!(header));
    assert_ne!(avatar, header);
    assert!(anonymous_reads(&h, &path_in_pod(&avatar)).await);
    assert!(anonymous_reads(&h, &path_in_pod(&header)).await);
    assert_eq!(
        profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION),
        std::slice::from_ref(&avatar)
    );
    assert_eq!(
        profile_iris(&h, user, brolly_domain::vocab::AS2_IMAGE),
        std::slice::from_ref(&header)
    );
    assert_eq!(actor(&h).await["image"]["url"], json!(header));
}

#[tokio::test]
async fn multipart_avatar_only_updates_only_the_avatar() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let r = update_credentials(
        &h,
        &token,
        &[
            Part::Text("display_name", "Alice"),
            Part::File("header", "image/png", png_of(2)),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let header = r.json()["header"].clone();
    let r = update_credentials(&h, &token, &[Part::File("avatar", "image/png", png_of(1))]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let account = r.json();
    assert!(account["avatar"].is_string());
    assert_eq!(account["header"], header);
    assert_eq!(account["display_name"], "Alice");
}

#[tokio::test]
async fn a_non_image_avatar_is_422_with_the_mastodon_message() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let r = update_credentials(
        &h,
        &token,
        &[Part::File(
            "avatar",
            "application/pdf",
            b"%PDF-1.4".to_vec(),
        )],
    )
    .await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text());
    assert_eq!(
        r.json()["error"],
        "Validation failed: Avatar content type is invalid"
    );
}

#[tokio::test]
async fn an_avatar_over_the_upload_limit_is_413() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let mut bytes = png();
    bytes.resize(brolly_domain::media::MAX_UPLOAD_BYTES + 1, 7);
    let r = update_credentials(&h, &token, &[Part::File("avatar", "image/png", bytes)]).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "{}", r.text());
}

#[tokio::test]
async fn a_mastodon_avatar_reaches_bluesky_when_eligible() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let mut bytes = png();
    bytes.resize(10 * 1024, 7);
    let r = update_credentials(
        &h,
        &token,
        &[Part::File("avatar", "image/png", bytes.clone())],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let cid = brolly_atproto::blob::cid_of(&digest_of(&bytes)).unwrap();
    profile_record_until(&h, |r| r["avatar"]["ref"]["$link"] == json!(cid)).await;
}

#[tokio::test]
async fn the_previous_marked_avatar_is_queued_due_now() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let first = png_of(1);
    let r = update_credentials(
        &h,
        &token,
        &[Part::File("avatar", "image/png", first.clone())],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let r = update_credentials(&h, &token, &[Part::File("avatar", "image/png", png_of(2))]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let (due_at, _) = queued(&h, user, &digest_of(&first)).await;
    assert!(due_at <= time::OffsetDateTime::now_utc());
}

#[tokio::test]
async fn delete_profile_avatar_clears_it_and_answers_the_account() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let r = update_credentials(&h, &token, &[Part::File("avatar", "image/png", png())]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let r = mastodon(&h, "DELETE", "/api/v1/profile/avatar", &token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(r.json()["avatar"].is_null());
    assert!(profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION).is_empty());
}

#[tokio::test]
async fn delete_profile_header_clears_it() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let r = update_credentials(&h, &token, &[Part::File("header", "image/png", png())]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let r = mastodon(&h, "DELETE", "/api/v1/profile/header", &token).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert!(r.json()["header"].is_null());
    assert!(profile_iris(&h, user, brolly_domain::vocab::AS2_IMAGE).is_empty());
}

#[tokio::test]
async fn delete_profile_avatar_is_404_with_media_off() {
    for media in [false, true] {
        let h = harness_with(brolly_test_support::one_write_path(), true, media).await;
        let (user, _) = a_member(&h, "alice").await;
        let token = mastodon_token(&h, user).await;
        let not_found = json!({"error": "Record not found"});
        if !media {
            for token in [Some(token.as_str()), None] {
                for path in ["/api/v1/profile/avatar", "/api/v1/profile/header"] {
                    let r =
                        mastodon_with(&h, "DELETE", path, token, BASE, "text/plain", vec![]).await;
                    assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}: {}", r.text());
                    assert_eq!(r.json(), not_found);
                }
            }
        }
        // Never 405, media on or off.
        for method in ["GET", "POST", "PUT", "PATCH"] {
            let r = mastodon_with(
                &h,
                method,
                "/api/v1/profile/avatar",
                Some(&token),
                BASE,
                "text/plain",
                vec![],
            )
            .await;
            assert_eq!(r.status, StatusCode::NOT_FOUND, "{method} (media {media})");
            assert_eq!(r.json(), not_found);
        }
    }
}

#[tokio::test]
async fn json_and_form_bodies_answer_as_before_with_media_on_and_off() {
    for media in [false, true] {
        let h = harness_with(brolly_test_support::one_write_path(), true, media).await;
        let (user, _) = a_member(&h, "alice").await;
        let token = mastodon_token(&h, user).await;
        let uri = "/api/v1/accounts/update_credentials";
        let r = mastodon_with(
            &h,
            "PATCH",
            uri,
            Some(&token),
            BASE,
            "application/json",
            br#"{"display_name":"Json"}"#.to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
        assert_eq!(r.json()["display_name"], "Json");
        let r = mastodon_with(
            &h,
            "PATCH",
            uri,
            Some(&token),
            BASE,
            "application/x-www-form-urlencoded",
            b"display_name=Form".to_vec(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.text());
        assert_eq!(r.json()["display_name"], "Form");

        let over = vec![b' '; 2 * 1024 * 1024 + 1];
        let r = mastodon_with(
            &h,
            "PATCH",
            uri,
            Some(&token),
            BASE,
            "application/json",
            over.clone(),
        )
        .await;
        assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            r.text(),
            "Failed to buffer the request body: length limit exceeded"
        );
        // Before the host and the credential, as the extractor answered.
        let r = mastodon_with(
            &h,
            "PATCH",
            uri,
            None,
            &format!("alice.{BASE}"),
            "application/json",
            over,
        )
        .await;
        assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(
            r.text(),
            "Failed to buffer the request body: length limit exceeded"
        );

        let exact = vec![b' '; 2 * 1024 * 1024];
        let r = mastodon_with(
            &h,
            "PATCH",
            uri,
            Some(&token),
            BASE,
            "application/json",
            exact,
        )
        .await;
        assert_ne!(r.status, StatusCode::PAYLOAD_TOO_LARGE, "media {media}");
    }
}

#[tokio::test]
async fn with_media_off_a_multipart_body_changes_nothing_and_answers_200() {
    // Pinned media off: SPEC CONFLICT 7 (stage 4d).
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let before = mastodon(&h, "GET", "/api/v1/accounts/verify_credentials", &token)
        .await
        .json();
    let r = update_credentials(
        &h,
        &token,
        &[
            Part::Text("display_name", "Changed"),
            Part::File("avatar", "image/png", png()),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["display_name"], before["display_name"]);
    assert_eq!(r.json()["avatar"], before["avatar"]);
    assert!(profile_iris(&h, user, brolly_domain::vocab::FOAF_DEPICTION).is_empty());
}

#[tokio::test]
async fn with_media_off_as_image_never_shows_as_header_or_actor_image() {
    // Pinned media off: the behaviour under test is media off (stage 4d).
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let r = patch_profile(
        &h,
        &cookie,
        brolly_domain::vocab::AS2_IMAGE,
        &format!("<https://alice.{BASE}/~/header.png>"),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    let token = mastodon_token(&h, user).await;
    let account = mastodon(&h, "GET", "/api/v1/accounts/verify_credentials", &token)
        .await
        .json();
    assert!(account["header"].is_null(), "{account}");
    assert!(actor(&h).await.get("image").is_none());
}

/// A compose naming `media_id`.
async fn compose(h: &Harness, token: &str, media_id: &str) -> Reply {
    mastodon_with(
        h,
        "POST",
        "/api/v1/statuses",
        Some(token),
        BASE,
        "application/x-www-form-urlencoded",
        format!("status=hello&media_ids[]={media_id}").into_bytes(),
    )
    .await
}

#[tokio::test]
async fn the_compose_race_cleanup_first_is_422_with_nothing_stored() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let (id, iri) = mastodon_upload(&h, &token, png(), None).await;
    let pod_of = h.stores.pod(user).unwrap();
    brolly_server::record_write::seam::before_compose_write(user, 1, move || {
        let (pod_of, iri) = (pod_of.clone(), iri.clone());
        async move {
            // What the cleanup does.
            pod_of.write(|w| w.remove(&iri).map(|_| ())).unwrap();
        }
    });
    let r = compose(&h, &token, &id).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text());
    assert_eq!(
        r.json()["error"],
        "Validation failed: Media attachment not found"
    );
    let notes = h
        .stores
        .pod(user)
        .unwrap()
        .read(|r| {
            Ok(r.members(&format!("https://alice.{BASE}/~/notes/"))
                .unwrap_or_default())
        })
        .unwrap();
    assert!(notes.is_empty(), "{notes:?}");
}

// --- the cleanup (Task 6.1, P9) --------------------------------------------------

fn now() -> time::OffsetDateTime {
    time::OffsetDateTime::now_utc()
}

async fn cleanup(h: &Harness, at: time::OffsetDateTime) -> brolly_server::media::Cleaned {
    brolly_server::media::cleanup_step(&h.state, at).await
}

fn exists(h: &Harness, user: uuid::Uuid, iri: &str) -> bool {
    h.stores
        .pod(user)
        .unwrap()
        .read(|r| r.meta(iri))
        .unwrap()
        .is_some()
}

/// Make `digest`'s row due now (the queue keeps the earlier time).
async fn due_now(h: &Harness, user: uuid::Uuid, digest: &str) {
    brolly_server::media::queue(&h.db.pool, user, &[digest.to_string()], now(), false)
        .await
        .unwrap();
}

async fn rows(h: &Harness, user: uuid::Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM media_cleanup WHERE user_id = $1")
        .bind(user)
        .fetch_one(&h.db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_orphaned_upload_over_a_day_old_is_deleted_with_its_acl_meta_and_bytes() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let (_, iri) = uploaded(&h, user, &cookie, bytes.clone()).await;
    let acl = format!(
        "@prefix acl: <http://www.w3.org/ns/auth/acl#> .
<#owner> a acl:Authorization ; acl:agent <https://alice.{BASE}/profile#me> ;
    acl:accessTo <{iri}> ; acl:mode acl:Read, acl:Write, acl:Control ."
    );
    let put = pod(
        &h,
        "PUT",
        &format!("{}.acl", path_in_pod(&iri)),
        Some(&cookie),
        Some(("text/turtle", acl.into_bytes())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());

    let report = cleanup(&h, now() + time::Duration::hours(25)).await;
    assert_eq!(report.deleted, 1, "{report:?}");
    assert!(!exists(&h, user, &iri));
    assert!(!exists(&h, user, &format!("{iri}.acl")));
    assert!(!exists(&h, user, &format!("{iri}.meta")));
    assert!(!h.stores.blobs(user).unwrap().contains(&digest_of(&bytes)));
    assert_eq!(rows(&h, user).await, 0);
}

#[tokio::test]
async fn an_upload_under_a_day_old_is_kept_and_requeued_at_its_uploaded_at_plus_a_day() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let (_, iri) = uploaded(&h, user, &cookie, bytes.clone()).await;
    let digest = digest_of(&bytes);
    due_now(&h, user, &digest).await;
    let report = cleanup(&h, now() + time::Duration::hours(1)).await;
    assert_eq!(report.deleted, 0, "{report:?}");
    assert!(exists(&h, user, &iri));
    let uploaded_at = mark_of(&h, user, &iri).unwrap().uploaded_at.unwrap();
    let (due_at, _) = queued(&h, user, &digest).await;
    assert!(
        (due_at - (uploaded_at + time::Duration::hours(24))).abs()
            < time::Duration::milliseconds(2),
        "{due_at} vs {uploaded_at}"
    );
}

#[tokio::test]
async fn a_never_attached_mastodon_upload_is_deleted() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let (_, iri) = mastodon_upload(&h, &token, png(), None).await;
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(!exists(&h, user, &iri));
}

#[tokio::test]
async fn an_attached_mastodon_upload_is_kept_by_the_notes_literal_url() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let (id, iri) = mastodon_upload(&h, &token, png(), None).await;
    let r = compose(&h, &token, &id).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(exists(&h, user, &iri));
}

#[tokio::test]
async fn the_compose_race_note_first_keeps_the_file() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let (id, iri) = mastodon_upload(&h, &token, png(), None).await;
    assert_eq!(compose(&h, &token, &id).await.status, StatusCode::OK);
    let report = cleanup(&h, now() + time::Duration::hours(25)).await;
    assert_eq!(report.deleted, 0, "{report:?}");
    assert!(exists(&h, user, &iri), "is_linked keeps it");
}

#[tokio::test]
async fn a_file_the_webid_names_is_kept() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (_, iri) = uploaded(&h, user, &cookie, png()).await;
    set_profile_iri(&h, user, brolly_domain::vocab::FOAF_DEPICTION, Some(&iri));
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(exists(&h, user, &iri));
}

#[tokio::test]
async fn a_solid_document_linking_the_file_keeps_it() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (_, iri) = uploaded(&h, user, &cookie, png()).await;
    let doc = format!("<> <http://schema.org/image> <{iri}> .");
    let put = pod(
        &h,
        "PUT",
        "/~/doc.ttl",
        Some(&cookie),
        Some(("text/turtle", doc.into_bytes())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(exists(&h, user, &iri));
}

#[tokio::test]
async fn contains_acl_and_meta_alone_do_not_keep_a_file() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    // Alt text in its `.meta`, its container's `ldp:contains`, and an `.acl`.
    let (_, iri) = mastodon_upload(&h, &token, png(), Some("described")).await;
    h.stores
        .pod(user)
        .unwrap()
        .write(|w| {
            w.put(
                &format!("{iri}.acl"),
                brolly_store::resources::Content::Auxiliary(&brolly_store::media::public_acl(
                    &iri,
                    &alice_webid(),
                )),
            )
            .map(|_| ())
        })
        .unwrap();
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(!exists(&h, user, &iri));
}

#[tokio::test]
async fn an_unparseable_uploaded_at_keeps_the_file() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let bytes = png();
    let (_, iri) = uploaded(&h, user, &cookie, bytes.clone()).await;
    let meta = format!(
        "<{iri}> <{}> <{}> ; <{}> \"yesterday\" .",
        brolly_domain::vocab::BROLLY_UPLOADED_VIA,
        brolly_domain::vocab::BROLLY_VIA_ATPROTO,
        brolly_domain::vocab::BROLLY_UPLOADED_AT,
    );
    let put = pod(
        &h,
        "PUT",
        &format!("{}.meta", path_in_pod(&iri)),
        Some(&cookie),
        Some(("text/turtle", meta.into_bytes())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    assert_eq!(mark_of(&h, user, &iri).unwrap().uploaded_at, None);
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(exists(&h, user, &iri));
}

#[tokio::test]
async fn a_member_whose_stamp_is_behind_is_skipped_until_rebuilt() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (_, iri) = uploaded(&h, user, &cookie, png()).await;
    sqlx::query("UPDATE atproto_record_blob_heads SET rev = '2222222222222' WHERE user_id = $1")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    // Not taken at all: the queue's read leaves an inexact member's rows
    // where they are, so they can't hold the front (4d, fixes).
    let report = cleanup(&h, now() + time::Duration::hours(25)).await;
    assert_eq!(report, brolly_server::media::Cleaned::default());
    assert_eq!(rows(&h, user).await, 1, "still due");
    assert!(exists(&h, user, &iri));
    brolly_server::media::rebuild_index(&h.db.pool, &h.stores, user)
        .await
        .unwrap();
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(!exists(&h, user, &iri));
}

#[tokio::test]
async fn an_unmarked_file_in_media_and_a_marked_file_elsewhere_are_never_touched() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let unmarked = png_of(1);
    let put = pod(
        &h,
        "PUT",
        "/~/media/mine.png",
        Some(&cookie),
        Some(("image/png", unmarked.clone())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    let elsewhere = png_of(2);
    let put = pod(
        &h,
        "PUT",
        "/~/photos/y.png",
        Some(&cookie),
        Some(("image/png", elsewhere.clone())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    let y = format!("https://alice.{BASE}/~/photos/y.png");
    let meta = pod(
        &h,
        "PUT",
        "/~/photos/y.png.meta",
        Some(&cookie),
        Some((
            "text/turtle",
            mark_turtle(
                &y,
                brolly_domain::vocab::BROLLY_VIA_ATPROTO,
                "2026-01-01T00:00:00.000Z",
            ),
        )),
    )
    .await;
    assert!(meta.status.is_success(), "{}", meta.text());
    due_now(&h, user, &digest_of(&unmarked)).await;
    due_now(&h, user, &digest_of(&elsewhere)).await;
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(exists(
        &h,
        user,
        &format!("https://alice.{BASE}/~/media/mine.png")
    ));
    assert!(exists(&h, user, &y));
}

#[tokio::test]
async fn dirty_inactive_and_backfilling_members_are_skipped() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (_, iri) = uploaded(&h, user, &cookie, png()).await;
    let later = now() + time::Duration::hours(25);
    let pool = &h.db.pool;

    brolly_atproto::books::mark_dirty(pool, user).await.unwrap();
    cleanup(&h, later).await;
    assert!(exists(&h, user, &iri), "dirty");
    brolly_atproto::books::clear_dirty(pool, user)
        .await
        .unwrap();

    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    cleanup(&h, later).await;
    assert!(exists(&h, user, &iri), "inactive");
    sqlx::query("UPDATE users SET status = 'active' WHERE id = $1")
        .bind(user)
        .execute(pool)
        .await
        .unwrap();

    sqlx::query("INSERT INTO media_backfill (user_id) VALUES ($1)")
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    cleanup(&h, later).await;
    assert!(exists(&h, user, &iri), "backfilling");
    sqlx::query("DELETE FROM media_backfill WHERE user_id = $1")
        .bind(user)
        .execute(pool)
        .await
        .unwrap();

    cleanup(&h, later).await;
    assert!(!exists(&h, user, &iri));
}

#[tokio::test]
async fn the_step_stops_at_its_per_tick_bound() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = a_member(&h, "alice").await;
    // 101 due rows. Rows over no file are judged and dropped like any other;
    // the bound counts rows, not files.
    let digests: Vec<String> = (0..101u32).map(|i| format!("{i:064x}")).collect();
    brolly_server::media::queue(&h.db.pool, user, &digests, now(), false)
        .await
        .unwrap();
    let report = cleanup(&h, now() + time::Duration::hours(25)).await;
    assert_eq!(report.kept, 100, "{report:?}");
    assert_eq!(rows(&h, user).await, 1);
}

#[tokio::test]
async fn deletion_frees_quota() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let mut bytes = png();
    bytes.resize(64 * 1024, 7);
    uploaded(&h, user, &cookie, bytes.clone()).await;
    let before = (h.stores.pod_bytes(user).unwrap(), blob_bytes(&h, user));
    cleanup(&h, now() + time::Duration::hours(25)).await;
    let after = (h.stores.pod_bytes(user).unwrap(), blob_bytes(&h, user));
    // The bytes themselves are gone. The quota's measure is the whole pod
    // directory, whose RDF store grows a little with the deleting write, so
    // it falls by less than the file, but it falls.
    assert!(
        before.1 - after.1 >= bytes.len() as u64,
        "{before:?} -> {after:?}"
    );
    assert!(after.0 < before.0, "{before:?} -> {after:?}");
}

/// Bytes under the member's blob directory.
fn blob_bytes(h: &Harness, user: uuid::Uuid) -> u64 {
    fn walk(dir: &std::path::Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .map(|e| e.unwrap())
            .map(|e| {
                let kind = e.file_type().unwrap();
                if kind.is_dir() {
                    walk(&e.path())
                } else {
                    e.metadata().unwrap().len()
                }
            })
            .sum()
    }
    walk(
        &h._dir
            .path()
            .join("users")
            .join(user.to_string())
            .join("blobs"),
    )
}

#[tokio::test]
async fn deleting_the_post_stops_get_blob_at_once_and_the_cleanup_removes_the_file() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, iri) = uploaded(&h, user, &cookie, png()).await;
    let cid = cid_in(&blob);
    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    let uri = format!("/xrpc/com.atproto.sync.getBlob?did=alice.{BASE}&cid={cid}");
    assert_eq!(get(&h, &uri).await.status, StatusCode::OK);
    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"repo": format!("alice.{BASE}"), "collection": "app.bsky.feed.post", "rkey": "3kaaaaaaaaaaa"}),
        Some(&cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    let gone = get(&h, &uri).await;
    assert_eq!(gone.status, StatusCode::BAD_REQUEST, "{}", gone.text());
    assert_eq!(gone.json()["error"], "BlobNotFound");
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(!exists(&h, user, &iri));
}

#[tokio::test]
async fn the_race_cleanup_first_refuses_the_post_with_blob_not_found() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, iri) = uploaded(&h, user, &cookie, png()).await;
    let spawned: std::sync::Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<StatusCode>>>> =
        Default::default();
    let (router, slot) = (h.router.clone(), std::sync::Arc::clone(&spawned));
    brolly_server::record_write::seam::before_cleanup_write(user, 1, move || {
        let (router, slot, cookie, blob) =
            (router.clone(), slot.clone(), cookie.clone(), blob.clone());
        async move {
            // The write waits for the member lock the cleanup holds.
            let handle = tokio::spawn(async move {
                let request = Request::builder()
                    .method("POST")
                    .uri("/xrpc/com.atproto.repo.createRecord")
                    .header(header::HOST, BASE)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(
                        json!({
                            "repo": format!("alice.{BASE}"),
                            "collection": "app.bsky.feed.post",
                            "rkey": "3kaaaaaaaaaaa",
                            "record": post_with(&[blob]),
                        })
                        .to_string(),
                    ))
                    .unwrap();
                router.oneshot(request).await.unwrap().status()
            });
            *slot.lock().unwrap() = Some(handle);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(!exists(&h, user, &iri));
    let handle = spawned.lock().unwrap().take().expect("the hook ran");
    assert_eq!(handle.await.unwrap(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_race_post_first_keeps_the_file() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, iri) = uploaded(&h, user, &cookie, png()).await;
    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    let digest = h
        .stores
        .pod(user)
        .unwrap()
        .read(|r| r.meta(&iri))
        .unwrap()
        .unwrap()
        .blob
        .unwrap()
        .digest;
    due_now(&h, user, &digest).await;
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(exists(&h, user, &iri), "referenced");
}

// --- the cutover, the backfill, the index step, the pass (Task 6.2, P7, P10) ------

/// The same database, stores and pods with media's switch flipped: a new
/// state, and a router built from it.
fn switched(h: Harness, media_sync: bool) -> Harness {
    let state = AppState {
        media_sync,
        ..h.state.clone()
    };
    Harness {
        router: app(state.clone(), "server/static"),
        state,
        ..h
    }
}

async fn cutover_and_backfill(h: &Harness) -> usize {
    brolly_server::media::cutover(&h.db.pool).await.unwrap();
    brolly_server::media::backfill_step(&h.state, now()).await
}

fn modified_of(h: &Harness, user: uuid::Uuid, iri: &str) -> time::OffsetDateTime {
    let modified = h
        .stores
        .pod(user)
        .unwrap()
        .read(|r| r.meta(iri))
        .unwrap()
        .unwrap()
        .modified;
    time::OffsetDateTime::parse(&modified, &time::format_description::well_known::Rfc3339).unwrap()
}

/// Postgres keeps microseconds; `at` has nanoseconds.
fn assert_close(stored: Option<time::OffsetDateTime>, at: time::OffsetDateTime) {
    let stored = stored.expect("logged");
    assert!(
        (stored - at).abs() < time::Duration::milliseconds(1),
        "{stored} vs {at}"
    );
}

async fn logged_at(h: &Harness, user: uuid::Uuid, digest: &str) -> Option<time::OffsetDateTime> {
    sqlx::query_scalar("SELECT logged_at FROM media_cleanup WHERE user_id = $1 AND digest = $2")
        .bind(user)
        .bind(digest)
        .fetch_one(&h.db.pool)
        .await
        .unwrap()
}

/// A member with a Mastodon upload made with media off, then media on, the
/// cutover and the backfill run: the harness, the member, the token, the
/// upload's id, IRI and digest.
async fn a_legacy_upload(
    alt: Option<&str>,
) -> (Harness, uuid::Uuid, String, String, String, String) {
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let bytes = png();
    let (id, iri) = mastodon_upload(&h, &token, bytes.clone(), alt).await;
    assert!(mark_of(&h, user, &iri).is_none(), "media off marks nothing");
    let h = switched(h, true);
    (h, user, token, id, iri, digest_of(&bytes))
}

#[tokio::test]
async fn the_first_start_with_media_on_fills_the_backfill_once() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    a_user(&h, "alice").await;
    a_user(&h, "bob").await;
    assert!(brolly_server::media::cutover(&h.db.pool).await.unwrap());
    assert!(!brolly_server::media::cutover(&h.db.pool).await.unwrap());
    let (users, backfills, cutovers): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM users), (SELECT count(*) FROM media_backfill), \
                (SELECT count(*) FROM media_cutover)",
    )
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    assert!(users >= 2);
    assert_eq!(backfills, users, "one row per user");
    assert_eq!(cutovers, 1);
    // A member made after the cutover is not backfilled by a later start.
    a_user(&h, "carol").await;
    assert!(!brolly_server::media::cutover(&h.db.pool).await.unwrap());
    let backfills_after: i64 = sqlx::query_scalar("SELECT count(*) FROM media_backfill")
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(backfills_after, users);
}

#[tokio::test]
async fn the_backfill_rebuilds_marks_minted_uploads_keeps_alt_and_marks_the_profile_pending() {
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let bytes = png();
    let (_, iri) = mastodon_upload(&h, &token, bytes.clone(), Some("a heron")).await;
    let notes = pod(
        &h,
        "PUT",
        "/~/media/notes.txt",
        Some(&cookie),
        Some(("text/plain", b"not an upload".to_vec())),
    )
    .await;
    assert!(notes.status.is_success(), "{}", notes.text());
    let photo = pod(
        &h,
        "PUT",
        "/~/photos/x.png",
        Some(&cookie),
        Some(("image/png", png_of(7))),
    )
    .await;
    assert!(photo.status.is_success(), "{}", photo.text());
    let modified = modified_of(&h, user, &iri);
    assert_eq!(
        brolly_atproto::blob_index::stamp(&h.db.pool, user)
            .await
            .unwrap(),
        None,
        "media off never stamps"
    );

    let h = switched(h, true);
    assert_eq!(cutover_and_backfill(&h).await, 1);

    let mark = mark_of(&h, user, &iri).expect("the minted upload is marked");
    assert_eq!(mark.via, brolly_store::media::Via::Mastodon);
    assert_eq!(mark.uploaded_at, Some(modified));
    assert_eq!(alt_of(&h, user, &iri).as_deref(), Some("a heron"));
    let root = brolly_identity::routing::storage_root("alice", BASE);
    assert!(mark_of(&h, user, &format!("{root}media/notes.txt")).is_none());
    assert!(mark_of(&h, user, &format!("{root}photos/x.png")).is_none());
    let (due_at, legacy) = queued(&h, user, &digest_of(&bytes)).await;
    assert!(legacy);
    assert!(due_at <= now());
    assert_eq!(rows(&h, user).await, 1, "only the minted upload is queued");
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM atproto_profile_pending WHERE user_id = $1)",
    )
    .bind(user)
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    assert!(
        pending,
        "the profile is pending, so the avatar reaches Bluesky"
    );
    let (stamp, head) = stamp_and_head(&h, user).await;
    assert_eq!(stamp.as_deref(), Some(head.as_str()));
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM media_backfill WHERE user_id = $1")
        .bind(user)
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_legacy_row_is_logged_on_first_look_and_deleted_no_sooner_than_a_day_later() {
    let (h, user, _, _, iri, digest) = a_legacy_upload(None).await;
    cutover_and_backfill(&h).await;
    // The file is new here, so the first look is a day on (a real legacy
    // upload is older than a day already).
    let first = now() + time::Duration::hours(25);
    let report = cleanup(&h, first).await;
    assert_eq!(report.legacy_logged, 1, "{report:?}");
    assert_eq!(report.deleted, 0);
    assert!(exists(&h, user, &iri));
    assert_close(logged_at(&h, user, &digest).await, first);

    cleanup(&h, first + time::Duration::hours(23)).await;
    assert!(exists(&h, user, &iri), "a day hasn't passed since the log");
    let report = cleanup(&h, first + time::Duration::hours(25)).await;
    assert_eq!(report.deleted, 1, "{report:?}");
    assert!(!exists(&h, user, &iri));
    assert_eq!(rows(&h, user).await, 0);
}

#[tokio::test]
async fn a_requeue_due_now_cannot_pull_a_logged_legacy_deletion_forward() {
    let (h, user, _, _, iri, digest) = a_legacy_upload(None).await;
    cutover_and_backfill(&h).await;
    let first = now() + time::Duration::hours(25);
    cleanup(&h, first).await;
    assert_close(logged_at(&h, user, &digest).await, first);
    // What `media requeue` does: due now, not legacy.
    let queued_n =
        brolly_server::media::requeue(&h.db.pool, &h.stores, &user_of(&h, user).await, BASE)
            .await
            .unwrap();
    assert_eq!(queued_n, 1);
    let (_, legacy) = queued(&h, user, &digest).await;
    assert!(legacy, "legacy is sticky");
    cleanup(&h, first + time::Duration::hours(1)).await;
    assert!(exists(&h, user, &iri), "the first log's day still stands");
    assert_close(logged_at(&h, user, &digest).await, first);
}

#[tokio::test]
async fn a_legacy_upload_attached_to_a_status_is_kept() {
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, _) = a_member(&h, "alice").await;
    let token = mastodon_token(&h, user).await;
    let (id, iri) = mastodon_upload(&h, &token, png(), None).await;
    let r = compose(&h, &token, &id).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let h = switched(h, true);
    cutover_and_backfill(&h).await;
    let later = now() + time::Duration::hours(25);
    let report = cleanup(&h, later).await;
    assert_eq!(report.legacy_logged, 0, "{report:?}");
    assert!(exists(&h, user, &iri));
    cleanup(&h, later + time::Duration::hours(25)).await;
    assert!(exists(&h, user, &iri), "linked by the note");
}

#[tokio::test]
async fn after_a_lost_step_8_the_cleanup_skips_until_the_repair_and_a_rebuild() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, iri) = uploaded(&h, user, &cookie, png()).await;
    post(&h, &cookie, "3kaaaaaaaaaab", &[blob]).await;
    // The lost step 8: the stamp left a rev behind and the member dirty.
    sqlx::query("UPDATE atproto_record_blob_heads SET rev = '2222222222222' WHERE user_id = $1")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    brolly_atproto::books::mark_dirty(&h.db.pool, user)
        .await
        .unwrap();
    // So a cleanup that trusted the index would delete.
    sqlx::query("DELETE FROM atproto_record_blobs WHERE user_id = $1")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let later = now() + time::Duration::hours(25);
    let report = cleanup(&h, later).await;
    assert_eq!(report.deleted, 0, "{report:?}");
    assert!(exists(&h, user, &iri));

    let pass = brolly_server::recovery::pass(&h.state).await;
    assert_eq!(pass.cleared, 1, "{pass:?}");
    assert!(
        !brolly_atproto::books::is_dirty(&h.db.pool, user)
            .await
            .unwrap()
    );
    brolly_server::media::index_step(&h.state).await;
    let (stamp, head) = stamp_and_head(&h, user).await;
    assert_eq!(stamp.as_deref(), Some(head.as_str()), "rebuilt");
    cleanup(&h, later).await;
    assert!(exists(&h, user, &iri), "referenced by the post");
}

#[tokio::test]
async fn switch_off_then_on_deletes_nothing_a_record_names_before_the_rebuild() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (blob, first_iri) = uploaded(&h, user, &cookie, png_of(1)).await;
    post(&h, &cookie, "3kaaaaaaaaaac", &[blob]).await;

    // Off: a Mastodon upload, named by a Bluesky post nobody verifies.
    let h = switched(h, false);
    let token = mastodon_token(&h, user).await;
    let bytes = png_of(2);
    let (_, second_iri) = mastodon_upload(&h, &token, bytes.clone(), None).await;
    let digest = digest_of(&bytes);
    let second = json!({
        "$type": "blob",
        "ref": {"$link": brolly_atproto::blob::cid_of(&digest).unwrap()},
        "mimeType": "image/png",
        "size": bytes.len(),
    });
    post(&h, &cookie, "3kaaaaaaaaaad", &[second]).await;

    // On again: everything queued due now, as a requeue would.
    let h = switched(h, true);
    let first_digest = digest_of(&png_of(1));
    due_now(&h, user, &first_digest).await;
    due_now(&h, user, &digest).await;
    let later = now() + time::Duration::hours(25);
    let report = cleanup(&h, later).await;
    assert_eq!(report.deleted, 0, "{report:?}");
    assert!(exists(&h, user, &first_iri));
    assert!(exists(&h, user, &second_iri));

    assert_eq!(brolly_server::media::index_step(&h.state).await, 1);
    due_now(&h, user, &first_digest).await;
    due_now(&h, user, &digest).await;
    let report = cleanup(&h, later).await;
    assert_eq!(report.deleted, 0, "{report:?}");
    assert!(exists(&h, user, &first_iri));
    assert!(exists(&h, user, &second_iri));
}

#[tokio::test]
async fn recovery_pass_runs_the_media_steps_only_with_media_on() {
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let digest = digest_of(&png());
    due_now(&h, user, &digest).await;
    // A stale index, and a backfill row, neither of which the pass may touch.
    let plain = json!({
        "$type": "app.bsky.feed.post",
        "text": "no picture",
        "createdAt": "2026-12-16T00:00:00.000Z",
    });
    let r = create_record(&h, &cookie, "app.bsky.feed.post", "3kaaaaaaaaaae", plain).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    sqlx::query("INSERT INTO media_backfill (user_id) VALUES ($1)")
        .bind(user)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let before = queued(&h, user, &digest).await;
    let report = brolly_server::recovery::pass(&h.state).await;
    assert_eq!(
        (
            report.backfilled,
            report.indexed,
            report.cleaned,
            report.cleanup_kept,
            report.cleanup_deferred
        ),
        (0, 0, 0, 0, 0),
        "{report:?}"
    );
    assert_eq!(queued(&h, user, &digest).await, before);
    assert_eq!(rows(&h, user).await, 1);
    let backfills: i64 = sqlx::query_scalar("SELECT count(*) FROM media_backfill")
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(backfills, 1);
    assert_eq!(
        brolly_atproto::blob_index::stamp(&h.db.pool, user)
            .await
            .unwrap(),
        None
    );
}

// --- review fixes (4d, fixes) ---------------------------------------------------

#[tokio::test]
async fn a_newly_provisioned_members_first_image_post_is_served_at_once() {
    // Genesis stamps the index (P7): nothing waits on the pass's index step,
    // so an onboarding avatar is never fetched before getBlob can serve it.
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, _) = brolly_server::provision::account(
        &h.db.pool,
        &h.stores,
        "alice",
        None,
        "correct-horse-battery",
        "member",
        BASE,
        None,
        true,
    )
    .await
    .unwrap();
    let (stamp, head) = stamp_and_head(&h, user.id).await;
    assert_eq!(stamp.as_deref(), Some(head.as_str()), "stamped at genesis");
    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    let cookie = format!("{SESSION_COOKIE}={session}");
    let bytes = png();
    let (blob, _) = uploaded(&h, user.id, &cookie, bytes.clone()).await;
    let cid = cid_in(&blob);
    post(&h, &cookie, "3kaaaaaaaaaaa", &[blob]).await;
    let got = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getBlob?did=alice.{BASE}&cid={cid}"),
    )
    .await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.text());
    assert_eq!(got.body, bytes);
}

#[tokio::test]
async fn provisioning_with_media_off_writes_no_stamp() {
    let h = harness_with(brolly_test_support::one_write_path(), true, false).await;
    let (user, _) = brolly_server::provision::account(
        &h.db.pool,
        &h.stores,
        "alice",
        None,
        "correct-horse-battery",
        "member",
        BASE,
        None,
        false,
    )
    .await
    .unwrap();
    assert_eq!(
        brolly_atproto::blob_index::stamp(&h.db.pool, user.id)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn rows_of_a_member_whose_index_is_behind_do_not_hold_the_front_of_the_queue() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (alice, _) = a_member(&h, "alice").await;
    let bob = a_user(&h, "bob").await;
    // Alice's stamp is behind: a full tick of her rows, due first.
    sqlx::query("UPDATE atproto_record_blob_heads SET rev = '2222222222222' WHERE user_id = $1")
        .bind(alice)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let hers: Vec<String> = (0..100u32).map(|i| format!("{i:064x}")).collect();
    brolly_server::media::queue(
        &h.db.pool,
        alice,
        &hers,
        now() - time::Duration::hours(1),
        false,
    )
    .await
    .unwrap();
    // Bob has no repo, so his index is exact by definition.
    due_now(&h, bob, &format!("{:064x}", 7777)).await;
    let report = cleanup(&h, now() + time::Duration::hours(25)).await;
    assert_eq!(report.kept, 1, "{report:?}");
    assert_eq!(report.deferred, 0, "{report:?}");
    assert_eq!(rows(&h, bob).await, 0, "bob's row was judged");
    assert_eq!(rows(&h, alice).await, 100, "alice's wait");
}

#[tokio::test]
async fn members_whose_rebuild_keeps_failing_go_to_the_back_of_the_index_step() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    // 20 members whose repo root is no CID: every rebuild fails.
    for i in 0..20 {
        let id = a_user(&h, &format!("broken{i}")).await;
        let rev = brolly_atproto::tid::Tid::new("3kaaaaaaaaaaa".to_string()).unwrap();
        brolly_atproto::state::create(&h.db.pool, id, "bafyreinotread", &rev)
            .await
            .unwrap();
    }
    let (alice, _) = a_member(&h, "alice").await;
    sqlx::query("DELETE FROM atproto_record_blob_heads WHERE user_id = $1")
        .bind(alice)
        .execute(&h.db.pool)
        .await
        .unwrap();
    // Two ticks at 20 a tick reach all 21, whatever the member order.
    let first = brolly_server::media::index_step(&h.state).await;
    let second = brolly_server::media::index_step(&h.state).await;
    assert_eq!(first + second, 1, "only alice rebuilds");
    let (stamp, head) = stamp_and_head(&h, alice).await;
    assert_eq!(stamp.as_deref(), Some(head.as_str()));
}

#[tokio::test]
async fn a_solid_overwrite_of_a_marked_upload_makes_it_the_members() {
    let h = harness_with(brolly_test_support::one_write_path(), true, true).await;
    let (user, cookie) = a_member(&h, "alice").await;
    let (_, iri) = uploaded(&h, user, &cookie, png_of(1)).await;
    let mark = |h: &Harness| {
        h.stores
            .pod(user)
            .unwrap()
            .read(|r| brolly_store::media::mark(r, &iri))
            .unwrap()
    };
    assert!(mark(&h).is_some());
    let mine = png_of(2);
    let put = pod(
        &h,
        "PUT",
        &path_in_pod(&iri),
        Some(&cookie),
        Some(("image/png", mine.clone())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.text());
    assert_eq!(mark(&h), None, "the mark went with the overwrite");
    due_now(&h, user, &digest_of(&mine)).await;
    cleanup(&h, now() + time::Duration::hours(25)).await;
    assert!(exists(&h, user, &iri), "the member's own bytes stay");
}
