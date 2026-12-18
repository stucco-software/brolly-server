//! Mastodon Tier 2 (spec 2026-12-18, "Mastodon Tiers 2–3"): the switches,
//! the settings documents, bookmarks, account notes, thread mutes, follow
//! options, followed and featured tags, endorsements. Every test names its
//! switches in its own harness, so the feature tests run in every
//! combination of the environment's and the off tests prove the off answers.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::*;

#[allow(dead_code)]
async fn on() -> Harness {
    harness_switched(Switches::tier_2()).await
}

async fn off() -> Harness {
    harness_switched(Switches::off()).await
}

// --- Task 1.1: the switches ------------------------------------------------------

#[test]
fn tier_2_needs_tier_1() {
    if !brolly_test_support::mastodon_tier_1() {
        assert!(!brolly_test_support::mastodon_tier_2());
        assert!(!brolly_test_support::mastodon_streaming());
        assert!(!brolly_test_support::mastodon_push());
    }
}

#[tokio::test]
async fn with_every_switch_off_the_instance_entities_are_todays() {
    let h = off().await;
    let v1 = get(&h, "/api/v1/instance", None).await.json();
    let v2 = get(&h, "/api/v2/instance", None).await.json();
    // Today's answer, from the adapter's Tier 1 shape.
    let users = v2["usage"]["users"]["active_month"].as_i64().unwrap();
    let posts = v2["stats"]["status_count"].as_i64().unwrap();
    let today_v2 = brolly_mastodon::instance::instance_v2_with(
        BASE,
        BASE,
        "A private community server.",
        users,
        posts,
        true,
    );
    let today_v1 = brolly_mastodon::instance::instance_v1_with(
        BASE,
        BASE,
        "A private community server.",
        users,
        posts,
        true,
    );
    assert_eq!(v2, today_v2);
    assert_eq!(v1, today_v1);
    assert_eq!(v1["urls"], json!({}));
    assert_eq!(v2["configuration"]["urls"], json!({}));
    assert!(v2["configuration"].get("vapid").is_none());
    assert_eq!(v2["configuration"]["accounts"]["max_featured_tags"], 0);
    assert_eq!(v2["configuration"]["polls"]["max_options"], 0);
    let _: Value = v1;
    let _ = StatusCode::OK;
}

// --- Task 1.4: the settings documents ----------------------------------------------

/// An anonymous GET of a pod resource.
async fn pod_get(h: &Harness, username: &str, path: &str) -> Reply {
    send(
        h,
        axum::http::Request::builder()
            .method("GET")
            .uri(path)
            .header(axum::http::header::HOST, format!("{username}.{BASE}"))
            .header(axum::http::header::ACCEPT, "text/turtle")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await
}

#[tokio::test]
async fn the_featured_document_is_publicly_readable_and_the_others_are_not() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let user = brolly_identity::db::find_by_id(&h.db.pool, alice.id)
        .await
        .unwrap()
        .unwrap();
    brolly_server::tier_2::update_featured(&h.state, &user, |f| {
        f.tags.push(brolly_mastodon::settings::FeaturedTag {
            tag: "rust".into(),
            created: "2026-12-18T10:00:00.000000000Z".into(),
        });
        Ok(())
    })
    .unwrap();
    brolly_server::tier_2::update_lists(&h.state, &user, |l| {
        l.lists.push(brolly_mastodon::settings::MastodonList {
            id: "l1".into(),
            title: "Friends".into(),
            replies_policy: "list".into(),
            exclusive: false,
            members: vec![],
            created: "2026-12-18T10:00:00.000000000Z".into(),
        });
        Ok(())
    })
    .unwrap();
    brolly_server::tier_2::update_filters(&h.state, &user, |f| {
        f.filters.push(brolly_mastodon::settings::Filter {
            id: "f1".into(),
            title: "x".into(),
            context: vec!["home".into()],
            action: "warn".into(),
            expires_at: None,
            keywords: vec![],
            statuses: vec![],
            created: "2026-12-18T10:00:00.000000000Z".into(),
        });
        Ok(())
    })
    .unwrap();
    let featured = pod_get(&h, "alice", "/~/settings/featured.ttl").await;
    assert_eq!(featured.status, StatusCode::OK, "{}", featured.body);
    assert!(featured.body.contains("rust"));
    for private in [
        "/~/settings/lists.ttl",
        "/~/settings/filters.ttl",
        "/~/settings/mastodon.ttl",
    ] {
        let reply = pod_get(&h, "alice", private).await;
        assert!(
            matches!(
                reply.status,
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
            ),
            "{private}: {}",
            reply.status
        );
    }
}

