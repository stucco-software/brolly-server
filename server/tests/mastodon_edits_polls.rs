//! Mastodon Tier 2 (spec 2026-12-18): edits (T3) and polls (T4). Every test
//! names its switches, so the feature tests run in every combination of the
//! environment's and the off tests prove the off answers.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use support::*;

async fn on() -> Harness {
    harness_switched(Switches::tier_2()).await
}

async fn off() -> Harness {
    harness_switched(Switches::off()).await
}

fn id_of(status: &Value) -> String {
    status["id"].as_str().unwrap().to_string()
}

async fn put(h: &Harness, uri: &str, token: &str, form: &str) -> Reply {
    call(h, "PUT", uri, Some(token), Some(form)).await
}

async fn edit(h: &Harness, m: &Member, status: &Value, form: &str) -> Reply {
    put(
        h,
        &format!("/api/v1/statuses/{}", id_of(status)),
        &m.token,
        form,
    )
    .await
}

async fn edited(h: &Harness, m: &Member, status: &Value, form: &str) -> Value {
    let reply = edit(h, m, status, form).await;
    assert_eq!(reply.status, StatusCode::OK, "edit: {}", reply.body);
    reply.json()
}

async fn home(h: &Harness, m: &Member) -> Vec<Value> {
    get(h, "/api/v1/timelines/home", Some(&m.token))
        .await
        .json()
        .as_array()
        .unwrap()
        .clone()
}

/// A Solid GET of `path` on `owner`'s pod as `reader`, or anonymously.
async fn pod_read(h: &Harness, reader: Option<&Member>, owner: &str, path: &str) -> Reply {
    let host = format!("{owner}.{BASE}");
    let mut request = Request::builder()
        .uri(path)
        .header(header::HOST, &host)
        .header(header::ACCEPT, "text/turtle");
    if let Some(reader) = reader {
        let (authorization, proof) =
            solid_headers(h, &reader.webid(), "GET", &format!("https://{host}{path}"));
        request = request
            .header(header::AUTHORIZATION, authorization)
            .header("dpop", proof);
    }
    send(h, request.body(Body::empty()).unwrap()).await
}

fn edits_path(status: &Value) -> String {
    format!("/~/edits/{}", id_of(status))
}

// --- Task 3.1: the edit write -------------------------------------------------------

#[tokio::test]
async fn an_edit_rewrites_the_note_in_place() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=first").await;
    let published = record(&h, &alice, &iri_of(&st)).unwrap()["published"].clone();
    let after = edited(&h, &alice, &st, "status=second").await;
    assert_eq!(after["id"], st["id"]);
    assert_eq!(after["uri"], st["uri"]);
    assert!(after["content"].as_str().unwrap().contains("second"));
    let note = record(&h, &alice, &iri_of(&st)).unwrap();
    assert!(note["content"].as_str().unwrap().contains("second"));
    assert_eq!(note["source"]["content"], "second");
    assert_eq!(note["published"], published);
    let shown = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
    )
    .await
    .json();
    assert!(shown["content"].as_str().unwrap().contains("second"));
}

#[tokio::test]
async fn the_history_holds_every_version_oldest_first() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=one").await;
    edited(&h, &alice, &st, "status=two").await;
    edited(&h, &alice, &st, "status=three&spoiler_text=cw").await;
    let history = get(
        &h,
        &format!("/api/v1/statuses/{}/history", id_of(&st)),
        Some(&alice.token),
    )
    .await;
    assert_eq!(history.status, StatusCode::OK, "{}", history.body);
    let versions = history.json();
    let contents: Vec<&str> = versions
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["content"].as_str().unwrap())
        .collect();
    assert_eq!(contents.len(), 3);
    assert!(contents[0].contains("one"));
    assert!(contents[1].contains("two"));
    assert!(contents[2].contains("three"));
    assert_eq!(versions[2]["spoiler_text"], "cw");
    assert_eq!(versions[0]["account"]["id"], alice.account_id());
    assert_eq!(versions[0]["emojis"], json!([]));
}

