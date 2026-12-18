//! The harness the Mastodon Tier 1 test files share (spec 2026-12-17):
//! an app over a fresh database and stores, with the Tier 1 switch named by
//! the test rather than read from the environment, so the feature tests run
//! in every combination of the other switches and the off tests prove the
//! off answers.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use brolly_identity::db;
use brolly_server::{AppState, app};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

pub const BASE: &str = "brolly.test";

pub struct Harness {
    pub db: brolly_test_support::TestDb,
    pub dir: std::sync::Arc<tempfile::TempDir>,
    pub router: axum::Router,
    pub state: AppState,
    pub stores: std::sync::Arc<brolly_store::StoreManager>,
}

/// The app with Tier 1 on.
pub async fn on() -> Harness {
    harness(true).await
}

/// The app with Tier 1 off: today's answers.
pub async fn off() -> Harness {
    harness(false).await
}

pub async fn harness(tier_1: bool) -> Harness {
    harness_with(tier_1, brolly_test_support::instance_moderation()).await
}

/// The app with both switches named by the test: Tier 1 and instance
/// moderation (spec 2026-12-18).
pub async fn harness_with(tier_1: bool, moderation: bool) -> Harness {
    harness_switched(Switches {
        tier_1,
        moderation,
        ..Switches::from_env()
    })
    .await
}

/// Every switch a harness names (spec 2026-12-18, S1).
#[derive(Debug, Clone, Copy)]
pub struct Switches {
    pub tier_1: bool,
    pub moderation: bool,
    pub tier_2: bool,
    pub streaming: bool,
    pub push: bool,
    pub bluesky: bool,
}

impl Switches {
    /// What the environment says, as before.
    pub fn from_env() -> Self {
        Switches {
            tier_1: brolly_test_support::mastodon_tier_1(),
            moderation: brolly_test_support::instance_moderation(),
            tier_2: brolly_test_support::mastodon_tier_2(),
            streaming: brolly_test_support::mastodon_streaming(),
            push: brolly_test_support::mastodon_push(),
            bluesky: brolly_test_support::bluesky_account(),
        }
    }

    /// Tier 1 and Tier 2 on, moderation from the environment, the rest off.
    pub fn tier_2() -> Self {
        Switches {
            tier_1: true,
            moderation: brolly_test_support::instance_moderation(),
            tier_2: true,
            streaming: false,
            push: false,
            bluesky: false,
        }
    }

    /// Tier 1 on, every Tiers 2–3 switch off: today's answers.
    pub fn off() -> Self {
        Switches {
            tier_1: true,
            moderation: brolly_test_support::instance_moderation(),
            tier_2: false,
            streaming: false,
            push: false,
            bluesky: false,
        }
    }
}

/// The app with every switch named by the test.
pub async fn harness_switched(switches: Switches) -> Harness {
    let Switches {
        tier_1,
        moderation,
        tier_2,
        streaming,
        push,
        bluesky,
    } = switches;
    let db = brolly_test_support::postgres().await;
    db::MIGRATOR.run(&db.pool).await.expect("migrations");
    let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
    let stores = std::sync::Arc::new(brolly_server::open_stores(dir.path(), 8, 60).unwrap());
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
        mastodon_tier_1: tier_1,
        instance_moderation: moderation,
        mastodon_tier_2: tier_2 && tier_1,
        mastodon_streaming: streaming && tier_1,
        mastodon_push: push && tier_1,
        bluesky_account: bluesky,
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
        issuer_discovery: std::sync::Arc::new(
            brolly_server::client_metadata::StaticDocuments::default(),
        ),
        issuer_jwks: std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
        webid_documents: std::sync::Arc::new(
            brolly_server::client_metadata::StaticDocuments::default(),
        ),
    };
    Harness {
        db,
        dir,
        router: app(state.clone(), "server/static"),
        state,
        stores,
    }
}

impl Harness {
    /// The same database and stores with the switch set to `tier_1`: a new
    /// state, and a router built from it.
    pub fn switched(&self, tier_1: bool) -> Harness {
        let state = AppState {
            mastodon_tier_1: tier_1,
            mastodon_tier_2: self.state.mastodon_tier_2 && tier_1,
            mastodon_streaming: self.state.mastodon_streaming && tier_1,
            mastodon_push: self.state.mastodon_push && tier_1,
            directory: Default::default(),
            ..self.state.clone()
        };
        self.with_state(state)
    }

