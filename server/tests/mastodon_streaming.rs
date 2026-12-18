//! Mastodon Tier 2 (spec 2026-12-18, S2, T13): the event bus's producers,
//! and the streaming WebSocket, over a real socket.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use axum::http::StatusCode;
use brolly_server::social::{Event, Kind};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use support::*;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn streaming() -> Switches {
    Switches {
        streaming: true,
        ..Switches::tier_2()
    }
}

async fn on() -> Harness {
    harness_switched(streaming()).await
}

fn id_of(status: &Value) -> String {
    status["id"].as_str().unwrap().to_string()
}

fn drain(rx: &mut tokio::sync::broadcast::Receiver<Event>) -> Vec<Event> {
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        out.push(event);
    }
    out
}

async fn serve(router: axum::Router) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    addr
}

async fn open(addr: std::net::SocketAddr, token: &str, query: &str) -> Socket {
    let (socket, response) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/api/v1/streaming?access_token={token}&{query}"
    ))
    .await
    .expect("the stream opens");
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    socket
}

async fn connect_status(
    addr: std::net::SocketAddr,
    request: impl IntoClientRequest + Unpin,
) -> u16 {
    match tokio_tungstenite::connect_async(request).await {
        Ok((_, response)) => response.status().as_u16(),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => response.status().as_u16(),
        Err(e) => panic!("{addr}: {e}"),
    }
}

/// The next text frame, within a few seconds.
async fn next(socket: &mut Socket) -> Option<Value> {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(4), socket.next())
            .await
            .ok()??
            .ok()?;
        match message {
            Message::Text(text) => return serde_json::from_str(text.as_str()).ok(),
            Message::Close(_) => return None,
            _ => continue,
        }
    }
}

/// Every text frame that arrives within `ms`.
async fn frames_within(socket: &mut Socket, ms: u64) -> Vec<Value> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    while let Ok(Some(Ok(message))) = tokio::time::timeout_at(deadline, socket.next()).await {
        if let Message::Text(text) = message {
            out.push(serde_json::from_str(text.as_str()).unwrap());
        }
    }
    out
}

/// The first frame of `event` (and stream) within a few seconds.
async fn expect(socket: &mut Socket, event: &str) -> Value {
    for _ in 0..20 {
        let frame = next(socket)
            .await
            .unwrap_or_else(|| panic!("no {event} frame"));
        if frame["event"] == event {
            return frame;
        }
    }
    panic!("no {event} frame");
}

fn payload(frame: &Value) -> Value {
    serde_json::from_str(frame["payload"].as_str().unwrap()).unwrap()
}

async fn subscribe(socket: &mut Socket, message: Value) {
    socket
        .send(Message::Text(message.to_string()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
}

async fn token_with(h: &Harness, m: &Member, scopes: &str) -> String {
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Scoped",
        &["https://app.example/cb".into()],
        scopes,
        None,
    )
    .await
    .unwrap();
    brolly_mastodon::oauth::issue_token(&h.db.pool, &app.app.client_id, m.id, scopes)
        .await
        .unwrap()
}

// --- Task 7.1: producers ------------------------------------------------------------

#[tokio::test]
async fn a_delivered_post_emits_delivered() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let mut rx = h.state.events.subscribe();
    post_status(&h, &alice, "status=hello").await;
    let events = drain(&mut rx);
    assert!(
        events.iter().any(|e| matches!(e,
            Event::Delivered { recipient, kind: Kind::Create, .. } if *recipient == bob.id)),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_follow_emits_followed() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let mut rx = h.state.events.subscribe();
    follow(&h, &bob, &alice).await;
    let events = drain(&mut rx);
    assert!(
        events.iter().any(|e| matches!(e,
            Event::Followed { recipient, follower, pending: false }
                if *recipient == alice.id && *follower == bob.actor())),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_public_post_emits_public_with_tags() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let mut rx = h.state.events.subscribe();
    let st = post_status(&h, &alice, "status=hi+%23Rust").await;
    post_status(&h, &alice, "status=quiet&visibility=private").await;
    let events = drain(&mut rx);
    let public: Vec<&Event> = events
        .iter()
        .filter(|e| matches!(e, Event::Public { .. }))
        .collect();
    assert_eq!(public.len(), 1, "{events:?}");
    let Event::Public {
        note,
        author,
        tags,
        has_media,
    } = public[0]
    else {
        unreachable!()
    };
    assert_eq!(*note, iri_of(&st));
    assert_eq!(*author, alice.actor());
    assert_eq!(*tags, vec!["rust".to_string()]);
    assert!(!has_media);
}

#[tokio::test]
async fn a_delete_emits_deleted() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let public = post_status(&h, &alice, "status=hello").await;
    let private = post_status(&h, &alice, "status=quiet&visibility=private").await;
    let mut rx = h.state.events.subscribe();
    delete(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&public)),
        &alice.token,
    )
    .await;
    delete(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&private)),
        &alice.token,
    )
    .await;
    let events = drain(&mut rx);
    assert!(
        events.iter().any(|e| matches!(e,
            Event::Deleted { id, recipients: None } if *id == id_of(&public))),
        "{events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e,
            Event::Deleted { id, recipients: Some(r) }
                if *id == id_of(&private) && r.contains(&bob.id) && r.contains(&alice.id))),
        "{events:?}"
    );
}