#[tokio::test]
async fn history_is_readable_by_exactly_the_notes_audience() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &bob, &alice).await;
    let st = post_status(&h, &alice, "status=quiet&visibility=private").await;
    edited(&h, &alice, &st, "status=quieter").await;
    let uri = format!("/api/v1/statuses/{}/history", id_of(&st));
    assert_eq!(get(&h, &uri, Some(&bob.token)).await.status, StatusCode::OK);
    assert_eq!(
        get(&h, &uri, Some(&carol.token)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(get(&h, &uri, None).await.status, StatusCode::NOT_FOUND);
    // The pod document has the note's audience too.
    let path = edits_path(&st);
    assert_eq!(
        pod_read(&h, Some(&bob), "alice", &path).await.status,
        StatusCode::OK
    );
    assert_eq!(
        pod_read(&h, Some(&alice), "alice", &path).await.status,
        StatusCode::OK
    );
    assert!(
        pod_read(&h, Some(&carol), "alice", &path)
            .await
            .status
            .is_client_error()
    );
    assert!(
        pod_read(&h, None, "alice", &path)
            .await
            .status
            .is_client_error()
    );
    // A public post's history is public.
    let open = post_status(&h, &alice, "status=open").await;
    edited(&h, &alice, &open, "status=opener").await;
    assert_eq!(
        pod_read(&h, None, "alice", &edits_path(&open)).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn source_is_the_authors_only() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &alice, "status=hello+%23world&spoiler_text=cw").await;
    let uri = format!("/api/v1/statuses/{}/source", id_of(&st));
    let source = get(&h, &uri, Some(&alice.token)).await;
    assert_eq!(source.status, StatusCode::OK, "{}", source.body);
    assert_eq!(
        source.json(),
        json!({"id": id_of(&st), "text": "hello #world", "spoiler_text": "cw"})
    );
    assert_eq!(
        get(&h, &uri, Some(&bob.token)).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_edit_of_someone_elses_status_is_404() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &alice, "status=mine").await;
    assert_eq!(
        edit(&h, &bob, &st, "status=yours").await.status,
        StatusCode::NOT_FOUND
    );
    // A boost is not editable.
    let boost = post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", id_of(&st)),
        &bob.token,
        "",
    )
    .await
    .json();
    assert_eq!(
        edit(&h, &bob, &boost, "status=x").await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn an_edit_cannot_change_visibility() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=quiet&visibility=unlisted").await;
    let after = edited(&h, &alice, &st, "status=loud&visibility=public").await;
    assert_eq!(after["visibility"], "unlisted");
    let note = record(&h, &alice, &iri_of(&st)).unwrap();
    assert_eq!(
        note["to"],
        json!([format!("https://alice.{BASE}/followers")])
    );
}

#[tokio::test]
async fn edited_at_is_set() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=one").await;
    assert_eq!(st["edited_at"], Value::Null);
    let after = edited(&h, &alice, &st, "status=two").await;
    assert!(after["edited_at"].is_string(), "{after}");
}

#[tokio::test]
async fn the_51st_version_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=v1").await;
    for n in 2..=50 {
        edited(&h, &alice, &st, &format!("status=v{n}")).await;
    }
    let reply = edit(&h, &alice, &st, "status=v51").await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
}

/// Upload a small PNG; its media id and pod IRI.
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

fn exists(h: &Harness, m: &Member, iri: &str) -> bool {
    use brolly_store::resources::PodRead;
    let pod = h.stores.pod(m.id).unwrap();
    pod.read_store().meta(iri).unwrap().is_some()
}

async fn sweep(h: &Harness, m: &Member, iri: &str) {
    use brolly_store::resources::PodRead;
    if !h.state.media_sync {
        return;
    }
    let digest = {
        let pod = h.stores.pod(m.id).unwrap();
        pod.read_store()
            .meta(iri)
            .unwrap()
            .and_then(|meta| meta.blob)
            .map(|blob| blob.digest)
    };
    let Some(digest) = digest else { return };
    let later = time::OffsetDateTime::now_utc() + time::Duration::days(30);
    brolly_server::media::queue(&h.db.pool, m.id, &[digest], later, false)
        .await
        .unwrap();
    brolly_server::media::cleanup_step(&h.state, later).await;
}