// --- Task 2.1: bookmarks ----------------------------------------------------------

fn id_of(status: &Value) -> String {
    status["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn bookmark_and_list() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &bob, "status=hello").await;
    let reply = post(
        &h,
        &format!("/api/v1/statuses/{}/bookmark", id_of(&st)),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["bookmarked"], true);
    let list = get(&h, "/api/v1/bookmarks", Some(&alice.token)).await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(list.ids(), vec![id_of(&st)]);
}

#[tokio::test]
async fn bookmark_is_idempotent() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=mine").await;
    for _ in 0..2 {
        let reply = post(
            &h,
            &format!("/api/v1/statuses/{}/bookmark", id_of(&st)),
            &alice.token,
            "",
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
    }
    assert_eq!(
        get(&h, "/api/v1/bookmarks", Some(&alice.token))
            .await
            .ids()
            .len(),
        1
    );
    let pod = h.stores.pod(alice.id).unwrap();
    let container = format!("https://alice.{BASE}/~/bookmarks/");
    assert_eq!(
        brolly_store::resources::PodRead::members(&pod.read_store(), &container)
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn unbookmark_removes() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=mine").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/bookmark", id_of(&st)),
        &alice.token,
        "",
    )
    .await;
    let reply = post(
        &h,
        &format!("/api/v1/statuses/{}/unbookmark", id_of(&st)),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["bookmarked"], false);
    assert!(
        get(&h, "/api/v1/bookmarks", Some(&alice.token))
            .await
            .ids()
            .is_empty()
    );
}

#[tokio::test]
async fn bookmarks_page_with_link_headers() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let mut ids = Vec::new();
    for n in 0..3 {
        let st = post_status(&h, &alice, &format!("status=post{n}")).await;
        post(
            &h,
            &format!("/api/v1/statuses/{}/bookmark", id_of(&st)),
            &alice.token,
            "",
        )
        .await;
        ids.push(id_of(&st));
    }
    let page = get(&h, "/api/v1/bookmarks?limit=2", Some(&alice.token)).await;
    assert_eq!(page.ids(), vec![ids[2].clone(), ids[1].clone()]);
    let link = page.link().expect("a Link header");
    let next = link
        .split(", ")
        .find(|p| p.ends_with("rel=\"next\""))
        .unwrap()
        .trim_start_matches('<')
        .split('>')
        .next()
        .unwrap()
        .replace(&format!("https://{BASE}"), "");
    assert!(link.contains("rel=\"prev\""));
    let second = get(&h, &next, Some(&alice.token)).await;
    assert_eq!(second.ids(), vec![ids[0].clone()]);
}

#[tokio::test]
async fn bookmark_names_sort_by_time() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let first = post_status(&h, &alice, "status=one").await;
    let second = post_status(&h, &alice, "status=two").await;
    // Bookmarked in the opposite order to posting: the list follows the
    // bookmarking.
    post(
        &h,
        &format!("/api/v1/statuses/{}/bookmark", id_of(&second)),
        &alice.token,
        "",
    )
    .await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/bookmark", id_of(&first)),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(
        get(&h, "/api/v1/bookmarks", Some(&alice.token)).await.ids(),
        vec![id_of(&first), id_of(&second)]
    );
    let pod = h.stores.pod(alice.id).unwrap();
    let container = format!("https://alice.{BASE}/~/bookmarks/");
    let mut names =
        brolly_store::resources::PodRead::members(&pod.read_store(), &container).unwrap();
    names.sort();
    assert!(names[1].ends_with(&id_of(&first)), "{names:?}");
}

#[tokio::test]
async fn a_bookmark_of_an_unreadable_status_is_404() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let private = post_status(&h, &bob, "status=secret&visibility=private").await;
    let reply = post(
        &h,
        &format!("/api/v1/statuses/{}/bookmark", id_of(&private)),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(
        get(&h, "/api/v1/bookmarks", Some(&alice.token))
            .await
            .ids()
            .is_empty()
    );
}

