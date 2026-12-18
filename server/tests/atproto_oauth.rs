//! ATProtocol OAuth, end to end.
//!
//! Three protocol requirements shape every assertion here, and they are the
//! reasons this is not just the Solid or Mastodon flow with different paths:
//!
//! * **PAR is mandatory** — the request is pushed and referenced by an opaque
//!   handle, so nothing meaningful travels through the browser.
//! * **DPoP is mandatory**, with the key pledged at push time, so the token is
//!   bound to a key the client committed to before consent was shown.
//! * **`client_id` is a URL** serving client metadata; there is no
//!   registration and no secret to leak.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use brolly_identity::db;
use brolly_server::client_metadata::{
    ClientLookup, Lookup, StaticClientDocuments, StaticClients, StaticDocuments,
};
use brolly_server::{AppState, app};
use http_body_util::BodyExt;
use p256::ecdsa::SigningKey;
use p256::ecdsa::signature::Signer;
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

const BASE: &str = "brolly.test";
const CLIENT: &str = "https://app.example/client-metadata.json";
const REDIRECT: &str = "https://app.example/cb";

/// The client every test here pushes as, registered the way production would
/// accept it: through `validate`, so it can't be a client production refuses.
fn app_example() -> StaticClients {
    brolly_server::client_metadata::StaticClients::default()
        .with(
            CLIENT,
            &serde_json::json!({
                "client_id": CLIENT,
                "client_name": "Example App",
                "redirect_uris": [REDIRECT],
                "scope": "atproto transition:generic",
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "application_type": "web",
                "dpop_bound_access_tokens": true,
            })
            .to_string(),
        )
        .expect("app.example's metadata validates")
}

struct Harness {
    db: brolly_test_support::TestDb,
    _dir: tempfile::TempDir,
    /// The instance's nonce secret, kept so tests can mint the nonces a real
    /// client would receive in a `DPoP-Nonce` header (stage 2, C).
    nonce_secret: [u8; 64],
    router: axum::Router,
}

async fn harness() -> Harness {
    harness_with(Arc::new(app_example())).await
}

async fn harness_with(
    clients: Arc<
        dyn ClientLookup<
                Document = brolly_atproto::client_metadata::ClientMetadata,
                Invalid = brolly_atproto::client_metadata::ClientError,
            >,
    >,
) -> Harness {
    harness_with_jwks(
        clients,
        Arc::new(StaticDocuments::<brolly_atproto::client_metadata::ClientJwks>::default()),
    )
    .await
}

/// The harness with both ATProto client lookups supplied (stage 2, F): the
/// metadata lookup, and the key-set lookup a `jwks_uri` client's assertions
/// verify against.
async fn harness_with_jwks(
    clients: Arc<
        dyn ClientLookup<
                Document = brolly_atproto::client_metadata::ClientMetadata,
                Invalid = brolly_atproto::client_metadata::ClientError,
            >,
    >,
    client_jwks: Arc<
        dyn ClientLookup<
                Document = brolly_atproto::client_metadata::ClientJwks,
                Invalid = brolly_atproto::client_metadata::ClientError,
            >,
    >,
) -> Harness {
    let db = brolly_test_support::postgres().await;
    db::MIGRATOR.run(&db.pool).await.expect("migrations");
    let dir = tempfile::tempdir().unwrap();
    let nonce_secret = brolly_identity::dpop::load_or_create_nonce_secret(&db.pool)
        .await
        .expect("nonce secret");
    let router = app(
        AppState {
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
            stores: std::sync::Arc::new(brolly_server::open_stores(dir.path(), 8, 60).unwrap()),
            provider_key: std::sync::Arc::new(
                brolly_solid::oidc::store::load_or_create_key(&db.pool)
                    .await
                    .expect("provider key"),
            ),
            instance_actor: std::sync::Arc::new(
                brolly_identity::instance::load_or_create(
                    &db.pool,
                    brolly_activitypub::keys::generate,
                )
                .await
                .expect("instance actor"),
            ),
            dpop_nonce_secret: nonce_secret,
            commits: tokio::sync::broadcast::channel(64).0,
            plc_client: None,
            appview: None,
            clients,
            client_jwks,
            solid_clients: std::sync::Arc::new(StaticClientDocuments::default()),
            // The remote path's lookups (spec 6, H5): empty here, as a fetch
            // that finds nothing would be — these tests never leave the
            // instance.
            issuer_discovery: std::sync::Arc::new(StaticDocuments::default()),
            issuer_jwks: std::sync::Arc::new(StaticDocuments::default()),
            webid_documents: std::sync::Arc::new(StaticDocuments::default()),
        },
        "server/static",
    );
    Harness {
        db,
        _dir: dir,
        nonce_secret,
        router,
    }
}

struct Reply {
    status: StatusCode,
    body: String,
    location: Option<String>,
    cookies: Vec<String>,
    /// The `DPoP-Nonce` a response hands out (stage 2, C) — `None` when the
    /// response carries no nonce, which is itself an assertion the tests make.
    dpop_nonce: Option<String>,
}

impl Reply {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("expected JSON, got {}: {e}", self.body))
    }
    fn redirect_params(&self) -> std::collections::HashMap<String, String> {
        let location = self.location.as_deref().expect("a Location header");
        let query = location.split_once('?').map(|(_, q)| q).unwrap_or("");
        form_urlencoded::parse(query.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }
}

