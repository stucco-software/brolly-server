//! Mastodon Tier 2 (spec 2026-12-18, T8, R11): scheduled statuses. The post
//! waits in the pod; Postgres holds only its due time.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use brolly_server::mastodon_scheduled::{self as scheduled, publish_due};
use serde_json::{Value, json};
use support::*;

async fn on() -> Harness {
    harness_switched(Switches::tier_2()).await
}

async fn off() -> Harness {
    harness_switched(Switches::off()).await
}

fn ahead(minutes: i64) -> String {
    (time::OffsetDateTime::now_utc() + time::Duration::minutes(minutes))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn at_day(day: i64, minute: i64) -> String {
    let base = time::OffsetDateTime::now_utc().date() + time::Duration::days(day);
    base.with_hms(12, 0, 0)
        .unwrap()
        .assume_utc()
        .checked_add(time::Duration::minutes(minute))
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn enc(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

async fn schedule(h: &Harness, m: &Member, form: &str, at: &str) -> Reply {
    post(
        h,
        "/api/v1/statuses",
        &m.token,
        &format!("{form}&scheduled_at={}", enc(at)),
    )
    .await
}

async fn statuses_of(h: &Harness, m: &Member) -> Value {
    get(
        h,
        &format!("/api/v1/accounts/{}/statuses", m.account_id()),
        Some(&m.token),
    )
    .await
    .json()
}

async fn make_due(h: &Harness, id: &str) {
    sqlx::query("UPDATE scheduled_statuses SET due_at = now() - interval '1 minute' WHERE id = $1")
        .bind(id)
        .execute(&h.db.pool)
        .await
        .unwrap();
}

async fn row(h: &Harness, id: &str) -> Option<(i32, Option<String>)> {
    sqlx::query_as("SELECT attempts, last_error FROM scheduled_statuses WHERE id = $1")
        .bind(id)
        .fetch_optional(&h.db.pool)
        .await
        .unwrap()
}

fn resource(h: &Harness, m: &Member, id: &str) -> Option<scheduled::Scheduled> {
    let pod = h.stores.pod(m.id).unwrap();
    let container = format!("https://{}.{BASE}/~/scheduled/", m.username);
    scheduled::read_all(&pod.read_store(), &container)
        .into_iter()
        .find(|s| s.id == id)
}

async fn upload(h: &Harness, m: &Member) -> (String, String) {
    let boundary = "----brollytest";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
         Content-Type: image/png\r\n\r\nPNG-BYTES\r\n--{boundary}--\r\n"
    );
    let reply = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/api/v1/media")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {}", m.token))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "upload: {}", reply.body);
    let json = reply.json();
    (
        json["id"].as_str().unwrap().to_string(),
        json["url"].as_str().unwrap().to_string(),
    )
}

// --- Task 6.1 -----------------------------------------------------------------------

#[tokio::test]
async fn scheduled_at_answers_a_scheduled_status_and_posts_nothing() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let at = ahead(60);
    let reply = schedule(&h, &alice, "status=later&visibility=unlisted", &at).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let entity = reply.json();
    let id = entity["id"].as_str().unwrap();
    assert!(entity["scheduled_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(entity["params"]["text"], "later");
    assert_eq!(entity["params"]["visibility"], "unlisted");
    assert_eq!(entity["media_attachments"], json!([]));
    assert_eq!(statuses_of(&h, &alice).await, json!([]));
    assert!(resource(&h, &alice, id).is_some());
    assert_eq!(row(&h, id).await, Some((0, None)));
}

#[tokio::test]
async fn too_soon_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = schedule(&h, &alice, "status=soon", &ahead(2)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.json()["error"],
        "Validation failed: Scheduled at The scheduled date must be in the future"
    );
    assert_eq!(statuses_of(&h, &alice).await, json!([]));
}