#[tokio::test]
async fn an_edit_emits_edited() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=one").await;
    let mut rx = h.state.events.subscribe();
    let edited = call(
        &h,
        "PUT",
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
        Some("status=two"),
    )
    .await;
    assert_eq!(edited.status, StatusCode::OK);
    let events = drain(&mut rx);
    assert!(
        events.iter().any(|e| matches!(e,
            Event::Edited { note, recipients: None } if *note == iri_of(&st))),
        "{events:?}"
    );
}

#[tokio::test]
async fn an_edit_emits_delivered_update_to_local_boosters() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &alice, "status=one").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", id_of(&st)),
        &bob.token,
        "",
    )
    .await;
    let mut rx = h.state.events.subscribe();
    call(
        &h,
        "PUT",
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
        Some("status=two"),
    )
    .await;
    let events = drain(&mut rx);
    assert!(
        events.iter().any(|e| matches!(e,
            Event::Delivered { recipient, kind: Kind::Update, .. } if *recipient == bob.id)),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_filter_change_emits_filters_changed() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let mut rx = h.state.events.subscribe();
    post(
        &h,
        "/api/v2/filters",
        &alice.token,
        "title=x&context[]=home&keywords_attributes[][keyword]=x",
    )
    .await;
    let events = drain(&mut rx);
    assert!(
        events.iter().any(|e| matches!(e,
            Event::SettingsChanged { member, filters: true } if *member == alice.id)),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_mute_or_block_change_emits_settings_changed() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    for action in ["mute", "block"] {
        let mut rx = h.state.events.subscribe();
        post(
            &h,
            &format!("/api/v1/accounts/{}/{action}", bob.account_id()),
            &alice.token,
            "",
        )
        .await;
        let events = drain(&mut rx);
        assert!(
            events.iter().any(|e| matches!(e,
                Event::SettingsChanged { member, filters: false } if *member == alice.id)),
            "{action}: {events:?}"
        );
    }
}

#[tokio::test]
async fn a_moderation_warning_emits_notice() {
    let h = harness_switched(Switches {
        moderation: true,
        ..streaming()
    })
    .await;
    let admin = member(&h, "admin").await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1")
        .bind(admin.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let alice = member(&h, "alice").await;
    let admin_user = brolly_identity::db::find_by_id(&h.db.pool, admin.id)
        .await
        .unwrap()
        .unwrap();
    let alice_user = brolly_identity::db::find_by_id(&h.db.pool, alice.id)
        .await
        .unwrap()
        .unwrap();
    let mut rx = h.state.events.subscribe();
    brolly_server::moderation::limit_account(&h.state, &admin_user, &alice_user, "spam", None)
        .await
        .unwrap();
    let events = drain(&mut rx);
    let notice = events
        .iter()
        .find_map(|e| match e {
            Event::Notice {
                recipient,
                notification_id,
            } if *recipient == alice.id => Some(notification_id.clone()),
            _ => None,
        })
        .expect("a notice");
    // It names a notification the member has.
    let notifications = get(&h, "/api/v1/notifications", Some(&alice.token))
        .await
        .json();
    assert!(
        notifications
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["id"] == notice.as_str()),
        "{notice}: {notifications}"
    );
}

#[tokio::test]
async fn with_streaming_and_push_off_nothing_is_emitted() {
    let h = harness_switched(Switches::tier_2()).await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let mut rx = h.state.events.subscribe();
    follow(&h, &bob, &alice).await;
    let st = post_status(&h, &alice, "status=hello").await;
    delete(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        &alice.token,
    )
    .await;
    assert_eq!(drain(&mut rx), vec![]);
}

// --- Task 7.2: the endpoint ---------------------------------------------------------

#[tokio::test]
async fn the_token_in_the_query_header_or_protocol_connects() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let addr = serve(h.router.clone()).await;
    // Query.
    open(addr, &alice.token, "stream=user").await;
    // Header.
    let mut request = format!("ws://{addr}/api/v1/streaming?stream=user")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", alice.token).parse().unwrap(),
    );
    assert_eq!(connect_status(addr, request).await, 101);
    // Protocol, echoed back.
    let mut request = format!("ws://{addr}/api/v1/streaming?stream=user")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("sec-websocket-protocol", alice.token.parse().unwrap());
    let (_, response) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(
        response.headers()["sec-websocket-protocol"],
        alice.token.as_str()
    );
}

