//! Mastodon Tier 2 (spec 2026-12-18, T14, R7, R8): Web Push subscriptions,
//! the instance's VAPID key, and the worker, through a recording client.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use brolly_server::AppState;
use brolly_server::push::seam::{Answer, Client};
use serde_json::{Value, json};
use support::*;

fn pushing() -> Switches {
    Switches {
        push: true,
        ..Switches::tier_2()
    }
}

async fn on() -> Harness {
    harness_switched(pushing()).await
}

fn id_of(status: &Value) -> String {
    status["id"].as_str().unwrap().to_string()
}

/// A subscriber's keys.
struct Device {
    secret: p256::SecretKey,
    p256dh: String,
    auth: [u8; 16],
}

fn device() -> Device {
    use p256::elliptic_curve::sec1::ToSec1Point as _;
    let secret = loop {
        let bytes: [u8; 32] = rand::random();
        if let Ok(secret) = p256::SecretKey::from_bytes(&bytes.into()) {
            break secret;
        }
    };
    let public = secret.public_key().to_sec1_point(false).as_bytes().to_vec();
    Device {
        p256dh: URL_SAFE_NO_PAD.encode(public),
        secret,
        auth: rand::random(),
    }
}

fn form_for(d: &Device, endpoint: &str, alerts: &[&str], policy: &str) -> String {
    let mut form = format!(
        "subscription[endpoint]={}&subscription[keys][p256dh]={}&subscription[keys][auth]={}&data[policy]={policy}",
        form_urlencoded::byte_serialize(endpoint.as_bytes()).collect::<String>(),
        d.p256dh,
        URL_SAFE_NO_PAD.encode(d.auth),
    );
    for alert in alerts {
        form.push_str(&format!("&data[alerts][{alert}]=true"));
    }
    form
}

const ALL: &[&str] = &[
    "mention",
    "status",
    "reblog",
    "follow",
    "follow_request",
    "favourite",
    "poll",
    "update",
];

async fn subscribe_with(h: &Harness, token: &str, form: &str) -> Reply {
    post(h, "/api/v1/push/subscription", token, form).await
}

/// One recorded push.
#[derive(Clone)]
struct Sent {
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    at: std::time::Instant,
}

#[derive(Default)]
struct Recorder {
    sent: Mutex<Vec<Sent>>,
    /// Answers to give, in order, then 201: a status and `Retry-After`.
    answers: Mutex<Vec<(u16, Option<u64>)>>,
    /// How long each send takes.
    slow: Option<Duration>,
}

impl Client for Recorder {
    fn send<'a>(
        &'a self,
        url: &'a str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Answer> + Send + 'a>> {
        Box::pin(async move {
            if let Some(slow) = self.slow {
                tokio::time::sleep(slow).await;
            }
            self.sent.lock().unwrap().push(Sent {
                url: url.to_string(),
                headers,
                body,
                at: std::time::Instant::now(),
            });
            let answer = {
                let mut answers = self.answers.lock().unwrap();
                if answers.is_empty() {
                    (201, None)
                } else {
                    answers.remove(0)
                }
            };
            Ok(answer)
        })
    }
}

/// The harness with the recorder installed and the worker running.
fn with_worker(h: &Harness) -> (Harness, Arc<Recorder>) {
    with_recorder(h, Recorder::default())
}

fn with_recorder(h: &Harness, recorder: Recorder) -> (Harness, Arc<Recorder>) {
    let recorder = Arc::new(recorder);
    let state = AppState {
        push_client: Some(recorder.clone()),
        ..h.state.clone()
    };
    let h = h.with_state(state);
    brolly_server::push::spawn(h.state.clone());
    (h, recorder)
}