#[tokio::test]
async fn media_dropped_by_an_edit_survives_cleanup_while_history_names_it() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let (media, url) = upload(&h, &alice).await;
    let st = post_status(&h, &alice, &format!("status=pic&media_ids[]={media}")).await;
    let after = edited(&h, &alice, &st, "status=no+pic").await;
    assert_eq!(after["media_attachments"], json!([]));
    sweep(&h, &alice, &url).await;
    assert!(exists(&h, &alice, &url), "the history still names it");
    let history = get(
        &h,
        &format!("/api/v1/statuses/{}/history", id_of(&st)),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(history[0]["media_attachments"].as_array().unwrap().len(), 1);
    assert_eq!(history[1]["media_attachments"], json!([]));
}

#[tokio::test]
async fn deleting_the_status_deletes_its_history() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let (media, url) = upload(&h, &alice).await;
    let st = post_status(&h, &alice, &format!("status=pic&media_ids[]={media}")).await;
    edited(&h, &alice, &st, "status=no+pic").await;
    let doc = format!("https://alice.{BASE}{}", edits_path(&st));
    assert!(exists(&h, &alice, &doc));
    let gone = delete(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        &alice.token,
    )
    .await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    assert!(!exists(&h, &alice, &doc));
    assert!(!exists(&h, &alice, &url), "the post's media go with it");
    // And the Update in the outbox.
    let types: Vec<String> = {
        let pod = h.stores.pod(alice.id).unwrap();
        let read = pod.read_store();
        brolly_store::collection::members(&read, &alice.outbox())
            .iter()
            .filter_map(|a| brolly_store::collection::record_type(&read, a))
            .collect()
    };
    assert!(
        !types.iter().any(|t| t == "Update" || t == "Create"),
        "{types:?}"
    );
}

#[tokio::test]
async fn edits_off_are_404() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=one").await;
    let reply = edit(&h, &alice, &st, "status=two").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.json()["error"], "Record not found");
    for path in ["history", "source"] {
        let reply = get(
            &h,
            &format!("/api/v1/statuses/{}/{path}", id_of(&st)),
            Some(&alice.token),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(st["edited_at"], Value::Null);
}

// --- Task 3.2: Update delivery and processing ---------------------------------------

#[tokio::test]
async fn a_followers_home_shows_the_edited_text() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let st = post_status(&h, &alice, "status=before").await;
    edited(&h, &alice, &st, "status=after").await;
    let rows = home(&h, &bob).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["content"].as_str().unwrap().contains("after"));
    assert!(rows[0]["edited_at"].is_string());
}

#[tokio::test]
async fn a_newly_mentioned_member_receives_the_edit_once() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let carol = member(&h, "carol").await;
    let st = post_status(&h, &alice, "status=hello").await;
    edited(&h, &alice, &st, "status=hello+%40carol").await;
    edited(&h, &alice, &st, "status=hello+again+%40carol").await;
    let rows = home(&h, &carol).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0]["content"].as_str().unwrap().contains("again"));
    let mentions: Vec<Value> = get(
        &h,
        "/api/v1/notifications?types[]=mention",
        Some(&carol.token),
    )
    .await
    .json()
    .as_array()
    .unwrap()
    .clone();
    assert_eq!(mentions.len(), 1, "{mentions:?}");
    // She can read it, history included.
    let uri = format!("/api/v1/statuses/{}/history", id_of(&st));
    assert_eq!(
        get(&h, &uri, Some(&carol.token)).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn an_update_from_a_non_owner_is_refused() {
    use brolly_activitypub::processor::{self, Flags, ProcessError};
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let st = post_status(&h, &alice, "status=real").await;
    let note = iri_of(&st);
    let forged = json!({
        "type": "Update",
        "id": format!("https://mallory.{BASE}/~/activities/x"),
        "actor": format!("https://mallory.{BASE}/actor"),
        "object": {"id": note, "type": "Note", "content": "forged"},
    });
    let pod = h.stores.pod(bob.id).unwrap();
    let outcome = pod
        .write(|w| {
            Ok(processor::process_member_flags(
                w,
                &bob.inbox(),
                &bob.outbox(),
                &forged,
                "2026-12-18T00:00:00Z",
                Flags {
                    undo: true,
                    update: true,
                },
            ))
        })
        .unwrap();
    assert!(matches!(outcome, Err(ProcessError::ForeignObject)));
    let rows = home(&h, &bob).await;
    assert!(rows[0]["content"].as_str().unwrap().contains("real"));
}

#[tokio::test]
async fn the_edited_note_shows_once_in_home() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let st = post_status(&h, &alice, "status=hi+%40bob").await;
    edited(&h, &alice, &st, "status=hey+%40bob").await;
    let ids: Vec<String> = home(&h, &bob).await.iter().map(id_of).collect();
    assert_eq!(ids, vec![id_of(&st)]);
}