#[tokio::test]
async fn a_bad_token_is_401_before_upgrade() {
    let h = on().await;
    let addr = serve(h.router.clone()).await;
    let status = connect_status(
        addr,
        format!("ws://{addr}/api/v1/streaming?access_token=nope&stream=user"),
    )
    .await;
    assert_eq!(status, 401);
    let status = connect_status(addr, format!("ws://{addr}/api/v1/streaming?stream=user")).await;
    assert_eq!(status, 401);
}

#[tokio::test]
async fn the_17th_connection_is_429() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let addr = serve(h.router.clone()).await;
    let mut held = Vec::new();
    for _ in 0..16 {
        held.push(open(addr, &alice.token, "stream=user").await);
    }
    let status = connect_status(
        addr,
        format!(
            "ws://{addr}/api/v1/streaming?access_token={}&stream=user",
            alice.token
        ),
    )
    .await;
    assert_eq!(status, 429);
    assert_eq!(h.state.streaming.of(alice.id), 16);
}

#[tokio::test]
async fn the_connection_counter_drops_on_disconnect() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.state.streaming.of(alice.id), 1);
    socket.close(None).await.unwrap();
    drop(socket);
    for _ in 0..40 {
        if h.state.streaming.of(alice.id) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(h.state.streaming.of(alice.id), 0);
    assert_eq!(h.state.streaming.total(), 0);
}

#[tokio::test]
async fn subscribe_and_unsubscribe_on_one_socket() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "").await;
    subscribe(
        &mut socket,
        json!({"type": "subscribe", "stream": "hashtag", "tag": "Rust"}),
    )
    .await;
    post_status(&h, &bob, "status=one+%23rust").await;
    let frame = expect(&mut socket, "update").await;
    assert_eq!(frame["stream"], json!(["hashtag", "rust"]));
    subscribe(
        &mut socket,
        json!({"type": "unsubscribe", "stream": "hashtag", "tag": "rust"}),
    )
    .await;
    post_status(&h, &bob, "status=two+%23rust").await;
    assert_eq!(frames_within(&mut socket, 600).await, Vec::<Value>::new());
}

#[tokio::test]
async fn health_is_ok() {
    let h = on().await;
    let reply = get(&h, "/api/v1/streaming/health", None).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body, "OK");
}

