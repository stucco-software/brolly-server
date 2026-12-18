//! bsky.app's Settings → Account (spec 2026-12-18, T15): chat through the
//! proxy, custom handles, and the account methods the dashboard owns.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use brolly_server::AppState;
use brolly_server::bluesky_account::seam::Resolve;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use support::*;

const PASSWORD: &str = "correct-horse-battery";

// --- the fakes ----------------------------------------------------------------------

/// DNS, `.well-known` and the PLC directory, in memory.
#[derive(Default)]
struct World {
    txt: Mutex<HashMap<String, Vec<String>>>,
    well_known: Mutex<HashMap<String, String>>,
    submitted: Mutex<Vec<(String, Value)>>,
    refuse: Mutex<bool>,
}

impl Resolve for World {
    fn txt<'a>(
        &'a self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Vec<String>> + Send + 'a>> {
        Box::pin(async move {
            self.txt
                .lock()
                .unwrap()
                .get(name)
                .cloned()
                .unwrap_or_default()
        })
    }

    fn well_known<'a>(
        &'a self,
        domain: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move { self.well_known.lock().unwrap().get(domain).cloned() })
    }

    fn submit<'a>(
        &'a self,
        did: &'a str,
        operation: &'a Value,
    ) -> brolly_server::bluesky_account::seam::Submission<'a> {
        Box::pin(async move {
            if *self.refuse.lock().unwrap() {
                return Some(Err("refused".to_string()));
            }
            self.submitted
                .lock()
                .unwrap()
                .push((did.to_string(), operation.clone()));
            Some(Ok(()))
        })
    }
}

fn switches(bluesky: bool) -> Switches {
    Switches {
        bluesky,
        ..Switches::off()
    }
}

/// The harness with the fake world installed.
async fn world(bluesky: bool) -> (Harness, Arc<World>) {
    let h = harness_switched(switches(bluesky)).await;
    let world = Arc::new(World::default());
    let state = AppState {
        handle_resolver: Some(world.clone()),
        ..h.state.clone()
    };
    (h.with_state(state), world)
}

/// A member with a `did:plc`, its genesis logged, and a primary-password
/// session.
struct Bsky {
    member: Member,
    did: String,
    access: String,
    refresh: String,
}

async fn bsky_member(h: &Harness, username: &str) -> Bsky {
    let member = member(h, username).await;
    brolly_server::provision::atproto_identity(
        &h.db.pool,
        &h.stores,
        member.id,
        username,
        BASE,
        None,
        h.state.media_sync,
    )
    .await
    .unwrap();
    let login = create_session(h, &format!("{username}.{BASE}"), PASSWORD).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.body);
    let login = login.json();
    Bsky {
        did: login["did"].as_str().unwrap().to_string(),
        access: login["accessJwt"].as_str().unwrap().to_string(),
        refresh: login["refreshJwt"].as_str().unwrap().to_string(),
        member,
    }
}

async fn xrpc(
    h: &Harness,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Reply {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, BASE);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    send(h, request.body(body).unwrap()).await
}

async fn create_session(h: &Harness, identifier: &str, password: &str) -> Reply {
    xrpc(
        h,
        "POST",
        "/xrpc/com.atproto.server.createSession",
        None,
        Some(json!({"identifier": identifier, "password": password})),
    )
    .await
}

async fn update_handle(h: &Harness, token: &str, handle: &str) -> Reply {
    xrpc(
        h,
        "POST",
        "/xrpc/com.atproto.identity.updateHandle",
        Some(token),
        Some(json!({"handle": handle})),
    )
    .await
}

fn by_txt(world: &World, handle: &str, did: &str) {
    world
        .txt
        .lock()
        .unwrap()
        .insert(format!("_atproto.{handle}"), vec![format!("did={did}")]);
}

async fn stored_handle(h: &Harness, m: &Member) -> Option<String> {
    sqlx::query_scalar("SELECT atproto_handle FROM users WHERE id = $1")
        .bind(m.id)
        .fetch_one(&h.db.pool)
        .await
        .unwrap()
}

async fn chain(h: &Harness, m: &Member) -> Vec<(String, Value, Option<String>)> {
    sqlx::query_as("SELECT cid, operation, prev FROM atproto_plc_operations WHERE user_id = $1 ORDER BY created_at")
        .bind(m.id)
        .fetch_all(&h.db.pool)
        .await
        .unwrap()
}