#[tokio::test]
async fn a_bookmarked_status_says_so() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=mine").await;
    let before = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
    )
    .await;
    assert_eq!(before.json()["bookmarked"], false);
    post(
        &h,
        &format!("/api/v1/statuses/{}/bookmark", id_of(&st)),
        &alice.token,
        "",
    )
    .await;
    let after = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
    )
    .await;
    assert_eq!(after.json()["bookmarked"], true);
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token))
        .await
        .json();
    assert!(
        home.as_array()
            .unwrap()
            .iter()
            .all(|s| s["bookmarked"] == true)
    );
}

#[tokio::test]
async fn a_deleted_status_drops_out_of_bookmarks() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &bob, "status=soon+gone").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/bookmark", id_of(&st)),
        &alice.token,
        "",
    )
    .await;
    let deleted = delete(&h, &format!("/api/v1/statuses/{}", id_of(&st)), &bob.token).await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert!(
        get(&h, "/api/v1/bookmarks", Some(&alice.token))
            .await
            .ids()
            .is_empty()
    );
}

#[tokio::test]
async fn bookmarks_live_in_the_pod_owner_only() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=mine").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/bookmark", id_of(&st)),
        &alice.token,
        "",
    )
    .await;
    let pod = h.stores.pod(alice.id).unwrap();
    let container = format!("https://alice.{BASE}/~/bookmarks/");
    let names = brolly_store::resources::PodRead::members(&pod.read_store(), &container).unwrap();
    assert_eq!(names.len(), 1);
    let path = names[0].replace(&format!("https://alice.{BASE}"), "");
    let anonymous = pod_get(&h, "alice", &path).await;
    assert!(
        matches!(
            anonymous.status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "{}",
        anonymous.status
    );
    let listing = pod_get(&h, "alice", "/~/bookmarks/").await;
    assert!(matches!(
        listing.status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
    ));
}

#[tokio::test]
async fn bookmarks_off_is_the_stub() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let st = post_status(&h, &alice, "status=mine").await;
    let list = get(&h, "/api/v1/bookmarks", Some(&alice.token)).await;
    assert_eq!(list.status, StatusCode::OK);
    assert_eq!(list.body, "[]");
    assert_eq!(
        get(&h, "/api/v1/bookmarks", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    for path in ["bookmark", "unbookmark"] {
        let reply = post(
            &h,
            &format!("/api/v1/statuses/{}/{path}", id_of(&st)),
            &alice.token,
            "",
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.json(), json!({"error": "Record not found"}));
    }
    assert!(
        post_status(&h, &alice, "status=x")
            .await
            .get("bookmarked")
            .is_some()
    );
    let status = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(status["bookmarked"], false);
    assert!(status.get("filtered").is_none());
}

// --- Task 2.2: account notes and thread mutes --------------------------------------

async fn relationship_with(h: &Harness, viewer: &Member, other: &Member) -> Value {
    let reply = get(
        h,
        &format!("/api/v1/accounts/relationships?id[]={}", other.account_id()),
        Some(&viewer.token),
    )
    .await;
    reply.json()[0].clone()
}

#[tokio::test]
async fn a_note_is_stored_and_shown_in_the_relationship() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let reply = post(
        &h,
        &format!("/api/v1/accounts/{}/note", bob.account_id()),
        &alice.token,
        "comment=met+at+the+fair",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["note"], "met at the fair");
    assert_eq!(
        relationship_with(&h, &alice, &bob).await["note"],
        "met at the fair"
    );
    // Bob doesn't see Alice's note.
    assert_eq!(relationship_with(&h, &bob, &alice).await["note"], "");
}

#[tokio::test]
async fn an_empty_note_removes_it() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post(
        &h,
        &format!("/api/v1/accounts/{}/note", bob.account_id()),
        &alice.token,
        "comment=x",
    )
    .await;
    let reply = post(
        &h,
        &format!("/api/v1/accounts/{}/note", bob.account_id()),
        &alice.token,
        "comment=",
    )
    .await;
    assert_eq!(reply.json()["note"], "");
    let pod = h.stores.pod(alice.id).unwrap();
    let settings = brolly_server::social::mastodon_settings(
        &pod.read_store(),
        &format!("https://alice.{BASE}/~/"),
    );
    assert!(settings.notes.is_empty());
}