#[tokio::test]
async fn a_revoked_token_closes_the_socket() {
    brolly_server::streaming::RECHECK_MILLIS.store(200, std::sync::atomic::Ordering::Relaxed);
    let h = on().await;
    let alice = member(&h, "alice").await;
    let token = token_with(&h, &alice, "read").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &token, "stream=user").await;
    brolly_mastodon::oauth::revoke_token(&h.db.pool, &token)
        .await
        .unwrap();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Close(Some(frame)) = message {
                return Some(u16::from(frame.code));
            }
        }
        None
    })
    .await
    .expect("closed in time");
    brolly_server::streaming::RECHECK_MILLIS.store(60_000, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(closed, Some(4001));
}

#[tokio::test]
async fn streaming_off_is_404_and_the_instance_has_no_url() {
    let h = harness_switched(Switches::tier_2()).await;
    let alice = member(&h, "alice").await;
    let addr = serve(h.router.clone()).await;
    let status = connect_status(
        addr,
        format!(
            "ws://{addr}/api/v1/streaming?access_token={}&stream=user",
            alice.token
        ),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(
        get(&h, "/api/v1/streaming/health", None).await.status,
        StatusCode::NOT_FOUND
    );
    let v2 = get(&h, "/api/v2/instance", None).await.json();
    assert!(
        v2["configuration"]["urls"].get("streaming").is_none(),
        "{v2}"
    );
    let on = on().await;
    let v2 = get(&on, "/api/v2/instance", None).await.json();
    assert_eq!(
        v2["configuration"]["urls"]["streaming"],
        format!("wss://{BASE}")
    );
}

#[tokio::test]
async fn streaming_on_a_member_subdomain_is_404() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let addr = serve(h.router.clone()).await;
    let mut request = format!(
        "ws://{addr}/api/v1/streaming?access_token={}&stream=user",
        alice.token
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert("host", format!("alice.{BASE}").parse().unwrap());
    assert_eq!(connect_status(addr, request).await, 404);
}

#[tokio::test]
async fn a_read_statuses_token_gets_no_notification_frames() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let token = token_with(&h, &alice, "read:statuses").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &token, "stream=user").await;
    let st = post_status(&h, &alice, "status=mine").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/favourite", id_of(&st)),
        &bob.token,
        "",
    )
    .await;
    let frames = frames_within(&mut socket, 800).await;
    assert!(
        frames.iter().all(|f| f["event"] != "notification"),
        "{frames:?}"
    );
    // And user:notification is refused for it.
    let status = connect_status(
        addr,
        format!("ws://{addr}/api/v1/streaming?access_token={token}&stream=user:notification"),
    )
    .await;
    assert_eq!(status, 400);
}

// --- Task 7.3: frames ---------------------------------------------------------------

#[tokio::test]
async fn user_stream_gets_a_followed_members_post() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    let st = post_status(&h, &bob, "status=hello+alice").await;
    let frame = expect(&mut socket, "update").await;
    assert_eq!(frame["stream"], json!(["user"]));
    assert_eq!(payload(&frame)["id"], st["id"]);
}

#[tokio::test]
async fn user_stream_gets_a_notification_for_a_favourite() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &alice, "status=mine").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/favourite", id_of(&st)),
        &bob.token,
        "",
    )
    .await;
    let frame = expect(&mut socket, "notification").await;
    let n = payload(&frame);
    assert_eq!(n["type"], "favourite");
    assert_eq!(n["account"]["id"], bob.account_id());
    assert_eq!(n["status"]["id"], st["id"]);
    // The same notification the list gives.
    let listed = get(&h, "/api/v1/notifications", Some(&alice.token))
        .await
        .json();
    assert_eq!(listed[0]["id"], n["id"]);
}

#[tokio::test]
async fn user_stream_skips_a_muted_authors_post() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    post(
        &h,
        &format!("/api/v1/accounts/{}/mute", bob.account_id()),
        &alice.token,
        "",
    )
    .await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    post_status(&h, &bob, "status=muted").await;
    let frames = frames_within(&mut socket, 800).await;
    assert!(frames.iter().all(|f| f["event"] != "update"), "{frames:?}");
}

