//! The service API (`/internal/v1/`): what an app in front of the instance
//! runs the account lifecycle through.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::body::{Body, Bytes};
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

/// [`harness`], and the pod stores the router writes through, for a test that
/// needs to act as the member directly.
async fn harness_with_stores(
    token: Option<&str>,
) -> (
    brolly_test_support::TestDb,
    tempfile::TempDir,
    axum::Router,
    std::sync::Arc<brolly_store::StoreManager>,
) {
    let (db, dir, router, state) = harness_with(
        token,
        std::sync::Arc::new(brolly_server::client_metadata::StaticDocuments::default()),
    )
    .await;
    let stores = state.stores.clone();
    (db, dir, router, stores)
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
        stores: std::sync::Arc::new(brolly_server::open_stores(dir.path(), 4, 60).expect("stores")),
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

// --- sign-in links (ADR 0024) -----------------------------------------------

/// Status, `Location`, the session `Set-Cookie` (name=value), body.
async fn send_with_cookie(
    router: &axum::Router,
    request: Request<Body>,
) -> (StatusCode, Option<String>, Option<String>, String) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let header_value = |name| {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let location = header_value(header::LOCATION);
    let cookie =
        header_value(header::SET_COOKIE).and_then(|c| c.split(';').next().map(str::to_string));
    let body = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    (status, location, cookie, body)
}

fn get_with(path: &str, cookie: Option<&str>) -> Request<Body> {
    let mut request = Request::builder().uri(path);
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    request.body(Body::empty()).unwrap()
}

/// The link's path and query (`/sign-in?token=…`), from the API's answer.
fn link_path(body: &str) -> String {
    let body = json(body);
    let url = body["signInUrl"].as_str().expect("signInUrl");
    assert!(
        url.starts_with("https://brolly.test/sign-in?token="),
        "{url}"
    );
    assert!(
        body["expiresAt"].as_str().is_some_and(|t| t.contains('T')),
        "{body}"
    );
    url.trim_start_matches("https://brolly.test").to_string()
}

#[tokio::test]
async fn a_sign_in_link_signs_a_new_account_in_once_and_goes_on_to_next() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;

    let response = router
        .clone()
        .oneshot(call(
            "POST",
            "/internal/v1/accounts/alice/sign-in-links",
            Some(r#"{"next":"https://app.example/signup?continue=1"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body = String::from_utf8_lossy(&response.into_body().collect().await.unwrap().to_bytes())
        .to_string();
    let path = link_path(&body);

    // The link starts a session and goes on to `next`.
    let (status, location, cookie, _) = send_with_cookie(&router, get_with(&path, None)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        location.as_deref(),
        Some("https://app.example/signup?continue=1")
    );
    let cookie = cookie.expect("a session cookie");
    assert!(
        cookie.starts_with(brolly_identity::extract::SESSION_COOKIE),
        "{cookie}"
    );
    // The session is alice's.
    let (status, _, _, body) = send_with_cookie(&router, get_with("/account", Some(&cookie))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("alice"), "{body}");

    // Once only: then it's the login form, with a 410 and no session.
    let (status, _, cookie, body) = send_with_cookie(&router, get_with(&path, None)).await;
    assert_eq!(status, StatusCode::GONE);
    assert!(cookie.is_none(), "{cookie:?}");
    assert!(body.contains("name=\"password\""), "{body}");
    let (status, _, _, _) =
        send_with_cookie(&router, get_with("/sign-in?token=not-a-token", None)).await;
    assert_eq!(status, StatusCode::GONE);
}

#[tokio::test]
async fn a_sign_in_link_without_next_goes_to_the_dashboard() {
    let (_db, _dir, router) = harness(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    let (status, _, body) = send(
        &router,
        call("POST", "/internal/v1/accounts/alice/sign-in-links", None),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, location, _, _) =
        send_with_cookie(&router, get_with(&link_path(&body), None)).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(location.as_deref(), Some("/account"));
}

#[tokio::test]
async fn sign_in_links_are_refused_for_nobody_a_bad_next_or_an_old_account() {
    let (db, _dir, router) = harness(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;

    let (status, _, body) = send(
        &router,
        call("POST", "/internal/v1/accounts/nobody/sign-in-links", None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    for next in [
        "javascript:alert(1)",
        "//evil.example/x",
        "https://user:pass@evil.example/",
        "ftp://evil.example/",
    ] {
        let (status, _, body) = send(
            &router,
            call(
                "POST",
                "/internal/v1/accounts/alice/sign-in-links",
                Some(&format!(r#"{{"next":{}}}"#, serde_json::json!(next))),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{next}: {body}");
        assert_eq!(json(&body)["field"], "next", "{next}");
    }

    // Without the token, nothing.
    let (status, _, _) = send(
        &router,
        call_as(
            "POST",
            "/internal/v1/accounts/alice/sign-in-links",
            None,
            None,
            None,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // An account older than the limit gets none: the query checks its age.
    let alice = db::find_by_username(&db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    let none = db::issue_sign_in_link(
        &db.pool,
        alice.id,
        None,
        time::Duration::minutes(1),
        time::Duration::ZERO,
    )
    .await
    .unwrap();
    assert!(none.is_none(), "an account made before the cut-off");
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

// --- files: PUT/DELETE /internal/v1/accounts/{username}/files/{*path} ---------

const FILES: &str = "/internal/v1/accounts/alice/files";

fn file_call(
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: &[u8],
    token: Option<&str>,
    host: Option<&str>,
) -> Request<Body> {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(host) = host {
        request = request.header(header::HOST, host);
    }
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    request.body(Body::from(body.to_vec())).unwrap()
}

fn put_file(path: &str, content_type: &str, body: &[u8]) -> Request<Body> {
    file_call(
        "PUT",
        &format!("{FILES}/{path}"),
        Some(content_type),
        body,
        Some(TOKEN),
        None,
    )
}

/// The pod's own public surface, as an anonymous visitor sees it.
async fn public_get(router: &axum::Router, path: &str) -> (StatusCode, Vec<u8>) {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, "alice.brolly.test")
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    (
        status,
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
}

/// Every quad in one resource's content graph.
fn acl_quads(pod: &brolly_store::resources::Pod, graph: &str) -> Vec<oxigraph_model::Quad> {
    use brolly_store::resources::PodRead;
    use oxigraph_model::{GraphNameRef, NamedNodeRef};
    pod.read(|r| {
        r.quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(graph))),
        )
        .map(|q| q.map_err(brolly_store::StoreError::from))
        .collect()
    })
    .unwrap()
}

async fn with_alice() -> (brolly_test_support::TestDb, tempfile::TempDir, axum::Router) {
    let (db, dir, router) = harness(Some(TOKEN)).await;
    let (status, _, _) = send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    (db, dir, router)
}

#[tokio::test]
async fn file_routes_need_the_token_and_the_apex() {
    let (_db, _dir, router) = with_alice().await;
    for method in ["PUT", "DELETE"] {
        for token in [None, Some("not-the-token")] {
            let (status, _, _) = send(
                &router,
                file_call(
                    method,
                    &format!("{FILES}/bt/a.png"),
                    Some("image/png"),
                    b"x",
                    token,
                    None,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {token:?}");
        }
        let (status, _, _) = send(
            &router,
            file_call(
                method,
                &format!("{FILES}/bt/a.png"),
                Some("image/png"),
                b"x",
                Some(TOKEN),
                Some("alice.brolly.test"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} on a subdomain");
    }
}

#[tokio::test]
async fn a_file_is_created_then_replaced_and_read_publicly() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, body) = send(
        &router,
        put_file("bt/instagram/posts/1.png", "image/png", b"one"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        json(&body),
        serde_json::json!({"url": "https://alice.brolly.test/~/bt/instagram/posts/1.png"})
    );

    // No credential at all.
    let (status, bytes) = public_get(&router, "/~/bt/instagram/posts/1.png").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"one");

    let (status, _, body) = send(
        &router,
        put_file("bt/instagram/posts/1.png", "image/png", b"two"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(body.is_empty());
    let (_, bytes) = public_get(&router, "/~/bt/instagram/posts/1.png").await;
    assert_eq!(bytes, b"two");

    // JSON is accepted too, and the container lists what was written.
    let (status, _, _) = send(
        &router,
        put_file(
            "bt/instagram/feed.json",
            "application/json",
            br#"{"posts":[]}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, listing) = public_get(&router, "/~/bt/instagram/posts/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        String::from_utf8_lossy(&listing).contains("1.png"),
        "the container names its member"
    );
}

#[tokio::test]
async fn an_unknown_account_is_not_found() {
    let (_db, _dir, router) = with_alice().await;
    for method in ["PUT", "DELETE"] {
        let (status, _, _) = send(
            &router,
            file_call(
                method,
                "/internal/v1/accounts/nobody/files/bt/a.png",
                Some("image/png"),
                b"x",
                Some(TOKEN),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method}");
    }
}

#[tokio::test]
async fn file_paths_are_validated() {
    let (_db, _dir, router) = with_alice().await;
    for path in [
        "a.png",
        "notbt/a.png",
        "bt",
        "bt/",
        "bt/dir/",
        "bt//a.png",
        "bt/../a.png",
        "bt/./a.png",
        "bt/a%20b.png",
        "bt/%C3%A9.png",
        "bt/a.png.acl",
        "bt/.acl",
        "bt/a.png.meta",
        "bt/.meta",
        "bt/x.acl/a.png",
    ] {
        let (status, _, body) = send(&router, put_file(path, "image/png", b"x")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        let body = json(&body);
        assert_eq!(body["error"], "validation", "{path}");
        assert_eq!(body["field"], "path", "{path}");
    }
    // Deleting is held to the same paths.
    let (status, _, body) = send(
        &router,
        file_call(
            "DELETE",
            &format!("{FILES}/bt/a.png.acl"),
            None,
            b"",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json(&body)["field"], "path");
}

#[tokio::test]
async fn file_types_and_sizes_are_limited() {
    let (_db, _dir, router) = with_alice().await;
    for content_type in ["text/html", "application/x-sh", "image/svg+xml"] {
        let (status, _, body) = send(&router, put_file("bt/a.bin", content_type, b"x")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{content_type}");
        assert_eq!(json(&body)["field"], "content_type");
    }
    let (status, _, _) = send(
        &router,
        file_call(
            "PUT",
            &format!("{FILES}/bt/a.png"),
            None,
            b"x",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let big = vec![0u8; 10 * 1024 * 1024 + 1];
    let (status, _, _) = send(&router, put_file("bt/big.png", "image/png", &big)).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _) = public_get(&router, "/~/bt/big.png").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_file_is_deleted() {
    let (_db, _dir, router) = with_alice().await;
    send(&router, put_file("bt/a.png", "image/png", b"x")).await;
    let delete = |path: &str| {
        file_call(
            "DELETE",
            &format!("{FILES}/{path}"),
            None,
            b"",
            Some(TOKEN),
            None,
        )
    };
    let (status, _, _) = send(&router, delete("bt/a.png")).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = public_get(&router, "/~/bt/a.png").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(&router, delete("bt/a.png")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_first_write_makes_a_public_read_acl_and_never_replaces_one() {
    let (db, _dir, router, stores) = harness_with_stores(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    let alice_id = db::find_by_username(&db.pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    let acl = "https://alice.brolly.test/~/bt/.acl";
    let pod = stores.pod(alice_id).unwrap();

    send(&router, put_file("bt/a.png", "image/png", b"x")).await;
    let made = acl_quads(&pod, acl);
    let text = format!("{made:?}");
    for expected in [
        "acl#accessTo",
        "acl#default",
        "acl#Read",
        "acl#Write",
        "acl#Control",
        "acl#agentClass",
        "xmlns.com/foaf/0.1/Agent",
        "https://alice.brolly.test/profile#me",
    ] {
        assert!(text.contains(expected), "{expected} in {text}");
    }
    let (status, _) = public_get(&router, "/~/bt/a.png").await;
    assert_eq!(status, StatusCode::OK);

    // The member takes control: an ACL of their own, granting the public
    // nothing. A later write must leave it exactly as it is.
    let owner_only: Vec<_> = made
        .iter()
        .filter(|q| !format!("{q:?}").contains("agentClass"))
        .cloned()
        .collect();
    pod.write(|w| {
        w.put(
            acl,
            brolly_store::resources::Content::Auxiliary(&owner_only),
        )
        .map(|_| ())
    })
    .unwrap();
    let before = acl_quads(&pod, acl);

    let (status, _, _) = send(&router, put_file("bt/b.png", "image/png", b"y")).await;
    assert_eq!(status, StatusCode::CREATED);
    let after = acl_quads(&pod, acl);
    assert_eq!(before.len(), after.len());
    assert!(!format!("{after:?}").contains("agentClass"));
    let (status, _) = public_get(&router, "/~/bt/b.png").await;
    assert_ne!(status, StatusCode::OK, "the member's ACL governs");
}

#[tokio::test]
async fn a_pod_over_its_quota_refuses_a_file() {
    let (db, _dir, router) = with_alice().await;
    let alice_id = db::find_by_username(&db.pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    // A pod's own store is already past one byte.
    db::set_quota(&db.pool, alice_id, Some(1), None)
        .await
        .unwrap();
    let (status, _, _) = send(&router, put_file("bt/a.png", "image/png", b"x")).await;
    assert_eq!(status, StatusCode::INSUFFICIENT_STORAGE);
    let (status, _) = public_get(&router, "/~/bt/a.png").await;
    assert_ne!(status, StatusCode::OK);
}

// --- files: GET /internal/v1/accounts/{username}/files/{*path} ----------------

/// Status, `Content-Type`, raw bytes.
async fn send_raw(
    router: &axum::Router,
    request: Request<Body>,
) -> (StatusCode, Option<String>, Vec<u8>) {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, content_type, bytes.to_vec())
}

fn get_file(path: &str, token: Option<&str>) -> Request<Body> {
    file_call("GET", &format!("{FILES}/{path}"), None, b"", token, None)
}

#[tokio::test]
async fn get_file_roundtrips_put() {
    let (_db, _dir, router) = with_alice().await;
    let payload = [0x89u8, b'P', b'N', b'G', 0, 255, 1, 2];
    let (status, _, _) = send(&router, put_file("bt/x/a.png", "image/png", &payload)).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, content_type, bytes) =
        send_raw(&router, get_file("bt/x/a.png", Some(TOKEN))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("image/png"));
    assert_eq!(bytes, payload);

    let (status, _, _) = send(
        &router,
        put_file("bt/x/f.json", "application/json", br#"{"a":1}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, content_type, bytes) =
        send_raw(&router, get_file("bt/x/f.json", Some(TOKEN))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/json"));
    assert_eq!(bytes, br#"{"a":1}"#);
}

#[tokio::test]
async fn get_file_missing_404() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, _) = send(&router, get_file("bt/nope.png", Some(TOKEN))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send(
        &router,
        file_call(
            "GET",
            "/internal/v1/accounts/nobody/files/bt/a.png",
            None,
            b"",
            Some(TOKEN),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn get_file_requires_service_token() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, _) = send(&router, put_file("bt/a.png", "image/png", b"x")).await;
    assert_eq!(status, StatusCode::CREATED);
    for token in [None, Some("not-the-token")] {
        let (status, _, _) = send(&router, get_file("bt/a.png", token)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
    }
}

#[tokio::test]
async fn get_file_refuses_acl_path() {
    let (_db, _dir, router) = with_alice().await;
    // The same path rules as PUT: the refusal is its 422 validation error.
    for path in ["bt/x.acl", "bt/x.meta", "a.png", "bt/../a.png"] {
        let (status, _, body) = send(&router, get_file(path, Some(TOKEN))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert_eq!(json(&body)["field"], "path", "{path}");
    }
}

// --- ACL put: PUT /internal/v1/accounts/{username}/acl/{*path} ----------------

const ACLS: &str = "/internal/v1/accounts/alice/acl";

fn put_acl(path: &str, token: Option<&str>, body: &str) -> Request<Body> {
    file_call(
        "PUT",
        &format!("{ACLS}/{path}"),
        Some("text/turtle"),
        body.as_bytes(),
        token,
        None,
    )
}

fn owner_only_acl(target: &str, mode_target: &str) -> String {
    format!(
        "@prefix acl: <http://www.w3.org/ns/auth/acl#>.\n\
         <#owner> a acl:Authorization;\n\
           acl:agent <https://alice.brolly.test/profile#me>;\n\
           acl:accessTo <{target}>;\n\
           acl:default <{mode_target}>;\n\
           acl:mode acl:Read, acl:Write, acl:Control.\n"
    )
}

#[tokio::test]
async fn acl_put_gates_public_read() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, _) = send(&router, put_file("bt/a.png", "image/png", b"x")).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _) = public_get(&router, "/~/bt/a.png").await;
    assert_eq!(status, StatusCode::OK);

    let acl = owner_only_acl(
        "https://alice.brolly.test/~/bt/a.png",
        "https://alice.brolly.test/~/bt/a.png",
    );
    let (status, _, _) = send(&router, put_acl("bt/a.png", Some(TOKEN), &acl)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = public_get(&router, "/~/bt/a.png").await;
    assert!(
        status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN,
        "{status}"
    );
}

#[tokio::test]
async fn acl_put_on_container() {
    let (db, _dir, router, stores) = harness_with_stores(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    let id = db::find_by_username(&db.pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    let (status, _, _) = send(&router, put_file("bt/d/a.png", "image/png", b"x")).await;
    assert_eq!(status, StatusCode::CREATED);
    let acl = owner_only_acl(
        "https://alice.brolly.test/~/bt/d/",
        "https://alice.brolly.test/~/bt/d/",
    );
    let (status, _, _) = send(&router, put_acl("bt/d/", Some(TOKEN), &acl)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let pod = stores.pod(id).unwrap();
    let quads = acl_quads(&pod, "https://alice.brolly.test/~/bt/d/.acl");
    assert!(
        format!("{quads:?}").contains("acl#Control"),
        "stored at <dir>/.acl: {quads:?}"
    );
    let (status, _) = public_get(&router, "/~/bt/d/a.png").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn acl_put_missing_resource_404() {
    let (_db, _dir, router) = with_alice().await;
    let acl = owner_only_acl("https://alice.brolly.test/~/bt/nope.png", "x:y");
    let (status, _, _) = send(&router, put_acl("bt/nope.png", Some(TOKEN), &acl)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn acl_put_on_missing_container_creates_it() {
    let (db, _dir, router, stores) = harness_with_stores(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    let id = db::find_by_username(&db.pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    let acl = owner_only_acl(
        "https://alice.brolly.test/~/bt/new/",
        "https://alice.brolly.test/~/bt/new/",
    );
    let (status, _, _) = send(&router, put_acl("bt/new/", Some(TOKEN), &acl)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let pod = stores.pod(id).unwrap();
    assert!(!acl_quads(&pod, "https://alice.brolly.test/~/bt/new/.acl").is_empty());
    let (status, _, _) = send_raw(&router, get_file("bt/new/", Some(TOKEN))).await;
    assert_eq!(status, StatusCode::OK, "the container exists now");
}

#[tokio::test]
async fn acl_put_requires_service_token() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, _) = send(&router, put_file("bt/a.png", "image/png", b"x")).await;
    assert_eq!(status, StatusCode::CREATED);
    for token in [None, Some("not-the-token")] {
        let (status, _, _) = send(&router, put_acl("bt/a.png", token, "")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{token:?}");
    }
}

#[tokio::test]
async fn acl_put_validates_path() {
    let (_db, _dir, router) = with_alice().await;
    for path in ["bt/a.png.acl", "a.png", "bt/../a.png", "bt//a.png"] {
        let (status, _, body) = send(&router, put_acl(path, Some(TOKEN), "<a> <b> <c>.")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        assert_eq!(json(&body)["field"], "path", "{path}");
    }
}

#[tokio::test]
async fn get_file_honors_accept_on_rdf() {
    let (db, _dir, router, stores) = harness_with_stores(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    let id = db::find_by_username(&db.pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    // The service writes only binaries; an RDF document comes from the pod.
    let doc = "https://alice.brolly.test/~/bt/d.ttl";
    let quad = oxigraph_model::Quad::new(
        oxigraph_model::NamedNode::new_unchecked(doc),
        oxigraph_model::NamedNode::new_unchecked("http://example.org/p"),
        oxigraph_model::Literal::new_simple_literal("v"),
        oxigraph_model::NamedNode::new_unchecked(doc),
    );
    stores
        .pod(id)
        .unwrap()
        .write(|w| {
            w.put(doc, brolly_store::resources::Content::Rdf(&[quad]))
                .map(|_| ())
        })
        .unwrap();
    let mut request = get_file("bt/d.ttl", Some(TOKEN));
    request
        .headers_mut()
        .insert(header::ACCEPT, "application/n-triples".parse().unwrap());
    let (status, content_type, bytes) = send_raw(&router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("application/n-triples"));
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("<http://example.org/p> \"v\""), "{text}");
}

#[tokio::test]
async fn get_file_on_container_lists_children() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, _) = send(&router, put_file("bt/d/a.png", "image/png", b"x")).await;
    assert_eq!(status, StatusCode::CREATED);
    let mut request = get_file("bt/d/", Some(TOKEN));
    request
        .headers_mut()
        .insert(header::ACCEPT, "application/n-triples".parse().unwrap());
    let (status, _, bytes) = send_raw(&router, request).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(bytes).unwrap();
    assert!(
        text.contains("https://alice.brolly.test/~/bt/d/a.png"),
        "{text}"
    );
}

#[tokio::test]
async fn acl_put_rejects_invalid_turtle() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, _) = send(&router, put_file("bt/a.png", "image/png", b"x")).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, _, body) = send(&router, put_acl("bt/a.png", Some(TOKEN), "<a> <b>")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let body = json(&body);
    assert_eq!(body["error"], "validation");
    assert_eq!(body["field"], "body");
}

#[tokio::test]
async fn acl_put_rejects_wrong_content_type() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, _) = send(&router, put_file("bt/a.png", "image/png", b"x")).await;
    assert_eq!(status, StatusCode::CREATED);
    let request = file_call(
        "PUT",
        &format!("{ACLS}/bt/a.png"),
        Some("application/json"),
        b"{}",
        Some(TOKEN),
        None,
    );
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let body = json(&body);
    assert_eq!(body["error"], "validation");
    assert_eq!(body["field"], "content_type");
}

#[tokio::test]
async fn put_file_accepts_turtle_roundtrip() {
    let (_db, _dir, router) = with_alice().await;
    let ttl = "<https://alice.brolly.test/~/bt/groups/members> <http://example.org/p> \"v\" .\n";
    let (status, _, body) = send(
        &router,
        put_file("bt/groups/members", "text/turtle", ttl.as_bytes()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, content_type, bytes) =
        send_raw(&router, get_file("bt/groups/members", Some(TOKEN))).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        content_type
            .as_deref()
            .unwrap_or("")
            .starts_with("text/turtle"),
        "{content_type:?}"
    );
    assert!(String::from_utf8(bytes).unwrap().contains("example.org/p"));

    let mut request = get_file("bt/groups/members", Some(TOKEN));
    request
        .headers_mut()
        .insert(header::ACCEPT, "application/n-triples".parse().unwrap());
    let (status, content_type, bytes) = send_raw(&router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        content_type
            .as_deref()
            .unwrap_or("")
            .starts_with("application/n-triples"),
        "{content_type:?}"
    );
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("<http://example.org/p> \"v\""), "{text}");
}

#[tokio::test]
async fn put_file_rejects_invalid_turtle() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, body) = send(
        &router,
        put_file("bt/teasers/a.ttl", "text/turtle", b"<a> <b>"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let body = json(&body);
    assert_eq!(body["error"], "validation");
    assert_eq!(body["field"], "body");
}

#[tokio::test]
async fn an_acl_put_never_reaches_the_atproto_namespace() {
    // Stage 4c, H0: the service writes under bt/ alone, so a container in
    // /~/at/ (no place in the namespace, or a collection) is refused as a
    // path before any write, never a logged 500 from the guard. The 422 is
    // `valid_file_path`'s; the guard's own refusals behind it are defence in
    // depth, their answers pinned by `acl_write_answer`'s unit test.
    let (db, _dir, router, stores) = harness_with_stores(Some(TOKEN)).await;
    send(
        &router,
        call("POST", "/internal/v1/accounts", Some(alice())),
    )
    .await;
    let id = db::find_by_username(&db.pool, "alice")
        .await
        .unwrap()
        .unwrap()
        .id;
    for path in ["at/foo/", "at/app.bsky.feed.post/"] {
        let target = format!("https://alice.brolly.test/~/{path}");
        let acl = owner_only_acl(&target, &target);
        let (status, _, _) = send(&router, put_acl(path, Some(TOKEN), &acl)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
        let pod = stores.pod(id).unwrap();
        assert!(
            brolly_store::resources::PodRead::meta(&pod.read_store(), &target)
                .unwrap()
                .is_none(),
            "{path}: nothing made"
        );
    }
}

// --- streamed file reads (stage 4d, P1) --------------------------------------------

#[tokio::test]
async fn get_file_streams_a_binary_with_content_length() {
    let (_db, _dir, router) = with_alice().await;
    let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let (status, _, _) = send(&router, put_file("bt/s/big.png", "image/png", &payload)).await;
    assert_eq!(status, StatusCode::CREATED);
    let response = router
        .clone()
        .oneshot(get_file("bt/s/big.png", Some(TOKEN)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "200000");
    assert_eq!(response.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/png");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.to_vec(), payload);
}

#[tokio::test]
async fn get_file_answers_a_single_range() {
    let (_db, _dir, router) = with_alice().await;
    let payload: Vec<u8> = (0..100u8).collect();
    let (status, _, _) = send(&router, put_file("bt/s/r.png", "image/png", &payload)).await;
    assert_eq!(status, StatusCode::CREATED);
    let mut request = get_file("bt/s/r.png", Some(TOKEN));
    request
        .headers_mut()
        .insert(header::RANGE, "bytes=10-19".parse().unwrap());
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 10-19/100");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.to_vec(), &payload[10..20]);
}

// --- streamed file writes (stage 4d, P1) -------------------------------------------

#[tokio::test]
async fn a_streamed_file_put_lands_and_reads_back() {
    let (_db, _dir, router) = with_alice().await;
    let payload: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
    let parts: Vec<Result<Bytes, std::io::Error>> = payload
        .chunks(10_000)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    let request = Request::builder()
        .method("PUT")
        .uri(format!("{FILES}/bt/s/streamed.png"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from_stream(futures_util::stream::iter(parts)))
        .unwrap();
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, content_type, bytes) =
        send_raw(&router, get_file("bt/s/streamed.png", Some(TOKEN))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type.as_deref(), Some("image/png"));
    assert_eq!(bytes, payload);
}

#[tokio::test]
async fn a_streamed_file_over_the_limit_is_the_too_large_json() {
    let (_db, _dir, router) = with_alice().await;
    let max = brolly_domain::media::MAX_UPLOAD_BYTES;
    // Declared: refused before a byte is read.
    let mut declared = file_call(
        "PUT",
        &format!("{FILES}/bt/big.png"),
        Some("image/png"),
        b"",
        Some(TOKEN),
        None,
    );
    *declared.body_mut() = Body::from_stream(futures_util::stream::poll_fn(
        |_| -> std::task::Poll<Option<Result<Bytes, std::io::Error>>> {
            panic!("the body was read")
        },
    ));
    declared.headers_mut().insert(
        header::CONTENT_LENGTH,
        (max + 1).to_string().parse().unwrap(),
    );
    let (status, _, body) = send(&router, declared).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(json(&body)["error"], "too_large");
    assert_eq!(json(&body)["max_bytes"], max);

    // Undeclared, in chunks.
    let parts: Vec<Result<Bytes, std::io::Error>> = (0..=max / (1024 * 1024))
        .map(|_| Ok(Bytes::from(vec![0u8; 1024 * 1024])))
        .collect();
    let request = Request::builder()
        .method("PUT")
        .uri(format!("{FILES}/bt/big.png"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from_stream(futures_util::stream::iter(parts)))
        .unwrap();
    let (status, _, body) = send(&router, request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(json(&body)["error"], "too_large");
    let (status, _) = public_get(&router, "/~/bt/big.png").await;
    assert_ne!(status, StatusCode::OK);
}

#[tokio::test]
async fn an_empty_streamed_file_is_422() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, body) = send(&router, put_file("bt/empty.png", "image/png", b"")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json(&body)["field"], "body");
}

#[tokio::test]
async fn a_turtle_file_is_still_parsed_whole() {
    let (_db, _dir, router) = with_alice().await;
    let (status, _, body) = send(
        &router,
        put_file("bt/bad.ttl", "text/turtle", b"this is not turtle <"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(json(&body)["field"], "body");
    let (status, _, _) = send(
        &router,
        put_file(
            "bt/good.ttl",
            "text/turtle",
            br#"<> <https://example.org/title> "ok" ."#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn an_unknown_account_is_404_before_the_body_is_read() {
    let (_db, _dir, router) = with_alice().await;
    let mut request = file_call(
        "PUT",
        "/internal/v1/accounts/nobody/files/bt/a.png",
        Some("image/png"),
        b"",
        Some(TOKEN),
        None,
    );
    *request.body_mut() = Body::from_stream(futures_util::stream::poll_fn(
        |_| -> std::task::Poll<Option<Result<Bytes, std::io::Error>>> {
            panic!("the body was read")
        },
    ));
    let (status, _, _) = send(&router, request).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