#[tokio::test]
async fn a_note_over_2000_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let long = "a".repeat(2001);
    let reply = post(
        &h,
        &format!("/api/v1/accounts/{}/note", bob.account_id()),
        &alice.token,
        &format!("comment={long}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.json()["error"],
        "Validation failed: Comment is too long (maximum is 2000 characters)"
    );
}

async fn notification_kinds(h: &Harness, m: &Member) -> Vec<String> {
    get(h, "/api/v1/notifications", Some(&m.token))
        .await
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["type"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn muting_a_thread_drops_its_notifications() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let root = post_status(&h, &alice, "status=root").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/favourite", id_of(&root)),
        &bob.token,
        "",
    )
    .await;
    post_status(
        &h,
        &bob,
        &format!("status=@alice+hi&in_reply_to_id={}", id_of(&root)),
    )
    .await;
    let before = notification_kinds(&h, &alice).await;
    assert!(before.contains(&"favourite".to_string()), "{before:?}");
    assert!(before.contains(&"mention".to_string()), "{before:?}");
    let muted = post(
        &h,
        &format!("/api/v1/statuses/{}/mute", id_of(&root)),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(muted.status, StatusCode::OK, "{}", muted.body);
    let after = notification_kinds(&h, &alice).await;
    assert!(!after.contains(&"favourite".to_string()), "{after:?}");
    assert!(!after.contains(&"mention".to_string()), "{after:?}");
}

#[tokio::test]
async fn a_status_in_a_muted_thread_says_muted() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let root = post_status(&h, &alice, "status=root").await;
    let reply = post_status(
        &h,
        &bob,
        &format!("status=@alice+hi&in_reply_to_id={}", id_of(&root)),
    )
    .await;
    let muted = post(
        &h,
        &format!("/api/v1/statuses/{}/mute", id_of(&reply)),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(muted.status, StatusCode::OK, "{}", muted.body);
    assert_eq!(muted.json()["muted"], true);
    for id in [id_of(&root), id_of(&reply)] {
        let status = get(&h, &format!("/api/v1/statuses/{id}"), Some(&alice.token))
            .await
            .json();
        assert_eq!(status["muted"], true, "{id}");
    }
    // Only for the member who muted it.
    let theirs = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&root)),
        Some(&bob.token),
    )
    .await
    .json();
    assert_eq!(theirs["muted"], false);
}

#[tokio::test]
async fn muting_a_thread_you_are_not_in_is_422() {
    let h = on().await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let post_ = post_status(&h, &bob, "status=public").await;
    let reply = post(
        &h,
        &format!("/api/v1/statuses/{}/mute", id_of(&post_)),
        &carol.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.json()["error"],
        "Validation failed: You are not part of this conversation"
    );
}

#[tokio::test]
async fn unmute_restores_notifications() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let root = post_status(&h, &alice, "status=root").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/favourite", id_of(&root)),
        &bob.token,
        "",
    )
    .await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/mute", id_of(&root)),
        &alice.token,
        "",
    )
    .await;
    assert!(notification_kinds(&h, &alice).await.is_empty());
    let unmuted = post(
        &h,
        &format!("/api/v1/statuses/{}/unmute", id_of(&root)),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(unmuted.json()["muted"], false);
    assert_eq!(notification_kinds(&h, &alice).await, vec!["favourite"]);
}

#[tokio::test]
async fn notes_and_thread_mutes_off_are_404() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let st = post_status(&h, &alice, "status=root").await;
    for uri in [
        format!("/api/v1/accounts/{}/note", bob.account_id()),
        format!("/api/v1/statuses/{}/mute", id_of(&st)),
        format!("/api/v1/statuses/{}/unmute", id_of(&st)),
    ] {
        let reply = post(&h, &uri, &alice.token, "comment=x").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(reply.json(), json!({"error": "Record not found"}));
    }
    let relationship = relationship_with(&h, &alice, &bob).await;
    assert!(relationship.get("languages").is_none());
    assert_eq!(relationship["note"], "");
    let status = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&st)),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(status["muted"], false);
}