#[tokio::test]
async fn account_statuses_ignore_update_entries() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=one").await;
    edited(&h, &alice, &st, "status=two").await;
    let ids = get(
        &h,
        &format!("/api/v1/accounts/{}/statuses", alice.account_id()),
        Some(&alice.token),
    )
    .await
    .ids();
    assert_eq!(ids, vec![id_of(&st)]);
}

#[tokio::test]
async fn a_public_edit_updates_the_tag_timeline() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=about+%23rust").await;
    edited(&h, &alice, &st, "status=about+%23go").await;
    assert!(
        get(&h, "/api/v1/timelines/tag/rust", None)
            .await
            .ids()
            .is_empty()
    );
    assert_eq!(
        get(&h, "/api/v1/timelines/tag/go", None).await.ids(),
        vec![id_of(&st)]
    );
}

#[tokio::test]
async fn with_tier_2_off_an_update_is_not_processed() {
    use brolly_activitypub::processor::{self, Flags};
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let st = post_status(&h, &alice, "status=kept").await;
    let update = json!({
        "type": "Update",
        "id": format!("https://alice.{BASE}/~/activities/01JZZZZZZZZZZZZZZZZZZZZZZZ"),
        "actor": alice.actor(),
        "object": {"id": iri_of(&st), "type": "Note", "content": "changed",
                   "attributedTo": alice.actor()},
    });
    let pod = h.stores.pod(bob.id).unwrap();
    pod.write(|w| {
        Ok(processor::process_member_flags(
            w,
            &bob.inbox(),
            &bob.outbox(),
            &update,
            "2026-12-18T00:00:00Z",
            Flags {
                undo: true,
                update: false,
            },
        ))
    })
    .unwrap()
    .unwrap();
    let h_off = h.reswitched(Switches::off());
    let rows = home(&h_off, &bob).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["content"].as_str().unwrap().contains("kept"));
}

#[tokio::test]
async fn a_follower_since_compose_does_not_receive_the_edit() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &alice, "status=before").await;
    follow(&h, &bob, &alice).await;
    edited(&h, &alice, &st, "status=after").await;
    assert!(home(&h, &bob).await.is_empty());
    assert!(!inbox_types(&h, &bob).iter().any(|t| t == "Update"));
}

#[tokio::test]
async fn an_update_after_a_delete_stores_nothing() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let st = post_status(&h, &alice, "status=soon+gone").await;
    let gone = delete(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        &alice.token,
    )
    .await;
    assert_eq!(gone.status, StatusCode::OK);
    assert_eq!(
        edit(&h, &alice, &st, "status=too+late").await.status,
        StatusCode::NOT_FOUND
    );
    assert!(home(&h, &bob).await.is_empty());
    assert!(record(&h, &bob, &iri_of(&st)).is_none());
}

/// R2: Solid's `POST /outbox` can't carry an edit. Its `Update` names the
/// note by id (the outbox strips any embedded object), and nothing holding
/// the note changes.
#[tokio::test]
async fn a_c2s_update_is_refused() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let st = post_status(&h, &alice, "status=one").await;
    let cookie = session(&h, &alice).await;
    let body = json!({
        "type": "Update",
        "actor": alice.actor(),
        "object": {"id": iri_of(&st), "type": "Note", "content": "sneaky"},
    });
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/outbox")
            .header(header::HOST, format!("alice.{BASE}"))
            .header(
                header::COOKIE,
                format!("{}={cookie}", brolly_identity::extract::SESSION_COOKIE),
            )
            .header(header::CONTENT_TYPE, "application/activity+json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await;
    assert_ne!(
        reply.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        reply.body
    );
    let note = record(&h, &alice, &iri_of(&st)).unwrap();
    assert!(note["content"].as_str().unwrap().contains("one"));
    let rows = home(&h, &bob).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["content"].as_str().unwrap().contains("one"));
}