async fn send(h: &Harness, request: Request<Body>) -> Reply {
    let response = h.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let cookies = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let dpop_nonce = response
        .headers()
        .get("dpop-nonce")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    Reply {
        status,
        body,
        location,
        cookies,
        dpop_nonce,
    }
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// The nonce a real client would have received in a `DPoP-Nonce` header
/// (stage 2, C): the current bucket's value for this harness's secret.
fn nonce(h: &Harness) -> String {
    brolly_identity::dpop::current_nonce(&h.nonce_secret, now())
}

/// A DPoP proof, as a real client produces one. `None` for the nonce omits
/// the claim — the shape a client that has not yet done the nonce dance
/// presents, and the shape the endpoints must answer `use_dpop_nonce` to.
fn proof(
    key: &SigningKey,
    method: &str,
    url: &str,
    ath: Option<&str>,
    nonce: Option<&str>,
) -> String {
    let sec1 = key.verifying_key().to_sec1_bytes();
    let header = serde_json::json!({
        "alg": "ES256", "typ": "dpop+jwt",
        "jwk": {"kty": "EC", "crv": "P-256",
                "x": B64.encode(&sec1[1..33]), "y": B64.encode(&sec1[33..65])},
    });
    let mut claims = serde_json::json!({
        "htm": method, "htu": url,
        "jti": uuid::Uuid::new_v4().to_string(), "iat": now(),
    });
    if let Some(ath) = ath {
        claims["ath"] = serde_json::Value::String(ath.to_string());
    }
    if let Some(nonce) = nonce {
        claims["nonce"] = serde_json::Value::String(nonce.to_string());
    }
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    format!("{signed}.{}", B64.encode(signature.to_bytes()))
}

fn client_key() -> SigningKey {
    SigningKey::from_slice(&[11u8; 32]).unwrap()
}

fn pkce() -> (String, String) {
    let verifier = "a-high-entropy-value-for-the-atproto-oauth-flow-tests".to_string();
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// A PKCE pair with a challenge no other push has spent — for tests that push
/// more than once, since a `code_challenge` is single-use within 24 hours
/// (stage 2, H) and [`pkce`]'s fixed pair is not.
fn fresh_pkce() -> (String, String) {
    let verifier = format!(
        "a-high-entropy-value-for-the-atproto-oauth-flow-tests-{}",
        uuid::Uuid::new_v4()
    );
    let challenge = B64.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn urlencode(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn push(h: &Harness, key: &SigningKey, challenge: &str) -> Reply {
    let dpop = proof(
        key,
        "POST",
        &format!("https://{BASE}/oauth/atproto/par"),
        None,
        Some(&nonce(h)),
    );
    push_with_proof(h, &dpop, challenge).await
}

/// PAR with a proof the caller supplies, so a test can present one twice.
async fn push_with_proof(h: &Harness, dpop: &str, challenge: &str) -> Reply {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", CLIENT)
        .append_pair("redirect_uri", REDIRECT)
        .append_pair("response_type", "code")
        .append_pair("scope", "atproto transition:generic")
        .append_pair("state", "client-state")
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();

    send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/par")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("DPoP", dpop)
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

/// PAR with exactly these form fields, signed by the test client's key.
async fn par_with(h: &Harness, fields: &[(&str, &str)]) -> Reply {
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (name, value) in fields {
        form.append_pair(name, value);
    }
    send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/par")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &client_key(),
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/par"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(form.finish()))
            .unwrap(),
    )
    .await
}

/// The consent screen for a pushed request, as a logged-in member sees it.
async fn consent_page(h: &Harness, client_id: &str, request_uri: &str, cookie: &str) -> Reply {
    send(
        h,
        Request::builder()
            .uri(format!(
                "/oauth/atproto/authorize?client_id={}&request_uri={}",
                urlencode(client_id),
                urlencode(request_uri)
            ))
            .header(header::HOST, BASE)
            .header(header::COOKIE, cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// Counts lookups. Defined here so the production types carry no counters.
struct CountingClients {
    inner: StaticClients,
    lookups: Arc<AtomicUsize>,
}

impl ClientLookup for CountingClients {
    type Document = brolly_atproto::client_metadata::ClientMetadata;
    type Invalid = brolly_atproto::client_metadata::ClientError;

    fn fetch<'a>(&'a self, url: &'a url::Url) -> Lookup<'a, Self::Document, Self::Invalid> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        self.inner.fetch(url)
    }
}

async fn a_logged_in_member(h: &Harness) -> String {
    logged_in_as(h, "alice").await
}

/// A member logged in by name — the `login_hint` tests need someone logged in
/// *as the wrong member* (2, H).
async fn logged_in_as(h: &Harness, username: &str) -> String {
    db::create_user(
        &h.db.pool,
        username,
        Some(&format!("{username}@example.com")),
        "correct-horse-battery-staple",
        "member",
    )
    .await
    .unwrap();
    let reply = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/login")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "username={username}&password=correct-horse-battery-staple"
            )))
            .unwrap(),
    )
    .await;
    reply.cookies[0].split(';').next().unwrap().to_string()
}

fn request_token(html: &str) -> String {
    let marker = r#"name="request" value=""#;
    let start = html
        .find(marker)
        .unwrap_or_else(|| panic!("no token in {html}"))
        + marker.len();
    html[start..].split('"').next().unwrap().to_string()
}

/// A refresh request as a client sends one — the shape every anchored-session
/// test presents (2, G).
async fn refresh(h: &Harness, key: &p256::ecdsa::SigningKey, token: &str) -> Reply {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", token)
        .append_pair("client_id", CLIENT)
        .finish();
    send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await
}

/// Move a session's anchor back in time — the test's stand-in for the passage
/// of days (2, G). The anchor is the session's property, so every row of it
/// moves together.
async fn anchor_days_ago(h: &Harness, days: i32) {
    sqlx::query("UPDATE atproto_tokens SET anchored_at = now() - make_interval(days => $1)")
        .bind(days)
        .execute(&h.db.pool)
        .await
        .unwrap();
}

/// The whole flow, returning the token response.
async fn full_flow(h: &Harness, key: &SigningKey) -> serde_json::Value {
    let (verifier, challenge) = pkce();
    let pushed = push(h, key, &challenge).await;
    assert_eq!(pushed.status, StatusCode::CREATED, "par: {}", pushed.body);
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();

    let cookie = a_logged_in_member(h).await;
    let consent = send(
        h,
        Request::builder()
            .uri(format!(
                "/oauth/atproto/authorize?client_id={}&request_uri={}",
                urlencode(CLIENT),
                urlencode(&request_uri)
            ))
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        consent.status,
        StatusCode::OK,
        "authorize: {}",
        consent.body
    );

    let decision = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/authorize")
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "request={}&decision=allow",
                urlencode(&request_token(&consent.body))
            )))
            .unwrap(),
    )
    .await;
    let code = decision.redirect_params()["code"].clone();

    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", &code)
        .append_pair("redirect_uri", REDIRECT)
        .append_pair("client_id", CLIENT)
        .append_pair("code_verifier", &verifier)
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
                proof(
                    key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(token.status, StatusCode::OK, "token: {}", token.body);
    token.json()
}

// --- discovery ---------------------------------------------------------------------

#[tokio::test]
async fn the_metadata_advertises_mounted_endpoints_and_mandatory_par() {
    let h = harness().await;
    let reply = send(
        &h,
        Request::builder()
            .uri("/.well-known/oauth-authorization-server")
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let doc = reply.json();

    assert_eq!(doc["require_pushed_authorization_requests"], true);
    assert_eq!(doc["dpop_signing_alg_values_supported"][0], "ES256");
    assert_eq!(doc["code_challenge_methods_supported"][0], "S256");
    // The two fields the draft's consumers read before their first PAR (2,
    // E): the `iss` the redirect already emits, and the one
    // client-authentication algorithm the profile requires.
    assert_eq!(doc["authorization_response_iss_parameter_supported"], true);
    assert_eq!(
        doc["token_endpoint_auth_signing_alg_values_supported"],
        serde_json::json!(["ES256"])
    );
    // What PAR enforces is what the metadata advertises (2, E): one constant,
    // so the two cannot drift.
    assert_eq!(
        doc["scopes_supported"],
        serde_json::json!(["atproto", "transition:generic"])
    );

    // Every advertised endpoint must actually answer (ADR 0008).
    for key in [
        "authorization_endpoint",
        "token_endpoint",
        "pushed_authorization_request_endpoint",
    ] {
        let url = doc[key].as_str().unwrap_or_else(|| panic!("{key} missing"));
        let path = url.strip_prefix(&format!("https://{BASE}")).unwrap();
        let reply = send(
            &h,
            Request::builder()
                .uri(path)
                .header(header::HOST, BASE)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_ne!(
            reply.status,
            StatusCode::NOT_FOUND,
            "{path} is advertised but not mounted"
        );
    }
}

// --- PAR ---------------------------------------------------------------------------

#[tokio::test]
async fn a_pushed_request_yields_an_opaque_handle() {
    let h = harness().await;
    let (_, challenge) = pkce();
    let reply = push(&h, &client_key(), &challenge).await;

    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
    let uri = reply.json()["request_uri"].as_str().unwrap().to_string();
    assert!(
        uri.starts_with("urn:ietf:params:oauth:request_uri:"),
        "expected an RFC 9126 URN, got {uri}"
    );
    // The point of PAR: nothing meaningful is in the handle itself.
    assert!(!uri.contains(REDIRECT));
    assert!(!uri.contains(&challenge));
}

#[tokio::test]
async fn a_pushed_request_requires_a_dpop_proof() {
    // The key is pledged here, so the token can be bound to it later.
    let h = harness().await;
    let (_, challenge) = pkce();
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", CLIENT)
        .append_pair("redirect_uri", REDIRECT)
        .append_pair("response_type", "code")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();

    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/par")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "invalid_dpop_proof");
}

#[tokio::test]
async fn a_proof_without_a_nonce_gets_use_dpop_nonce_and_a_fresh_one() {
    // The AS-side dance (stage 2, C): the 400 names the retry and carries the
    // nonce to retry with, and the retry succeeds. RFC 9449's own flow, which
    // every client is required to be resilient to — a first proof without a
    // nonce is how every session starts against a server it hasn't seen.
    let h = harness().await;
    let key = client_key();
    let (_, challenge) = pkce();

    let bare = proof(
        &key,
        "POST",
        &format!("https://{BASE}/oauth/atproto/par"),
        None,
        None,
    );
    let refused = push_with_proof(&h, &bare, &challenge).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(refused.json()["error"], "use_dpop_nonce");
    let fresh = refused
        .dpop_nonce
        .as_deref()
        .expect("the refusal carries the nonce to retry with");
    // The handed-out nonce is one this instance's secret produced.
    assert_eq!(fresh, nonce(&h));

    // The retry, with the nonce in the proof's claim, is the same session.
    let retry = proof(
        &key,
        "POST",
        &format!("https://{BASE}/oauth/atproto/par"),
        None,
        Some(fresh),
    );
    let pushed = push_with_proof(&h, &retry, &challenge).await;
    assert_eq!(pushed.status, StatusCode::CREATED, "{}", pushed.body);
    // The 201 carries the nonce too (stage 2, C): the profile's own flow, so a
    // client that never meets a refusal stays current anyway.
    assert!(pushed.dpop_nonce.is_some());
}

#[tokio::test]
async fn a_nonce_two_buckets_old_is_refused_at_par() {
    // One stale generation is the in-flight allowance; two is a refusal, and
    // the refusal is the nonce dance again — not a generic bad proof.
    let h = harness().await;
    let key = client_key();
    let (_, challenge) = pkce();
    let stale = brolly_identity::dpop::current_nonce(
        &h.nonce_secret,
        now() - 2 * brolly_identity::dpop::NONCE_BUCKET_SECONDS,
    );

    let proof_with_it = proof(
        &key,
        "POST",
        &format!("https://{BASE}/oauth/atproto/par"),
        None,
        Some(&stale),
    );
    let reply = push_with_proof(&h, &proof_with_it, &challenge).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "use_dpop_nonce");
    assert!(reply.dpop_nonce.is_some(), "the retry nonce is attached");
}

#[tokio::test]
async fn a_nonce_from_a_foreign_secret_is_refused_at_par() {
    // Only this instance's secret produces the values it accepts — a nonce
    // from another server (or a client's guess) is the dance, not a pass.
    let h = harness().await;
    let key = client_key();
    let (_, challenge) = pkce();
    let foreign = brolly_identity::dpop::current_nonce(&[0xAB; 64], now());

    let proof_with_it = proof(
        &key,
        "POST",
        &format!("https://{BASE}/oauth/atproto/par"),
        None,
        Some(&foreign),
    );
    let reply = push_with_proof(&h, &proof_with_it, &challenge).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "use_dpop_nonce");
}