async fn sent_after(recorder: &Recorder, n: usize) -> Vec<Sent> {
    for _ in 0..200 {
        let sent = recorder.sent.lock().unwrap().clone();
        if sent.len() >= n {
            return sent;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    recorder.sent.lock().unwrap().clone()
}

async fn nothing_sent(recorder: &Recorder) {
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(recorder.sent.lock().unwrap().len(), 0);
}

fn opened(d: &Device, sent: &Sent) -> Value {
    let plain = brolly_server::push::decrypt(&d.secret, &d.auth, &sent.body).expect("decrypts");
    serde_json::from_slice(&plain).unwrap()
}

async fn subscription_count(h: &Harness, m: &Member) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM push_subscriptions WHERE user_id = $1")
        .bind(m.id)
        .fetch_one(&h.db.pool)
        .await
        .unwrap()
}

const ENDPOINT: &str = "https://push.example.net/wpush/abc";

// --- Task 8.1 -----------------------------------------------------------------------

#[tokio::test]
async fn the_vapid_key_is_made_once_and_kept() {
    let h = on().await;
    let one = brolly_server::push::vapid(&h.db.pool).await.unwrap();
    let two = brolly_server::push::vapid(&h.db.pool).await.unwrap();
    assert_eq!(one.public_b64(), two.public_b64());
    assert_eq!(URL_SAFE_NO_PAD.decode(one.public_b64()).unwrap().len(), 65);
    let v2 = get(&h, "/api/v2/instance", None).await.json();
    assert_eq!(v2["configuration"]["vapid"]["public_key"], one.public_b64());
    let app = post(
        &h,
        "/api/v1/apps",
        "",
        "client_name=x&redirect_uris=urn:ietf:wg:oauth:2.0:oob&scopes=read+push",
    )
    .await
    .json();
    assert_eq!(app["vapid_key"], one.public_b64());
}

#[tokio::test]
async fn subscribe_get_update_delete() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let d = device();
    let reply = subscribe_with(
        &h,
        &alice.token,
        &form_for(&d, ENDPOINT, &["mention"], "all"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let entity = reply.json();
    assert_eq!(entity["endpoint"], ENDPOINT);
    assert_eq!(entity["standard"], true);
    assert_eq!(entity["policy"], "all");
    assert_eq!(entity["alerts"]["mention"], true);
    assert_eq!(entity["alerts"]["favourite"], false);
    let key = brolly_server::push::vapid(&h.db.pool).await.unwrap();
    assert_eq!(entity["server_key"], key.public_b64());
    let got = get(&h, "/api/v1/push/subscription", Some(&alice.token)).await;
    assert_eq!(got.json(), entity);
    let changed = call(
        &h,
        "PUT",
        "/api/v1/push/subscription",
        Some(&alice.token),
        Some("data[alerts][favourite]=true&data[policy]=followed"),
    )
    .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    let changed = changed.json();
    assert_eq!(changed["alerts"]["favourite"], true);
    assert_eq!(changed["alerts"]["mention"], false);
    assert_eq!(changed["policy"], "followed");
    assert_eq!(changed["endpoint"], ENDPOINT);
    let gone = delete(&h, "/api/v1/push/subscription", &alice.token).await;
    assert_eq!(gone.status, StatusCode::OK);
    assert_eq!(gone.json(), json!({}));
    let got = get(&h, "/api/v1/push/subscription", Some(&alice.token)).await;
    assert_eq!(got.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_second_subscribe_replaces() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    let other = "https://push.example.org/other";
    let reply = subscribe_with(&h, &alice.token, &form_for(&device(), other, ALL, "all")).await;
    assert_eq!(reply.json()["endpoint"], other);
    assert_eq!(subscription_count(&h, &alice).await, 1);
}

#[tokio::test]
async fn an_http_endpoint_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = subscribe_with(
        &h,
        &alice.token,
        &form_for(&device(), "http://push.example.net/x", ALL, "all"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn an_ip_literal_endpoint_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    for endpoint in [
        "https://10.1.2.3/x",
        "https://[::1]/x",
        "https://127.0.0.1/x",
    ] {
        let reply =
            subscribe_with(&h, &alice.token, &form_for(&device(), endpoint, ALL, "all")).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{endpoint}");
    }
}

#[tokio::test]
async fn an_endpoint_under_the_base_domain_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    for endpoint in [
        format!("https://{BASE}/x"),
        format!("https://alice.{BASE}/x"),
    ] {
        let reply = subscribe_with(
            &h,
            &alice.token,
            &form_for(&device(), &endpoint, ALL, "all"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{endpoint}");
    }
}

#[tokio::test]
async fn a_bad_p256dh_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let mut d = device();
    d.p256dh = URL_SAFE_NO_PAD.encode([4u8; 65]);
    let reply = subscribe_with(&h, &alice.token, &form_for(&d, ENDPOINT, ALL, "all")).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let d = device();
    let short_auth = form_for(&d, ENDPOINT, ALL, "all").replace(
        &URL_SAFE_NO_PAD.encode(d.auth),
        &URL_SAFE_NO_PAD.encode([1u8; 8]),
    );
    let reply = subscribe_with(&h, &alice.token, &short_auth).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn revoking_the_token_or_all_tokens_or_suspending_deletes_the_subscription() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    brolly_mastodon::oauth::revoke_token(&h.db.pool, &alice.token)
        .await
        .unwrap();
    assert_eq!(subscription_count(&h, &alice).await, 0);

    let bob = member(&h, "bob").await;
    subscribe_with(&h, &bob.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    brolly_mastodon::oauth::revoke_all_for_user(&h.db.pool, bob.id)
        .await
        .unwrap();
    assert_eq!(subscription_count(&h, &bob).await, 0);

    let carol = member(&h, "carol").await;
    subscribe_with(&h, &carol.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    let user = brolly_identity::db::find_by_id(&h.db.pool, carol.id)
        .await
        .unwrap()
        .unwrap();
    brolly_server::provision::disable_account(&h.db.pool, &h.state.commits, &user)
        .await
        .unwrap();
    assert_eq!(subscription_count(&h, &carol).await, 0);
}

#[tokio::test]
async fn a_dpop_caller_is_refused_push() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let url = format!("https://{BASE}/api/v1/push/subscription");
    let (authorization, dpop) = solid_headers(&h, &alice.webid(), "POST", &url);
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/api/v1/push/subscription")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, authorization)
            .header("DPoP", dpop)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form_for(&device(), ENDPOINT, ALL, "all")))
            .unwrap(),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    assert_eq!(
        reply.json()["error"],
        "Validation failed: Push needs a Mastodon app token"
    );
}

#[tokio::test]
async fn the_push_scope_is_required() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Reader",
        &["https://app.example/cb".into()],
        "read write",
        None,
    )
    .await
    .unwrap();
    let token =
        brolly_mastodon::oauth::issue_token(&h.db.pool, &app.app.client_id, alice.id, "read write")
            .await
            .unwrap();
    let reply = subscribe_with(&h, &token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn push_off_is_404_and_no_vapid_key_is_advertised() {
    let h = harness_switched(Switches::tier_2()).await;
    let alice = member(&h, "alice").await;
    let reply = subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let got = get(&h, "/api/v1/push/subscription", Some(&alice.token)).await;
    assert_eq!(got.status, StatusCode::NOT_FOUND);
    let v2 = get(&h, "/api/v2/instance", None).await.json();
    assert!(v2["configuration"].get("vapid").is_none(), "{v2}");
    let app = post(
        &h,
        "/api/v1/apps",
        "",
        "client_name=x&redirect_uris=urn:ietf:wg:oauth:2.0:oob&scopes=read",
    )
    .await
    .json();
    assert!(app.get("vapid_key").is_none());
}

// --- Task 8.3: the worker -----------------------------------------------------------

#[tokio::test]
async fn a_mention_pushes_to_a_subscribed_member() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    post_status(&h, &bob, "status=%40alice+hi").await;
    let sent = sent_after(&recorder, 1).await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url, ENDPOINT);
    let header = |name: &str| {
        sent[0]
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
            .unwrap()
    };
    assert_eq!(header("Content-Encoding"), "aes128gcm");
    assert_eq!(header("TTL"), "172800");
    assert!(header("Authorization").starts_with("vapid t="));
}

#[tokio::test]
async fn the_payload_decrypts_to_mastodons_shape() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let d = device();
    subscribe_with(&h, &alice.token, &form_for(&d, ENDPOINT, ALL, "all")).await;
    post_status(&h, &bob, "status=%40alice+hello+there").await;
    let sent = sent_after(&recorder, 1).await;
    let payload = opened(&d, &sent[0]);
    assert_eq!(payload["notification_type"], "mention");
    assert_eq!(payload["access_token"], "");
    assert_eq!(payload["preferred_locale"], "en");
    assert_eq!(payload["title"], "bob mentioned you");
    assert!(payload["body"].as_str().unwrap().contains("hello there"));
    // Bob has no avatar, so there is no icon rather than a null one.
    assert!(payload.get("icon").is_none(), "{payload}");
    let listed = get(&h, "/api/v1/notifications", Some(&alice.token))
        .await
        .json();
    assert_eq!(payload["notification_id"], listed[0]["id"]);
}

