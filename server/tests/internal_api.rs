//! The service API (`/internal/v1/`): what an app in front of the instance
//! runs the account lifecycle through.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use brolly_identity::db;
use brolly_server::{AppState, FrontEnd, app};
use http_body_util::BodyExt;
use tower::ServiceExt;

/// The lookup a WebID's document is read through.
type WebIdLookup = std::sync::Arc<
    dyn brolly_server::client_metadata::ClientLookup<
            Document = brolly_solid::webid_documents::WebIdDocument,
            Invalid = brolly_solid::webid_documents::InvalidWebIdDocument,
        >,
>;

async fn harness(
    token: Option<&str>,
) -> (brolly_test_support::TestDb, tempfile::TempDir, axum::Router) {
    let (db, dir, router, _state) = harness_with(
        token,
        std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
    )
    .await;
    (db, dir, router)
}

async fn harness_with(
    token: Option<&str>,
    webid_documents: WebIdLookup,
) -> (
    brolly_test_support::TestDb,
    tempfile::TempDir,
    axum::Router,
    AppState,
) {
    let db = brolly_test_support::postgres().await;
    db::MIGRATOR.run(&db.pool).await.expect("migrations");
    let dir = tempfile::tempdir().expect("tempdir");
    let state = AppState {
        pool: db.pool.clone(),
        base_domain: "brolly.test".into(),
        instance_name: "brolly.test".to_string(),
        instance_description: "A private community server.".to_string(),
        source_url: brolly_server::SOURCE_URL_DEFAULT.to_string(),
        terms_url: None,
        privacy_url: None,
        theme_css: false,
        // Invite-only on purpose: the service must not need an open door.
        public_registration: false,
        front_end: FrontEnd {
            service_token_hash: token.map(db::hash_secret),
            ..FrontEnd::default()
        },
        limiter: std::sync::Arc::new(brolly_server::ratelimit::Limiter::new()),
        www_redirect: None,
        max_upload_bytes: brolly_domain::media::MAX_UPLOAD_BYTES,
        pod_quota_bytes: brolly_domain::media::DEFAULT_POD_QUOTA_BYTES,
        member_locks: Default::default(),
        stores: std::sync::Arc::new(
            brolly_store::StoreManager::open(dir.path(), 4, 60).expect("stores"),
        ),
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
        webid_documents,
    };
    let router = app(state.clone(), "server/static");
    (db, dir, router, state)
}

/// Status, `Location`, body.
async fn send(
    router: &axum::Router,
    request: Request<Body>,
) -> (StatusCode, Option<String>, String) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let location = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    (status, location, body)
}

const TOKEN: &str = "0123456789abcdef0123456789abcdef-service";

fn call(method: &str, path: &str, body: Option<&str>) -> Request<Body> {
    call_as(method, path, body, Some(TOKEN), None, None)
}

fn call_as(
    method: &str,
    path: &str,
    body: Option<&str>,
    token: Option<&str>,
    host: Option<&str>,
    forwarded_for: Option<&str>,
) -> Request<Body> {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(host) = host {
        request = request.header(header::HOST, host);
    }
    if let Some(ip) = forwarded_for {
        request = request.header("x-forwarded-for", ip);
    }
    match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => request.body(Body::empty()).unwrap(),
    }
}

fn alice() -> &'static str {
    r#"{"username":"alice","email":"alice@example.org","password":"correct-horse-battery"}"#
}

fn json(body: &str) -> serde_json::Value {
    serde_json::from_str(body).unwrap_or_else(|e| panic!("{e}: {body}"))
}