#[tokio::test]
async fn a_client_id_that_is_not_a_fetchable_url_is_refused() {
    // Without a fetchable metadata document there is nothing to hold the
    // client to its declared redirect URIs.
    let h = harness().await;
    let (_, challenge) = pkce();
    let key = client_key();
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", "urn:uuid:not-a-url")
        .append_pair("redirect_uri", REDIRECT)
        .append_pair("response_type", "code")
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();

    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/par")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/par"),
                    None,
                    Some(&nonce(&h)),
                ),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "invalid_client");
}

#[tokio::test]
async fn an_unknown_client_is_refused_without_saying_why_it_could_not_be_reached() {
    // Every unreachable client gets the same words, so PAR can't be used to
    // find out which internal hosts exist or answer.
    let h = harness().await;
    let (_, challenge) = pkce();
    let reply = par_with(
        &h,
        &[
            ("client_id", "https://unknown.example/client-metadata.json"),
            ("redirect_uri", "https://unknown.example/cb"),
            ("response_type", "code"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");
    assert_eq!(
        reply.json()["error_description"],
        "client metadata could not be retrieved"
    );
}

#[tokio::test]
async fn an_undeclared_redirect_uri_is_refused_without_redirecting() {
    // Hole 3: this is where the code used to go.
    let h = harness().await;
    let (_, challenge) = pkce();
    let reply = par_with(
        &h,
        &[
            ("client_id", CLIENT),
            ("redirect_uri", "https://evil.example/cb"),
            ("response_type", "code"),
            ("scope", "atproto"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_request");
    assert!(reply.location.is_none(), "a refusal never redirects");
}

#[tokio::test]
async fn a_scope_without_atproto_is_refused() {
    let h = harness().await;
    let (_, challenge) = pkce();
    let reply = par_with(
        &h,
        &[
            ("client_id", CLIENT),
            ("redirect_uri", REDIRECT),
            ("response_type", "code"),
            ("scope", "transition:generic"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_scope");
}

#[tokio::test]
async fn a_scope_the_client_did_not_declare_is_refused() {
    let h = harness().await;
    let (_, challenge) = pkce();
    let reply = par_with(
        &h,
        &[
            ("client_id", CLIENT),
            ("redirect_uri", REDIRECT),
            ("response_type", "code"),
            ("scope", "atproto transition:chat.bsky"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_scope");
}

#[tokio::test]
async fn a_loopback_client_id_naming_an_external_redirect_is_refused() {
    let h = harness().await;
    let (_, challenge) = pkce();
    let reply = par_with(
        &h,
        &[
            (
                "client_id",
                "http://localhost?redirect_uri=https%3A%2F%2Fevil.example%2Fcb",
            ),
            ("redirect_uri", "https://evil.example/cb"),
            ("response_type", "code"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");
    assert!(reply.location.is_none());
}

#[tokio::test]
async fn a_request_missing_pkce_is_refused_before_any_lookup() {
    // The request's own checks cost nothing; a fetch costs up to five seconds
    // and a request to someone else's server.
    let lookups = Arc::new(AtomicUsize::new(0));
    let h = harness_with(Arc::new(CountingClients {
        inner: app_example(),
        lookups: lookups.clone(),
    }))
    .await;

    let reply = par_with(
        &h,
        &[
            ("client_id", CLIENT),
            ("redirect_uri", REDIRECT),
            ("response_type", "code"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "invalid_request");
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        0,
        "refused before the lookup"
    );

    // And the counter isn't vacuous: a complete request does look the client up.
    let (_, challenge) = pkce();
    let pushed = push(&h, &client_key(), &challenge).await;
    assert_eq!(pushed.status, StatusCode::CREATED, "{}", pushed.body);
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_consent_screen_names_the_client_by_its_host() {
    // Not its self-asserted client_name: brolly has no list of vetted clients
    // (S5). The full client_id is still shown as the requester.
    let h = harness().await;
    let (_, challenge) = pkce();
    let pushed = push(&h, &client_key(), &challenge).await;
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();
    let cookie = a_logged_in_member(&h).await;

    let consent = consent_page(&h, CLIENT, &request_uri, &cookie).await;
    assert_eq!(consent.status, StatusCode::OK, "{}", consent.body);
    assert!(
        consent.body.contains("Authorise app.example"),
        "{}",
        consent.body
    );
    assert!(!consent.body.contains("Authorise https://"));
    assert!(
        !consent.body.contains("Example App"),
        "client_name is not shown"
    );
    assert!(
        consent.body.contains("client-metadata.json"),
        "the full client_id still appears"
    );
}

#[tokio::test]
async fn a_loopback_client_needs_no_metadata_and_is_named_as_development() {
    let h = harness().await;
    let (_, challenge) = pkce();
    let client = "http://localhost?redirect_uri=http%3A%2F%2F127.0.0.1%2Fcallback&scope=atproto";
    let pushed = par_with(
        &h,
        &[
            ("client_id", client),
            ("redirect_uri", "http://127.0.0.1:52431/callback"),
            ("response_type", "code"),
            ("scope", "atproto"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .await;
    assert_eq!(pushed.status, StatusCode::CREATED, "{}", pushed.body);
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();
    let cookie = a_logged_in_member(&h).await;

    let consent = consent_page(&h, client, &request_uri, &cookie).await;
    assert_eq!(consent.status, StatusCode::OK, "{}", consent.body);
    assert!(
        consent.body.contains("Authorise localhost (development)"),
        "{}",
        consent.body
    );
}

#[tokio::test]
async fn a_loopback_redirect_uri_not_in_canonical_form_is_refused() {
    // A loopback redirect matches after URL parsing, which strips tabs and
    // newlines. The string stored, put in Location and compared at the token
    // endpoint must be the one that was checked, so only the canonical form
    // is accepted.
    let h = harness().await;
    let (_, challenge) = pkce();
    let reply = par_with(
        &h,
        &[
            (
                "client_id",
                "http://localhost?redirect_uri=http%3A%2F%2F127.0.0.1%2Fcallback",
            ),
            ("redirect_uri", "http://127.0.0.1:52431/call\nback"),
            ("response_type", "code"),
            ("scope", "atproto"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_request");
    assert!(reply.location.is_none());
}

#[tokio::test]
async fn a_par_proof_is_good_for_one_request() {
    // PAR is where the key is pledged. A replayed proof would let anyone who
    // saw one push requests pledged to a key they don't hold.
    let h = harness().await;
    let key = client_key();
    let (_, challenge) = pkce();
    let dpop = proof(
        &key,
        "POST",
        &format!("https://{BASE}/oauth/atproto/par"),
        None,
        Some(&nonce(&h)),
    );

    let first = push_with_proof(&h, &dpop, &challenge).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);

    let replayed = push_with_proof(&h, &dpop, &challenge).await;
    assert_eq!(
        replayed.status,
        StatusCode::BAD_REQUEST,
        "{}",
        replayed.body
    );
    assert_eq!(replayed.json()["error"], "invalid_dpop_proof");

    // A fresh challenge for the fresh proof: the proof was the refused thing,
    // and the challenge must not become the second refusal (2, H spends one
    // per push).
    let (_, second) = pkce();
    let second = B64.encode(Sha256::digest(
        format!("{second}-a-second-verifier").as_bytes(),
    ));
    let fresh = push(&h, &key, &second).await;
    assert_eq!(fresh.status, StatusCode::CREATED, "{}", fresh.body);
}

#[tokio::test]
async fn authorize_without_par_is_refused() {
    // PAR is not optional here, and the error says which requirement was missed.
    let h = harness().await;
    let cookie = a_logged_in_member(&h).await;
    let reply = send(
        &h,
        Request::builder()
            .uri(format!(
                "/oauth/atproto/authorize?client_id={}&redirect_uri={}&response_type=code",
                urlencode(CLIENT),
                urlencode(REDIRECT)
            ))
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(
        reply.json()["error_description"]
            .as_str()
            .unwrap_or_default()
            .contains("PAR")
    );
}

// --- the full flow -------------------------------------------------------------------

#[tokio::test]
async fn a_client_gets_a_dpop_bound_token_pair() {
    let h = harness().await;
    let tokens = full_flow(&h, &client_key()).await;

    assert_eq!(
        tokens["token_type"], "DPoP",
        "a Bearer token_type would invite clients to drop the proof"
    );
    assert!(tokens["access_token"].as_str().is_some());
    assert!(tokens["refresh_token"].as_str().is_some());
    assert!(
        tokens["sub"]
            .as_str()
            .is_some_and(|s| s.starts_with("did:")),
        "clients read the subject DID straight off the token response"
    );
}

#[tokio::test]
async fn the_token_is_bound_to_the_key_that_pushed_the_request() {
    // Otherwise PAR's key pledge would be decorative: someone who intercepted
    // the code could redeem it with a key of their own.
    let h = harness().await;
    let key = client_key();
    let (verifier, challenge) = pkce();

    let pushed = push(&h, &key, &challenge).await;
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();
    let cookie = a_logged_in_member(&h).await;

    let consent = send(
        &h,
        Request::builder()
            .uri(format!(
                "/oauth/atproto/authorize?client_id={}&request_uri={}",
                urlencode(CLIENT),
                urlencode(&request_uri)
            ))
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let decision = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/authorize")
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "request={}&decision=allow",
                urlencode(&request_token(&consent.body))
            )))
            .unwrap(),
    )
    .await;
    let code = decision.redirect_params()["code"].clone();

    // A different key redeems the code.
    let thief = SigningKey::from_slice(&[99u8; 32]).unwrap();
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", &code)
        .append_pair("client_id", CLIENT)
        .append_pair("code_verifier", &verifier)
        .finish();
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &thief,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(&h)),
                ),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await;

    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "invalid_grant");
}

#[tokio::test]
async fn a_pushed_request_is_answerable_only_once() {
    let h = harness().await;
    let key = client_key();
    let (_, challenge) = pkce();
    let pushed = push(&h, &key, &challenge).await;
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();
    let cookie = a_logged_in_member(&h).await;

    let authorize_url = format!(
        "/oauth/atproto/authorize?client_id={}&request_uri={}",
        urlencode(CLIENT),
        urlencode(&request_uri)
    );
    let consent = send(
        &h,
        Request::builder()
            .uri(&authorize_url)
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let token = request_token(&consent.body);

    let answer = |token: String, cookie: String| {
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/authorize")
            .header(header::HOST, BASE)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "request={}&decision=allow",
                urlencode(&token)
            )))
            .unwrap()
    };

    let first = send(&h, answer(token.clone(), cookie.clone())).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER);

    let second = send(&h, answer(token, cookie)).await;
    assert_eq!(
        second.status,
        StatusCode::BAD_REQUEST,
        "one authorization per pushed request"
    );
}

#[tokio::test]
async fn declining_tells_the_client_and_preserves_state() {
    let h = harness().await;
    let key = client_key();
    let (_, challenge) = pkce();
    let pushed = push(&h, &key, &challenge).await;
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();
    let cookie = a_logged_in_member(&h).await;

    let consent = send(
        &h,
        Request::builder()
            .uri(format!(
                "/oauth/atproto/authorize?client_id={}&request_uri={}",
                urlencode(CLIENT),
                urlencode(&request_uri)
            ))
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/authorize")
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "request={}&decision=deny",
                urlencode(&request_token(&consent.body))
            )))
            .unwrap(),
    )
    .await;

    let params = reply.redirect_params();
    assert_eq!(params["error"], "access_denied");
    assert_eq!(params["state"], "client-state");
    assert!(!params.contains_key("code"));
}

#[tokio::test]
async fn a_refresh_rotates_and_the_old_token_dies() {
    let h = harness().await;
    let key = client_key();
    let tokens = full_flow(&h, &key).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();

    let request = |token: &str| {
        let body = form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "refresh_token")
            .append_pair("refresh_token", token)
            .append_pair("client_id", CLIENT)
            .finish();
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(&h)),
                ),
            )
            .body(Body::from(body))
            .unwrap()
    };

    let rotated = send(&h, request(&refresh)).await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.body);
    assert_ne!(rotated.json()["refresh_token"].as_str().unwrap(), refresh);

    let replayed = send(&h, request(&refresh)).await;
    assert_eq!(
        replayed.status,
        StatusCode::BAD_REQUEST,
        "a spent refresh token must not work twice"
    );
}

#[tokio::test]
async fn the_token_endpoint_answers_the_nonce_dance_too() {
    // The token endpoint shares `proof_thumbprint` with PAR, so the nonce
    // applies there too — the AS-side shape, the fresh nonce attached. This is
    // the endpoint an access-token expiry drives every client back to, so a
    // nonce that lapsed across the session's life is the common case.
    let h = harness().await;
    let key = client_key();
    let tokens = full_flow(&h, &key).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();

    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", &refresh)
        .append_pair("client_id", CLIENT)
        .finish();
    let bare = proof(
        &key,
        "POST",
        &format!("https://{BASE}/oauth/atproto/token"),
        None,
        None,
    );
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("DPoP", bare)
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "use_dpop_nonce");
    let fresh = reply
        .dpop_nonce
        .as_deref()
        .expect("the refusal carries the nonce to retry with");

    // The retry succeeds, and the 200 carries the nonce too (stage 2, C),
    // keeping the client current for the next round.
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "refresh_token")
        .append_pair("refresh_token", &refresh)
        .append_pair("client_id", CLIENT)
        .finish();
    let with_it = proof(
        &key,
        "POST",
        &format!("https://{BASE}/oauth/atproto/token"),
        None,
        Some(fresh),
    );
    let retry = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header("DPoP", with_it)
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(retry.status, StatusCode::OK, "{}", retry.body);
    assert!(retry.dpop_nonce.is_some(), "the 200 carries the nonce");
}

#[tokio::test]
async fn the_protected_resource_document_names_this_origin_alone() {
    // 2, E: the draft's requirements, both of them — `authorization_servers`
    // holds a single origin URL, no path, naming where OAuth happens. A client
    // that finds this document is told where to go, not left guessing at an AS
    // on some other host.
    let h = harness().await;
    let reply = send(
        &h,
        Request::builder()
            .uri("/.well-known/oauth-protected-resource")
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let doc = reply.json();

    assert_eq!(doc["resource"], format!("https://{BASE}"));
    let servers = doc["authorization_servers"]
        .as_array()
        .expect("authorization_servers is a list");
    assert_eq!(servers.len(), 1, "one authorization server: this origin");
    // Equal to `https://{BASE}` is the whole requirement: a bare origin, no
    // path — the draft rejects an origin URL with one.
    assert_eq!(servers[0], format!("https://{BASE}"));
}

#[tokio::test]
async fn a_scope_the_server_does_not_grant_is_refused_at_push() {
    // 2, E: requested ⊆ client-declared is not enough. A scope outside the
    // server's `scopes_supported` — `transition:email`, which the client
    // declares here — is refused `invalid_scope` at push time, not echoed in a
    // token response the metadata then lies about.
    let h = harness_with(Arc::new(
        brolly_server::client_metadata::StaticClients::default()
            .with(
                CLIENT,
                &serde_json::json!({
                    "client_id": CLIENT,
                    "client_name": "Example App",
                    "redirect_uris": [REDIRECT],
                    "scope": "atproto transition:generic transition:email",
                    "grant_types": ["authorization_code", "refresh_token"],
                    "response_types": ["code"],
                    "token_endpoint_auth_method": "none",
                    "application_type": "web",
                    "dpop_bound_access_tokens": true,
                })
                .to_string(),
            )
            .expect("app.example's metadata validates"),
    ))
    .await;

    let (_, challenge) = pkce();
    let reply = par_with(
        &h,
        &[
            ("client_id", CLIENT),
            ("redirect_uri", REDIRECT),
            ("response_type", "code"),
            ("scope", "atproto transition:email"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_scope");
}

#[tokio::test]
async fn a_code_challenge_is_good_for_one_push_a_day_long() {
    // 2, H: the profile's PKCE "must" — a challenge that already built one
    // session must not build another within 24 hours, so a
    // challenge-carrying interceptor gets nothing either.
    let h = harness().await;
    let (_, challenge) = pkce();
    let first = push(&h, &client_key(), &challenge).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);

    // A fresh proof, so the challenge is the refused thing here, not a
    // replayed jti.
    let second = push(&h, &client_key(), &challenge).await;
    assert_eq!(second.status, StatusCode::BAD_REQUEST, "{}", second.body);
    assert_eq!(second.json()["error"], "invalid_request");
}

#[tokio::test]
async fn a_login_hint_naming_another_member_redirects_to_login_never_consent() {
    // 2, H: the hint is the account the *client* bound the session to. A
    // member logged in as someone else never sees the consent screen — they
    // are sent to log in as the hinted account, the same `next` an anonymous
    // arrival gets. Consenting as someone else would only surface later as
    // the client's `sub` verification failure: a flow that completes and then
    // breaks, rather than one that never misleads.
    let h = harness().await;
    let (_, challenge) = pkce();
    let pushed = par_with(
        &h,
        &[
            ("client_id", CLIENT),
            ("redirect_uri", REDIRECT),
            ("response_type", "code"),
            ("scope", "atproto transition:generic"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("login_hint", "bob.brolly.test"),
        ],
    )
    .await;
    assert_eq!(pushed.status, StatusCode::CREATED, "{}", pushed.body);
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();

    // Alice is logged in; the hint names bob.
    let cookie = a_logged_in_member(&h).await;
    let reply = consent_page(&h, CLIENT, &request_uri, &cookie).await;
    assert_eq!(
        reply.status,
        StatusCode::SEE_OTHER,
        "never consent: {}",
        reply.body
    );
    let location = reply.location.expect("a redirect");
    assert!(
        location.starts_with("/login?"),
        "to login, not consent: {location}"
    );
    let next: std::collections::HashMap<String, String> =
        form_urlencoded::parse(location.split_once('?').unwrap().1.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
    assert_eq!(
        next["next"]
            .split_once('?')
            .expect("next is the authorize URL")
            .0,
        "/oauth/atproto/authorize",
        "the same next an anonymous arrival gets"
    );
}

#[tokio::test]
async fn a_login_hint_matching_any_identifier_form_consents() {
    // 2, H: any of the member's identifiers satisfies the hint — username,
    // handle, either DID, email.
    let h = harness().await;
    let cookie = a_logged_in_member(&h).await;
    let alice = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .expect("alice was created");
    // A member without a stored `did:plc` still has the derived `did:web` —
    // but the hint must match the stored form too, so give alice one.
    let did_plc = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa".to_string();
    db::set_did_plc(&h.db.pool, alice.id, &did_plc)
        .await
        .unwrap();
    let handle = format!("alice.{BASE}");

    for (i, hint) in [
        "alice".to_string(),
        handle.clone(),
        did_plc,
        format!("did:web:{handle}"),
        "alice@example.com".to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        // A distinct challenge per push — one challenge builds one session a
        // day (2, H).
        let challenge = B64.encode(Sha256::digest(
            format!("verifier-{i}-for-hint-{hint}").as_bytes(),
        ));
        let pushed = par_with(
            &h,
            &[
                ("client_id", CLIENT),
                ("redirect_uri", REDIRECT),
                ("response_type", "code"),
                ("scope", "atproto transition:generic"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("login_hint", hint.as_str()),
            ],
        )
        .await;
        assert_eq!(
            pushed.status,
            StatusCode::CREATED,
            "hint {hint}: {}",
            pushed.body
        );
        let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();
        let consent = consent_page(&h, CLIENT, &request_uri, &cookie).await;
        assert_eq!(
            consent.status,
            StatusCode::OK,
            "hint {hint} consents: {}",
            consent.body
        );
    }
}

#[tokio::test]
async fn a_public_refresh_past_two_weeks_from_anchored_at_is_refused() {
    // 2, G: the anchor caps overall session lifetime, which rotation alone
    // never could — the token itself has two weeks to run, and that launders
    // nothing.
    let h = harness().await;
    let key = client_key();
    let tokens = full_flow(&h, &key).await;
    let token = tokens["refresh_token"].as_str().unwrap().to_string();

    anchor_days_ago(&h, 15).await;
    let reply = refresh(&h, &key, &token).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_grant");
}

#[tokio::test]
async fn rotation_copies_the_anchor_forward_so_refreshing_launders_nothing() {
    // The iat-freshness lesson (identity/src/dpop.rs tests) applied to
    // sessions: a refresh token minted seconds ago still answers to the
    // anchor its session was born with (2, G).
    let h = harness().await;
    let key = client_key();
    let tokens = full_flow(&h, &key).await;
    let token = tokens["refresh_token"].as_str().unwrap().to_string();

    // The session started a fortnight less a day ago: inside the cap, so the
    // rotation is answered.
    anchor_days_ago(&h, 13).await;
    let anchor: time::OffsetDateTime =
        sqlx::query_scalar("SELECT anchored_at FROM atproto_tokens WHERE token_hash = $1")
            .bind(db::hash_secret(&token))
            .fetch_one(&h.db.pool)
            .await
            .unwrap();

    let rotated = refresh(&h, &key, &token).await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.body);
    let new_token = rotated.json()["refresh_token"]
        .as_str()
        .unwrap()
        .to_string();

    // The new pair carries the session's anchor forward, not `now()` — the
    // copy is the whole cap: without it, rotation makes the session
    // unlimited.
    let carried: time::OffsetDateTime =
        sqlx::query_scalar("SELECT anchored_at FROM atproto_tokens WHERE token_hash = $1")
            .bind(db::hash_secret(&new_token))
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    assert_eq!(carried, anchor, "rotation must not reset the anchor");

    // The anchor passes the cap. The new token is seconds old and fresh —
    // and that launders nothing.
    anchor_days_ago(&h, 15).await;
    let refused = refresh(&h, &key, &new_token).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(refused.json()["error"], "invalid_grant");
}

// --- confidential clients (stage 2, F) ---------------------------------------------

/// A second, confidential client: the metadata document a client with a key
/// pair publishes. Its `jwks` is built from the keys it will assert with, so
/// the signatures below really are its.
const CONFIDENTIAL: &str = "https://conf.example/client-metadata.json";
const CONFIDENTIAL_REDIRECT: &str = "https://conf.example/cb";

fn jwks_of(keys: &[SigningKey]) -> serde_json::Value {
    serde_json::json!({
        "keys": keys.iter().map(|key| {
            let sec1 = key.verifying_key().to_sec1_bytes();
            serde_json::json!({
                "kty": "EC", "crv": "P-256",
                "x": B64.encode(&sec1[1..33]),
                "y": B64.encode(&sec1[33..65]),
            })
        }).collect::<Vec<_>>()
    })
}

/// The key a confidential test client asserts with. A different key from
/// `client_key()`, the DPoP key: the client-key binding and the DPoP binding
/// are different bindings, and the two must not be confused for each other.
fn assertion_key() -> SigningKey {
    SigningKey::from_slice(&[22u8; 32]).unwrap()
}

fn second_assertion_key() -> SigningKey {
    SigningKey::from_slice(&[33u8; 32]).unwrap()
}

fn confidential_document(keys: &[SigningKey]) -> String {
    serde_json::json!({
        "client_id": CONFIDENTIAL,
        "client_name": "Confidential App",
        "redirect_uris": [CONFIDENTIAL_REDIRECT],
        "scope": "atproto transition:generic",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "private_key_jwt",
        "application_type": "web",
        "dpop_bound_access_tokens": true,
        "jwks": jwks_of(keys),
    })
    .to_string()
}

/// A client assertion as a confidential client produces one (stage 2, F):
/// ES256, aud = this server's issuer, iat, a fresh jti.
fn client_assertion(key: &SigningKey, jti: &str) -> String {
    assertion_for_audience(key, &format!("https://{BASE}"), jti, now())
}

fn assertion_for_audience(key: &SigningKey, aud: &str, jti: &str, iat: i64) -> String {
    let header = serde_json::json!({"alg": "ES256", "typ": "jwt"});
    let claims = serde_json::json!({"aud": aud, "iat": iat, "jti": jti});
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    format!("{signed}.{}", B64.encode(signature.to_bytes()))
}

fn assertion_fields(assertion: &str) -> Vec<(String, String)> {
    vec![
        (
            "client_assertion_type".to_string(),
            "urn:ietf:params:oauth:client-assertion-type:jwt-bearer".to_string(),
        ),
        ("client_assertion".to_string(), assertion.to_string()),
    ]
}

/// PAR for the confidential client, carrying an assertion — or, with `None`,
/// none at all, which is itself the thing under test.
async fn push_confidential(
    h: &Harness,
    challenge: &str,
    assertion: Option<&str>,
    extra: &[(String, String)],
) -> Reply {
    let mut fields = vec![
        ("client_id".to_string(), CONFIDENTIAL.to_string()),
        (
            "redirect_uri".to_string(),
            CONFIDENTIAL_REDIRECT.to_string(),
        ),
        ("response_type".to_string(), "code".to_string()),
        (
            "scope".to_string(),
            "atproto transition:generic".to_string(),
        ),
        ("state".to_string(), "client-state".to_string()),
        ("code_challenge".to_string(), challenge.to_string()),
        ("code_challenge_method".to_string(), "S256".to_string()),
    ];
    if let Some(assertion) = assertion {
        fields.extend(assertion_fields(assertion));
    }
    fields.extend(extra.iter().cloned());
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (name, value) in &fields {
        form.append_pair(name, value);
    }
    send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/par")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &client_key(),
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/par"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(form.finish()))
            .unwrap(),
    )
    .await
}

/// The consent and decision for a pushed confidential request, returning the
/// authorization code.
async fn consent_confidential(h: &Harness, request_uri: &str) -> String {
    let cookie = a_logged_in_member(h).await;
    let consent = send(
        h,
        Request::builder()
            .uri(format!(
                "/oauth/atproto/authorize?client_id={}&request_uri={}",
                urlencode(CONFIDENTIAL),
                urlencode(request_uri)
            ))
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        consent.status,
        StatusCode::OK,
        "authorize: {}",
        consent.body
    );
    let decision = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/authorize")
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!(
                "request={}&decision=allow",
                urlencode(&request_token(&consent.body))
            )))
            .unwrap(),
    )
    .await;
    decision.redirect_params()["code"].clone()
}

/// The code grant for the confidential client, carrying an assertion.
async fn token_confidential(
    h: &Harness,
    code: &str,
    verifier: &str,
    assertion: Option<&str>,
) -> Reply {
    let mut fields = vec![
        ("grant_type".to_string(), "authorization_code".to_string()),
        ("code".to_string(), code.to_string()),
        (
            "redirect_uri".to_string(),
            CONFIDENTIAL_REDIRECT.to_string(),
        ),
        ("client_id".to_string(), CONFIDENTIAL.to_string()),
        ("code_verifier".to_string(), verifier.to_string()),
    ];
    if let Some(assertion) = assertion {
        fields.extend(assertion_fields(assertion));
    }
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (name, value) in &fields {
        form.append_pair(name, value);
    }
    send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &client_key(),
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(form.finish()))
            .unwrap(),
    )
    .await
}

/// A confidential refresh, carrying an assertion.
async fn refresh_confidential(h: &Harness, token: &str, assertion: Option<&str>) -> Reply {
    let mut fields = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), token.to_string()),
        ("client_id".to_string(), CONFIDENTIAL.to_string()),
    ];
    if let Some(assertion) = assertion {
        fields.extend(assertion_fields(assertion));
    }
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (name, value) in &fields {
        form.append_pair(name, value);
    }
    send(
        h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &client_key(),
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(h)),
                ),
            )
            .body(Body::from(form.finish()))
            .unwrap(),
    )
    .await
}