#[tokio::test]
async fn the_301st_and_the_26th_same_day_are_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    for n in 0..25 {
        let reply = schedule(&h, &alice, &format!("status=n{n}"), &at_day(2, n)).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }
    let reply = schedule(&h, &alice, "status=one+more", &at_day(2, 30)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap()
            .contains("for today"),
        "{}",
        reply.body
    );
    // Fill to 300 over later days, 25 a day.
    for n in 25..300 {
        let day = 3 + (n - 25) / 25;
        let reply = schedule(&h, &alice, "status=x", &at_day(day, n % 25)).await;
        assert_eq!(reply.status, StatusCode::OK, "{n}: {}", reply.body);
    }
    let reply = schedule(&h, &alice, "status=too+many", &at_day(40, 0)).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        reply.json()["error"]
            .as_str()
            .unwrap()
            .contains("limit of 300"),
        "{}",
        reply.body
    );
}

#[tokio::test]
async fn list_get_reschedule_delete() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let one = schedule(&h, &alice, "status=one", &ahead(60)).await.json();
    let two = schedule(&h, &alice, "status=two", &ahead(90)).await.json();
    let listed = get(&h, "/api/v1/scheduled_statuses", Some(&alice.token))
        .await
        .json();
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[0]["id"], two["id"], "newest id first");
    let id = one["id"].as_str().unwrap();
    let fetched = get(
        &h,
        &format!("/api/v1/scheduled_statuses/{id}"),
        Some(&alice.token),
    )
    .await;
    assert_eq!(fetched.json(), one);
    let later = ahead(600);
    let moved = call(
        &h,
        "PUT",
        &format!("/api/v1/scheduled_statuses/{id}"),
        Some(&alice.token),
        Some(&format!("scheduled_at={}", enc(&later))),
    )
    .await;
    assert_eq!(moved.status, StatusCode::OK, "{}", moved.body);
    assert_ne!(moved.json()["scheduled_at"], one["scheduled_at"]);
    let too_soon = call(
        &h,
        "PUT",
        &format!("/api/v1/scheduled_statuses/{id}"),
        Some(&alice.token),
        Some(&format!("scheduled_at={}", enc(&ahead(1)))),
    )
    .await;
    assert_eq!(too_soon.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Someone else's is not found.
    let bob = member(&h, "bob").await;
    let theirs = get(
        &h,
        &format!("/api/v1/scheduled_statuses/{id}"),
        Some(&bob.token),
    )
    .await;
    assert_eq!(theirs.status, StatusCode::NOT_FOUND);
    let gone = delete(
        &h,
        &format!("/api/v1/scheduled_statuses/{id}"),
        &alice.token,
    )
    .await;
    assert_eq!(gone.status, StatusCode::OK);
    assert!(resource(&h, &alice, id).is_none());
    assert_eq!(row(&h, id).await, None);
    let listed = get(&h, "/api/v1/scheduled_statuses", Some(&alice.token))
        .await
        .json();
    assert_eq!(listed.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_pod_resource_without_a_row_is_listed_and_its_row_recreated() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let entity = schedule(&h, &alice, "status=later", &ahead(60))
        .await
        .json();
    let id = entity["id"].as_str().unwrap();
    sqlx::query("DELETE FROM scheduled_statuses WHERE id = $1")
        .bind(id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let listed = get(&h, "/api/v1/scheduled_statuses", Some(&alice.token))
        .await
        .json();
    assert_eq!(listed[0]["id"], entity["id"]);
    assert_eq!(row(&h, id).await, Some((0, None)));
}

#[tokio::test]
async fn a_scheduled_posts_media_survive_cleanup() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let (media, url) = upload(&h, &alice).await;
    let entity = schedule(
        &h,
        &alice,
        &format!("status=pic&media_ids[]={media}"),
        &ahead(60),
    )
    .await
    .json();
    assert_eq!(entity["media_attachments"].as_array().unwrap().len(), 1);
    if h.state.media_sync {
        use brolly_store::resources::PodRead;
        let digest = {
            let pod = h.stores.pod(alice.id).unwrap();
            pod.read_store()
                .meta(&url)
                .unwrap()
                .unwrap()
                .blob
                .unwrap()
                .digest
        };
        let later = time::OffsetDateTime::now_utc() + time::Duration::days(30);
        brolly_server::media::queue(&h.db.pool, alice.id, &[digest], later, false)
            .await
            .unwrap();
        brolly_server::media::cleanup_step(&h.state, later).await;
    }
    {
        use brolly_store::resources::PodRead;
        let pod = h.stores.pod(alice.id).unwrap();
        assert!(pod.read_store().meta(&url).unwrap().is_some());
    }
    // And it posts with the medium.
    make_due(&h, entity["id"].as_str().unwrap()).await;
    publish_due(&h.state).await;
    let posted = statuses_of(&h, &alice).await;
    assert_eq!(posted[0]["media_attachments"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn scheduled_off_is_the_stub_and_posts_at_once() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let listed = get(&h, "/api/v1/scheduled_statuses", Some(&alice.token)).await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.json(), json!([]));
    let anonymous = get(&h, "/api/v1/scheduled_statuses", None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let one = get(&h, "/api/v1/scheduled_statuses/x", Some(&alice.token)).await;
    assert_eq!(one.status, StatusCode::NOT_FOUND);
    let reply = schedule(&h, &alice, "status=now", &ahead(60)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.json()["content"].as_str().unwrap().contains("now"));
    assert_eq!(statuses_of(&h, &alice).await.as_array().unwrap().len(), 1);
}

// --- Task 6.2 -----------------------------------------------------------------------

#[tokio::test]
async fn a_due_post_is_published_by_the_pass_and_removed() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let entity = schedule(&h, &alice, "status=at+last", &ahead(60))
        .await
        .json();
    let id = entity["id"].as_str().unwrap();
    // Not due: nothing.
    brolly_server::recovery::pass(&h.state).await;
    assert_eq!(statuses_of(&h, &alice).await, json!([]));
    make_due(&h, id).await;
    let report = brolly_server::recovery::pass(&h.state).await;
    assert_eq!(report.scheduled_published, 1);
    let posted = statuses_of(&h, &alice).await;
    assert_eq!(posted.as_array().unwrap().len(), 1);
    assert!(posted[0]["content"].as_str().unwrap().contains("at last"));
    assert!(resource(&h, &alice, id).is_none());
    assert_eq!(row(&h, id).await, None);
    let listed = get(&h, "/api/v1/scheduled_statuses", Some(&alice.token))
        .await
        .json();
    assert_eq!(listed, json!([]));
}

#[tokio::test]
async fn a_due_post_with_a_poll_and_media_publishes_both() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let (media, _) = upload(&h, &alice).await;
    let with_media = schedule(
        &h,
        &alice,
        &format!("status=pic&media_ids[]={media}"),
        &ahead(60),
    )
    .await
    .json();
    let with_poll = schedule(
        &h,
        &alice,
        "status=vote&poll[options][]=a&poll[options][]=b&poll[expires_in]=3600",
        &ahead(61),
    )
    .await;
    assert_eq!(with_poll.status, StatusCode::OK, "{}", with_poll.body);
    let with_poll = with_poll.json();
    assert_eq!(with_poll["params"]["poll"]["options"], json!(["a", "b"]));
    make_due(&h, with_media["id"].as_str().unwrap()).await;
    make_due(&h, with_poll["id"].as_str().unwrap()).await;
    let report = publish_due(&h.state).await;
    assert_eq!(report.published, 2);
    let posted = statuses_of(&h, &alice).await;
    let posted = posted.as_array().unwrap();
    assert_eq!(posted.len(), 2);
    assert!(
        posted
            .iter()
            .any(|s| s["media_attachments"].as_array().unwrap().len() == 1)
    );
    assert!(posted.iter().any(|s| {
        s["poll"]["options"]
            .as_array()
            .is_some_and(|o| o.len() == 2)
    }));
}

#[tokio::test]
async fn a_failing_post_counts_attempts_and_stops_at_five() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let (media, url) = upload(&h, &alice).await;
    let entity = schedule(
        &h,
        &alice,
        &format!("status=pic&media_ids[]={media}"),
        &ahead(60),
    )
    .await
    .json();
    let id = entity["id"].as_str().unwrap();
    // The medium goes, so the post can't be made.
    {
        let pod = h.stores.pod(alice.id).unwrap();
        pod.write(|w| w.remove(&url).map(|_| ())).unwrap();
    }
    make_due(&h, id).await;
    for n in 1..=5 {
        let report = publish_due(&h.state).await;
        assert_eq!(report.failed, 1, "attempt {n}");
        assert_eq!(row(&h, id).await.unwrap().0, n);
    }
    let report = publish_due(&h.state).await;
    assert_eq!(report.failed, 0);
    let (attempts, last_error) = row(&h, id).await.unwrap();
    assert_eq!(attempts, 5);
    assert!(last_error.unwrap().contains("422"));
    assert!(resource(&h, &alice, id).is_some(), "it stays, listed");
    assert_eq!(statuses_of(&h, &alice).await, json!([]));
}