#[tokio::test]
async fn a_mute_mid_connection_applies() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    post_status(&h, &bob, "status=before").await;
    expect(&mut socket, "update").await;
    post(
        &h,
        &format!("/api/v1/accounts/{}/mute", bob.account_id()),
        &alice.token,
        "",
    )
    .await;
    post_status(&h, &bob, "status=after").await;
    let frames = frames_within(&mut socket, 800).await;
    assert!(frames.iter().all(|f| f["event"] != "update"), "{frames:?}");
}

#[tokio::test]
async fn a_hide_filter_keeps_it_off_the_stream() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    post(
        &h,
        "/api/v2/filters",
        &alice.token,
        "title=x&context[]=home&context[]=public&filter_action=hide&keywords_attributes[][keyword]=finale",
    )
    .await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    subscribe(
        &mut socket,
        json!({"type": "subscribe", "stream": "public"}),
    )
    .await;
    post_status(&h, &bob, "status=the+finale").await;
    let frames = frames_within(&mut socket, 800).await;
    assert!(frames.iter().all(|f| f["event"] != "update"), "{frames:?}");
}

#[tokio::test]
async fn public_stream_gets_public_not_followers_only() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=public").await;
    post_status(&h, &bob, "status=quiet&visibility=private").await;
    let st = post_status(&h, &bob, "status=loud").await;
    let frame = expect(&mut socket, "update").await;
    assert_eq!(frame["stream"], json!(["public"]));
    assert_eq!(payload(&frame)["id"], st["id"]);
    let more = frames_within(&mut socket, 500).await;
    assert!(more.iter().all(|f| f["event"] != "update"), "{more:?}");
}

#[tokio::test]
async fn public_media_only_with_media() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=public:media").await;
    post_status(&h, &bob, "status=no+media").await;
    let frames = frames_within(&mut socket, 600).await;
    assert!(frames.is_empty(), "{frames:?}");
    let remote = open(addr, &alice.token, "stream=public:remote").await;
    drop(remote);
}

#[tokio::test]
async fn hashtag_stream_by_tag() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=hashtag&tag=cats").await;
    post_status(&h, &bob, "status=dogs+%23dogs").await;
    let st = post_status(&h, &bob, "status=cats+%23Cats").await;
    let frame = expect(&mut socket, "update").await;
    assert_eq!(frame["stream"], json!(["hashtag", "cats"]));
    assert_eq!(payload(&frame)["id"], st["id"]);
}

#[tokio::test]
async fn list_stream_for_members_only_and_only_the_owners_list() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &alice, &carol).await;
    let list = post(&h, "/api/v1/lists", &alice.token, "title=l")
        .await
        .json();
    let list = list["id"].as_str().unwrap().to_string();
    post(
        &h,
        &format!("/api/v1/lists/{list}/accounts"),
        &alice.token,
        &format!("account_ids[]={}", bob.account_id()),
    )
    .await;
    let addr = serve(h.router.clone()).await;
    // Someone else's list is refused.
    let status = connect_status(
        addr,
        format!(
            "ws://{addr}/api/v1/streaming?access_token={}&stream=list&list={list}",
            carol.token
        ),
    )
    .await;
    assert_eq!(status, 400);
    let mut socket = open(addr, &alice.token, &format!("stream=list&list={list}")).await;
    post_status(&h, &carol, "status=from+carol").await;
    let st = post_status(&h, &bob, "status=from+bob").await;
    let frame = expect(&mut socket, "update").await;
    assert_eq!(frame["stream"], json!(["list", list]));
    assert_eq!(payload(&frame)["id"], st["id"]);
}

#[tokio::test]
async fn direct_stream_gets_a_conversation() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=direct").await;
    let st = post_status(&h, &bob, "status=%40alice+psst&visibility=direct").await;
    let frame = expect(&mut socket, "conversation").await;
    assert_eq!(frame["stream"], json!(["direct"]));
    assert_eq!(payload(&frame)["last_status"]["id"], st["id"]);
}