#[tokio::test]
async fn without_a_token_configured_the_api_does_not_exist() {
    let (_db, _dir, router) = harness(None).await;
    let (status, _, _) = send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_missing_or_wrong_token_is_refused() {
    let (db, _dir, router) = harness(Some(TOKEN)).await;
    for token in [None, Some("not-the-token"), Some("")] {
        let (status, _, body) = send(
            &router,
            call_as(
                "POST",
                "/internal/v1/accounts",
                Some(alice()),
                token,
                None,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
        assert_eq!(json(&body)["error"], "unauthorized");
    }
    assert!(
        db::find_by_username(&db.pool, "alice")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn a_members_subdomain_has_no_service_api() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    let (status, _, _) = send(
        &router,
        call_as(
            "GET",
            "/internal/v1/usernames/bob",
            None,
            Some(TOKEN),
            Some("alice.brolly.test"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_service_creates_a_member_on_an_invite_only_instance() {
    let (db, _dir, router) = harness(Some(TOKEN)).await;

    let (status, _, body) = send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "got: {body}");
    let body = json(&body);
    assert_eq!(body["username"], "alice");
    assert_eq!(body["email"], "alice@example.org");
    assert_eq!(body["webId"], "https://alice.brolly.test/profile#me");
    assert_eq!(body["storage"], "https://alice.brolly.test/~/");

    let alice = db::find_by_username(&db.pool, "alice")
        .await
        .unwrap()
        .expect("created");
    assert_eq!(alice.role, "member");
    // The whole member: the login works.
    db::authenticate(&db.pool, "alice", "correct-horse-battery")
        .await
        .unwrap();
}

#[tokio::test]
async fn creation_names_what_is_wrong() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    let (status, _, _) = send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    for (request, status, expected) in [
        (
            r#"{"username":"alice","email":"other@example.org","password":"correct-horse-battery"}"#,
            StatusCode::CONFLICT,
            serde_json::json!({"error": "username_taken"}),
        ),
        (
            r#"{"username":"alice2","email":"ALICE@example.org","password":"correct-horse-battery"}"#,
            StatusCode::CONFLICT,
            serde_json::json!({"error": "email_taken"}),
        ),
    ] {
        let (got, _, body) = send(
            &router,
            call("POST", "/internal/v1/accounts", Some(request)),
        )
        .await;
        assert_eq!(got, status, "{request}");
        assert_eq!(json(&body), expected, "{request}");
    }

    for (request, field) in [
        (
            r#"{"username":"bob","email":"bob@example.org","password":"short"}"#,
            "password",
        ),
        (
            r#"{"username":"-bob","email":"bob@example.org","password":"correct-horse-battery"}"#,
            "username",
        ),
        (
            r#"{"username":"admin","email":"bob@example.org","password":"correct-horse-battery"}"#,
            "username",
        ),
        (
            r#"{"username":"bob","email":"  ","password":"correct-horse-battery"}"#,
            "email",
        ),
        (r#"{"username":"bob"}"#, "body"),
    ] {
        let (got, _, body) = send(
            &router,
            call("POST", "/internal/v1/accounts", Some(request)),
        )
        .await;
        assert_eq!(got, StatusCode::UNPROCESSABLE_ENTITY, "{request}");
        let body = json(&body);
        assert_eq!(body["error"], "validation", "{request}");
        assert_eq!(body["field"], field, "{request}");
        assert!(
            body["reason"].as_str().is_some_and(|r| !r.is_empty()),
            "{request}"
        );
    }
}

/// Every StuccoID signup comes from the same few addresses. The door's
/// per-address gate (5 per 10 minutes) would stop the sixth person.
#[tokio::test]
async fn the_service_is_not_held_by_the_signup_gate() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    for i in 0..8 {
        let request = format!(
            r#"{{"username":"member{i}","email":"member{i}@example.org","password":"correct-horse-battery"}}"#
        );
        let (status, _, body) = send(
            &router,
            call_as(
                "POST",
                "/internal/v1/accounts",
                Some(&request),
                Some(TOKEN),
                None,
                Some("203.0.113.7"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "signup {i}: {body}");
    }
}

#[tokio::test]
async fn usernames_are_available_taken_reserved_or_invalid() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;

    for (username, expected) in [
        ("bob", serde_json::json!({"available": true})),
        (
            "alice",
            serde_json::json!({"available": false, "reason": "taken"}),
        ),
        (
            "admin",
            serde_json::json!({"available": false, "reason": "reserved"}),
        ),
        (
            "-bob",
            serde_json::json!({"available": false, "reason": "invalid"}),
        ),
        (
            "Bob",
            serde_json::json!({"available": false, "reason": "invalid"}),
        ),
    ] {
        let (status, _, body) = send(
            &router,
            call("GET", &format!("/internal/v1/usernames/{username}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{username}");
        assert_eq!(json(&body), expected, "{username}");
    }
}

#[tokio::test]
async fn an_account_is_found_by_its_webid_and_nothing_else() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;

    let (status, _, body) = send(
        &router,
        call(
            "GET",
            "/internal/v1/accounts?webId=https%3A%2F%2Falice.brolly.test%2Fprofile%23me",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "got: {body}");
    let body = json(&body);
    assert_eq!(body["username"], "alice");
    assert_eq!(body["email"], "alice@example.org");

    for web_id in [
        "https%3A%2F%2Fbob.brolly.test%2Fprofile%23me", // nobody
        "https%3A%2F%2Falice.elsewhere.test%2Fprofile%23me", // another instance
        "https%3A%2F%2Falice.brolly.test%2Fprofile%2Fcard%23me", // not a brolly WebID
        "https%3A%2F%2Fevil.alice.brolly.test%2Fprofile%23me", // nested subdomain
    ] {
        let (status, _, _) = send(
            &router,
            call(
                "GET",
                &format!("/internal/v1/accounts?webId={web_id}"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{web_id}");
    }
}

#[tokio::test]
async fn a_password_is_checked_and_guessing_is_limited() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    let check = |password: &str| {
        call(
            "POST",
            "/internal/v1/accounts/alice/verify-password",
            Some(&format!(r#"{{"password":"{password}"}}"#)),
        )
    };

    let (status, _, _) = send(&router, check("correct-horse-battery")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _, _) = send(&router, check("wrong")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // Unknown members answer like wrong passwords.
    let (status, _, _) = send(
        &router,
        call(
            "POST",
            "/internal/v1/accounts/nobody/verify-password",
            Some(r#"{"password":"x"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Ten attempts per username per fifteen minutes; two are spent above.
    for _ in 0..8 {
        send(&router, check("wrong")).await;
    }
    let (status, _, _) = send(&router, check("correct-horse-battery")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn a_deleted_account_is_gone() {
    let (db, _dir, router) = harness(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;

    let (status, _, _) = send(&router, call("DELETE", "/internal/v1/accounts/alice", None)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        db::find_by_username(&db.pool, "alice")
            .await
            .unwrap()
            .is_none()
    );

    let (status, _, _) = send(&router, call("DELETE", "/internal/v1/accounts/alice", None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The name is free again.
    let (_, _, body) = send(&router, call("GET", "/internal/v1/usernames/alice", None)).await;
    assert_eq!(json(&body), serde_json::json!({"available": true}));
}

#[tokio::test]
async fn a_reset_link_is_minted_for_a_member_and_nobody_else() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;

    // Any case: emails are one address.
    let (status, _, body) = send(
        &router,
        call(
            "POST",
            "/internal/v1/password-resets",
            Some(r#"{"email":"Alice@Example.org"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "got: {body}");
    let body = json(&body);
    let url = body["resetUrl"].as_str().expect("resetUrl");
    assert!(url.starts_with("https://brolly.test/reset?token="), "{url}");
    assert!(
        url.len() > "https://brolly.test/reset?token=".len() + 32,
        "{url}"
    );
    assert!(
        body["expiresAt"].as_str().is_some_and(|t| t.contains('T')),
        "{body}"
    );

    // Inside the cooldown, and for nobody: the same empty answer.
    for email in ["alice@example.org", "nobody@example.org"] {
        let (status, _, body) = send(
            &router,
            call(
                "POST",
                "/internal/v1/password-resets",
                Some(&format!(r#"{{"email":"{email}"}}"#)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{email}: {body}");
        assert!(body.is_empty(), "{email}: {body}");
    }

    let (status, _, body) = send(
        &router,
        call("POST", "/internal/v1/password-resets", Some(r#"{}"#)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json(&body)["field"], "body");
}

// --- agents (ADR 0023) -------------------------------------------------------

const ISSUER: &str = "https://brolly.test";

/// Serve WebID documents on an ephemeral loopback port, as an agent's own
/// service would on a developer's machine: `/agent` names this instance,
/// `/elsewhere` names another issuer, anything else is a 404. Returns the
/// origin, `http://127.0.0.1:PORT`.
async fn serve_webids() -> String {
    use axum::routing::get;
    let turtle = |issuer: &'static str| {
        move || async move {
            (
                [(header::CONTENT_TYPE, "text/turtle")],
                format!(
                    "@prefix solid: <http://www.w3.org/ns/solid/terms#>.\n\
                     <#it> solid:oidcIssuer <{issuer}> ."
                ),
            )
        }
    };
    let router = axum::Router::new()
        .route("/agent", get(turtle(ISSUER)))
        .route("/second", get(turtle(ISSUER)))
        .route("/elsewhere", get(turtle("https://idp.example")));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    origin
}

/// The harness with a real WebID fetcher that reaches loopback over plain
/// HTTP — what `BROLLY_DEV_LOCAL_WEBIDS` builds, for an address a test can
/// serve on.
async fn agent_harness() -> (
    brolly_test_support::TestDb,
    tempfile::TempDir,
    axum::Router,
    String,
) {
    let origin = serve_webids().await;
    let minute = std::time::Duration::from_secs(60);
    let fetcher = brolly_server::client_metadata::Fetcher::<
        brolly_solid::webid_documents::WebIdDocument,
    >::for_tests(true, true, minute, minute)
    .unwrap();
    let (db, dir, router, _state) = harness_with(Some(TOKEN), std::sync::Arc::new(fetcher)).await;
    (db, dir, router, origin)
}

fn agent(username: &str, web_id: &str) -> String {
    serde_json::json!({ "username": username, "webId": web_id }).to_string()
}

/// Status, `Cache-Control`, body.
async fn send_agent(router: &axum::Router, body: &str) -> (StatusCode, Option<String>, String) {
    let response = router
        .clone()
        .oneshot(call("POST", "/internal/v1/agents", Some(body)))
        .await
        .unwrap();
    let status = response.status();
    let cache = response
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    (status, cache, body)
}

fn dpop_proof(key: &p256::ecdsa::SigningKey, method: &str, url: &str) -> String {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
    use p256::ecdsa::signature::Signer;
    let sec1 = key.verifying_key().to_sec1_bytes();
    let header = serde_json::json!({
        "alg": "ES256",
        "typ": "dpop+jwt",
        "jwk": {"kty": "EC", "crv": "P-256", "x": B64.encode(&sec1[1..33]), "y": B64.encode(&sec1[33..65])},
    });
    let claims = serde_json::json!({
        "htm": method,
        "htu": url,
        "jti": uuid::Uuid::new_v4().to_string(),
        "iat": time::OffsetDateTime::now_utc().unix_timestamp(),
    });
    let signed = format!(
        "{}.{}",
        B64.encode(serde_json::to_vec(&header).unwrap()),
        B64.encode(serde_json::to_vec(&claims).unwrap())
    );
    let signature: p256::ecdsa::Signature = key.sign(signed.as_bytes());
    format!("{signed}.{}", B64.encode(signature.to_bytes()))
}

#[tokio::test]
async fn the_service_provisions_an_agent_whose_pair_mints_a_token() {
    let (db, _dir, router, origin) = agent_harness().await;
    let web_id = format!("{origin}/agent#it");

    let (status, cache, body) = send_agent(&router, &agent("graph-knower", &web_id)).await;
    assert_eq!(status, StatusCode::CREATED, "got: {body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    let body = json(&body);
    assert_eq!(body["username"], "graph-knower");
    assert_eq!(body["webId"], web_id.as_str());
    let client_id = body["clientId"].as_str().expect("clientId");
    let client_secret = body["clientSecret"].as_str().expect("clientSecret");

    // The account is a whole member's, and the WebID is linked to it.
    let user = db::find_by_username(&db.pool, "graph-knower")
        .await
        .unwrap()
        .expect("created");
    assert_eq!(user.role, "member");
    assert_eq!(
        brolly_solid::oidc::store::webid_link_owner(&db.pool, &web_id)
            .await
            .unwrap(),
        Some(user.id)
    );

    // And the pair is good at the token endpoint: the agent grant, Basic
    // and DPoP, answers with a token for the linked WebID.
    use base64::Engine;
    let key = p256::ecdsa::SigningKey::from_slice(&[7u8; 32]).unwrap();
    let basic =
        base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:{client_secret}"));
    let (status, _, body) = send(
        &router,
        Request::builder()
            .method("POST")
            .uri("/oauth/solid/token")
            .header(header::HOST, "brolly.test")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::AUTHORIZATION, format!("Basic {basic}"))
            .header(
                "DPoP",
                dpop_proof(&key, "POST", "https://brolly.test/oauth/solid/token"),
            )
            .body(Body::from("grant_type=client_credentials&scope=webid"))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "token endpoint: {body}");
    assert_eq!(json(&body)["token_type"], "DPoP");
}

#[tokio::test]
async fn agents_need_the_token() {
    let (db, _dir, router, origin) = agent_harness().await;
    let request = agent("graph-knower", &format!("{origin}/agent#it"));
    for token in [None, Some("not-the-token")] {
        let (status, _, body) = send(
            &router,
            call_as(
                "POST",
                "/internal/v1/agents",
                Some(&request),
                token,
                None,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
        assert_eq!(json(&body)["error"], "unauthorized");
    }
    assert!(
        db::find_by_username(&db.pool, "graph-knower")
            .await
            .unwrap()
            .is_none()
    );

    // And on a member's subdomain the route does not exist.
    let (status, _, _) = send(
        &router,
        call_as(
            "POST",
            "/internal/v1/agents",
            Some(&request),
            Some(TOKEN),
            Some("alice.brolly.test"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_taken_username_or_a_linked_webid_is_a_conflict() {
    let (db, _dir, router, origin) = agent_harness().await;
    let web_id = format!("{origin}/agent#it");
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    let (status, _, _) = send_agent(&router, &agent("graph-knower", &web_id)).await;
    assert_eq!(status, StatusCode::CREATED);

    for (request, expected) in [
        // A member's username.
        (
            agent("alice", &format!("{origin}/second#it")),
            "username_taken",
        ),
        // Another agent's username.
        (
            agent("graph-knower", &format!("{origin}/second#it")),
            "username_taken",
        ),
        // A WebID linked already, under a new username.
        (agent("another-knower", &web_id), "webid_linked"),
    ] {
        let (status, cache, body) = send_agent(&router, &request).await;
        assert_eq!(status, StatusCode::CONFLICT, "{request}: {body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(json(&body), serde_json::json!({"error": expected}));
    }
    // Nothing was left behind by the refusal.
    assert!(
        db::find_by_username(&db.pool, "another-knower")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn an_agent_request_names_what_is_wrong() {
    let (_db, _dir, router, origin) = agent_harness().await;
    let web_id = format!("{origin}/agent#it");
    for (request, field) in [
        (r#"{"username":"graph-knower"}"#.to_string(), "body"),
        ("not json".to_string(), "body"),
        (agent("-knower", &web_id), "username"),
        (agent("Knower", &web_id), "username"),
        (agent("admin", &web_id), "username"),
        (agent("graph-knower", "not a url"), "webId"),
        // A WebID this instance hosts is its member's, never an agent's.
        (
            agent("graph-knower", "https://alice.brolly.test/profile#me"),
            "webId",
        ),
    ] {
        let (status, _, body) = send_agent(&router, &request).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{request}: {body}"
        );
        let body = json(&body);
        assert_eq!(body["error"], "validation", "{request}");
        assert_eq!(body["field"], field, "{request}");
        assert!(
            body["reason"].as_str().is_some_and(|r| !r.is_empty()),
            "{request}"
        );
    }
}

#[tokio::test]
async fn a_webid_that_does_not_vouch_for_this_issuer_is_refused_and_leaves_nothing() {
    let (db, _dir, router, origin) = agent_harness().await;
    for web_id in [
        // Names another issuer.
        format!("{origin}/elsewhere#it"),
        // Serves nothing.
        format!("{origin}/missing#it"),
    ] {
        let (status, cache, body) = send_agent(&router, &agent("graph-knower", &web_id)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{web_id}: {body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        let body = json(&body);
        assert_eq!(body["error"], "webid_unverified", "{web_id}");
        assert!(
            body["reason"].as_str().is_some_and(|r| !r.is_empty()),
            "{web_id}"
        );
        assert!(
            db::find_by_username(&db.pool, "graph-knower")
                .await
                .unwrap()
                .is_none(),
            "{web_id}: no account is created for a WebID that says no"
        );
    }
}

/// Production's WebID lookup fetches only HTTPS, and linking follows it:
/// an `http://` WebID is not a WebID until `BROLLY_DEV_LOCAL_WEBIDS` says so.
#[tokio::test]
async fn without_the_development_flag_an_http_webid_is_refused() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    let (status, _, body) = send_agent(
        &router,
        &agent("graph-knower", "http://host.orb.internal:8080/agent#it"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let body = json(&body);
    assert_eq!(body["error"], "validation");
    assert_eq!(body["field"], "webId");
}