#[tokio::test]
async fn a_row_without_a_resource_is_deleted() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let entity = schedule(&h, &alice, "status=x", &ahead(60)).await.json();
    let id = entity["id"].as_str().unwrap();
    {
        let pod = h.stores.pod(alice.id).unwrap();
        let doc = format!("https://alice.{BASE}/~/scheduled/{id}");
        pod.write(|w| w.remove(&doc).map(|_| ())).unwrap();
    }
    make_due(&h, id).await;
    let report = publish_due(&h.state).await;
    assert_eq!(report.dropped, 1);
    assert_eq!(row(&h, id).await, None);
    assert_eq!(statuses_of(&h, &alice).await, json!([]));
}

#[tokio::test]
async fn an_inactive_members_due_post_waits() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let entity = schedule(&h, &alice, "status=x", &ahead(60)).await.json();
    let id = entity["id"].as_str().unwrap();
    make_due(&h, id).await;
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let report = publish_due(&h.state).await;
    assert_eq!(report.waiting, 1);
    assert_eq!(row(&h, id).await, Some((0, None)));
    sqlx::query("UPDATE users SET status = 'active' WHERE id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let report = publish_due(&h.state).await;
    assert_eq!(report.published, 1);
}

#[tokio::test]
async fn due_posts_wait_while_the_switch_is_off() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let entity = schedule(&h, &alice, "status=x", &ahead(60)).await.json();
    let id = entity["id"].as_str().unwrap();
    make_due(&h, id).await;
    let switched_off = h.reswitched(Switches::off());
    let report = brolly_server::recovery::pass(&switched_off.state).await;
    assert_eq!(report.scheduled_published, 0);
    assert_eq!(publish_due(&switched_off.state).await.published, 0);
    assert!(row(&h, id).await.is_some());
    assert!(resource(&h, &alice, id).is_some());
}