// --- Task 3.3: update notifications --------------------------------------------------

async fn update_notifications(h: &Harness, m: &Member) -> Vec<Value> {
    get(h, "/api/v1/notifications?types[]=update", Some(&m.token))
        .await
        .json()
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn editing_a_boosted_post_notifies_the_booster() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &alice, "status=boost+me").await;
    let boost = post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", id_of(&st)),
        &bob.token,
        "",
    )
    .await;
    assert_eq!(boost.status, StatusCode::OK, "{}", boost.body);
    edited(&h, &alice, &st, "status=boosted+me").await;
    let found = update_notifications(&h, &bob).await;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0]["type"], "update");
    assert_eq!(found[0]["account"]["id"], alice.account_id());
    assert!(
        found[0]["status"]["content"]
            .as_str()
            .unwrap()
            .contains("boosted")
    );
    // The author hears nothing of their own edit.
    assert!(update_notifications(&h, &alice).await.is_empty());
}

#[tokio::test]
async fn an_edit_before_the_boost_does_not_notify() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &alice, "status=one").await;
    edited(&h, &alice, &st, "status=two").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", id_of(&st)),
        &bob.token,
        "",
    )
    .await;
    assert!(update_notifications(&h, &bob).await.is_empty());
}

// --- Task 4.1: creating polls --------------------------------------------------------

const POLL: &str = "status=which&poll[options][]=yes&poll[options][]=no&poll[expires_in]=3600";

async fn poll_status(h: &Harness, m: &Member, form: &str) -> Value {
    post_status(h, m, form).await
}

#[tokio::test]
async fn a_status_with_a_poll_is_a_question() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = poll_status(&h, &alice, POLL).await;
    let note = record(&h, &alice, &iri_of(&st)).unwrap();
    assert_eq!(note["type"], "Question");
    let names: Vec<&str> = note["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["yes", "no"]);
    assert!(note["endTime"].is_string());
    assert_eq!(st["poll"]["id"], st["id"]);
    assert_eq!(st["poll"]["multiple"], false);
    assert_eq!(st["poll"]["expired"], false);
    assert_eq!(st["poll"]["votes_count"], 0);
    assert_eq!(st["poll"]["options"][0]["title"], "yes");
    assert_eq!(st["poll"]["voted"], false);
    assert_eq!(st["poll"]["own_votes"], json!([]));
}