#[tokio::test]
async fn delete_frames_carry_the_bare_id() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let st = post_status(&h, &bob, "status=gone+soon").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    delete(&h, &format!("/api/v1/statuses/{}", id_of(&st)), &bob.token).await;
    let frame = expect(&mut socket, "delete").await;
    assert_eq!(frame["payload"], st["id"]);
}

#[tokio::test]
async fn status_update_on_edit() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let st = post_status(&h, &bob, "status=one").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    call(
        &h,
        "PUT",
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&bob.token),
        Some("status=two"),
    )
    .await;
    let frame = expect(&mut socket, "status.update").await;
    let status = payload(&frame);
    assert_eq!(status["id"], st["id"]);
    assert!(status["content"].as_str().unwrap().contains("two"));
}

#[tokio::test]
async fn a_private_edit_reaches_only_its_recipients() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &bob).await;
    let st = post_status(&h, &bob, "status=one&visibility=private").await;
    let addr = serve(h.router.clone()).await;
    let mut alices = open(addr, &alice.token, "stream=user").await;
    let mut carols = open(addr, &carol.token, "stream=user").await;
    subscribe(
        &mut carols,
        json!({"type": "subscribe", "stream": "public"}),
    )
    .await;
    call(
        &h,
        "PUT",
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&bob.token),
        Some("status=two"),
    )
    .await;
    expect(&mut alices, "status.update").await;
    let frames = frames_within(&mut carols, 800).await;
    assert!(frames.is_empty(), "{frames:?}");
}

#[tokio::test]
async fn filters_changed_on_a_filter_edit() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    post(
        &h,
        "/api/v2/filters",
        &alice.token,
        "title=x&context[]=home&keywords_attributes[][keyword]=x",
    )
    .await;
    let frame = expect(&mut socket, "filters_changed").await;
    assert_eq!(frame["stream"], json!(["user"]));
    assert!(frame.get("payload").is_none());
}

#[tokio::test]
async fn a_followed_tag_post_reaches_the_user_stream() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post(&h, "/api/v1/tags/rust/follow", &alice.token, "").await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    let st = post_status(&h, &bob, "status=hi+%23rust").await;
    let frame = expect(&mut socket, "update").await;
    assert_eq!(frame["stream"], json!(["user"]));
    assert_eq!(payload(&frame)["id"], st["id"]);
}

#[tokio::test]
async fn a_blocked_authors_post_stays_off_public_and_followed_tag_streams() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post(&h, "/api/v1/tags/rust/follow", &alice.token, "").await;
    post(
        &h,
        &format!("/api/v1/accounts/{}/block", bob.account_id()),
        &alice.token,
        "",
    )
    .await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    subscribe(
        &mut socket,
        json!({"type": "subscribe", "stream": "public"}),
    )
    .await;
    subscribe(
        &mut socket,
        json!({"type": "subscribe", "stream": "hashtag", "tag": "rust"}),
    )
    .await;
    post_status(&h, &bob, "status=hi+%23rust").await;
    let frames = frames_within(&mut socket, 800).await;
    assert!(frames.is_empty(), "{frames:?}");
}

#[tokio::test]
async fn two_viewers_streams_are_isolated() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &carol).await;
    let addr = serve(h.router.clone()).await;
    let mut alices = open(addr, &alice.token, "stream=user").await;
    let mut bobs = open(addr, &bob.token, "stream=user").await;
    post_status(&h, &carol, "status=for+followers&visibility=private").await;
    expect(&mut alices, "update").await;
    let frames = frames_within(&mut bobs, 800).await;
    assert!(frames.is_empty(), "{frames:?}");
}

#[tokio::test]
async fn frames_match_the_rest_rendering() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let addr = serve(h.router.clone()).await;
    let mut socket = open(addr, &alice.token, "stream=user").await;
    let st = post_status(&h, &bob, "status=same+%23everywhere").await;
    let frame = expect(&mut socket, "update").await;
    let rest = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(payload(&frame), rest);
}