// --- Task 2.3: follow options ---------------------------------------------------------

async fn follow_with(h: &Harness, follower: &Member, followee: &Member, form: &str) -> Value {
    let reply = post(
        h,
        &format!("/api/v1/accounts/{}/follow", followee.account_id()),
        &follower.token,
        form,
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "follow: {}", reply.body);
    reply.json()
}

async fn home_ids(h: &Harness, m: &Member) -> Vec<String> {
    get(h, "/api/v1/timelines/home", Some(&m.token)).await.ids()
}

#[tokio::test]
async fn follow_with_reblogs_false_hides_their_boosts() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow_with(&h, &alice, &bob, "reblogs=false").await;
    let own = post_status(&h, &bob, "status=mine").await;
    let theirs = post_status(&h, &carol, "status=carols").await;
    let boost = post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", id_of(&theirs)),
        &bob.token,
        "",
    )
    .await;
    assert_eq!(boost.status, StatusCode::OK, "{}", boost.body);
    let home = home_ids(&h, &alice).await;
    assert_eq!(home, vec![id_of(&own)]);
}

#[tokio::test]
async fn follow_with_notify_true_gives_status_notifications() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow_with(&h, &alice, &bob, "notify=true").await;
    let st = post_status(&h, &bob, "status=news").await;
    // A reply isn't a `status` notification.
    post_status(
        &h,
        &bob,
        &format!("status=more&in_reply_to_id={}", id_of(&st)),
    )
    .await;
    let notifications = get(
        &h,
        "/api/v1/notifications?types[]=status",
        Some(&alice.token),
    )
    .await
    .json();
    let list = notifications.as_array().unwrap();
    assert_eq!(list.len(), 1, "{notifications}");
    assert_eq!(list[0]["type"], "status");
    assert_eq!(list[0]["status"]["id"], id_of(&st));
}

#[tokio::test]
async fn follow_with_languages_keeps_only_those() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow_with(&h, &alice, &bob, "languages[]=en").await;
    let en = post_status(&h, &bob, "status=hello&language=en").await;
    post_status(&h, &bob, "status=hallo&language=de").await;
    let none = post_status(&h, &bob, "status=plain").await;
    let home = home_ids(&h, &alice).await;
    assert_eq!(home, vec![id_of(&none), id_of(&en)]);
}

#[tokio::test]
async fn following_again_updates_options_without_a_new_follow() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow_with(&h, &alice, &bob, "").await;
    let again = follow_with(&h, &alice, &bob, "notify=true&reblogs=false").await;
    assert_eq!(again["notifying"], true);
    assert_eq!(again["showing_reblogs"], false);
    let follows: Vec<String> = members_of(&h, &alice, &alice.outbox())
        .into_iter()
        .filter(|a| {
            brolly_store::collection::record_type(&h.stores.pod(alice.id).unwrap().read_store(), a)
                .as_deref()
                == Some("Follow")
        })
        .collect();
    assert_eq!(follows.len(), 1);
}

#[tokio::test]
async fn options_survive_a_request_being_accepted() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let locked = call(
        &h,
        "PATCH",
        "/api/v1/accounts/update_credentials",
        Some(&bob.token),
        Some("locked=true"),
    )
    .await;
    assert_eq!(locked.status, StatusCode::OK, "{}", locked.body);
    let requested = follow_with(&h, &alice, &bob, "notify=true").await;
    assert_eq!(requested["requested"], true);
    let accepted = post(
        &h,
        &format!("/api/v1/follow_requests/{}/authorize", alice.account_id()),
        &bob.token,
        "",
    )
    .await;
    assert_eq!(accepted.status, StatusCode::OK, "{}", accepted.body);
    let relationship = relationship_with(&h, &alice, &bob).await;
    assert_eq!(relationship["following"], true);
    assert_eq!(relationship["notifying"], true);
}