/// The whole confidential flow: a push, a consent, and a code grant, each
/// carrying an assertion signed by `auth_key`.
async fn confidential_flow(h: &Harness, auth_key: &SigningKey) -> serde_json::Value {
    let (verifier, challenge) = pkce();
    let pushed = push_confidential(
        h,
        &challenge,
        Some(&client_assertion(
            auth_key,
            &uuid::Uuid::new_v4().to_string(),
        )),
        &[],
    )
    .await;
    assert_eq!(pushed.status, StatusCode::CREATED, "par: {}", pushed.body);
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();

    let code = consent_confidential(h, &request_uri).await;

    let token = token_confidential(
        h,
        &code,
        &verifier,
        Some(&client_assertion(
            auth_key,
            &uuid::Uuid::new_v4().to_string(),
        )),
    )
    .await;
    assert_eq!(token.status, StatusCode::OK, "token: {}", token.body);
    token.json()
}

/// A metadata lookup whose answer can change — the shape a key rotation looks
/// like from the server's side (stage 2, F) — and one that counts, so a test
/// can prove the refresh re-fetched rather than read a cached answer.
struct SwitchableClients {
    current: std::sync::Mutex<brolly_atproto::client_metadata::ClientMetadata>,
    lookups: Arc<AtomicUsize>,
}