    /// The same database, stores and bus with every switch as `switches`
    /// names: a new state, and a router built from it.
    pub fn reswitched(&self, switches: Switches) -> Harness {
        let state = AppState {
            mastodon_tier_1: switches.tier_1,
            instance_moderation: switches.moderation,
            mastodon_tier_2: switches.tier_2 && switches.tier_1,
            mastodon_streaming: switches.streaming && switches.tier_1,
            mastodon_push: switches.push && switches.tier_1,
            bluesky_account: switches.bluesky,
            directory: Default::default(),
            ..self.state.clone()
        };
        self.with_state(state)
    }

    /// This harness's database and stores under `state`.
    pub fn with_state(&self, state: AppState) -> Harness {
        Harness {
            db: brolly_test_support::TestDb {
                url: self.db.url.clone(),
                pool: self.db.pool.clone(),
            },
            dir: std::sync::Arc::clone(&self.dir),
            router: app(state.clone(), "server/static"),
            state,
            stores: std::sync::Arc::clone(&self.stores),
        }
    }
}

pub struct Reply {
    pub status: StatusCode,
    pub body: String,
    pub headers: HeaderMap,
}

impl Reply {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("expected JSON, got {} {}: {}", self.status, self.body, e))
    }

    pub fn link(&self) -> Option<String> {
        self.headers
            .get(header::LINK)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }

    pub fn ids(&self) -> Vec<String> {
        self.json()
            .as_array()
            .unwrap_or_else(|| panic!("expected an array: {}", self.body))
            .iter()
            .map(|v| v["id"].as_str().unwrap_or_default().to_string())
            .collect()
    }
}

pub async fn send(h: &Harness, request: Request<Body>) -> Reply {
    let response = h.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    Reply {
        status,
        body,
        headers,
    }
}

/// A request on the apex, with an optional bearer token and an optional
/// form body.
pub async fn call(
    h: &Harness,
    method: &str,
    uri: &str,
    token: Option<&str>,
    form: Option<&str>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, BASE);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match form {
        Some(form) => {
            request = request.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            Body::from(form.to_string())
        }
        None => Body::empty(),
    };
    send(h, request.body(body).unwrap()).await
}

pub async fn get(h: &Harness, uri: &str, token: Option<&str>) -> Reply {
    call(h, "GET", uri, token, None).await
}

pub async fn post(h: &Harness, uri: &str, token: &str, form: &str) -> Reply {
    call(h, "POST", uri, Some(token), Some(form)).await
}