#[tokio::test]
async fn the_relationship_reports_the_options() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow_with(
        &h,
        &alice,
        &bob,
        "reblogs=false&notify=true&languages[]=en&languages[]=fr",
    )
    .await;
    let relationship = relationship_with(&h, &alice, &bob).await;
    assert_eq!(relationship["showing_reblogs"], false);
    assert_eq!(relationship["notifying"], true);
    assert_eq!(relationship["languages"], json!(["en", "fr"]));
    // JSON bodies too.
    let reply = post_json(
        &h,
        &format!("/api/v1/accounts/{}/follow", bob.account_id()),
        &alice.token,
        &json!({"reblogs": true, "notify": false}),
    )
    .await;
    assert_eq!(reply.json()["showing_reblogs"], true);
    assert_eq!(reply.json()["notifying"], false);
}

#[tokio::test]
async fn follow_options_off_are_ignored_as_today() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let answer = follow_with(&h, &alice, &bob, "reblogs=false&notify=true").await;
    assert_eq!(answer["showing_reblogs"], true);
    assert_eq!(answer["notifying"], false);
    assert!(answer.get("languages").is_none());
    let theirs = post_status(&h, &carol, "status=carols").await;
    post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", id_of(&theirs)),
        &bob.token,
        "",
    )
    .await;
    assert_eq!(
        home_ids(&h, &alice).await.len(),
        1,
        "the boost shows, as today"
    );
    let pod = h.stores.pod(alice.id).unwrap();
    let options =
        brolly_activitypub::follows::options(&pod.read_store(), &alice.actor(), &bob.actor());
    assert_eq!(
        options,
        brolly_activitypub::follows::FollowOptions::default()
    );
}

// --- Task 2.4: followed tags ------------------------------------------------------------

#[tokio::test]
async fn follow_a_tag_and_list_it() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = post(&h, "/api/v1/tags/Rust/follow", &alice.token, "").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["following"], true);
    assert_eq!(
        reply.json()["name"].as_str().unwrap().to_lowercase(),
        "rust"
    );
    let listed = get(&h, "/api/v1/followed_tags", Some(&alice.token)).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.body);
    let names: Vec<String> = listed
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_lowercase())
        .collect();
    assert_eq!(names, vec!["rust"]);
    let reply = post(&h, "/api/v1/tags/rust/unfollow", &alice.token, "").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["following"], false);
    let listed = get(&h, "/api/v1/followed_tags", Some(&alice.token)).await;
    assert_eq!(listed.json(), json!([]));
}

#[tokio::test]
async fn a_followed_tags_public_post_reaches_home() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post(&h, "/api/v1/tags/rust/follow", &alice.token, "").await;
    let tagged = post_status(&h, &bob, "status=hello+%23rust").await;
    post_status(&h, &bob, "status=untagged").await;
    assert_eq!(home_ids(&h, &alice).await, vec![id_of(&tagged)]);
}

#[tokio::test]
async fn a_tag_post_already_in_home_shows_once() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    post(&h, "/api/v1/tags/rust/follow", &alice.token, "").await;
    let tagged = post_status(&h, &bob, "status=hello+%23rust").await;
    let own = post_status(&h, &alice, "status=mine+%23rust").await;
    let home = home_ids(&h, &alice).await;
    assert_eq!(home.iter().filter(|id| **id == id_of(&tagged)).count(), 1);
    assert_eq!(home.iter().filter(|id| **id == id_of(&own)).count(), 1);
}

#[tokio::test]
async fn a_blocked_authors_tag_post_stays_out() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post(&h, "/api/v1/tags/rust/follow", &alice.token, "").await;
    let reply = post(
        &h,
        &format!("/api/v1/accounts/{}/block", bob.account_id()),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    post_status(&h, &bob, "status=hello+%23rust").await;
    assert!(home_ids(&h, &alice).await.is_empty());
}

#[tokio::test]
async fn get_tag_says_following() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let before = get(&h, "/api/v1/tags/rust", Some(&alice.token)).await;
    assert_eq!(before.status, StatusCode::OK, "{}", before.body);
    assert_eq!(before.json()["following"], false);
    post(&h, "/api/v1/tags/rust/follow", &alice.token, "").await;
    let after = get(&h, "/api/v1/tags/Rust", Some(&alice.token)).await;
    assert_eq!(after.json()["following"], true);
    let anonymous = get(&h, "/api/v1/tags/rust", None).await;
    assert_eq!(anonymous.status, StatusCode::OK);
    assert!(anonymous.json().get("following").is_none());
}