// --- Task 1.2: the migration ------------------------------------------------------

#[tokio::test]
async fn a_users_custom_handle_is_unique_case_insensitively() {
    let h = harness_switched(Switches::off()).await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    sqlx::query("UPDATE users SET atproto_handle = 'alice.example' WHERE id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let taken = sqlx::query("UPDATE users SET atproto_handle = 'ALICE.example' WHERE id = $1")
        .bind(bob.id)
        .execute(&h.db.pool)
        .await;
    assert!(taken.is_err(), "a second holder, in any case, is refused");
    // The pending reservation has its own uniqueness.
    sqlx::query("UPDATE users SET atproto_handle_pending = 'x.example' WHERE id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let raced = sqlx::query("UPDATE users SET atproto_handle_pending = 'X.EXAMPLE' WHERE id = $1")
        .bind(bob.id)
        .execute(&h.db.pool)
        .await;
    assert!(raced.is_err());
    // NULL is the default handle, and many hold it.
    let (nulls,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM users WHERE atproto_handle IS NULL")
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    assert_eq!(nulls, 1);
}

// --- Task 9.1: chat -----------------------------------------------------------------

const CHAT_DID: &str = "did:plc:chatchatchatchatchatchat";

#[derive(Clone)]
struct Seen {
    path_and_query: String,
    headers: axum::http::HeaderMap,
}

/// A stub service that records what reaches it.
async fn stub_service() -> (String, Arc<Mutex<Vec<Seen>>>) {
    let seen = Arc::new(Mutex::new(Vec::<Seen>::new()));
    let record = seen.clone();
    let app = axum::Router::new().fallback(move |request: Request<Body>| {
        let record = record.clone();
        async move {
            let (parts, body) = request.into_parts();
            let _ = body.collect().await;
            record.lock().unwrap().push(Seen {
                path_and_query: parts.uri.path_and_query().unwrap().to_string(),
                headers: parts.headers,
            });
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"convos": []}).to_string()))
                .unwrap()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (origin, seen)
}

/// A stand-in PLC directory answering the chat service's DID document.
async fn stub_plc(chat_origin: String) -> String {
    let app = axum::Router::new().fallback(move |request: Request<Body>| {
        let chat_origin = chat_origin.clone();
        async move {
            let did = request.uri().path().trim_start_matches('/').to_string();
            if did == CHAT_DID {
                let doc = json!({
                    "id": CHAT_DID,
                    "service": [{"id": "#bsky_chat", "type": "BskyChatService", "serviceEndpoint": chat_origin}],
                });
                axum::response::Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/did+ld+json")
                    .body(Body::from(doc.to_string()))
                    .unwrap()
            } else {
                axum::response::Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::empty())
                    .unwrap()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// Every switch value: chat is today's behaviour.
async fn chat_harness() -> (Harness, Arc<Mutex<Vec<Seen>>>) {
    let (appview_origin, _) = stub_service().await;
    let (chat_origin, seen) = stub_service().await;
    let plc = stub_plc(chat_origin).await;
    let appview =
        brolly_server::appview::AppView::for_tests(&appview_origin, "did:web:appview.test")
            .unwrap()
            .with_plc_directory(&plc)
            .unwrap();
    let h = harness_switched(Switches::from_env()).await;
    let state = AppState {
        appview: Some(Arc::new(appview)),
        ..h.state.clone()
    };
    (h.with_state(state), seen)
}

async fn chat(h: &Harness, token: &str) -> Reply {
    send(
        h,
        Request::builder()
            .uri("/xrpc/chat.bsky.convo.listConvos?limit=5")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("atproto-proxy", format!("{CHAT_DID}#bsky_chat"))
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn chat_calls_forward_to_the_resolved_chat_service() {
    let (h, seen) = chat_harness().await;
    let alice = bsky_member(&h, "alice").await;
    let reply = chat(&h, &alice.access).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].path_and_query,
        "/xrpc/chat.bsky.convo.listConvos?limit=5"
    );
}

#[tokio::test]
async fn the_service_auth_jwt_names_the_chat_did_and_the_method() {
    let (h, seen) = chat_harness().await;
    let alice = bsky_member(&h, "alice").await;
    chat(&h, &alice.access).await;
    let seen = seen.lock().unwrap().clone();
    let authorization = seen[0].headers["authorization"]
        .to_str()
        .unwrap()
        .to_string();
    let jwt = authorization.strip_prefix("Bearer ").unwrap();
    let (private, _) = brolly_identity::db::load_key(
        &h.db.pool,
        alice.member.id,
        brolly_atproto::keys::ATPROTO_SIGNING,
    )
    .await
    .unwrap()
    .unwrap();
    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    brolly_atproto::service_auth::verify(
        jwt,
        &key.did_key(),
        CHAT_DID,
        "chat.bsky.convo.listConvos",
        time::OffsetDateTime::now_utc().unix_timestamp(),
    )
    .expect("aud is the chat DID, lxm the method, signed by the member's key");
}

#[tokio::test]
async fn an_app_password_without_chat_is_refused() {
    let (h, seen) = chat_harness().await;
    let alice = bsky_member(&h, "alice").await;
    let created = xrpc(
        &h,
        "POST",
        "/xrpc/com.atproto.server.createAppPassword",
        Some(&alice.access),
        Some(json!({"name": "plain"})),
    )
    .await;
    let password = created.json()["password"].as_str().unwrap().to_string();
    let login = create_session(&h, &format!("alice.{BASE}"), &password)
        .await
        .json();
    let reply = chat(&h, login["accessJwt"].as_str().unwrap()).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "InvalidToken");
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_chat_declaration_record_writes_through_put_record() {
    let h = harness_switched(Switches::from_env()).await;
    let alice = bsky_member(&h, "alice").await;
    let reply = xrpc(
        &h,
        "POST",
        "/xrpc/com.atproto.repo.putRecord",
        Some(&alice.access),
        Some(json!({
            "repo": alice.did,
            "collection": "chat.bsky.actor.declaration",
            "rkey": "self",
            "record": {"$type": "chat.bsky.actor.declaration", "allowIncoming": "following"},
        })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let got = xrpc(
        &h,
        "GET",
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo={}&collection=chat.bsky.actor.declaration&rkey=self",
            alice.did
        ),
        None,
        None,
    )
    .await;
    assert_eq!(got.json()["value"]["allowIncoming"], "following");
}

// --- Task 9.2: custom handles -------------------------------------------------------

#[tokio::test]
async fn a_custom_domain_with_a_txt_record_becomes_the_handle() {
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    by_txt(&world, "alice.example.com", &alice.did);
    let reply = update_handle(&h, &alice.access, "Alice.Example.com").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json(), json!({}));
    assert_eq!(
        stored_handle(&h, &alice.member).await.as_deref(),
        Some("alice.example.com")
    );
}

#[tokio::test]
async fn a_custom_domain_with_well_known_becomes_the_handle() {
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    world
        .well_known
        .lock()
        .unwrap()
        .insert("alice.example.org".into(), format!("{}\n", alice.did));
    let reply = update_handle(&h, &alice.access, "alice.example.org").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(
        stored_handle(&h, &alice.member).await.as_deref(),
        Some("alice.example.org")
    );
}

#[tokio::test]
async fn the_plc_operation_names_the_new_handle_and_chains_on_prev() {
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    by_txt(&world, "alice.example.com", &alice.did);
    update_handle(&h, &alice.access, "alice.example.com").await;
    let log = chain(&h, &alice.member).await;
    assert_eq!(log.len(), 2);
    let (genesis_cid, _, _) = &log[0];
    let (_, operation, prev) = &log[1];
    assert_eq!(prev.as_deref(), Some(genesis_cid.as_str()));
    assert_eq!(operation["alsoKnownAs"], json!(["at://alice.example.com"]));
    assert_eq!(operation["prev"], json!(genesis_cid));
    let submitted = world.submitted.lock().unwrap().clone();
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0].0, alice.did);
    assert_eq!(&submitted[0].1, operation);
}

#[tokio::test]
async fn a_refused_plc_submission_changes_nothing() {
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    by_txt(&world, "alice.example.com", &alice.did);
    *world.refuse.lock().unwrap() = true;
    let reply = update_handle(&h, &alice.access, "alice.example.com").await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY, "{}", reply.body);
    assert_eq!(
        chain(&h, &alice.member).await.len(),
        1,
        "not the chain head"
    );
    assert_eq!(stored_handle(&h, &alice.member).await, None);
    let pending: Option<String> =
        sqlx::query_scalar("SELECT atproto_handle_pending FROM users WHERE id = $1")
            .bind(alice.member.id)
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    assert_eq!(pending, None, "the reservation is released");
}

#[tokio::test]
async fn an_identity_event_is_emitted() {
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    by_txt(&world, "alice.example.com", &alice.did);
    let mut events = h.state.commits.subscribe();
    update_handle(&h, &alice.access, "alice.example.com").await;
    let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    match event {
        brolly_atproto::firehose::Event::Identity(identity) => {
            assert_eq!(identity.did, alice.did);
            assert_eq!(identity.handle.as_deref(), Some("alice.example.com"));
        }
        _ => panic!("expected #identity"),
    }
}

async fn with_custom_handle(h: &Harness, world: &World) -> Bsky {
    let alice = bsky_member(h, "alice").await;
    by_txt(world, "alice.example.com", &alice.did);
    let reply = update_handle(h, &alice.access, "alice.example.com").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    alice
}

#[tokio::test]
async fn resolve_handle_finds_the_custom_handle() {
    let (h, world) = world(true).await;
    let alice = with_custom_handle(&h, &world).await;
    let reply = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.identity.resolveHandle?handle=ALICE.example.com",
        None,
        None,
    )
    .await;
    assert_eq!(reply.json()["did"], alice.did);
}

#[tokio::test]
async fn create_session_accepts_the_custom_handle() {
    let (h, world) = world(true).await;
    let alice = with_custom_handle(&h, &world).await;
    let login = create_session(&h, "alice.example.com", PASSWORD).await;
    assert_eq!(login.status, StatusCode::OK, "{}", login.body);
    assert_eq!(login.json()["did"], alice.did);
    assert_eq!(login.json()["handle"], "alice.example.com");
}

#[tokio::test]
async fn get_session_and_describe_repo_report_it() {
    let (h, world) = world(true).await;
    let alice = with_custom_handle(&h, &world).await;
    let session = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.server.getSession",
        Some(&alice.access),
        None,
    )
    .await;
    assert_eq!(session.json()["handle"], "alice.example.com");
    let refreshed = xrpc(
        &h,
        "POST",
        "/xrpc/com.atproto.server.refreshSession",
        Some(&alice.refresh),
        None,
    )
    .await;
    assert_eq!(refreshed.json()["handle"], "alice.example.com");
    let described = xrpc(
        &h,
        "GET",
        &format!("/xrpc/com.atproto.repo.describeRepo?repo={}", alice.did),
        None,
        None,
    )
    .await
    .json();
    assert_eq!(described["handle"], "alice.example.com");
    assert_eq!(
        described["didDoc"]["alsoKnownAs"],
        json!(["at://alice.example.com"])
    );
    let by_handle = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.repo.describeRepo?repo=alice.example.com",
        None,
        None,
    )
    .await;
    assert_eq!(by_handle.json()["did"], alice.did);
}

