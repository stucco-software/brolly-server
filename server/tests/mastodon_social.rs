//! Mastodon Tier 1's social surface over HTTP (spec 2026-12-17): the switch
//! and its off answers, favourites, boosts, pins, mentions, threads, account
//! statuses, notifications, markers, preferences and conversations.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::*;

// --- the switch (T14, T15) ------------------------------------------------------

#[tokio::test]
async fn the_ex_stubs_answer_as_before() {
    // Favourites, conversations and markers left EMPTY_READS (spec T14);
    // with the switch off they answer the stub's body behind the stub's
    // checks.
    let h = off().await;
    let alice = member(&h, "alice").await;
    for (path, body) in [
        ("/api/v1/favourites", json!([])),
        ("/api/v1/conversations", json!([])),
        ("/api/v1/markers", json!({})),
    ] {
        let reply = get(&h, path, Some(&alice.token)).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.body);
        assert_eq!(reply.json(), body, "{path}");
        let reply = get(&h, path, None).await;
        assert_eq!(
            reply.status,
            StatusCode::UNAUTHORIZED,
            "{path} without a token"
        );
    }
    // POST markers was the wildcard's 404.
    let reply = post(&h, "/api/v1/markers", &alice.token, "home[last_read_id]=1").await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.json()["error"], "Record not found");
}

#[tokio::test]
async fn featured_tags_are_empty_on_and_404_off() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let own = get(&h, "/api/v1/featured_tags", Some(&alice.token)).await;
    assert_eq!(own.status, StatusCode::OK, "{}", own.body);
    assert_eq!(own.json(), json!([]));
    let theirs = get(
        &h,
        &format!("/api/v1/accounts/{}/featured_tags", alice.account_id()),
        None,
    )
    .await;
    assert_eq!(theirs.json(), json!([]));

    let h = h.switched(false);
    for path in [
        "/api/v1/featured_tags".to_string(),
        format!("/api/v1/accounts/{}/featured_tags", alice.account_id()),
    ] {
        let reply = get(&h, &path, Some(&alice.token)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(reply.json()["error"], "Record not found");
    }
}

#[tokio::test]
async fn a_wrong_method_on_a_new_route_is_404_not_405() {
    for h in [on().await, off().await] {
        let alice = member(&h, "alice").await;
        for (method, path) in [
            ("DELETE", "/api/v1/favourites"),
            ("PUT", "/api/v1/markers"),
            ("POST", "/api/v1/featured_tags"),
            ("PATCH", "/api/v1/conversations"),
        ] {
            let reply = call(&h, method, path, Some(&alice.token), None).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{method} {path}");
        }
    }
}

#[tokio::test]
async fn max_pinned_statuses_only_with_the_switch_on() {
    let h = on().await;
    let v2 = get(&h, "/api/v2/instance", None).await.json();
    assert_eq!(v2["configuration"]["accounts"]["max_pinned_statuses"], 5);
    let h = h.switched(false);
    for path in ["/api/v1/instance", "/api/v2/instance"] {
        let shape = get(&h, path, None).await.json();
        assert!(
            shape["configuration"]["accounts"]
                .get("max_pinned_statuses")
                .is_none(),
            "{path}"
        );
    }
}

// --- the settings documents (T11, T13) ------------------------------------------

#[tokio::test]
async fn a_settings_document_is_registered_and_readable_as_turtle() {
    // Switch-independent: the documents are the member's, readable by their
    // Solid apps, and registered in the private type index.
    let h = off().await;
    let alice = member(&h, "alice").await;
    let root = format!("https://alice.{BASE}/~/");
    let pod = h.stores.pod(alice.id).unwrap();
    pod.write(|w| {
        brolly_server::social::write_moderation(
            w,
            &root,
            &brolly_mastodon::settings::Moderation {
                blocks: vec![brolly_mastodon::settings::Block {
                    key: "k1".into(),
                    agent: format!("https://bob.{BASE}/actor"),
                    created: "2026-12-17T10:00:00.000000000Z".into(),
                }],
                ..Default::default()
            },
        )
    })
    .unwrap();

    let reply = solid_get(&h, &alice, "/~/settings/moderation.ttl").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert!(reply.body.contains("Block"), "{}", reply.body);
    assert!(
        reply.body.contains("bob.brolly.test/actor"),
        "{}",
        reply.body
    );

    let index = solid_get(&h, &alice, "/~/settings/privateTypeIndex.ttl").await;
    assert!(
        index.body.contains("ModerationSettings") && index.body.contains("moderation.ttl"),
        "{} {}",
        index.status,
        index.body
    );
    // And it reads back through the helper.
    let read = brolly_server::social::moderation(&pod.read_store(), &root, "2026-12-17T11:00:00Z");
    assert!(read.blocks(&format!("https://bob.{BASE}/actor")));
}