#[tokio::test]
async fn an_invalid_tag_is_404() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = post(&h, "/api/v1/tags/no%20spaces/follow", &alice.token, "").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let reply = get(&h, "/api/v1/tags/-bad-", Some(&alice.token)).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn followed_tags_off_are_404() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    for uri in ["/api/v1/tags/rust/follow", "/api/v1/tags/rust/unfollow"] {
        let reply = post(&h, uri, &alice.token, "").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
    }
    for uri in ["/api/v1/followed_tags", "/api/v1/tags/rust"] {
        let reply = get(&h, uri, Some(&alice.token)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

// --- Task 2.5: featured tags and endorsements -----------------------------------------

async fn feature(h: &Harness, m: &Member, name: &str) -> Reply {
    post(
        h,
        "/api/v1/featured_tags",
        &m.token,
        &format!("name={name}"),
    )
    .await
}

#[tokio::test]
async fn feature_a_tag_and_see_it_on_the_profile_anonymously() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = feature(&h, &alice, "Rust").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["name"], "rust");
    let own = get(&h, "/api/v1/featured_tags", Some(&alice.token))
        .await
        .json();
    assert_eq!(own.as_array().unwrap().len(), 1);
    let profile = get(
        &h,
        &format!("/api/v1/accounts/{}/featured_tags", alice.account_id()),
        None,
    )
    .await;
    assert_eq!(profile.status, StatusCode::OK, "{}", profile.body);
    assert_eq!(profile.json()[0]["name"], "rust");
    // And it is a public pod document.
    let doc = pod_get(&h, "alice", "/~/settings/featured.ttl").await;
    assert_eq!(doc.status, StatusCode::OK);
    assert!(doc.body.contains("rust"), "{}", doc.body);
    // Unfeature by name.
    let gone = delete(&h, "/api/v1/featured_tags/rust", &alice.token).await;
    assert_eq!(gone.status, StatusCode::OK, "{}", gone.body);
    let own = get(&h, "/api/v1/featured_tags", Some(&alice.token))
        .await
        .json();
    assert_eq!(own, json!([]));
}

#[tokio::test]
async fn featured_tag_counts_and_last_status_at() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post_status(&h, &alice, "status=one+%23rust").await;
    post_status(&h, &alice, "status=two+%23rust").await;
    post_status(&h, &bob, "status=bobs+%23rust").await;
    let tag = feature(&h, &alice, "rust").await.json();
    assert_eq!(tag["statuses_count"], "2");
    let today = time::OffsetDateTime::now_utc().date().to_string();
    assert_eq!(tag["last_status_at"], today);
}

#[tokio::test]
async fn featured_tag_counts_ignore_unlisted() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    post_status(&h, &alice, "status=one+%23rust").await;
    post_status(&h, &alice, "status=quiet+%23rust&visibility=unlisted").await;
    post_status(&h, &alice, "status=secret+%23rust&visibility=private").await;
    let tag = feature(&h, &alice, "rust").await.json();
    assert_eq!(tag["statuses_count"], "1");
}

#[tokio::test]
async fn the_eleventh_featured_tag_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    for n in 0..10 {
        let reply = feature(&h, &alice, &format!("tag{n}")).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }
    let reply = feature(&h, &alice, "tag10").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Featuring a held tag again is not a new one.
    let reply = feature(&h, &alice, "tag3").await;
    assert_eq!(reply.status, StatusCode::OK);
    let v2 = get(&h, "/api/v2/instance", None).await.json();
    assert_eq!(v2["configuration"]["accounts"]["max_featured_tags"], 10);
}

#[tokio::test]
async fn suggestions_are_the_most_used_tags() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    post_status(&h, &alice, "status=%23often+%23sometimes").await;
    post_status(&h, &alice, "status=%23often").await;
    post_status(&h, &alice, "status=%23often+%23sometimes+%23once").await;
    let reply = get(&h, "/api/v1/featured_tags/suggestions", Some(&alice.token)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let names: Vec<Value> = reply
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].clone())
        .collect();
    assert_eq!(
        names,
        vec![json!("often"), json!("sometimes"), json!("once")]
    );
}