#[tokio::test]
async fn multiple_uses_any_of() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = poll_status(&h, &alice, &format!("{POLL}&poll[multiple]=true")).await;
    let note = record(&h, &alice, &iri_of(&st)).unwrap();
    assert!(note["anyOf"].is_array());
    assert!(note.get("oneOf").is_none());
    assert_eq!(st["poll"]["multiple"], true);
    // JSON bodies too.
    let reply = post_json(
        &h,
        "/api/v1/statuses",
        &alice.token,
        &json!({"status": "json", "poll": {"options": ["a", "b", "c"], "expires_in": "600",
                 "multiple": true}}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["poll"]["options"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn poll_with_media_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let (media, _) = upload(&h, &alice).await;
    let reply = post(
        &h,
        "/api/v1/statuses",
        &alice.token,
        &format!("{POLL}&media_ids[]={media}"),
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
}

#[tokio::test]
async fn one_option_or_five_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    for options in [
        "poll[options][]=a",
        "poll[options][]=a&poll[options][]=b&poll[options][]=c&poll[options][]=d&poll[options][]=e",
    ] {
        let reply = post(
            &h,
            "/api/v1/statuses",
            &alice.token,
            &format!("status=x&{options}&poll[expires_in]=600"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{options}");
    }
}

#[tokio::test]
async fn expiry_out_of_range_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    for seconds in ["299", "2629747"] {
        let reply = post(
            &h,
            "/api/v1/statuses",
            &alice.token,
            &format!("status=x&poll[options][]=a&poll[options][]=b&poll[expires_in]={seconds}"),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "{seconds}");
    }
}

#[tokio::test]
async fn a_question_renders_in_home_public_account_and_context() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let st = poll_status(&h, &alice, POLL).await;
    let home = home(&h, &bob).await;
    assert_eq!(home[0]["id"], st["id"]);
    assert!(home[0]["poll"].is_object());
    let public = get(&h, "/api/v1/timelines/public", None).await.json();
    assert_eq!(public[0]["id"], st["id"]);
    assert!(public[0]["poll"].is_object());
    let account = get(
        &h,
        &format!("/api/v1/accounts/{}/statuses", alice.account_id()),
        None,
    )
    .await
    .json();
    assert_eq!(account[0]["id"], st["id"]);
    assert!(account[0]["poll"].is_object());
    let reply = post_status(
        &h,
        &bob,
        &format!("status=answer&in_reply_to_id={}", id_of(&st)),
    )
    .await;
    let context = get(
        &h,
        &format!("/api/v1/statuses/{}/context", id_of(&reply)),
        Some(&bob.token),
    )
    .await
    .json();
    assert_eq!(context["ancestors"][0]["id"], st["id"]);
    assert!(context["ancestors"][0]["poll"].is_object());
}

#[tokio::test]
async fn polls_off_are_ignored_as_today() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let st = poll_status(&h, &alice, POLL).await;
    let note = record(&h, &alice, &iri_of(&st)).unwrap();
    assert_eq!(note["type"], "Note");
    assert!(note.get("oneOf").is_none());
    assert_eq!(st["poll"], Value::Null);
    let reply = post(
        &h,
        &format!("/api/v1/polls/{}/votes", id_of(&st)),
        &alice.token,
        "choices[]=0",
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(
        get(
            &h,
            &format!("/api/v1/polls/{}", id_of(&st)),
            Some(&alice.token)
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
}

// --- Task 4.2: voting and counting ---------------------------------------------------

async fn vote(h: &Harness, m: &Member, status: &Value, choices: &str) -> Reply {
    post(
        h,
        &format!("/api/v1/polls/{}/votes", id_of(status)),
        &m.token,
        choices,
    )
    .await
}

async fn poll_of(h: &Harness, m: Option<&Member>, status: &Value) -> Value {
    get(
        h,
        &format!("/api/v1/polls/{}", id_of(status)),
        m.map(|m| m.token.as_str()),
    )
    .await
    .json()
}

/// End the poll now, in the author's pod (the note and its outbox copy).
fn end_poll(h: &Harness, author: &Member, status: &Value) {
    let iri = iri_of(status);
    let pod = h.stores.pod(author.id).unwrap();
    let mut note = record(h, author, &iri).unwrap();
    note["endTime"] = json!(
        time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    );
    pod.write(|w| {
        brolly_activitypub::inbox::write_record(w, &iri, &note).unwrap();
        for carrier in brolly_activitypub::inbox::embedding(&*w, &author.outbox(), &iri) {
            brolly_activitypub::inbox::replace_embedded(w, &carrier, &note).unwrap();
        }
        Ok(())
    })
    .unwrap();
}

#[tokio::test]
async fn a_vote_counts_for_the_author_and_the_voter_sees_own_votes() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    let reply = vote(&h, &bob, &st, "choices[]=1").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let poll = reply.json();
    assert_eq!(poll["voted"], true);
    assert_eq!(poll["own_votes"], json!([1]));
    assert_eq!(poll["votes_count"], 1);
    assert_eq!(poll["options"][1]["votes_count"], 1);
    let seen = poll_of(&h, Some(&alice), &st).await;
    assert_eq!(seen["votes_count"], 1);
    assert_eq!(seen["voters_count"], 1);
    assert_eq!(seen["voted"], false);
    let anonymous = poll_of(&h, None, &st).await;
    assert_eq!(anonymous["votes_count"], 1);
    assert!(anonymous.get("voted").is_none());
}

#[tokio::test]
async fn a_second_vote_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    assert_eq!(
        vote(&h, &bob, &st, "choices[]=0").await.status,
        StatusCode::OK
    );
    let again = vote(&h, &bob, &st, "choices[]=1").await;
    assert_eq!(again.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        again.json()["error"],
        "Validation failed: You have already voted on this poll"
    );
    assert_eq!(poll_of(&h, Some(&alice), &st).await["votes_count"], 1);
}

#[tokio::test]
async fn a_vote_on_an_ended_poll_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    end_poll(&h, &alice, &st);
    let reply = vote(&h, &bob, &st, "choices[]=0").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.json()["error"],
        "Validation failed: The poll has already ended"
    );
}