pub async fn post_json(h: &Harness, uri: &str, token: &str, body: &Value) -> Reply {
    send(
        h,
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

pub async fn delete(h: &Harness, uri: &str, token: &str) -> Reply {
    call(h, "DELETE", uri, Some(token), None).await
}

/// One member of the instance, with a pod and a token holding every scope.
pub struct Member {
    pub id: uuid::Uuid,
    pub username: String,
    pub token: String,
}

impl Member {
    pub fn account_id(&self) -> String {
        brolly_mastodon::translate::encode_account_id(self.id)
    }
    pub fn actor(&self) -> String {
        brolly_identity::webid::actor(&self.username, BASE)
    }
    pub fn webid(&self) -> String {
        brolly_identity::webid::webid(&self.username, BASE)
    }
    pub fn inbox(&self) -> String {
        brolly_identity::webid::inbox(&self.username, BASE)
    }
    pub fn outbox(&self) -> String {
        brolly_identity::webid::outbox(&self.username, BASE)
    }
}

pub async fn member(h: &Harness, username: &str) -> Member {
    let user = db::create_user(
        &h.db.pool,
        username,
        None,
        "correct-horse-battery",
        "member",
    )
    .await
    .expect("create user");
    let pod = h.stores.pod(user.id).unwrap();
    brolly_server::provision::pod(&pod, username, BASE).unwrap();
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Phanpy",
        &["https://app.example/cb".into()],
        "read write follow push",
        None,
    )
    .await
    .unwrap();
    let token = brolly_mastodon::oauth::issue_token(
        &h.db.pool,
        &app.app.client_id,
        user.id,
        "read write follow push",
    )
    .await
    .unwrap();
    Member {
        id: user.id,
        username: username.to_string(),
        token,
    }
}

/// `follower` follows `followee` through the API, as a client would: the
/// Follow and its automatic Accept, both sides recorded.
pub async fn follow(h: &Harness, follower: &Member, followee: &Member) {
    let reply = post(
        h,
        &format!("/api/v1/accounts/{}/follow", followee.account_id()),
        &follower.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "follow: {}", reply.body);
}

/// Post a status through the composer and return the Status.
pub async fn post_status(h: &Harness, member: &Member, form: &str) -> Value {
    let reply = post(h, "/api/v1/statuses", &member.token, form).await;
    assert_eq!(reply.status, StatusCode::OK, "post: {}", reply.body);
    reply.json()
}

/// A session cookie, for the Solid outbox.
pub async fn session(h: &Harness, member: &Member) -> String {
    db::create_session(&h.db.pool, member.id, time::Duration::hours(1), None)
        .await
        .unwrap()
}

/// Publish through the member's Solid outbox; the stored activity back.
pub async fn publish(h: &Harness, member: &Member, body: &Value) -> Value {
    let cookie = session(h, member).await;
    let reply = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/outbox")
            .header(header::HOST, format!("{}.{BASE}", member.username))
            .header(
                header::COOKIE,
                format!("{}={cookie}", brolly_identity::extract::SESSION_COOKIE),
            )
            .header(header::CONTENT_TYPE, "application/activity+json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "publish: {}", reply.body);
    reply.json()
}

/// The IRI a status names, from its `uri`.
pub fn iri_of(status: &Value) -> String {
    status["uri"].as_str().unwrap().to_string()
}

/// The ids of every activity in a member's collection.
pub fn members_of(h: &Harness, member: &Member, collection: &str) -> Vec<String> {
    let pod = h.stores.pod(member.id).unwrap();
    brolly_store::collection::members(&pod.read_store(), collection)
}

/// The types of the activities in a member's inbox.
pub fn inbox_types(h: &Harness, member: &Member) -> Vec<String> {
    let pod = h.stores.pod(member.id).unwrap();
    let read = pod.read_store();
    brolly_store::collection::members(&read, &member.inbox())
        .iter()
        .filter_map(|a| brolly_store::collection::record_type(&read, a))
        .collect()
}

/// A stored record in a member's pod.
pub fn record(h: &Harness, member: &Member, iri: &str) -> Option<Value> {
    let pod = h.stores.pod(member.id).unwrap();
    brolly_store::collection::read_record(&pod.read_store(), iri)
}

pub fn public() -> Value {
    json!("https://www.w3.org/ns/activitystreams#Public")
}

/// The `Authorization` and `DPoP` headers a Solid client sends for
/// `method url` as `webid`: a token our issuer minted, and a proof bound to
/// it (`social_graph.rs`'s shape).
pub fn solid_headers(h: &Harness, webid: &str, method: &str, url: &str) -> (String, String) {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use p256::ecdsa::signature::Signer;
    use sha2::Digest;
    let key = p256::ecdsa::SigningKey::from_slice(&[9u8; 32]).unwrap();
    let sec1 = key.verifying_key().to_sec1_bytes();
    let (x, y) = (B64.encode(&sec1[1..33]), B64.encode(&sec1[33..65]));
    let jkt = brolly_identity::dpop::thumbprint(&brolly_identity::dpop::PublicJwk {
        kty: "EC".into(),
        crv: "P-256".into(),
        x: x.clone(),
        y: y.clone(),
    });
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let token = brolly_solid::oidc::tokens::issue_access(
        &h.state.provider_key,
        &format!("https://{BASE}"),
        webid,
        "https://tasks.example/client",
        "openid webid offline_access",
        &jkt,
        now,
    )
    .unwrap();
    let header = json!({
        "alg": "ES256", "typ": "dpop+jwt",
        "jwk": {"kty": "EC", "crv": "P-256", "x": x, "y": y},
    });
    let claims = json!({
        "htm": method, "htu": url, "jti": uuid::Uuid::new_v4().to_string(), "iat": now,
        "ath": B64.encode(sha2::Sha256::digest(token.as_bytes())),
    });
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    (
        format!("DPoP {token}"),
        format!("{signed}.{}", B64.encode(signature.to_bytes())),
    )
}

/// A Solid GET of `path` in `member`'s pod, as them, asking for Turtle.
pub async fn solid_get(h: &Harness, member: &Member, path: &str) -> Reply {
    let host = format!("{}.{BASE}", member.username);
    let (authorization, proof) =
        solid_headers(h, &member.webid(), "GET", &format!("https://{host}{path}"));
    send(
        h,
        Request::builder()
            .uri(path)
            .header(header::HOST, host)
            .header(header::AUTHORIZATION, authorization)
            .header("dpop", proof)
            .header(header::ACCEPT, "text/turtle")
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// A Mastodon call as `member` with a Solid token instead of a bearer one.
pub async fn solid_api(h: &Harness, member: &Member, method: &str, uri: &str) -> Reply {
    let path = uri.split('?').next().unwrap();
    let (authorization, proof) =
        solid_headers(h, &member.webid(), method, &format!("https://{BASE}{path}"));
    send(
        h,
        Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, authorization)
            .header("dpop", proof)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}