impl SwitchableClients {
    fn holding(document: &str) -> (Arc<Self>, Arc<AtomicUsize>) {
        let id = brolly_atproto::client_metadata::parse_client_id(CONFIDENTIAL).unwrap();
        let metadata =
            brolly_atproto::client_metadata::validate(&id, "application/json", document.as_bytes())
                .unwrap();
        let lookups = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(Self {
                current: std::sync::Mutex::new(metadata),
                lookups: lookups.clone(),
            }),
            lookups,
        )
    }

    fn switch_to(&self, document: &str) {
        let id = brolly_atproto::client_metadata::parse_client_id(CONFIDENTIAL).unwrap();
        let metadata =
            brolly_atproto::client_metadata::validate(&id, "application/json", document.as_bytes())
                .unwrap();
        *self.current.lock().unwrap() = metadata;
    }
}

impl ClientLookup for SwitchableClients {
    type Document = brolly_atproto::client_metadata::ClientMetadata;
    type Invalid = brolly_atproto::client_metadata::ClientError;

    fn fetch<'a>(&'a self, _url: &'a url::Url) -> Lookup<'a, Self::Document, Self::Invalid> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let found = self.current.lock().unwrap().clone();
        Box::pin(std::future::ready(Ok(found)))
    }
}

#[tokio::test]
async fn a_confidential_client_must_carry_an_assertion_at_par() {
    let h = harness_with(Arc::new(
        brolly_server::client_metadata::StaticClients::default()
            .with(CONFIDENTIAL, &confidential_document(&[assertion_key()]))
            .expect("the confidential client's metadata validates"),
    ))
    .await;
    let (_verifier, challenge) = fresh_pkce();

    // No assertion fields at all.
    let reply = push_confidential(&h, &challenge, None, &[]).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");

    // The type without the JWT.
    let (_verifier, challenge) = fresh_pkce();
    let fields = vec![(
        "client_assertion_type".to_string(),
        "urn:ietf:params:oauth:client-assertion-type:jwt-bearer".to_string(),
    )];
    let reply = push_confidential(&h, &challenge, None, &fields).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");
}