#[tokio::test]
async fn a_custom_handle_keeps_working_with_the_switch_off() {
    let (h, world) = world(true).await;
    let alice = with_custom_handle(&h, &world).await;
    let off = h.reswitched(switches(false));
    let session = xrpc(
        &off,
        "GET",
        "/xrpc/com.atproto.server.getSession",
        Some(&alice.access),
        None,
    )
    .await;
    assert_eq!(session.json()["handle"], "alice.example.com");
}

#[tokio::test]
async fn going_back_to_the_default_clears_it() {
    let (h, world) = world(true).await;
    let alice = with_custom_handle(&h, &world).await;
    let reply = update_handle(&h, &alice.access, &format!("alice.{BASE}")).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(stored_handle(&h, &alice.member).await, None);
    let log = chain(&h, &alice.member).await;
    assert_eq!(
        log.last().unwrap().1["alsoKnownAs"],
        json!([format!("at://alice.{BASE}")])
    );
    let session = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.server.getSession",
        Some(&alice.access),
        None,
    )
    .await;
    assert_eq!(session.json()["handle"], format!("alice.{BASE}"));
}

#[tokio::test]
async fn another_name_under_the_base_is_refused() {
    let (h, _world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    for name in [
        format!("bob.{BASE}"),
        BASE.to_string(),
        format!("x.alice.{BASE}"),
    ] {
        let reply = update_handle(&h, &alice.access, &name).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(reply.json()["error"], "InvalidHandle");
        assert_eq!(
            reply.json()["message"],
            "Handle must be your default handle or a domain you control"
        );
    }
    for bad in ["not a handle", "alice.local", "alice.example", "x"] {
        let reply = update_handle(&h, &alice.access, bad).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{bad}");
        assert_eq!(reply.json()["error"], "InvalidHandle", "{bad}");
    }
}

#[tokio::test]
async fn a_handle_another_member_holds_is_refused() {
    let (h, world) = world(true).await;
    let _alice = with_custom_handle(&h, &world).await;
    let bob = bsky_member(&h, "bob").await;
    by_txt(&world, "alice.example.com", &bob.did);
    let reply = update_handle(&h, &bob.access, "alice.example.com").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "HandleNotAvailable");
}