#[tokio::test]
async fn two_choices_on_a_single_choice_poll_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    assert_eq!(
        vote(&h, &bob, &st, "choices[]=0&choices[]=1").await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        vote(&h, &bob, &st, "choices[]=7").await.status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn multiple_choice_counts_voters_once() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let st = poll_status(&h, &alice, &format!("{POLL}&poll[multiple]=true")).await;
    assert_eq!(
        vote(&h, &bob, &st, "choices[]=0&choices[]=1").await.status,
        StatusCode::OK
    );
    assert_eq!(
        vote(&h, &carol, &st, "choices[]=1").await.status,
        StatusCode::OK
    );
    let poll = poll_of(&h, Some(&alice), &st).await;
    assert_eq!(poll["votes_count"], 3);
    assert_eq!(poll["voters_count"], 2);
    assert_eq!(poll["options"][0]["votes_count"], 1);
    assert_eq!(poll["options"][1]["votes_count"], 2);
}

#[tokio::test]
async fn votes_received_after_the_end_are_ignored() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    end_poll(&h, &alice, &st);
    // A vote arriving late, as another server might send one.
    let late = json!({
        "type": "Create",
        "id": format!("https://bob.{BASE}/~/activities/01JLATEVOTE0000000000000000"),
        "actor": bob.actor(),
        "to": [alice.actor()],
        "object": {"type": "Note", "name": "yes", "inReplyTo": iri_of(&st),
                   "attributedTo": bob.actor(), "to": [alice.actor()]},
    });
    let later = (time::OffsetDateTime::now_utc() + time::Duration::minutes(5))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let pod = h.stores.pod(alice.id).unwrap();
    pod.write(|w| {
        brolly_activitypub::inbox::deliver(w, &alice.inbox(), &late, &later).unwrap();
        Ok(())
    })
    .unwrap();
    assert_eq!(poll_of(&h, Some(&alice), &st).await["votes_count"], 0);
}

#[tokio::test]
async fn hide_totals_hides_counts_until_the_end_except_for_the_author() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, &format!("{POLL}&poll[hide_totals]=true")).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    let theirs = poll_of(&h, Some(&bob), &st).await;
    assert_eq!(theirs["votes_count"], Value::Null);
    assert_eq!(theirs["options"][0]["votes_count"], Value::Null);
    assert_eq!(poll_of(&h, Some(&alice), &st).await["votes_count"], 1);
    end_poll(&h, &alice, &st);
    assert_eq!(poll_of(&h, Some(&bob), &st).await["votes_count"], 1);
}

#[tokio::test]
async fn a_vote_never_shows_in_any_timeline_or_notification_as_a_status() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &bob, &alice).await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    for m in [&alice, &bob] {
        let ids: Vec<String> = home(&h, m).await.iter().map(id_of).collect();
        assert!(ids.iter().all(|id| *id == id_of(&st)), "{ids:?}");
        let notifications = get(&h, "/api/v1/notifications", Some(&m.token))
            .await
            .json();
        assert!(
            notifications
                .as_array()
                .unwrap()
                .iter()
                .all(|n| n["type"] != "mention" && n["type"] != "status"),
            "{notifications}"
        );
        let conversations = get(&h, "/api/v1/conversations", Some(&m.token))
            .await
            .json();
        assert_eq!(conversations, json!([]), "{conversations}");
        let found = get(&h, "/api/v2/search?q=yes&type=statuses", Some(&m.token))
            .await
            .json();
        assert_eq!(found["statuses"], json!([]), "{found}");
    }
    assert!(
        get(&h, "/api/v1/timelines/public", None)
            .await
            .ids()
            .iter()
            .all(|id| *id == id_of(&st))
    );
}

#[tokio::test]
async fn a_vote_is_not_in_the_voters_outbox() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    assert!(members_of(&h, &bob, &bob.outbox()).is_empty());
    let statuses = get(
        &h,
        &format!("/api/v1/accounts/{}/statuses", bob.account_id()),
        Some(&bob.token),
    )
    .await
    .json();
    assert_eq!(statuses, json!([]));
}