#[tokio::test]
async fn a_crash_between_publish_and_delete_does_not_double_post() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let entity = schedule(&h, &alice, "status=once", &ahead(60)).await.json();
    let id = entity["id"].as_str().unwrap().to_string();
    let held = resource(&h, &alice, &id).unwrap();
    make_due(&h, &id).await;
    assert_eq!(publish_due(&h.state).await.published, 1);
    // As if the pass died after posting: the resource and the row are back.
    let doc = format!("https://alice.{BASE}/~/scheduled/{id}");
    {
        let pod = h.stores.pod(alice.id).unwrap();
        pod.write(|w| {
            w.put(
                &doc,
                brolly_store::resources::Content::Rdf(&scheduled::encode(&doc, &held)),
            )
            .map(|_| ())
        })
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO scheduled_statuses (id, user_id, due_at) VALUES ($1, $2, now() - interval '1 minute')",
    )
    .bind(&id)
    .bind(alice.id)
    .execute(&h.db.pool)
    .await
    .unwrap();
    assert_eq!(publish_due(&h.state).await.published, 1);
    assert_eq!(statuses_of(&h, &alice).await.as_array().unwrap().len(), 1);
    assert!(resource(&h, &alice, &id).is_none());
    assert_eq!(row(&h, &id).await, None);
}

#[tokio::test]
async fn two_concurrent_passes_publish_once() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let entity = schedule(&h, &alice, "status=once", &ahead(60)).await.json();
    let id = entity["id"].as_str().unwrap();
    make_due(&h, id).await;
    let (a, b) = tokio::join!(publish_due(&h.state), publish_due(&h.state));
    assert_eq!(a.published + b.published, 1);
    assert_eq!(statuses_of(&h, &alice).await.as_array().unwrap().len(), 1);
}