#[tokio::test]
async fn alerts_false_sends_nothing() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    subscribe_with(
        &h,
        &alice.token,
        &form_for(&device(), ENDPOINT, &["favourite"], "all"),
    )
    .await;
    post_status(&h, &bob, "status=%40alice+hi").await;
    nothing_sent(&recorder).await;
}

#[tokio::test]
async fn policy_followed_and_follower() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &bob).await;
    subscribe_with(
        &h,
        &alice.token,
        &form_for(&device(), ENDPOINT, &["mention"], "followed"),
    )
    .await;
    post_status(&h, &carol, "status=%40alice+stranger").await;
    post_status(&h, &bob, "status=%40alice+friend").await;
    let sent = sent_after(&recorder, 1).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(recorder.sent.lock().unwrap().len(), 1, "only bob's");
    drop(sent);

    let dave = member(&h, "dave").await;
    let erin = member(&h, "erin").await;
    follow(&h, &erin, &dave).await;
    subscribe_with(
        &h,
        &dave.token,
        &form_for(
            &device(),
            "https://push.example.org/d",
            &["mention"],
            "follower",
        ),
    )
    .await;
    recorder.sent.lock().unwrap().clear();
    post_status(&h, &carol, "status=%40dave+stranger").await;
    post_status(&h, &erin, "status=%40dave+follower").await;
    sent_after(&recorder, 1).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(recorder.sent.lock().unwrap().len(), 1, "only erin's");
}