#[tokio::test]
async fn a_public_client_pushing_an_assertion_is_refused() {
    // The asymmetry's other half (stage 2, F): an assertion is a credential
    // only a confidential client can have verified, so a public client
    // carrying one is refused rather than humored.
    let h = harness().await;
    let key = client_key();
    let (_verifier, challenge) = pkce();
    let assertion = client_assertion(&assertion_key(), &uuid::Uuid::new_v4().to_string());
    let mut fields = vec![
        ("client_id".to_string(), CLIENT.to_string()),
        ("redirect_uri".to_string(), REDIRECT.to_string()),
        ("response_type".to_string(), "code".to_string()),
        (
            "scope".to_string(),
            "atproto transition:generic".to_string(),
        ),
        ("code_challenge".to_string(), challenge.clone()),
        ("code_challenge_method".to_string(), "S256".to_string()),
    ];
    fields.extend(assertion_fields(&assertion));
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (name, value) in &fields {
        form.append_pair(name, value);
    }
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/par")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/par"),
                    None,
                    Some(&nonce(&h)),
                ),
            )
            .body(Body::from(form.finish()))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");
}

#[tokio::test]
async fn an_assertion_for_the_wrong_audience_or_with_a_stale_iat_is_refused() {
    let h = harness_with(Arc::new(
        brolly_server::client_metadata::StaticClients::default()
            .with(CONFIDENTIAL, &confidential_document(&[assertion_key()]))
            .expect("the confidential client's metadata validates"),
    ))
    .await;
    let key = assertion_key();

    let (_verifier, challenge) = fresh_pkce();
    let wrong_aud = assertion_for_audience(
        &key,
        "https://elsewhere.example",
        &uuid::Uuid::new_v4().to_string(),
        now(),
    );
    let reply = push_confidential(&h, &challenge, Some(&wrong_aud), &[]).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");

    let (_verifier, challenge) = fresh_pkce();
    let stale = assertion_for_audience(
        &key,
        &format!("https://{BASE}"),
        &uuid::Uuid::new_v4().to_string(),
        now() - 3600,
    );
    let reply = push_confidential(&h, &challenge, Some(&stale), &[]).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");
}

