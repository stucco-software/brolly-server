//! The social graph (BR1–BR6 of the Tasks app's People spec): one Solid
//! sign-in on the social surface, the Follow → Accept lifecycle, the
//! Mastodon endpoints over it, and the WebID ↔ actor link.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
// Helpers land before the tests that first use them.
#![allow(dead_code)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use brolly_activitypub::follows::{self, Role};
use brolly_identity::db;
use brolly_server::{AppState, app};
use brolly_store::StoreManager;
use http_body_util::BodyExt;
use p256::ecdsa::SigningKey;
use p256::ecdsa::signature::Signer;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
use uuid::Uuid;

const BASE: &str = "brolly.test";
const PASSWORD: &str = "correct-horse-battery-staple";

struct Harness {
    db: brolly_test_support::TestDb,
    _dir: tempfile::TempDir,
    router: axum::Router,
    /// The state the router was built with, so a test can call
    /// `outbox::deliver` directly, the way a future caller might.
    state: AppState,
    stores: std::sync::Arc<StoreManager>,
    ids: std::collections::HashMap<String, Uuid>,
}

async fn harness() -> Harness {
    let db = brolly_test_support::postgres().await;
    db::MIGRATOR.run(&db.pool).await.expect("migrations");
    let dir = tempfile::tempdir().unwrap();
    let stores = std::sync::Arc::new(brolly_server::open_stores(dir.path(), 8, 60).unwrap());

    let mut ids = std::collections::HashMap::new();
    for name in ["alice", "bob", "mallory"] {
        let user = db::create_user(&db.pool, name, None, PASSWORD, "member")
            .await
            .unwrap();
        let pod = stores.pod(user.id).unwrap();
        // The real provisioning, so each member has the root ACL an attack
        // would aim at.
        brolly_server::provision::pod(&pod, name, BASE).unwrap();
        ids.insert(name.to_string(), user.id);
    }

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
        pod_quota_bytes: brolly_domain::media::DEFAULT_POD_QUOTA_BYTES,
        member_locks: Default::default(),
        one_write_path: brolly_test_support::one_write_path(),
        profile_sync: brolly_test_support::profile_sync(),
        media_sync: brolly_test_support::media_sync(),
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
        max_blob_bytes: brolly_domain::media::DEFAULT_MAX_BLOB_BYTES,
        relocations: Default::default(),
        layout_cutover_ms: 0,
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
        dpop_nonce_secret: [0x42; 64],
        commits: tokio::sync::broadcast::channel(64).0,
        plc_client: None,
        appview: None,
        clients: std::sync::Arc::new(brolly_server::client_metadata::StaticClients::default()),
        client_jwks: std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
        solid_clients: std::sync::Arc::new(
            brolly_server::client_metadata::StaticClientDocuments::default(),
        ),
        // The remote path's lookups (spec 6, H5): empty here, as a fetch
        // that finds nothing would be — these tests never leave the
        // instance.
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
        state,
        stores,
        ids,
    }
}

impl Harness {
    async fn login(&self, username: &str) -> String {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/login")
                    .header(header::HOST, BASE)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "username={username}&password={PASSWORD}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        response
            .headers()
            .get(header::SET_COOKIE)
            .expect("session")
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string()
    }

    /// Publish through the member's outbox — the publication surface (ADR 0012).
    async fn publish(&self, username: &str, cookie: &str, activity: &Value) -> (StatusCode, Value) {
        let response = self
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/outbox")
                    .header(header::HOST, format!("{username}.{BASE}"))
                    .header(header::CONTENT_TYPE, "application/activity+json")
                    .header(header::COOKIE, cookie)
                    .body(Body::from(activity.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body =
            String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
                .to_string();
        let value = serde_json::from_str(&body).unwrap_or(Value::String(body));
        (status, value)
    }

    async fn user(&self, username: &str) -> db::User {
        db::find_by_username(&self.db.pool, username)
            .await
            .unwrap()
            .unwrap()
    }

    fn pod(&self, username: &str) -> std::sync::Arc<brolly_store::resources::Pod> {
        self.stores.pod(self.ids[username]).unwrap()
    }
}

fn actor(username: &str) -> String {
    format!("https://{username}.{BASE}/actor")
}

fn inbox_of(username: &str) -> String {
    format!("https://{username}.{BASE}/inbox")
}

/// One client key per test run; the token is bound to it.
fn client_key() -> SigningKey {
    SigningKey::from_slice(&[9u8; 32]).unwrap()
}

fn jkt(key: &SigningKey) -> String {
    let sec1 = key.verifying_key().to_sec1_bytes();
    brolly_identity::dpop::thumbprint(&brolly_identity::dpop::PublicJwk {
        kty: "EC".into(),
        crv: "P-256".into(),
        x: B64.encode(&sec1[1..33]),
        y: B64.encode(&sec1[33..65]),
    })
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// A DPoP proof, as `solid_token_access.rs` builds one.
fn dpop_proof(key: &SigningKey, method: &str, url: &str, ath: Option<&str>) -> String {
    let sec1 = key.verifying_key().to_sec1_bytes();
    let header = json!({
        "alg": "ES256", "typ": "dpop+jwt",
        "jwk": {"kty": "EC", "crv": "P-256", "x": B64.encode(&sec1[1..33]), "y": B64.encode(&sec1[33..65])},
    });
    let mut claims =
        json!({"htm": method, "htu": url, "jti": Uuid::new_v4().to_string(), "iat": now()});
    if let Some(ath) = ath {
        claims["ath"] = json!(ath);
    }
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    format!("{signed}.{}", B64.encode(signature.to_bytes()))
}

impl Harness {
    /// A Solid access token our issuer minted for `webid`, bound to `client_key()`.
    fn solid_token(&self, webid: &str) -> String {
        brolly_solid::oidc::tokens::issue_access(
            &self.state.provider_key,
            &format!("https://{BASE}"),
            webid,
            "https://tasks.example/client",
            "openid webid offline_access",
            &jkt(&client_key()),
            now(),
        )
        .unwrap()
    }

    /// The `Authorization` value and `DPoP` proof for a request to `url` as
    /// `webid`: a fresh token our issuer minted, and a proof bound to it.
    fn solid_headers(&self, webid: &str, method: &str, url: &str) -> (String, String) {
        let token = self.solid_token(webid);
        let proof = dpop_proof(
            &client_key(),
            method,
            url,
            Some(&B64.encode(Sha256::digest(token.as_bytes()))),
        );
        (format!("DPoP {token}"), proof)
    }

    /// Send a request through the router, reading the body as JSON when it is.
    async fn send(&self, request: Request<Body>) -> (StatusCode, Value, axum::http::HeaderMap) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let value = serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, value, headers)
    }

    /// Call the Mastodon API on the apex as `username`, with a Solid token and its proof.
    async fn api(
        &self,
        method: &str,
        path_and_query: &str,
        username: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value, axum::http::HeaderMap) {
        // The proof's `htu` carries no query (RFC 9449 §4.3).
        let path = path_and_query.split('?').next().unwrap();
        let (authorization, proof) = self.solid_headers(
            &brolly_identity::webid::webid(username, BASE),
            method,
            &format!("https://{BASE}{path}"),
        );
        let mut request = Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, authorization)
            .header("dpop", proof);
        let body = match body {
            Some(json) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(json.to_string())
            }
            None => Body::empty(),
        };
        self.send(request.body(body).unwrap()).await
    }

    fn account_id(&self, username: &str) -> String {
        brolly_mastodon::translate::encode_account_id(self.ids[username])
    }

    /// Lock or unlock a member's account, as the profile form would.
    fn set_locked(&self, username: &str, locked: bool) {
        let webid = brolly_identity::webid::webid(username, BASE);
        let document = brolly_identity::webid::profile_document(username, BASE);
        self.pod(username)
            .write(|w| {
                let mut profile = brolly_solid::profile::read(&*w, &webid, &document);
                profile.locked = locked;
                brolly_solid::profile::write(w, &webid, &document, &profile)
            })
            .unwrap();
    }
}