#[tokio::test]
async fn a_muted_authors_favourite_pushes_nothing() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post(
        &h,
        &format!("/api/v1/accounts/{}/mute", bob.account_id()),
        &alice.token,
        "",
    )
    .await;
    let st = post_status(&h, &alice, "status=mine").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/favourite", id_of(&st)),
        &bob.token,
        "",
    )
    .await;
    nothing_sent(&recorder).await;
}

#[tokio::test]
async fn a_hide_filtered_mention_pushes_nothing() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post(
        &h,
        "/api/v2/filters",
        &alice.token,
        "title=x&context[]=notifications&filter_action=hide&keywords_attributes[][keyword]=finale",
    )
    .await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    post_status(&h, &bob, "status=%40alice+the+finale").await;
    nothing_sent(&recorder).await;
}

#[tokio::test]
async fn a_410_deletes_the_subscription() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    recorder.answers.lock().unwrap().push((410, None));
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    post_status(&h, &bob, "status=%40alice+hi").await;
    sent_after(&recorder, 1).await;
    for _ in 0..40 {
        if subscription_count(&h, &alice).await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(subscription_count(&h, &alice).await, 0);
}

#[tokio::test]
async fn fifty_failures_delete_it() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    recorder.answers.lock().unwrap().push((500, None));
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    sqlx::query("UPDATE push_subscriptions SET failures = 49 WHERE user_id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    post_status(&h, &bob, "status=%40alice+hi").await;
    sent_after(&recorder, 1).await;
    for _ in 0..40 {
        if subscription_count(&h, &alice).await == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(subscription_count(&h, &alice).await, 0);
}

#[tokio::test]
async fn a_revoked_tokens_subscription_is_skipped() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    // Revoked by a path that leaves the row (as an older revoke did).
    sqlx::query("UPDATE mastodon_tokens SET revoked_at = now() WHERE user_id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    post_status(&h, &bob, "status=%40alice+hi").await;
    nothing_sent(&recorder).await;
}

#[tokio::test]
async fn a_members_pushes_arrive_in_order() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let d = device();
    subscribe_with(&h, &alice.token, &form_for(&d, ENDPOINT, ALL, "all")).await;
    for n in 0..4 {
        post_status(&h, &bob, &format!("status=%40alice+number+{n}")).await;
    }
    let sent = sent_after(&recorder, 4).await;
    assert_eq!(sent.len(), 4);
    let bodies: Vec<String> = sent
        .iter()
        .map(|s| opened(&d, s)["body"].as_str().unwrap().to_string())
        .collect();
    for (n, body) in bodies.iter().enumerate() {
        assert!(body.contains(&format!("number {n}")), "{bodies:?}");
    }
}