#[tokio::test]
async fn a_replayed_assertion_jti_is_refused() {
    // A jti is single-use (stage 2, F): the second push presenting the same
    // assertion — fresh DPoP proof and fresh challenge, so it is the jti
    // alone that is replayed — is refused.
    let h = harness_with(Arc::new(
        brolly_server::client_metadata::StaticClients::default()
            .with(CONFIDENTIAL, &confidential_document(&[assertion_key()]))
            .expect("the confidential client's metadata validates"),
    ))
    .await;
    let key = assertion_key();
    let assertion = client_assertion(&key, "one-time-only");

    let (_verifier, challenge) = fresh_pkce();
    let first = push_confidential(&h, &challenge, Some(&assertion), &[]).await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.body);

    let (_verifier, challenge) = fresh_pkce();
    let second = push_confidential(&h, &challenge, Some(&assertion), &[]).await;
    assert_eq!(second.status, StatusCode::BAD_REQUEST, "{}", second.body);
    assert_eq!(second.json()["error"], "invalid_client");
}

#[tokio::test]
async fn an_assertion_from_a_key_not_in_the_jwks_is_refused() {
    let h = harness_with(Arc::new(
        brolly_server::client_metadata::StaticClients::default()
            .with(CONFIDENTIAL, &confidential_document(&[assertion_key()]))
            .expect("the confidential client's metadata validates"),
    ))
    .await;
    let (_verifier, challenge) = pkce();
    let impostor = client_assertion(&second_assertion_key(), &uuid::Uuid::new_v4().to_string());
    let reply = push_confidential(&h, &challenge, Some(&impostor), &[]).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");
}

#[tokio::test]
async fn the_bound_key_must_reappear_at_the_token_endpoint() {
    // The session is bound to the client key (stage 2, F): the JWKS holds
    // two keys, the push asserts with the first, and the code grant asserts
    // with the second — a different key is a different client instance,
    // answered `invalid_grant`.
    let h = harness_with(Arc::new(
        brolly_server::client_metadata::StaticClients::default()
            .with(
                CONFIDENTIAL,
                &confidential_document(&[assertion_key(), second_assertion_key()]),
            )
            .expect("the confidential client's metadata validates"),
    ))
    .await;
    let key = assertion_key();

    let (verifier, challenge) = pkce();
    let pushed = push_confidential(
        &h,
        &challenge,
        Some(&client_assertion(&key, &uuid::Uuid::new_v4().to_string())),
        &[],
    )
    .await;
    assert_eq!(pushed.status, StatusCode::CREATED, "{}", pushed.body);
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();
    let code = consent_confidential(&h, &request_uri).await;

    let other = client_assertion(&second_assertion_key(), &uuid::Uuid::new_v4().to_string());
    let reply = token_confidential(&h, &code, &verifier, Some(&other)).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_grant");
}