// --- favourites and boosts through the one delivery path (T2–T4) ----------------

#[tokio::test]
async fn a_solid_like_goes_only_to_the_notes_owner() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    let note = iri_of(&post_status(&h, &bob, "status=hi").await);

    publish(&h, &alice, &json!({"type": "Like", "object": note})).await;

    assert!(inbox_types(&h, &bob).contains(&"Like".to_string()));
    assert!(
        !inbox_types(&h, &carol).contains(&"Like".to_string()),
        "a favourite is between the two of them"
    );
}

#[tokio::test]
async fn with_the_switch_off_a_like_still_reaches_followers() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    let note = iri_of(&post_status(&h, &bob, "status=hi").await);

    let like = publish(&h, &alice, &json!({"type": "Like", "object": note})).await;

    assert!(inbox_types(&h, &carol).contains(&"Like".to_string()));
    // And its id is today's UUIDv4.
    assert!(
        uuid::Uuid::parse_str(like["id"].as_str().unwrap().rsplit('/').next().unwrap()).is_ok()
    );
}

#[tokio::test]
async fn an_announce_id_is_a_ulid() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let note = iri_of(&post_status(&h, &bob, "status=hi").await);
    let announce = publish(
        &h,
        &alice,
        &json!({"type": "Announce", "object": note, "to": [public()]}),
    )
    .await;
    let id = announce["id"].as_str().unwrap();
    assert!(
        brolly_mastodon::status_id::is_note_id(id.rsplit('/').next().unwrap()),
        "{id}"
    );

    // Off, an Announce keeps its UUIDv4.
    let h = h.switched(false);
    let announce = publish(
        &h,
        &alice,
        &json!({"type": "Announce", "object": note, "to": [public()]}),
    )
    .await;
    let id = announce["id"].as_str().unwrap();
    assert!(
        uuid::Uuid::parse_str(id.rsplit('/').next().unwrap()).is_ok(),
        "{id}"
    );
}

#[tokio::test]
async fn a_public_announce_is_readable_anonymously_through_solid() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let note = iri_of(&post_status(&h, &bob, "status=hi").await);
    let announce = publish(
        &h,
        &alice,
        &json!({"type": "Announce", "object": note, "to": [public()]}),
    )
    .await;
    let path = announce["id"]
        .as_str()
        .unwrap()
        .strip_prefix(&format!("https://alice.{BASE}"))
        .unwrap()
        .to_string();
    let reply = send(
        &h,
        axum::http::Request::builder()
            .uri(&path)
            .header(axum::http::header::HOST, format!("alice.{BASE}"))
            .header(axum::http::header::ACCEPT, "text/turtle")
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

#[tokio::test]
async fn undo_of_a_like_removes_it_from_the_authors_pod() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let note = iri_of(&post_status(&h, &bob, "status=hi").await);
    let like = publish(&h, &alice, &json!({"type": "Like", "object": note})).await;
    let like_id = like["id"].as_str().unwrap().to_string();
    assert!(members_of(&h, &alice, &alice.outbox()).contains(&like_id));
    assert!(members_of(&h, &bob, &bob.inbox()).contains(&like_id));

    publish(&h, &alice, &json!({"type": "Undo", "object": like_id})).await;

    let outbox = members_of(&h, &alice, &alice.outbox());
    assert!(!outbox.contains(&like_id), "the Like is still listed");
    assert!(
        record(&h, &alice, &like_id).is_none(),
        "the Like resource remains"
    );
    assert!(
        !inbox_types(&h, &alice).contains(&"Undo".to_string())
            && !outbox
                .iter()
                .any(|a| record(&h, &alice, a).is_some_and(|r| r["type"] == "Undo")),
        "the Undo was stored"
    );
    assert!(
        !members_of(&h, &bob, &bob.inbox()).contains(&like_id),
        "the recipient's copy remains"
    );
    assert!(!inbox_types(&h, &bob).contains(&"Undo".to_string()));
}