#[tokio::test]
async fn an_unreadable_mention_pushes_nothing() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &bob).await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    // A followers-only post alice may not read, named to her on the bus as
    // if it had been delivered: nothing in her inbox, nothing pushed.
    let st = post_status(&h, &bob, "status=for+followers&visibility=private").await;
    let note = iri_of(&st);
    h.state
        .events
        .send(brolly_server::social::Event::Delivered {
            recipient: alice.id,
            activity: note,
            kind: brolly_server::social::Kind::Create,
            received: "2026-12-18T00:00:00Z".into(),
        })
        .unwrap();
    nothing_sent(&recorder).await;
}

#[tokio::test]
async fn a_legacy_ip_literal_endpoint_is_refused_at_send_time() {
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    // A row stored before the rule.
    sqlx::query("UPDATE push_subscriptions SET endpoint = 'https://10.0.0.7/x' WHERE user_id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    post_status(&h, &bob, "status=%40alice+hi").await;
    nothing_sent(&recorder).await;
    assert_eq!(subscription_count(&h, &alice).await, 0);
}

#[tokio::test]
async fn a_burst_of_events_loses_no_push() {
    let h = on().await;
    let (h, recorder) = with_recorder(
        &h,
        Recorder {
            slow: Some(Duration::from_millis(150)),
            ..Recorder::default()
        },
    );
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    post_status(&h, &bob, "status=%40alice+one").await;
    post_status(&h, &bob, "status=%40alice+two").await;
    // More events than the bus holds, while the endpoint is slow.
    let capacity = brolly_server::social::EVENTS_CAPACITY;
    for n in 0..capacity + 500 {
        let _ = h.state.events.send(brolly_server::social::Event::Public {
            note: format!("https://{BASE}/x/{n}"),
            author: String::new(),
            tags: vec![],
            has_media: false,
        });
        if n % 256 == 0 {
            tokio::task::yield_now().await;
        }
    }
    post_status(&h, &bob, "status=%40alice+three").await;
    let sent = sent_after(&recorder, 3).await;
    assert_eq!(sent.len(), 3);
}

#[tokio::test]
async fn retry_after_is_honoured() {
    brolly_server::push::RETRY_FLOOR_MILLIS.store(100, std::sync::atomic::Ordering::Relaxed);
    let h = on().await;
    let (h, recorder) = with_worker(&h);
    recorder.answers.lock().unwrap().push((503, Some(2)));
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    subscribe_with(&h, &alice.token, &form_for(&device(), ENDPOINT, ALL, "all")).await;
    post_status(&h, &bob, "status=%40alice+hi").await;
    let first = sent_after(&recorder, 1).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        recorder.sent.lock().unwrap().len(),
        1,
        "not before Retry-After"
    );
    let both = sent_after(&recorder, 2).await;
    assert_eq!(both.len(), 2);
    assert!(both[1].at.duration_since(first[0].at) >= Duration::from_secs(2));
    // The reset lands just after the recorder answers.
    let mut failures = -1;
    for _ in 0..40 {
        failures = sqlx::query_scalar("SELECT failures FROM push_subscriptions WHERE user_id = $1")
            .bind(alice.id)
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
        if failures == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(failures, 0, "the retry's success resets the count");
}