#[tokio::test]
async fn a_public_client_presenting_an_assertion_at_the_token_endpoint_is_refused() {
    // The token endpoint's half of the asymmetry (stage 2, F): a public
    // session's refresh carries no assertion, and one is refused.
    let h = harness().await;
    let key = client_key();
    let tokens = full_flow(&h, &key).await;
    let token = tokens["refresh_token"].as_str().unwrap().to_string();

    let assertion = client_assertion(&assertion_key(), &uuid::Uuid::new_v4().to_string());
    let mut fields = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), token),
        ("client_id".to_string(), CLIENT.to_string()),
    ];
    fields.extend(assertion_fields(&assertion));
    let mut form = form_urlencoded::Serializer::new(String::new());
    for (name, value) in &fields {
        form.append_pair(name, value);
    }
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/oauth/atproto/token")
            .header(header::HOST, BASE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(
                "DPoP",
                proof(
                    &key,
                    "POST",
                    &format!("https://{BASE}/oauth/atproto/token"),
                    None,
                    Some(&nonce(&h)),
                ),
            )
            .body(Body::from(form.finish()))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "invalid_client");
}

#[tokio::test]
async fn a_confidential_refresh_rotates_with_an_assertion_and_lives_180_days_uncapped() {
    let h = harness_with(Arc::new(
        brolly_server::client_metadata::StaticClients::default()
            .with(CONFIDENTIAL, &confidential_document(&[assertion_key()]))
            .expect("the confidential client's metadata validates"),
    ))
    .await;
    let key = assertion_key();
    let tokens = confidential_flow(&h, &key).await;
    let token = tokens["refresh_token"].as_str().unwrap().to_string();

    // The refresh rows are born 180 days out, not two weeks (stage 2, F) —
    // read off the row the flow just wrote, so the TTL is the one issued,
    // not the one remembered.
    let ttl: f64 = sqlx::query_scalar(
        "SELECT extract(epoch from (expires_at - now())) \
         FROM atproto_tokens WHERE token_hash = $1 AND kind = 'refresh'",
    )
    .bind(db::hash_secret(&token))
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    assert!(
        ttl > 60.0 * 60.0 * 24.0 * 179.0 && ttl <= 60.0 * 60.0 * 24.0 * 180.0,
        "a confidential refresh token lives 180 days, not {ttl}"
    );

    // The session is uncapped: an anchor a month old — past the public
    // client's fortnight — still refreshes (G's anchor is the public
    // client's rule), and the rotation answers with a new pair.
    anchor_days_ago(&h, 30).await;
    let rotated = refresh_confidential(
        &h,
        &token,
        Some(&client_assertion(&key, &uuid::Uuid::new_v4().to_string())),
    )
    .await;
    assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.body);
    assert!(rotated.json()["refresh_token"].is_string());

    // The old refresh token is dead — rotation spent it — and the new one
    // carries the binding forward: `client_jkt` rides to the tokens (stage
    // 2, F).
    assert!(
        brolly_atproto::oauth::verify_token(&h.db.pool, "refresh", &token)
            .await
            .unwrap()
            .is_none(),
        "rotation must retire the refresh token it answered"
    );
    let bound: Option<String> = sqlx::query_scalar(
        "SELECT client_jkt FROM atproto_tokens WHERE kind = 'refresh' AND revoked_at IS NULL",
    )
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    assert!(
        bound.is_some(),
        "the rotated pair stays bound to the client key"
    );
}

#[tokio::test]
async fn a_refresh_after_the_key_left_the_jwks_revokes_the_session() {
    // The kill switch (stage 2, F): the metadata is re-fetched —
    // cache-bypassingly, which the counted third lookup proves — and the
    // session is revoked when the key it is bound to has left the JWKS.
    let (clients, lookups) = SwitchableClients::holding(&confidential_document(&[assertion_key()]));
    let h = harness_with(clients.clone()).await;
    let key = assertion_key();
    let tokens = confidential_flow(&h, &key).await;
    let refresh = tokens["refresh_token"].as_str().unwrap().to_string();
    let access = tokens["access_token"].as_str().unwrap().to_string();

    let lookups_before = lookups.load(Ordering::SeqCst);

    // The client removes the key: its JWKS now holds only another key, and
    // the session's bound key has left it.
    clients.switch_to(&confidential_document(&[second_assertion_key()]));

    let refused = refresh_confidential(
        &h,
        &refresh,
        Some(&client_assertion(&key, &uuid::Uuid::new_v4().to_string())),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(refused.json()["error"], "invalid_grant");

    // The re-fetch happened — one more lookup than the flow's push and code
    // grant made — so the refusal read the wire, not a cached answer.
    assert_eq!(
        lookups.load(Ordering::SeqCst),
        lookups_before + 1,
        "the refresh must re-fetch the client metadata"
    );

    // The session is revoked, not just refused: the access token the code
    // grant issued — never presented, never rotated — is dead too.
    assert!(
        brolly_atproto::oauth::verify_token(&h.db.pool, "access", &access)
            .await
            .unwrap()
            .is_none(),
        "a revoked session's access token must stop verifying immediately"
    );
}

#[tokio::test]
async fn the_metadata_advertises_private_key_jwt() {
    // The AS metadata change (stage 2, F): `none` is no longer the only
    // client-authentication method — the one thing the metadata test above
    // does not already assert.
    let h = harness().await;
    let reply = send(
        &h,
        Request::builder()
            .uri("/.well-known/oauth-authorization-server")
            .header(header::HOST, BASE)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    let doc = reply.json();
    assert_eq!(
        doc["token_endpoint_auth_methods_supported"],
        serde_json::json!(["none", "private_key_jwt"])
    );
}

#[tokio::test]
async fn a_confidential_client_via_jwks_uri_verifies_against_the_fetched_set() {
    // The `jwks_uri` half of the metadata rule (stage 2, F): the key set is
    // fetched through the same hardened transport as the metadata, and the
    // assertion verifies against what it serves.
    const JWKS_URI: &str = "https://conf.example/jwks.json";
    let document = serde_json::json!({
        "client_id": CONFIDENTIAL,
        "redirect_uris": [CONFIDENTIAL_REDIRECT],
        "scope": "atproto transition:generic",
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "private_key_jwt",
        "application_type": "web",
        "dpop_bound_access_tokens": true,
        "jwks_uri": JWKS_URI,
    })
    .to_string();
    let key = assertion_key();
    let set = brolly_atproto::client_metadata::ClientJwks::parse(
        "application/json",
        jwks_of(std::slice::from_ref(&key)).to_string().as_bytes(),
    )
    .unwrap();
    let h = harness_with_jwks(
        Arc::new(
            brolly_server::client_metadata::StaticClients::default()
                .with(CONFIDENTIAL, &document)
                .expect("the jwks_uri client's metadata validates"),
        ),
        Arc::new(brolly_server::client_metadata::StaticDocuments::default().with(JWKS_URI, set)),
    )
    .await;

    let (verifier, challenge) = pkce();
    let pushed = push_confidential(
        &h,
        &challenge,
        Some(&client_assertion(&key, &uuid::Uuid::new_v4().to_string())),
        &[],
    )
    .await;
    assert_eq!(pushed.status, StatusCode::CREATED, "{}", pushed.body);
    let request_uri = pushed.json()["request_uri"].as_str().unwrap().to_string();
    let code = consent_confidential(&h, &request_uri).await;
    let token = token_confidential(
        &h,
        &code,
        &verifier,
        Some(&client_assertion(&key, &uuid::Uuid::new_v4().to_string())),
    )
    .await;
    assert_eq!(token.status, StatusCode::OK, "{}", token.body);
}

#[tokio::test]
async fn the_atproto_oauth_surface_is_apex_only() {
    let h = harness().await;
    for (method, path) in [
        ("GET", "/.well-known/oauth-authorization-server"),
        ("GET", "/.well-known/oauth-protected-resource"),
        ("POST", "/oauth/atproto/par"),
        ("GET", "/oauth/atproto/authorize"),
        ("POST", "/oauth/atproto/token"),
    ] {
        let reply = send(
            &h,
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::HOST, format!("alice.{BASE}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::NOT_FOUND,
            "{path} answered on a member subdomain"
        );
    }
}