#[tokio::test]
async fn account_statuses_tagged_filters() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let tagged = post_status(&h, &alice, "status=one+%23rust").await;
    post_status(&h, &alice, "status=two").await;
    let ids = get(
        &h,
        &format!(
            "/api/v1/accounts/{}/statuses?tagged=Rust",
            alice.account_id()
        ),
        Some(&alice.token),
    )
    .await
    .ids();
    assert_eq!(ids, vec![id_of(&tagged)]);
}

#[tokio::test]
async fn endorse_requires_following() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let uri = format!("/api/v1/accounts/{}/pin", bob.account_id());
    let reply = post(&h, &uri, &alice.token, "").await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    follow(&h, &alice, &bob).await;
    let reply = post(&h, &uri, &alice.token, "").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["endorsed"], true);
}

#[tokio::test]
async fn endorsements_list_and_show_on_the_profile() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &alice, &carol).await;
    for other in [&bob, &carol] {
        let uri = format!("/api/v1/accounts/{}/pin", other.account_id());
        assert_eq!(
            post(&h, &uri, &alice.token, "").await.status,
            StatusCode::OK
        );
    }
    let own = get(&h, "/api/v1/endorsements", Some(&alice.token))
        .await
        .ids();
    assert_eq!(own, vec![carol.account_id(), bob.account_id()]);
    let profile = get(
        &h,
        &format!("/api/v1/accounts/{}/endorsements", alice.account_id()),
        None,
    )
    .await;
    assert_eq!(profile.status, StatusCode::OK, "{}", profile.body);
    assert_eq!(profile.ids(), vec![carol.account_id(), bob.account_id()]);
    // Carol blocks Dan: Dan doesn't see her among Alice's endorsements.
    let dan = member(&h, "dan").await;
    let reply = post(
        &h,
        &format!("/api/v1/accounts/{}/block", carol.account_id()),
        &dan.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let seen = get(
        &h,
        &format!("/api/v1/accounts/{}/endorsements", alice.account_id()),
        Some(&dan.token),
    )
    .await
    .ids();
    assert_eq!(seen, vec![bob.account_id()]);
    // Unpin.
    let uri = format!("/api/v1/accounts/{}/unpin", bob.account_id());
    let reply = post(&h, &uri, &alice.token, "").await;
    assert_eq!(reply.json()["endorsed"], false);
    let own = get(&h, "/api/v1/endorsements", Some(&alice.token))
        .await
        .ids();
    assert_eq!(own, vec![carol.account_id()]);
}

#[tokio::test]
async fn the_relationship_says_endorsed() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    assert_eq!(relationship_with(&h, &alice, &bob).await["endorsed"], false);
    let uri = format!("/api/v1/accounts/{}/pin", bob.account_id());
    post(&h, &uri, &alice.token, "").await;
    assert_eq!(relationship_with(&h, &alice, &bob).await["endorsed"], true);
}

#[tokio::test]
async fn featured_off_answers_as_today() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let own = get(&h, "/api/v1/featured_tags", Some(&alice.token)).await;
    assert_eq!(own.status, StatusCode::OK);
    assert_eq!(own.json(), json!([]));
    let profile = get(
        &h,
        &format!("/api/v1/accounts/{}/featured_tags", alice.account_id()),
        None,
    )
    .await;
    assert_eq!(profile.json(), json!([]));
    assert_eq!(
        feature(&h, &alice, "rust").await.status,
        StatusCode::NOT_FOUND
    );
    for uri in [
        format!("/api/v1/accounts/{}/pin", bob.account_id()),
        format!("/api/v1/accounts/{}/unpin", bob.account_id()),
    ] {
        assert_eq!(
            post(&h, &uri, &alice.token, "").await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    for uri in [
        "/api/v1/endorsements".to_string(),
        "/api/v1/featured_tags/suggestions".to_string(),
        format!("/api/v1/accounts/{}/endorsements", alice.account_id()),
    ] {
        assert_eq!(
            get(&h, &uri, Some(&alice.token)).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
    let v2 = get(&h, "/api/v2/instance", None).await.json();
    assert_eq!(v2["configuration"]["accounts"]["max_featured_tags"], 0);
}