#[tokio::test]
async fn a_vote_goes_only_to_the_author() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &bob).await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    assert!(!inbox_types(&h, &carol).iter().any(|t| t == "Create"));
    assert_eq!(inbox_types(&h, &alice), vec!["Create"]);
}

#[tokio::test]
async fn an_unreadable_polls_vote_is_404() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, &format!("{POLL}&visibility=private")).await;
    assert_eq!(
        vote(&h, &bob, &st, "choices[]=0").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_author_may_vote() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = poll_status(&h, &alice, POLL).await;
    let reply = vote(&h, &alice, &st, "choices[]=0").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["votes_count"], 1);
    assert_eq!(reply.json()["own_votes"], json!([0]));
}

#[tokio::test]
async fn a_vote_does_not_change_replies_count() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    let shown = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(shown["replies_count"], 0);
}

#[tokio::test]
async fn a_vote_is_not_a_reply_pointer() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    let context = get(
        &h,
        &format!("/api/v1/statuses/{}/context", id_of(&st)),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(context["descendants"], json!([]));
}

#[tokio::test]
async fn a_vote_shaped_c2s_create_is_refused() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    let cookie = session(&h, &bob).await;
    let body = json!({
        "type": "Create",
        "actor": bob.actor(),
        "to": [alice.actor()],
        "object": {"type": "Note", "name": "yes", "inReplyTo": iri_of(&st),
                   "attributedTo": bob.actor(), "to": [alice.actor()]},
    });
    let reply = send(
        &h,
        Request::builder()
            .method("POST")
            .uri("/outbox")
            .header(header::HOST, format!("bob.{BASE}"))
            .header(
                header::COOKIE,
                format!("{}={cookie}", brolly_identity::extract::SESSION_COOKIE),
            )
            .header(header::CONTENT_TYPE, "application/activity+json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
    assert_eq!(poll_of(&h, Some(&alice), &st).await["votes_count"], 0);
}

// --- Task 4.3: poll notifications and edit resets ------------------------------------

async fn poll_notifications(h: &Harness, m: &Member) -> Vec<Value> {
    get(h, "/api/v1/notifications?types[]=poll", Some(&m.token))
        .await
        .json()
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test]
async fn an_ended_poll_notifies_the_author_and_voters() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    end_poll(&h, &alice, &st);
    for m in [&alice, &bob] {
        let found = poll_notifications(&h, m).await;
        assert_eq!(found.len(), 1, "{}: {found:?}", m.username);
        assert_eq!(found[0]["type"], "poll");
        assert_eq!(found[0]["status"]["id"], st["id"]);
        assert_eq!(found[0]["account"]["id"], alice.account_id());
    }
}

#[tokio::test]
async fn an_open_poll_notifies_nobody() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    assert!(poll_notifications(&h, &alice).await.is_empty());
    assert!(poll_notifications(&h, &bob).await.is_empty());
}

#[tokio::test]
async fn editing_the_options_resets_the_votes() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    let after = edited(
        &h,
        &alice,
        &st,
        "status=which&poll[options][]=yes&poll[options][]=maybe&poll[expires_in]=3600",
    )
    .await;
    assert_eq!(after["poll"]["votes_count"], 0);
    assert_eq!(after["poll"]["options"][1]["title"], "maybe");
    let theirs = poll_of(&h, Some(&bob), &st).await;
    assert_eq!(theirs["voted"], false);
    // And they may vote again.
    assert_eq!(
        vote(&h, &bob, &st, "choices[]=1").await.status,
        StatusCode::OK
    );
    assert_eq!(poll_of(&h, Some(&alice), &st).await["votes_count"], 1);
}

#[tokio::test]
async fn editing_only_the_text_keeps_the_votes() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = poll_status(&h, &alice, POLL).await;
    vote(&h, &bob, &st, "choices[]=0").await;
    let after = edited(
        &h,
        &alice,
        &st,
        "status=which+one&poll[options][]=yes&poll[options][]=no&poll[expires_in]=3600",
    )
    .await;
    assert_eq!(after["poll"]["votes_count"], 1);
    assert_eq!(poll_of(&h, Some(&bob), &st).await["own_votes"], json!([0]));
}