#[tokio::test]
async fn the_harness_publishes_with_a_browser_session() {
    let h = harness().await;
    let (status, body) = h
        .publish(
            "alice",
            &h.login("alice").await,
            &json!({"type": "Note", "content": "hi"}),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

// --- BR1: one sign-in -------------------------------------------------------

#[tokio::test]
async fn a_solid_session_works_on_the_mastodon_api() {
    let h = harness().await;
    let (status, body, _) = h
        .api("GET", "/api/v1/accounts/verify_credentials", "alice", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["username"], "alice");
}

#[tokio::test]
async fn a_solid_token_without_its_proof_is_refused() {
    let h = harness().await;
    let token = h.solid_token(&brolly_identity::webid::webid("alice", BASE));
    let response = h
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/accounts/verify_credentials")
                .header(header::HOST, BASE)
                .header(header::AUTHORIZATION, format!("DPoP {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_solid_token_for_a_webid_we_do_not_host_is_refused() {
    let h = harness().await;
    let (authorization, proof) = h.solid_headers(
        "https://elsewhere.example/carol#me",
        "GET",
        &format!("https://{BASE}/api/v1/accounts/verify_credentials"),
    );
    let (status, _, headers) = h
        .send(apex_get(
            "/api/v1/accounts/verify_credentials",
            &authorization,
            &proof,
        ))
        .await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "only a local member may act socially"
    );
    assert_challenge(&headers, "invalid_token");
}

/// A GET on the apex with the given `Authorization` and `DPoP` headers.
fn apex_get(path: &str, authorization: &str, proof: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, BASE)
        .header(header::AUTHORIZATION, authorization)
        .header("dpop", proof)
        .body(Body::empty())
        .unwrap()
}

/// The response challenges for a DPoP credential, naming `error`, as the pod
/// does (H3).
fn assert_challenge(headers: &axum::http::HeaderMap, error: &str) {
    let challenge = headers
        .get(header::WWW_AUTHENTICATE)
        .expect("a challenge")
        .to_str()
        .unwrap();
    assert!(challenge.starts_with("DPoP "), "{challenge}");
    assert!(
        challenge.contains(&format!("error=\"{error}\"")),
        "{challenge}"
    );
}

#[tokio::test]
async fn a_bad_solid_token_gets_a_dpop_challenge() {
    let h = harness().await;
    let url = format!("https://{BASE}/api/v1/accounts/verify_credentials");
    let token = "not-a-token";
    let proof = dpop_proof(
        &client_key(),
        "GET",
        &url,
        Some(&B64.encode(Sha256::digest(token.as_bytes()))),
    );
    let (status, _, headers) = h
        .send(apex_get(
            "/api/v1/accounts/verify_credentials",
            &format!("DPoP {token}"),
            &proof,
        ))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_challenge(&headers, "invalid_token");
}

#[tokio::test]
async fn a_proof_for_another_request_gets_a_proof_challenge() {
    let h = harness().await;
    let alice = brolly_identity::webid::webid("alice", BASE);
    let path = "/api/v1/accounts/verify_credentials";

    // Another URL (`htu`).
    let (authorization, proof) = h.solid_headers(
        &alice,
        "GET",
        &format!("https://{BASE}/api/v1/timelines/home"),
    );
    let (status, _, headers) = h.send(apex_get(path, &authorization, &proof)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_challenge(&headers, "invalid_dpop_proof");

    // Another method (`htm`).
    let (authorization, proof) = h.solid_headers(&alice, "POST", &format!("https://{BASE}{path}"));
    let (status, _, headers) = h.send(apex_get(path, &authorization, &proof)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_challenge(&headers, "invalid_dpop_proof");
}

#[tokio::test]
async fn a_linked_webid_is_not_a_member_on_the_social_surface() {
    const AGENT: &str = "https://pushbroom.example/agent#it";
    let h = harness().await;
    brolly_solid::oidc::store::link_webid(&h.db.pool, h.ids["bob"], AGENT)
        .await
        .unwrap();
    // The agent's own document names this issuer, so its token verifies.
    let turtle = format!(
        "@prefix solid: <http://www.w3.org/ns/solid/terms#>.\n\
         <{AGENT}> solid:oidcIssuer <https://{BASE}> ."
    );
    let document = brolly_solid::webid_documents::parse(
        &url::Url::parse(AGENT).unwrap(),
        "text/turtle",
        turtle.as_bytes(),
    )
    .unwrap();
    let mut state = h.state.clone();
    state.webid_documents = std::sync::Arc::new(
        brolly_server::client_metadata::StaticDocuments::default().with(AGENT, document),
    );
    let router = app(state, "server/static");

    // It is a verified agent on the pod: alice's public profile reads.
    let profile = format!("https://alice.{BASE}/profile");
    let (authorization, proof) = h.solid_headers(AGENT, "GET", &profile);
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/profile")
                .header(header::HOST, format!("alice.{BASE}"))
                .header(header::AUTHORIZATION, authorization)
                .header("dpop", proof)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the linked token verifies"
    );

    // But it holds no account here, so the social surface refuses it.
    let path = "/api/v1/accounts/verify_credentials";
    let (authorization, proof) = h.solid_headers(AGENT, "GET", &format!("https://{BASE}{path}"));
    let response = router
        .clone()
        .oneshot(apex_get(path, &authorization, &proof))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_challenge(response.headers(), "invalid_token");
}

#[tokio::test]
async fn a_solid_session_posts_a_status() {
    let h = harness().await;
    let (status, body, _) = h
        .api(
            "POST",
            "/api/v1/statuses",
            "alice",
            Some(json!({"status": "hi", "visibility": "public"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["account"]["username"], "alice", "{body}");
}

#[tokio::test]
async fn the_proof_ignores_the_query_string() {
    let h = harness().await;
    let (status, body, _) = h
        .api("GET", "/api/v1/timelines/home?limit=1", "alice", None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

impl Harness {
    /// POST to a member's outbox with a Solid session.
    async fn publish_solid(
        &self,
        username: &str,
        as_user: &str,
        activity: &Value,
    ) -> (StatusCode, Value) {
        let (authorization, proof) = self.solid_headers(
            &brolly_identity::webid::webid(as_user, BASE),
            "POST",
            &format!("https://{username}.{BASE}/outbox"),
        );
        let (status, body, _) = self
            .send(
                Request::builder()
                    .method("POST")
                    .uri("/outbox")
                    .header(header::HOST, format!("{username}.{BASE}"))
                    .header(header::CONTENT_TYPE, "application/activity+json")
                    .header(header::AUTHORIZATION, authorization)
                    .header("dpop", proof)
                    .body(Body::from(activity.to_string()))
                    .unwrap(),
            )
            .await;
        (status, body)
    }
}

#[tokio::test]
async fn a_solid_session_publishes_to_its_own_outbox() {
    let h = harness().await;
    let (status, body) = h
        .publish_solid("alice", "alice", &json!({"type": "Note", "content": "hi"}))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn a_solid_session_cannot_publish_to_someone_elses_outbox() {
    let h = harness().await;
    let (status, _) = h
        .publish_solid(
            "alice",
            "mallory",
            &json!({"type": "Note", "content": "hi"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_mastodon_bearer_token_cannot_publish_to_the_outbox() {
    let h = harness().await;
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Phanpy",
        &["https://app.example/cb".into()],
        "read write follow",
        None,
    )
    .await
    .unwrap();
    let token = brolly_mastodon::oauth::issue_token(
        &h.db.pool,
        &app.app.client_id,
        h.ids["alice"],
        "read write follow",
    )
    .await
    .unwrap();
    let (status, _, _) = h
        .send(
            Request::builder()
                .method("POST")
                .uri("/outbox")
                .header(header::HOST, format!("alice.{BASE}"))
                .header(header::CONTENT_TYPE, "application/activity+json")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from(
                    json!({"type": "Note", "content": "hi"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_bad_solid_token_is_not_downgraded_to_the_session_cookie() {
    let h = harness().await;
    let cookie = h.login("alice").await;
    let url = format!("https://alice.{BASE}/outbox");
    let token = "not-a-token";
    let proof = dpop_proof(
        &client_key(),
        "POST",
        &url,
        Some(&B64.encode(Sha256::digest(token.as_bytes()))),
    );
    let (status, _, headers) = h
        .send(
            Request::builder()
                .method("POST")
                .uri("/outbox")
                .header(header::HOST, format!("alice.{BASE}"))
                .header(header::CONTENT_TYPE, "application/activity+json")
                .header(header::COOKIE, cookie)
                .header(header::AUTHORIZATION, format!("DPoP {token}"))
                .header("dpop", proof)
                .body(Body::from(
                    json!({"type": "Note", "content": "hi"}).to_string(),
                ))
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_challenge(&headers, "invalid_token");
}

// --- BR5: follows are dated edges -------------------------------------------

#[tokio::test]
async fn a_follow_is_recorded_only_by_the_member_it_names() {
    let h = harness().await;
    let cookie = h.login("alice").await;
    h.publish(
        "bob",
        &h.login("bob").await,
        &json!({"type": "Follow", "object": actor("alice")}),
    )
    .await;
    // Bob follows alice, so alice's Follow of mallory reaches bob as well.
    h.publish(
        "alice",
        &cookie,
        &json!({"type": "Follow", "object": actor("mallory")}),
    )
    .await;
    assert!(
        follows::edges(
            &h.pod("bob").read_store(),
            &actor("mallory"),
            Role::Follower
        )
        .is_empty(),
        "bob's pod must not record a follow of mallory"
    );
}

// --- BR2: the follow lifecycle -------------------------------------------------

fn has(h: &Harness, owner: &str, role: Role, other: &str) -> bool {
    follows::edge(
        &h.pod(owner).read_store(),
        &actor(owner),
        role,
        &actor(other),
    )
    .is_some()
}

#[tokio::test]
async fn following_an_unlocked_account_is_accepted_at_once() {
    let h = harness().await;
    h.publish_solid(
        "bob",
        "bob",
        &json!({"type": "Follow", "object": actor("alice")}),
    )
    .await;
    assert!(has(&h, "alice", Role::Follower, "bob"));
    assert!(
        has(&h, "bob", Role::Following, "alice"),
        "alice's Accept should have reached bob"
    );
    assert!(!has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn following_a_locked_account_waits_as_a_request() {
    let h = harness().await;
    h.set_locked("alice", true);
    h.publish_solid(
        "bob",
        "bob",
        &json!({"type": "Follow", "object": actor("alice")}),
    )
    .await;
    assert!(has(&h, "alice", Role::Pending, "bob"));
    assert!(has(&h, "bob", Role::Requested, "alice"));
    assert!(
        !has(&h, "bob", Role::Following, "alice"),
        "bob must not count as following before alice approves"
    );
    assert!(
        follows::following(&h.pod("bob").read_store(), &actor("bob")).is_empty(),
        "the published /following must not list a request"
    );
}

#[tokio::test]
async fn approving_a_request_tells_the_follower() {
    let h = harness().await;
    h.set_locked("alice", true);
    h.publish_solid(
        "bob",
        "bob",
        &json!({"type": "Follow", "object": actor("alice")}),
    )
    .await;
    assert!(has(&h, "bob", Role::Requested, "alice") && !has(&h, "bob", Role::Following, "alice"));
    let (status, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/follow_requests/{}/authorize", h.account_id("bob")),
            "alice",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(has(&h, "alice", Role::Follower, "bob"));
    assert!(has(&h, "bob", Role::Following, "alice"));
    assert!(!has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn rejecting_a_request_tells_the_follower() {
    let h = harness().await;
    h.set_locked("alice", true);
    h.publish_solid(
        "bob",
        "bob",
        &json!({"type": "Follow", "object": actor("alice")}),
    )
    .await;
    let (status, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/follow_requests/{}/reject", h.account_id("bob")),
            "alice",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!has(&h, "alice", Role::Pending, "bob"));
    assert!(!has(&h, "bob", Role::Requested, "alice"));
    assert!(!has(&h, "bob", Role::Following, "alice"));
}

#[tokio::test]
async fn an_accept_reaches_only_the_follower() {
    // Mallory follows alice; bob then follows alice. Alice's Accept to bob
    // must not land in mallory's inbox: who alice accepts isn't a post.
    let h = harness().await;
    h.publish_solid(
        "mallory",
        "mallory",
        &json!({"type": "Follow", "object": actor("alice")}),
    )
    .await;
    h.publish_solid(
        "bob",
        "bob",
        &json!({"type": "Follow", "object": actor("alice")}),
    )
    .await;
    let accepts = brolly_activitypub::inbox::timeline(
        &h.pod("mallory").read_store(),
        &inbox_of("mallory"),
        &["Accept"],
        10,
        None,
    );
    assert_eq!(accepts.len(), 1, "mallory should see only her own Accept");
}

#[tokio::test]
async fn a_member_cannot_publish_an_answer_themselves() {
    // Answers come from the server, on approval or at once; a member posting
    // their own Accept would make bob "following" while alice still holds
    // him pending.
    let h = harness().await;
    for kind in ["Accept", "Reject"] {
        let (status, _) = h
            .publish_solid(
                "alice",
                "alice",
                &json!({"type": kind, "object": format!("https://bob.{BASE}/~/activities/x")}),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{kind}");
    }
}

#[tokio::test]
async fn an_accept_for_a_follow_nobody_sent_changes_nothing() {
    // Delivered directly, as the server would: an Accept naming a Follow id
    // bob never sent.
    let h = harness().await;
    let alice = h.user("alice").await;
    let accept = json!({
        "type": "Accept",
        "id": format!("https://alice.{BASE}/~/activities/{}", Uuid::new_v4()),
        "actor": actor("alice"),
        "object": format!("https://bob.{BASE}/~/activities/forged"),
    });
    brolly_server::outbox::deliver(&h.state, &alice, &actor("alice"), &accept)
        .await
        .unwrap();
    assert!(!has(&h, "bob", Role::Following, "alice"));
}

// --- BR2: undoing a follow -----------------------------------------------------

async fn follow(h: &Harness, from: &str, to: &str) -> String {
    let (_, follow) = h
        .publish_solid(from, from, &json!({"type": "Follow", "object": actor(to)}))
        .await;
    follow["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn undoing_a_follow_ends_it_in_both_pods() {
    let h = harness().await;
    let id = follow(&h, "bob", "alice").await;
    assert!(has(&h, "alice", Role::Follower, "bob") && has(&h, "bob", Role::Following, "alice"));
    h.publish_solid("bob", "bob", &json!({"type": "Undo", "object": id}))
        .await;
    assert!(!has(&h, "alice", Role::Follower, "bob"));
    assert!(!has(&h, "bob", Role::Following, "alice"));
}

#[tokio::test]
async fn undoing_a_request_withdraws_it_in_both_pods() {
    let h = harness().await;
    h.set_locked("alice", true);
    let id = follow(&h, "bob", "alice").await;
    assert!(has(&h, "alice", Role::Pending, "bob") && has(&h, "bob", Role::Requested, "alice"));
    h.publish_solid("bob", "bob", &json!({"type": "Undo", "object": id}))
        .await;
    assert!(!has(&h, "alice", Role::Pending, "bob"));
    assert!(!has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn an_undo_reaches_the_followee_even_when_they_do_not_follow_back() {
    // The Undo's object is bob's own Follow id, which names bob's host; it
    // used to resolve to bob's own inbox.
    let h = harness().await;
    let id = follow(&h, "bob", "alice").await;
    h.publish_solid("bob", "bob", &json!({"type": "Undo", "object": id}))
        .await;
    let undos = brolly_activitypub::inbox::timeline(
        &h.pod("alice").read_store(),
        &inbox_of("alice"),
        &["Undo"],
        10,
        None,
    );
    assert_eq!(undos.len(), 1);
}

#[tokio::test]
async fn nobody_can_undo_someone_elses_follow() {
    // Mallory forges bob's Undo, delivered as the server would. Alice follows
    // mallory, so it reaches alice as well as bob. Each side drops only the
    // Undo's own actor's edges, so bob's follow is safe either way; what
    // alice's check of whose Follow it is keeps is mallory's own follow of
    // her, which this Undo doesn't name.
    let h = harness().await;
    follow(&h, "alice", "mallory").await;
    follow(&h, "mallory", "alice").await;
    let id = follow(&h, "bob", "alice").await;
    let undo = json!({
        "type": "Undo",
        "id": format!("https://mallory.{BASE}/~/activities/{}", Uuid::new_v4()),
        "actor": actor("mallory"),
        "object": id,
    });
    let mallory = h.user("mallory").await;
    brolly_server::outbox::deliver(&h.state, &mallory, &actor("mallory"), &undo)
        .await
        .unwrap();
    let undos = brolly_activitypub::inbox::timeline(
        &h.pod("alice").read_store(),
        &inbox_of("alice"),
        &["Undo"],
        10,
        None,
    );
    assert_eq!(undos.len(), 1, "the forged Undo should have reached alice");
    assert!(has(&h, "alice", Role::Follower, "mallory"));
    assert!(has(&h, "alice", Role::Follower, "bob"));
    assert!(has(&h, "bob", Role::Following, "alice"));
}

// --- BR2: late answers, re-sends ----------------------------------------------

/// An answer from `from`, naming `follow`, delivered as the server would.
async fn answer(h: &Harness, from: &str, kind: &str, follow: &str) {
    let activity = json!({
        "type": kind,
        "id": format!("https://{from}.{BASE}/~/activities/{}", Uuid::new_v4()),
        "actor": actor(from),
        "object": follow,
    });
    let user = h.user(from).await;
    brolly_server::outbox::deliver(&h.state, &user, &actor(from), &activity)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_accept_from_someone_else_changes_nothing() {
    // Bob's Follow is real, but it went to alice: mallory can't accept it.
    let h = harness().await;
    h.set_locked("alice", true);
    let id = follow(&h, "bob", "alice").await;
    answer(&h, "mallory", "Accept", &id).await;
    assert!(!has(&h, "bob", Role::Following, "mallory"));
    assert!(!has(&h, "bob", Role::Following, "alice"));
    assert!(has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn an_accept_after_an_undo_does_not_restore_the_follow() {
    let h = harness().await;
    let id = follow(&h, "bob", "alice").await;
    h.publish_solid("bob", "bob", &json!({"type": "Undo", "object": id}))
        .await;
    answer(&h, "alice", "Accept", &id).await;
    assert!(!has(&h, "bob", Role::Following, "alice"));
}

#[tokio::test]
async fn a_late_accept_of_an_earlier_follow_is_ignored() {
    // Bob asked twice; alice holds the second request. An Accept of the
    // first must not make bob following while alice still holds him pending.
    let h = harness().await;
    h.set_locked("alice", true);
    let first = follow(&h, "bob", "alice").await;
    follow(&h, "bob", "alice").await;
    answer(&h, "alice", "Accept", &first).await;
    assert!(!has(&h, "bob", Role::Following, "alice"));
    assert!(has(&h, "bob", Role::Requested, "alice"));
}

/// After bob, already following alice, sends another Follow: one follow on
/// each side, and nothing left waiting.
fn assert_one_follow(h: &Harness) {
    let followers = follows::edges(
        &h.pod("alice").read_store(),
        &actor("alice"),
        Role::Follower,
    );
    assert_eq!(followers.len(), 1, "{followers:?}");
    assert!(!has(h, "alice", Role::Pending, "bob"));
    assert!(has(h, "bob", Role::Following, "alice"));
    assert!(!has(h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn a_follow_sent_again_while_following_stays_one_follow() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    follow(&h, "bob", "alice").await;
    assert_one_follow(&h);
}

#[tokio::test]
async fn a_follow_sent_again_to_a_locked_account_already_followed_is_accepted_at_once() {
    let h = harness().await;
    h.set_locked("alice", true);
    follow(&h, "bob", "alice").await;
    let (status, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/follow_requests/{}/authorize", h.account_id("bob")),
            "alice",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    follow(&h, "bob", "alice").await;
    assert_one_follow(&h);
}

#[tokio::test]
async fn a_reject_after_the_accept_leaves_the_follow_intact() {
    // A Reject answers a request. Once the follow is accepted there is no
    // request left to answer, so a late one changes nothing on either side.
    let h = harness().await;
    let id = follow(&h, "bob", "alice").await;
    answer(&h, "alice", "Reject", &id).await;
    assert!(has(&h, "bob", Role::Following, "alice"));
    assert!(has(&h, "alice", Role::Follower, "bob"));
}

// --- BR3: Mastodon endpoints ---------------------------------------------------

#[tokio::test]
async fn relationships_say_who_follows_whom() {
    let h = harness().await;
    h.set_locked("mallory", true);
    follow(&h, "bob", "alice").await; // accepted at once
    follow(&h, "alice", "mallory").await; // waits
    let ids = format!(
        "id[]={}&id[]={}",
        h.account_id("bob"),
        h.account_id("mallory")
    );
    let (status, body, _) = h
        .api(
            "GET",
            &format!("/api/v1/accounts/relationships?{ids}"),
            "alice",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let bob = &body[0];
    assert_eq!(bob["id"], h.account_id("bob"));
    assert_eq!(
        (
            bob["following"].clone(),
            bob["followed_by"].clone(),
            bob["requested"].clone()
        ),
        (json!(false), json!(true), json!(false))
    );
    let mallory = &body[1];
    assert_eq!(
        (mallory["following"].clone(), mallory["requested"].clone()),
        (json!(false), json!(true))
    );

    let (_, body, _) = h
        .api(
            "GET",
            &format!(
                "/api/v1/accounts/relationships?id[]={}",
                h.account_id("alice")
            ),
            "mallory",
            None,
        )
        .await;
    assert_eq!(body[0]["requested_by"], true);
}

#[tokio::test]
async fn following_through_the_api_publishes_a_follow() {
    let h = harness().await;
    let (status, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/accounts/{}/follow", h.account_id("alice")),
            "bob",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], h.account_id("alice"));
    assert_eq!(body["following"], true);
    assert!(has(&h, "alice", Role::Follower, "bob"));
}

#[tokio::test]
async fn following_a_locked_account_through_the_api_is_requested() {
    let h = harness().await;
    h.set_locked("alice", true);
    let (_, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/accounts/{}/follow", h.account_id("alice")),
            "bob",
            None,
        )
        .await;
    assert_eq!(
        (body["following"].clone(), body["requested"].clone()),
        (json!(false), json!(true))
    );
}

#[tokio::test]
async fn following_twice_sends_one_follow() {
    let h = harness().await;
    let path = format!("/api/v1/accounts/{}/follow", h.account_id("alice"));
    h.api("POST", &path, "bob", None).await;
    h.api("POST", &path, "bob", None).await;
    let follows = brolly_activitypub::inbox::timeline(
        &h.pod("alice").read_store(),
        &inbox_of("alice"),
        &["Follow"],
        10,
        None,
    );
    assert_eq!(follows.len(), 1);
}

#[tokio::test]
async fn unfollowing_through_the_api_undoes_the_follow() {
    let h = harness().await;
    h.api(
        "POST",
        &format!("/api/v1/accounts/{}/follow", h.account_id("alice")),
        "bob",
        None,
    )
    .await;
    let (status, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/accounts/{}/unfollow", h.account_id("alice")),
            "bob",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["following"], false);
    assert!(!has(&h, "alice", Role::Follower, "bob"));
    assert!(!has(&h, "bob", Role::Following, "alice"));
}

#[tokio::test]
async fn unfollowing_a_request_through_the_api_withdraws_it() {
    let h = harness().await;
    h.set_locked("alice", true);
    h.api(
        "POST",
        &format!("/api/v1/accounts/{}/follow", h.account_id("alice")),
        "bob",
        None,
    )
    .await;
    let (status, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/accounts/{}/unfollow", h.account_id("alice")),
            "bob",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["requested"], false);
    assert!(!has(&h, "alice", Role::Pending, "bob"));
    assert!(!has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn you_cannot_follow_yourself() {
    let h = harness().await;
    let (status, _, _) = h
        .api(
            "POST",
            &format!("/api/v1/accounts/{}/follow", h.account_id("bob")),
            "bob",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn unfollowing_a_legacy_follow_drops_both_sides() {
    // A follow recorded before BR5 has no Follow id to Undo.
    let h = harness().await;
    let since = "2026-01-01T00:00:00.000000000Z";
    h.pod("bob")
        .write(|w| {
            follows::put(
                w,
                &actor("bob"),
                Role::Following,
                &actor("alice"),
                since,
                None,
            )
        })
        .unwrap();
    h.pod("alice")
        .write(|w| {
            follows::put(
                w,
                &actor("alice"),
                Role::Follower,
                &actor("bob"),
                since,
                None,
            )
        })
        .unwrap();
    let (status, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/accounts/{}/unfollow", h.account_id("alice")),
            "bob",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!has(&h, "bob", Role::Following, "alice"));
    assert!(!has(&h, "alice", Role::Follower, "bob"));
}

/// A GET on the apex with no credential.
async fn get_public(h: &Harness, path: &str) -> (StatusCode, Value, axum::http::HeaderMap) {
    h.send(
        Request::builder()
            .method("GET")
            .uri(path)
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn lookup_finds_a_member_by_handle() {
    let h = harness().await;
    for acct in ["alice", "@alice", &format!("alice@{BASE}")] {
        let (status, body, _) =
            get_public(&h, &format!("/api/v1/accounts/lookup?acct={acct}")).await;
        assert_eq!(status, StatusCode::OK, "{acct}");
        assert_eq!(body["id"], h.account_id("alice"));
    }
    let (status, _, _) =
        get_public(&h, "/api/v1/accounts/lookup?acct=alice@elsewhere.example").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "remote accounts wait for federation"
    );
    let (status, _, _) = get_public(&h, "/api/v1/accounts/lookup?acct=nobody").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // `lookup` is a literal segment, so it wins over `{id}` and is never read
    // as an account id.
    let (status, body, _) = get_public(&h, "/api/v1/accounts/lookup?acct=bob").await;
    assert_eq!(
        (status, body["username"].clone()),
        (StatusCode::OK, json!("bob"))
    );
}

#[tokio::test]
async fn follower_lists_are_newest_first_and_paged() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    follow(&h, "mallory", "alice").await;
    let (status, body, headers) = get_public(
        &h,
        &format!(
            "/api/v1/accounts/{}/followers?limit=1",
            h.account_id("alice")
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["username"], "mallory");
    let next = headers[header::LINK].to_str().unwrap();
    assert!(next.contains("rel=\"next\""), "{next}");
    let path = next.split('<').nth(1).unwrap().split('>').next().unwrap();
    let path = path.trim_start_matches(&format!("https://{BASE}"));
    let (_, body, headers) = get_public(&h, path).await;
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["username"], "bob");
    assert!(
        headers.get(header::LINK).is_none(),
        "the last page has no next"
    );

    let (_, body, _) = get_public(
        &h,
        &format!("/api/v1/accounts/{}/following", h.account_id("bob")),
    )
    .await;
    assert_eq!(body[0]["username"], "alice");
}

#[tokio::test]
async fn follows_and_requests_are_notifications() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    h.set_locked("alice", true);
    follow(&h, "mallory", "alice").await;
    let (status, body, _) = h.api("GET", "/api/v1/notifications", "alice", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let kinds: Vec<(String, String)> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|n| {
            (
                n["type"].as_str().unwrap().to_string(),
                n["account"]["username"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        kinds,
        vec![
            ("follow_request".into(), "mallory".into()),
            ("follow".into(), "bob".into())
        ]
    );
    assert!(body[0]["id"].is_string() && body[0]["created_at"].is_string());

    let (_, only, _) = h
        .api(
            "GET",
            "/api/v1/notifications?types[]=follow_request",
            "alice",
            None,
        )
        .await;
    assert_eq!(only.as_array().unwrap().len(), 1);
    assert_eq!(only[0]["type"], "follow_request");

    let (_, without, _) = h
        .api(
            "GET",
            "/api/v1/notifications?exclude_types[]=follow_request",
            "alice",
            None,
        )
        .await;
    assert_eq!(without.as_array().unwrap().len(), 1);
    assert_eq!(without[0]["type"], "follow");
}

#[tokio::test]
async fn notifications_need_a_session() {
    let h = harness().await;
    let (status, _, _) = get_public(&h, "/api/v1/notifications").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

// --- BR3: what Mastodon apps expect --------------------------------------------

impl Harness {
    /// A Mastodon bearer token for `username`, granted exactly `scopes`.
    async fn bearer(&self, username: &str, scopes: &str) -> String {
        let app = brolly_mastodon::oauth::register_app(
            &self.db.pool,
            "Phanpy",
            &["https://app.example/cb".into()],
            scopes,
            None,
        )
        .await
        .unwrap();
        brolly_mastodon::oauth::issue_token(
            &self.db.pool,
            &app.app.client_id,
            self.ids[username],
            scopes,
        )
        .await
        .unwrap()
    }

    /// Call the Mastodon API on the apex with a bearer token.
    async fn bearer_api(
        &self,
        method: &str,
        path: &str,
        token: &str,
    ) -> (StatusCode, Value, axum::http::HeaderMap) {
        self.send(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, BASE)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    async fn disable(&self, username: &str) {
        sqlx::query("UPDATE users SET status = 'disabled' WHERE username = $1")
            .bind(username)
            .execute(&self.db.pool)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn the_legacy_follow_scope_can_follow() {
    // Mastodon's `follow` predates `write:follows`, and apps still ask for it.
    let h = harness().await;
    let token = h.bearer("bob", "follow").await;
    let path = format!("/api/v1/accounts/{}/follow", h.account_id("alice"));
    let (status, body, _) = h.bearer_api("POST", &path, &token).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(has(&h, "alice", Role::Follower, "bob"));
}

#[tokio::test]
async fn following_needs_a_follow_scope() {
    let h = harness().await;
    let token = h.bearer("bob", "read").await;
    let path = format!("/api/v1/accounts/{}/follow", h.account_id("alice"));
    let (status, _, _) = h.bearer_api("POST", &path, &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(!has(&h, "alice", Role::Follower, "bob"));
}

#[tokio::test]
async fn notifications_need_a_read_scope() {
    let h = harness().await;
    let token = h.bearer("alice", "write").await;
    let (status, _, _) = h.bearer_api("GET", "/api/v1/notifications", &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let token = h.bearer("alice", "read:notifications").await;
    let (status, _, _) = h.bearer_api("GET", "/api/v1/notifications", &token).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_disabled_account_can_be_unfollowed_but_not_followed() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    h.disable("alice").await;
    let (status, body, _) = h
        .api(
            "POST",
            &format!("/api/v1/accounts/{}/unfollow", h.account_id("alice")),
            "bob",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["following"], false);
    assert!(!has(&h, "bob", Role::Following, "alice"));

    let (status, _, _) = h
        .api(
            "POST",
            &format!("/api/v1/accounts/{}/follow", h.account_id("alice")),
            "bob",
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!has(&h, "bob", Role::Requested, "alice"));
}

#[tokio::test]
async fn follower_lists_leave_out_the_disabled_and_the_waiting() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    follow(&h, "mallory", "alice").await;
    h.disable("bob").await;
    let names = |body: &Value| -> Vec<String> {
        body.as_array()
            .unwrap()
            .iter()
            .map(|a| a["username"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, body, _) = get_public(
        &h,
        &format!("/api/v1/accounts/{}/followers", h.account_id("alice")),
    )
    .await;
    assert_eq!(names(&body), vec!["mallory".to_string()], "bob is disabled");

    h.set_locked("mallory", true);
    follow(&h, "alice", "mallory").await;
    let (_, body, _) = get_public(
        &h,
        &format!("/api/v1/accounts/{}/followers", h.account_id("mallory")),
    )
    .await;
    assert_eq!(names(&body), Vec::<String>::new(), "alice is only pending");
}

#[tokio::test]
async fn an_undated_follow_is_a_notification_from_the_epoch() {
    // A follow recorded before BR5 has no time. It is still a follow.
    let h = harness().await;
    follow(&h, "mallory", "alice").await;
    h.pod("alice")
        .write(|w| {
            w.insert(&[oxigraph::model::Quad::new(
                oxigraph::model::NamedNode::new_unchecked(actor("alice")),
                oxigraph::model::NamedNode::new_unchecked(follows::AS_FOLLOWERS),
                oxigraph::model::NamedNode::new_unchecked(actor("bob")),
                oxigraph::model::NamedNode::new_unchecked(format!("{}#social", actor("alice"))),
            )])
        })
        .unwrap();
    let (status, body, _) = h.api("GET", "/api/v1/notifications", "alice", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 2, "{body}");
    let dated = body[0]["created_at"].as_str().unwrap();
    assert_eq!(body[0]["account"]["username"], "mallory");
    // Mastodon's format: milliseconds.
    assert_eq!((dated.len(), &dated[19..20]), (24, "."), "{dated}");
    assert!(dated.ends_with('Z'), "{dated}");
    assert_eq!(body[1]["account"]["username"], "bob");
    assert_eq!(body[1]["created_at"], "1970-01-01T00:00:00.000Z");
    assert!(
        body[1]["id"]
            .as_str()
            .unwrap()
            .starts_with("1970-01-01T00:00:00")
    );
}

#[tokio::test]
async fn notifications_page_by_id() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    follow(&h, "mallory", "alice").await;
    let page = |query: String| {
        let h = &h;
        async move {
            let (status, body, _) = h
                .api(
                    "GET",
                    &format!("/api/v1/notifications?{query}"),
                    "alice",
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body.as_array()
                .unwrap()
                .iter()
                .map(|n| {
                    (
                        n["id"].as_str().unwrap().to_string(),
                        n["account"]["username"].as_str().unwrap().to_string(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    let encode = |id: &str| form_urlencoded::byte_serialize(id.as_bytes()).collect::<String>();

    let first = page("limit=1".into()).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].1, "mallory");
    let next = page(format!("limit=1&max_id={}", encode(&first[0].0))).await;
    assert_eq!(
        next.iter().map(|n| n.1.as_str()).collect::<Vec<_>>(),
        ["bob"]
    );
    let after = page(format!("max_id={}", encode(&next[0].0))).await;
    assert!(after.is_empty(), "{after:?}");

    // Newer than bob's: since_id gives the newest, min_id the nearest.
    let newer = page(format!("since_id={}", encode(&next[0].0))).await;
    assert_eq!(
        newer.iter().map(|n| n.1.as_str()).collect::<Vec<_>>(),
        ["mallory"]
    );
    let newest = page("limit=1&since_id=0".into()).await;
    assert_eq!(newest[0].1, "mallory");
    let nearest = page("limit=1&min_id=0".into()).await;
    assert_eq!(nearest[0].1, "bob");
}

// --- BR6: export and CORS --------------------------------------------------------

#[tokio::test]
async fn the_export_carries_the_social_graph() {
    let h = harness().await;
    follow(&h, "bob", "alice").await;
    let cookie = h.login("alice").await;
    let response = h
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/account/export")
                .header(header::HOST, BASE)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // The graph is the archive's `pod.nq`.
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).expect("a zip");
    let mut body = String::new();
    std::io::Read::read_to_string(&mut archive.by_name("pod.nq").unwrap(), &mut body).unwrap();
    assert!(
        body.contains(&format!("<{}#social>", actor("alice"))),
        "the #social graph is missing: {body}"
    );
    assert!(
        body.contains("https://brolly.id/ns#followerSince"),
        "follow times are missing: {body}"
    );
}

/// A browser app (Tasks) reads relationships and follows people with a Solid
/// token and its proof: `authorization` and `dpop` aren't on the CORS
/// safelist, so both the read and the write are preflighted.
#[tokio::test]
async fn a_browser_app_may_call_the_social_api() {
    let h = harness().await;
    let follow = format!("/api/v1/accounts/{}/follow", h.account_id("alice"));
    for (method, path) in [
        ("GET", "/api/v1/accounts/relationships"),
        ("POST", follow.as_str()),
    ] {
        let (_, _, headers) = h
            .send(
                Request::builder()
                    .method("OPTIONS")
                    .uri(path)
                    .header(header::HOST, BASE)
                    .header(header::ORIGIN, "https://tasks.example")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, method)
                    .header(
                        header::ACCESS_CONTROL_REQUEST_HEADERS,
                        "authorization, dpop",
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(
            headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://tasks.example",
            "{method} {path}"
        );
        let methods = headers[header::ACCESS_CONTROL_ALLOW_METHODS]
            .to_str()
            .unwrap();
        assert!(methods.contains(method), "{method} {path}: {methods}");
        let allowed = headers[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        assert!(
            allowed.contains("dpop") && allowed.contains("authorization"),
            "{method} {path}: {allowed}"
        );
    }
}