#[tokio::test]
async fn a_domain_that_does_not_resolve_to_the_did_is_refused() {
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    by_txt(
        &world,
        "alice.example.com",
        "did:plc:someoneelseentirely000",
    );
    let reply = update_handle(&h, &alice.access, "alice.example.com").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "InvalidHandle");
    assert!(
        reply.json()["message"]
            .as_str()
            .unwrap()
            .contains("does not resolve to your DID")
    );
    assert_eq!(chain(&h, &alice.member).await.len(), 1);
}

#[tokio::test]
async fn a_did_web_member_is_refused() {
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    sqlx::query("UPDATE users SET did_plc = NULL WHERE id = $1")
        .bind(alice.member.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    by_txt(&world, "alice.example.com", &alice.did);
    let reply = update_handle(&h, &alice.access, "alice.example.com").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(reply.json()["error"], "InvalidRequest");
    assert_eq!(
        reply.json()["message"],
        "Your identity can't change handles yet"
    );
}

#[tokio::test]
async fn an_app_password_or_oauth_session_is_refused() {
    // OAuth's arm is `CallerKind::may_manage_app_passwords`, tested with the
    // app passwords it already governs; an app password is refused here.
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    by_txt(&world, "alice.example.com", &alice.did);
    let created = xrpc(
        &h,
        "POST",
        "/xrpc/com.atproto.server.createAppPassword",
        Some(&alice.access),
        Some(json!({"name": "app", "privileged": true})),
    )
    .await;
    let password = created.json()["password"].as_str().unwrap().to_string();
    let login = create_session(&h, &format!("alice.{BASE}"), &password)
        .await
        .json();
    let reply = update_handle(
        &h,
        login["accessJwt"].as_str().unwrap(),
        "alice.example.com",
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.json()["error"], "InvalidToken");
    assert_eq!(reply.json()["message"], "Bad token method");
}

#[tokio::test]
async fn the_eleventh_change_in_a_day_is_429() {
    let (h, world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    by_txt(&world, "alice.example.com", &alice.did);
    for n in 0..10 {
        let handle = if n % 2 == 0 {
            "alice.example.com".to_string()
        } else {
            format!("alice.{BASE}")
        };
        let reply = update_handle(&h, &alice.access, &handle).await;
        assert_eq!(reply.status, StatusCode::OK, "{n}: {}", reply.body);
    }
    let reply = update_handle(&h, &alice.access, "alice.example.com").await;
    assert_eq!(reply.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn the_minute_pass_repairs_the_column_from_the_plc_log() {
    let (h, world) = world(true).await;
    let alice = with_custom_handle(&h, &world).await;
    // The PLC took it; the column write was lost.
    sqlx::query("UPDATE users SET atproto_handle = NULL WHERE id = $1")
        .bind(alice.member.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let mut events = h.state.commits.subscribe();
    let repaired = brolly_server::bluesky_account::repair_handles(&h.state).await;
    assert_eq!(repaired, 1);
    assert_eq!(
        stored_handle(&h, &alice.member).await.as_deref(),
        Some("alice.example.com")
    );
    assert!(matches!(
        events.try_recv(),
        Ok(brolly_atproto::firehose::Event::Identity(_))
    ));
    // Nothing to repair the second time.
    assert_eq!(
        brolly_server::bluesky_account::repair_handles(&h.state).await,
        0
    );
    // And through the pass itself.
    sqlx::query("UPDATE users SET atproto_handle = NULL WHERE id = $1")
        .bind(alice.member.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let report = brolly_server::recovery::pass(&h.state).await;
    assert_eq!(report.handles_repaired, 1);
}

#[tokio::test]
async fn the_username_webid_and_acct_do_not_change() {
    let (h, world) = world(true).await;
    let alice = with_custom_handle(&h, &world).await;
    let user = brolly_identity::db::find_by_id(&h.db.pool, alice.member.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.username, "alice");
    let me = get(
        &h,
        "/api/v1/accounts/verify_credentials",
        Some(&alice.member.token),
    )
    .await
    .json();
    assert_eq!(me["acct"], "alice");
    let did_web = send(
        &h,
        Request::builder()
            .uri("/.well-known/did.json")
            .header(header::HOST, format!("alice.{BASE}"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(
        did_web.body.contains(&format!("at://alice.{BASE}")),
        "{}",
        did_web.body
    );
    assert!(!did_web.body.contains("alice.example.com"));
}

#[tokio::test]
async fn update_handle_off_is_501() {
    let (h, world) = world(false).await;
    let alice = bsky_member(&h, "alice").await;
    by_txt(&world, "alice.example.com", &alice.did);
    let reply = update_handle(&h, &alice.access, "alice.example.com").await;
    assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
    assert_eq!(stored_handle(&h, &alice.member).await, None);
}

// --- Task 9.3: the other account methods --------------------------------------------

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

#[tokio::test]
async fn email_password_deactivate_delete_point_to_the_dashboard() {
    let (h, _world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    for method in DASHBOARD_METHODS {
        let reply = xrpc(
            &h,
            "POST",
            &format!("/xrpc/{method}"),
            Some(&alice.access),
            Some(json!({})),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{method}");
        assert_eq!(reply.json()["error"], "InvalidRequest", "{method}");
        assert_eq!(
            reply.json()["message"],
            format!("Manage this from your account page: https://{BASE}/account"),
            "{method}"
        );
    }
}

#[tokio::test]
async fn invite_codes_are_empty() {
    let (h, _world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    let reply = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.server.getAccountInviteCodes",
        Some(&alice.access),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), json!({"codes": []}));
}

#[tokio::test]
async fn check_account_status_reads_the_books() {
    let (h, _world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    let reply = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.server.checkAccountStatus",
        Some(&alice.access),
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let status = reply.json();
    assert_eq!(status["activated"], true);
    assert_eq!(status["validDid"], true);
    let repo = brolly_atproto::state::load(&h.db.pool, alice.member.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status["repoCommit"], repo.root_cid);
    assert_eq!(status["repoRev"], repo.rev.as_str());
    assert!(status["repoBlocks"].as_u64().unwrap() >= 1);
    assert_eq!(status["indexedRecords"], 0);
    assert_eq!(status["privateStateValues"], 0);
    assert_eq!(status["expectedBlobs"], 0);
    assert_eq!(status["importedBlobs"], 0);
    let anonymous = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.server.checkAccountStatus",
        None,
        None,
    )
    .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn get_session_reports_email_confirmed() {
    let (h, _world) = world(true).await;
    let alice = bsky_member(&h, "alice").await;
    sqlx::query("UPDATE users SET email = 'alice@example.com' WHERE id = $1")
        .bind(alice.member.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let session = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.server.getSession",
        Some(&alice.access),
        None,
    )
    .await
    .json();
    assert_eq!(session["email"], "alice@example.com");
    assert_eq!(session["emailConfirmed"], false);
    sqlx::query("UPDATE users SET email_verified = true WHERE id = $1")
        .bind(alice.member.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let session = xrpc(
        &h,
        "GET",
        "/xrpc/com.atproto.server.getSession",
        Some(&alice.access),
        None,
    )
    .await
    .json();
    assert_eq!(session["emailConfirmed"], true);
}

#[tokio::test]
async fn account_methods_off_are_501() {
    let (h, _world) = world(false).await;
    let alice = bsky_member(&h, "alice").await;
    for method in DASHBOARD_METHODS.iter().chain(&[
        "com.atproto.server.getAccountInviteCodes",
        "com.atproto.server.checkAccountStatus",
    ]) {
        let reply = xrpc(
            &h,
            "POST",
            &format!("/xrpc/{method}"),
            Some(&alice.access),
            Some(json!({})),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{method}");
    }
}