#[tokio::test]
async fn undoing_a_self_favourite_clears_the_authors_inbox_copy() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let note = iri_of(&post_status(&h, &alice, "status=me").await);
    let like = publish(&h, &alice, &json!({"type": "Like", "object": note})).await;
    let like_id = like["id"].as_str().unwrap().to_string();
    assert!(members_of(&h, &alice, &alice.inbox()).contains(&like_id));

    publish(&h, &alice, &json!({"type": "Undo", "object": like_id})).await;
    assert!(!members_of(&h, &alice, &alice.inbox()).contains(&like_id));
    assert!(!inbox_types(&h, &alice).contains(&"Undo".to_string()));
}

// --- Task 3.3: boosts render, counts and flags -------------------------------

async fn announce(h: &Harness, booster: &Member, note: &str) -> Value {
    publish(
        h,
        booster,
        &json!({"type": "Announce", "object": note, "to": [public()]}),
    )
    .await
}

#[tokio::test]
async fn a_boost_shows_in_a_followers_home_with_reblog_set() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    let status = post_status(&h, &bob, "status=hello").await;
    announce(&h, &alice, &iri_of(&status)).await;

    let home = get(&h, "/api/v1/timelines/home", Some(&carol.token))
        .await
        .json();
    let boost = home
        .as_array()
        .unwrap()
        .iter()
        .find(|s| !s["reblog"].is_null())
        .expect("a boost row");
    assert_eq!(boost["account"]["id"], alice.account_id());
    assert_eq!(boost["reblog"]["id"], status["id"]);
    assert_eq!(boost["reblog"]["reblogs_count"], 1);
}

#[tokio::test]
async fn a_boost_of_a_deleted_note_is_skipped() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    let status = post_status(&h, &bob, "status=gone%20soon").await;
    announce(&h, &alice, &iri_of(&status)).await;
    let id = status["id"].as_str().unwrap();
    let deleted = delete(&h, &format!("/api/v1/statuses/{id}"), &bob.token).await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.body);

    let home = get(&h, "/api/v1/timelines/home", Some(&carol.token))
        .await
        .json();
    assert!(
        home.as_array()
            .unwrap()
            .iter()
            .all(|s| s["reblog"].is_null()),
        "{home}"
    );
}

#[tokio::test]
async fn a_boost_opens_by_its_status_id() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    let status = post_status(&h, &bob, "status=hello").await;
    announce(&h, &alice, &iri_of(&status)).await;
    let home = get(&h, "/api/v1/timelines/home", Some(&carol.token))
        .await
        .json();
    let boost_id = home
        .as_array()
        .unwrap()
        .iter()
        .find(|s| !s["reblog"].is_null())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();

    let opened = get(&h, &format!("/api/v1/statuses/{boost_id}"), None).await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    assert_eq!(opened.json()["reblog"]["id"], status["id"]);

    // Off, a boost has no status of its own.
    let h = h.switched(false);
    let off = get(&h, &format!("/api/v1/statuses/{boost_id}"), None).await;
    assert_eq!(off.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn favourites_count_counts_every_like() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let status = post_status(&h, &bob, "status=liked").await;
    let note = iri_of(&status);
    publish(&h, &alice, &json!({"type": "Like", "object": note})).await;
    publish(&h, &carol, &json!({"type": "Like", "object": note})).await;

    let id = status["id"].as_str().unwrap();
    let seen = get(&h, &format!("/api/v1/statuses/{id}"), None)
        .await
        .json();
    assert_eq!(seen["favourites_count"], 2);
}

#[tokio::test]
async fn favourited_is_the_viewers_own() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let status = post_status(&h, &bob, "status=liked").await;
    publish(
        &h,
        &alice,
        &json!({"type": "Like", "object": iri_of(&status)}),
    )
    .await;
    let id = status["id"].as_str().unwrap();
    let uri = format!("/api/v1/statuses/{id}");

    assert_eq!(
        get(&h, &uri, Some(&alice.token)).await.json()["favourited"],
        true
    );
    assert_eq!(
        get(&h, &uri, Some(&carol.token)).await.json()["favourited"],
        false
    );
    assert_eq!(get(&h, &uri, None).await.json()["favourited"], false);
}

#[tokio::test]
async fn with_the_switch_off_counts_stay_zero() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=liked").await;
    publish(
        &h,
        &alice,
        &json!({"type": "Like", "object": iri_of(&status)}),
    )
    .await;
    let id = status["id"].as_str().unwrap();
    let seen = get(&h, &format!("/api/v1/statuses/{id}"), Some(&alice.token))
        .await
        .json();
    assert_eq!(seen["favourites_count"], 0);
    assert_eq!(seen["favourited"], false);
}
