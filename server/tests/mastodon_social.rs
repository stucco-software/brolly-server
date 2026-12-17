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

// --- Task 3.4: favourite, boost and pin endpoints ----------------------------

fn sid(status: &Value) -> String {
    status["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn favourite_round_trip_counts_flags_and_pod() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=hi").await;
    let id = sid(&status);
    let note = iri_of(&status);

    let faved = post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(faved.status, StatusCode::OK, "{}", faved.body);
    assert_eq!(faved.json()["favourites_count"], 1);
    assert_eq!(faved.json()["favourited"], true);
    let alice_likes: Vec<_> = members_of(&h, &alice, &alice.outbox())
        .into_iter()
        .filter(|a| {
            record(&h, &alice, a).is_some_and(|r| r["type"] == "Like" && r["object"] == note)
        })
        .collect();
    assert_eq!(alice_likes.len(), 1);

    let unfaved = post(
        &h,
        &format!("/api/v1/statuses/{id}/unfavourite"),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(unfaved.status, StatusCode::OK, "{}", unfaved.body);
    assert_eq!(unfaved.json()["favourites_count"], 0);
    assert_eq!(unfaved.json()["favourited"], false);
    assert!(!members_of(&h, &alice, &alice.outbox()).contains(&alice_likes[0]));
    assert!(!members_of(&h, &bob, &bob.inbox()).contains(&alice_likes[0]));
}

#[tokio::test]
async fn favourite_twice_is_one_like() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &alice.token,
        "",
    )
    .await;
    let again = post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(again.json()["favourites_count"], 1);
}

#[tokio::test]
async fn favourite_of_an_unreadable_status_is_404() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=secret&visibility=private").await);
    let reply = post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn reblog_of_a_private_status_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let id = sid(&post_status(&h, &bob, "status=followers&visibility=private").await);
    let reply = post(
        &h,
        &format!("/api/v1/statuses/{id}/reblog"),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(
        reply.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        reply.body
    );
    assert!(
        reply
            .body
            .contains("Reblog of private status is not allowed")
    );
}

#[tokio::test]
async fn an_author_may_reblog_their_own_private_status() {
    let h = on().await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=followers&visibility=private").await;
    let reply = post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", sid(&status)),
        &bob.token,
        "",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["reblog"]["id"], status["id"]);
}

#[tokio::test]
async fn reblog_of_a_direct_status_is_422() {
    let h = on().await;
    let bob = member(&h, "bob").await;
    member(&h, "alice").await;
    let id = sid(&post_status(&h, &bob, "status=%40alice%20hi&visibility=direct").await);
    let reply = post(&h, &format!("/api/v1/statuses/{id}/reblog"), &bob.token, "").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn unreblog_removes_it_from_a_followers_home() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    let boosted = post(
        &h,
        &format!("/api/v1/statuses/{id}/reblog"),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(boosted.status, StatusCode::OK, "{}", boosted.body);
    let home = get(&h, "/api/v1/timelines/home", Some(&carol.token))
        .await
        .json();
    assert!(
        home.as_array()
            .unwrap()
            .iter()
            .any(|s| !s["reblog"].is_null())
    );

    let undone = post(
        &h,
        &format!("/api/v1/statuses/{id}/unreblog"),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(undone.status, StatusCode::OK);
    assert_eq!(undone.json()["reblogged"], false);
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
async fn favourited_by_lists_accounts_with_a_link_header() {
    let h = on().await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    let mut fans = Vec::new();
    for name in ["alice", "carol", "dave"] {
        let fan = member(&h, name).await;
        post(
            &h,
            &format!("/api/v1/statuses/{id}/favourite"),
            &fan.token,
            "",
        )
        .await;
        fans.push(fan);
    }
    let page = get(
        &h,
        &format!("/api/v1/statuses/{id}/favourited_by?limit=2"),
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let accounts = page.json();
    assert_eq!(accounts.as_array().unwrap().len(), 2);
    assert_eq!(accounts[0]["id"], fans[2].account_id(), "newest first");
    let link = page.link().expect("a Link header");
    let next = link
        .split_once('<')
        .unwrap()
        .1
        .split_once('>')
        .unwrap()
        .0
        .strip_prefix(&format!("https://{BASE}"))
        .unwrap()
        .to_string();
    let rest = get(&h, &next, None).await.json();
    assert_eq!(rest.as_array().unwrap().len(), 1);
    assert_eq!(rest[0]["id"], fans[0].account_id());
}

#[tokio::test]
async fn favourites_lists_the_viewers_likes_newest_first() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let first = sid(&post_status(&h, &bob, "status=one").await);
    let second = sid(&post_status(&h, &bob, "status=two").await);
    post(
        &h,
        &format!("/api/v1/statuses/{first}/favourite"),
        &alice.token,
        "",
    )
    .await;
    post(
        &h,
        &format!("/api/v1/statuses/{second}/favourite"),
        &alice.token,
        "",
    )
    .await;
    let list = get(&h, "/api/v1/favourites", Some(&alice.token))
        .await
        .json();
    assert_eq!(list.as_array().unwrap().len(), 2);
    assert_eq!(list[0]["id"], second);
    assert_eq!(list[1]["id"], first);
    let none = get(&h, "/api/v1/favourites", Some(&bob.token)).await.json();
    assert_eq!(none, json!([]));
}

#[tokio::test]
async fn pin_limit_is_five() {
    let h = on().await;
    let bob = member(&h, "bob").await;
    for n in 0..5 {
        let id = sid(&post_status(&h, &bob, &format!("status=p{n}")).await);
        let pinned = post(&h, &format!("/api/v1/statuses/{id}/pin"), &bob.token, "").await;
        assert_eq!(pinned.status, StatusCode::OK, "{}", pinned.body);
        assert_eq!(pinned.json()["pinned"], true);
    }
    let id = sid(&post_status(&h, &bob, "status=sixth").await);
    let sixth = post(&h, &format!("/api/v1/statuses/{id}/pin"), &bob.token, "").await;
    assert_eq!(sixth.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(sixth.body.contains("maximum number of posts"));
}

#[tokio::test]
async fn pin_of_someone_elses_status_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    let reply = post(&h, &format!("/api/v1/statuses/{id}/pin"), &alice.token, "").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("Someone else's post cannot be pinned"));
}

#[tokio::test]
async fn pinned_is_true_only_for_the_owner() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    post(&h, &format!("/api/v1/statuses/{id}/pin"), &bob.token, "").await;
    let uri = format!("/api/v1/statuses/{id}");
    assert_eq!(get(&h, &uri, Some(&bob.token)).await.json()["pinned"], true);
    assert_eq!(
        get(&h, &uri, Some(&alice.token)).await.json()["pinned"],
        false
    );
    let unpinned = post(&h, &format!("/api/v1/statuses/{id}/unpin"), &bob.token, "").await;
    assert_eq!(unpinned.json()["pinned"], false);
}

#[tokio::test]
async fn the_routes_are_off_with_the_switch_off() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    for action in [
        "favourite",
        "unfavourite",
        "reblog",
        "unreblog",
        "pin",
        "unpin",
    ] {
        let reply = post(
            &h,
            &format!("/api/v1/statuses/{id}/{action}"),
            &alice.token,
            "",
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{action}");
    }
    for list in ["favourited_by", "reblogged_by"] {
        let reply = get(&h, &format!("/api/v1/statuses/{id}/{list}"), None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{list}");
    }
    let favourites = get(&h, "/api/v1/favourites", Some(&alice.token)).await;
    assert_eq!(favourites.status, StatusCode::OK);
    assert_eq!(favourites.json(), json!([]));
}

// --- Task 4.2: mentions address and reach; the tag timeline -----------------

fn inbox_creates(h: &Harness, member: &Member, note: &str) -> bool {
    members_of(h, member, &member.inbox()).iter().any(|a| {
        record(h, member, a).is_some_and(|r| r["object"]["id"] == note || r["object"] == note)
    })
}

#[tokio::test]
async fn a_mention_reaches_a_non_follower_and_links() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &alice, "status=hi%20%40bob").await;
    assert!(
        status["content"]
            .as_str()
            .unwrap()
            .contains("u-url mention"),
        "{}",
        status["content"]
    );
    assert!(inbox_creates(&h, &bob, &iri_of(&status)));
    let home = get(&h, "/api/v1/timelines/home", Some(&bob.token))
        .await
        .json();
    assert!(
        home.as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == status["id"])
    );
}

#[tokio::test]
async fn a_mentioned_member_reads_a_private_post_naming_them() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let id = sid(&post_status(&h, &alice, "status=%40bob%20secret&visibility=private").await);
    let uri = format!("/api/v1/statuses/{id}");
    assert_eq!(get(&h, &uri, Some(&bob.token)).await.status, StatusCode::OK);
    assert_eq!(
        get(&h, &uri, Some(&carol.token)).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_direct_message_reaches_only_the_mentioned() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    let status = post_status(&h, &alice, "status=%40bob%20psst&visibility=direct").await;
    assert_eq!(status["visibility"], "direct");
    assert!(inbox_creates(&h, &bob, &iri_of(&status)));
    assert!(!inbox_creates(&h, &carol, &iri_of(&status)));
}

#[tokio::test]
async fn direct_without_a_local_mention_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = post(
        &h,
        "/api/v1/statuses",
        &alice.token,
        "status=%40nobody%40elsewhere.example%20hi&visibility=direct",
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        reply
            .body
            .contains("Direct messages need at least one recipient")
    );
}

#[tokio::test]
async fn mentions_and_tags_render_in_the_status() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &alice, "status=hi%20%40bob%20%23Rust").await;
    let id = sid(&status);
    let seen = get(&h, &format!("/api/v1/statuses/{id}"), None)
        .await
        .json();
    assert_eq!(seen["mentions"][0]["acct"], "bob");
    assert_eq!(seen["mentions"][0]["id"], bob.account_id());
    assert_eq!(seen["tags"][0]["name"], "rust");
}

#[tokio::test]
async fn the_tag_timeline_lists_public_tagged_posts_only() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let public = sid(&post_status(&h, &alice, "status=one%20%23Rust").await);
    post_status(&h, &alice, "status=two%20%23rust&visibility=unlisted").await;
    post_status(&h, &alice, "status=three%20%23rust&visibility=private").await;
    post_status(&h, &alice, "status=four%20%23other").await;
    let list = get(&h, "/api/v1/timelines/tag/RUST", None).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert_eq!(list.ids(), vec![public]);
    let h = h.switched(false);
    assert_eq!(
        get(&h, "/api/v1/timelines/tag/rust", None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn with_the_switch_off_compose_is_as_before() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &alice, "status=%40bob%20%23rust&visibility=direct").await;
    assert_eq!(status["content"], "<p>@bob #rust</p>");
    assert_eq!(status["tags"], json!([]));
    assert_eq!(status["mentions"], json!([]));
    assert!(!inbox_creates(&h, &bob, &iri_of(&status)));
}

// --- Task 4.3: threads -------------------------------------------------------

async fn reply_to(h: &Harness, member: &Member, parent: &str, form: &str) -> Value {
    post_status(h, member, &format!("{form}&in_reply_to_id={parent}")).await
}

fn ids_of(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn context_lists_ancestors_oldest_first() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let a = sid(&post_status(&h, &alice, "status=a").await);
    let b = sid(&reply_to(&h, &bob, &a, "status=b").await);
    let c = sid(&reply_to(&h, &alice, &b, "status=c").await);
    let context = get(&h, &format!("/api/v1/statuses/{c}/context"), None).await;
    assert_eq!(context.status, StatusCode::OK, "{}", context.body);
    assert_eq!(ids_of(&context.json()["ancestors"]), vec![a, b]);
    assert_eq!(context.json()["descendants"], json!([]));
}

#[tokio::test]
async fn context_lists_descendants_depth_first() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let a = sid(&post_status(&h, &alice, "status=a").await);
    let b = sid(&reply_to(&h, &bob, &a, "status=b").await);
    let d = sid(&reply_to(&h, &alice, &a, "status=d").await);
    let c = sid(&reply_to(&h, &alice, &b, "status=c").await);
    let context = get(&h, &format!("/api/v1/statuses/{a}/context"), None)
        .await
        .json();
    assert_eq!(ids_of(&context["descendants"]), vec![b, c, d]);
}

#[tokio::test]
async fn a_followers_only_reply_shows_to_a_follower_and_not_to_a_stranger() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let dave = member(&h, "dave").await;
    follow(&h, &carol, &bob).await;
    let root = sid(&post_status(&h, &alice, "status=root").await);
    let reply = sid(&reply_to(&h, &bob, &root, "status=quiet&visibility=private").await);
    let uri = format!("/api/v1/statuses/{root}/context");
    let seen = get(&h, &uri, Some(&carol.token)).await.json();
    assert_eq!(ids_of(&seen["descendants"]), vec![reply]);
    let unseen = get(&h, &uri, Some(&dave.token)).await.json();
    assert_eq!(unseen["descendants"], json!([]));
    let anonymous = get(&h, &uri, None).await.json();
    assert_eq!(anonymous["descendants"], json!([]));
}

#[tokio::test]
async fn replies_count_counts_local_replies() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let root = sid(&post_status(&h, &alice, "status=root").await);
    reply_to(&h, &bob, &root, "status=loud").await;
    reply_to(&h, &bob, &root, "status=quiet&visibility=private").await;
    let seen = get(&h, &format!("/api/v1/statuses/{root}"), None)
        .await
        .json();
    assert_eq!(seen["replies_count"], 1);
}

#[tokio::test]
async fn the_backfill_indexes_an_old_reply_once() {
    let off = off().await;
    let alice = member(&off, "alice").await;
    let bob = member(&off, "bob").await;
    let root = post_status(&off, &alice, "status=root").await;
    reply_to(&off, &bob, &sid(&root), "status=old").await;
    let instance = off.stores.instance();
    assert_eq!(
        brolly_store::index::reply_count(instance, &iri_of(&root)),
        0
    );

    let on = off.switched(true);
    let first = brolly_server::social::backfill_replies(&on.state)
        .await
        .unwrap();
    assert_eq!(first, 1);
    let second = brolly_server::social::backfill_replies(&on.state)
        .await
        .unwrap();
    assert_eq!(second, 0);
    assert_eq!(
        brolly_store::index::reply_count(on.stores.instance(), &iri_of(&root)),
        1
    );
}

#[tokio::test]
async fn context_of_an_unreadable_status_is_404() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &alice, "status=mine&visibility=private").await);
    let reply = get(
        &h,
        &format!("/api/v1/statuses/{id}/context"),
        Some(&bob.token),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let off = h.switched(false);
    let reply = get(
        &off,
        &format!("/api/v1/statuses/{id}/context"),
        Some(&alice.token),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
}

// --- Task 4.4: account statuses and complete accounts ------------------------

fn statuses_uri(member: &Member, query: &str) -> String {
    format!("/api/v1/accounts/{}/statuses{query}", member.account_id())
}

async fn update_credentials(h: &Harness, member: &Member, form: &str) -> Reply {
    call(
        h,
        "PATCH",
        "/api/v1/accounts/update_credentials",
        Some(&member.token),
        Some(form),
    )
    .await
}

#[tokio::test]
async fn account_statuses_shows_public_posts_anonymously() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let public = sid(&post_status(&h, &alice, "status=open").await);
    let unlisted = sid(&post_status(&h, &alice, "status=quiet&visibility=unlisted").await);
    post_status(&h, &alice, "status=closed&visibility=private").await;
    let list = get(&h, &statuses_uri(&alice, ""), None).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert_eq!(list.ids(), vec![unlisted, public]);
}

#[tokio::test]
async fn account_statuses_shows_followers_only_posts_to_a_granted_follower() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &bob, &alice).await;
    let private = sid(&post_status(&h, &alice, "status=closed&visibility=private").await);
    let list = get(&h, &statuses_uri(&alice, ""), Some(&bob.token)).await;
    assert_eq!(list.ids(), vec![private]);
}

#[tokio::test]
async fn exclude_replies_keeps_self_replies() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let other = sid(&post_status(&h, &bob, "status=bob").await);
    let root = sid(&post_status(&h, &alice, "status=root").await);
    let own = sid(&reply_to(&h, &alice, &root, "status=more").await);
    reply_to(&h, &alice, &other, "status=hi%20bob").await;
    let list = get(&h, &statuses_uri(&alice, "?exclude_replies=true"), None).await;
    assert_eq!(list.ids(), vec![own, root]);
}

#[tokio::test]
async fn exclude_reblogs_drops_boosts() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let theirs = sid(&post_status(&h, &bob, "status=bob").await);
    let mine = sid(&post_status(&h, &alice, "status=mine").await);
    post(
        &h,
        &format!("/api/v1/statuses/{theirs}/reblog"),
        &alice.token,
        "",
    )
    .await;
    let all = get(&h, &statuses_uri(&alice, ""), None).await.json();
    assert_eq!(all.as_array().unwrap().len(), 2);
    assert_eq!(all[0]["reblog"]["id"], theirs);
    let list = get(&h, &statuses_uri(&alice, "?exclude_reblogs=true"), None).await;
    assert_eq!(list.ids(), vec![mine]);
}

#[tokio::test]
async fn only_media_keeps_attachments() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    post_status(&h, &alice, "status=words").await;
    publish(
        &h,
        &alice,
        &json!({
            "type": "Create",
            "to": [public()],
            "object": {
                "type": "Note",
                "content": "a picture",
                "to": [public()],
                "attachment": [{"type": "Document", "mediaType": "image/png", "url": "https://example.com/a.png"}],
            },
        }),
    )
    .await;
    let list = get(&h, &statuses_uri(&alice, "?only_media=true"), None)
        .await
        .json();
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list[0]["media_attachments"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn pinned_returns_pins_in_pin_order() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let first = sid(&post_status(&h, &alice, "status=one").await);
    let second = sid(&post_status(&h, &alice, "status=two").await);
    post_status(&h, &alice, "status=three").await;
    post(
        &h,
        &format!("/api/v1/statuses/{second}/pin"),
        &alice.token,
        "",
    )
    .await;
    post(
        &h,
        &format!("/api/v1/statuses/{first}/pin"),
        &alice.token,
        "",
    )
    .await;
    let list = get(&h, &statuses_uri(&alice, "?pinned=true"), None).await;
    assert_eq!(list.ids(), vec![first, second]);
}

#[tokio::test]
async fn tagged_filters_by_hashtag() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let tagged = sid(&post_status(&h, &alice, "status=%23Rust%20rocks").await);
    post_status(&h, &alice, "status=plain").await;
    let list = get(&h, &statuses_uri(&alice, "?tagged=rust"), None).await;
    assert_eq!(list.ids(), vec![tagged]);
}

#[tokio::test]
async fn account_counts_are_real() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    follow(&h, &alice, &bob).await;
    post_status(&h, &alice, "status=one").await;
    post_status(&h, &alice, "status=two&visibility=private").await;
    post_status(&h, &alice, "status=%40bob%20psst&visibility=direct").await;
    let account = get(
        &h,
        &format!("/api/v1/accounts/{}", alice.account_id()),
        None,
    )
    .await
    .json();
    assert_eq!(account["followers_count"], 1);
    assert_eq!(account["following_count"], 1);
    assert_eq!(account["statuses_count"], 2, "direct posts are not counted");
    assert_eq!(account["last_status_at"].as_str().unwrap().len(), 10);
}

#[tokio::test]
async fn discoverable_is_null_when_never_chosen() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let account = get(
        &h,
        &format!("/api/v1/accounts/{}", alice.account_id()),
        None,
    )
    .await
    .json();
    assert!(account["discoverable"].is_null(), "{account}");
    assert_eq!(account["indexable"], false);
}

#[tokio::test]
async fn a_member_who_only_edited_their_name_is_not_listed() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let updated = update_credentials(&h, &alice, "display_name=Alice").await;
    assert_eq!(updated.status, StatusCode::OK, "{}", updated.body);
    assert!(updated.json()["discoverable"].is_null());
}

#[tokio::test]
async fn explicit_discoverable_true_lists_and_false_unlists() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let listed = update_credentials(&h, &alice, "discoverable=true")
        .await
        .json();
    assert_eq!(listed["discoverable"], true);
    let unlisted = update_credentials(&h, &alice, "discoverable=false")
        .await
        .json();
    assert!(unlisted["discoverable"].is_null());
}

#[tokio::test]
async fn created_at_is_the_account_creation() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let account = get(
        &h,
        &format!("/api/v1/accounts/{}", alice.account_id()),
        None,
    )
    .await
    .json();
    let created = account["created_at"].as_str().unwrap();
    assert!(
        time::OffsetDateTime::parse(created, &time::format_description::well_known::Rfc3339)
            .is_ok(),
        "{created}"
    );
}

#[tokio::test]
async fn with_the_switch_off_accounts_are_unchanged() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    post_status(&h, &alice, "status=one").await;
    let account = get(
        &h,
        &format!("/api/v1/accounts/{}", alice.account_id()),
        None,
    )
    .await
    .json();
    assert_eq!(account["followers_count"], 0);
    assert_eq!(account["statuses_count"], 0);
    assert_eq!(account["discoverable"], true);
    assert_eq!(account["created_at"], "");
    assert!(account.get("indexable").is_none());
    let statuses = get(&h, &statuses_uri(&alice, ""), None).await;
    assert_eq!(statuses.status, StatusCode::NOT_FOUND);
}

// --- Task 5.1: notifications -------------------------------------------------

async fn notifications(h: &Harness, member: &Member, query: &str) -> Value {
    let reply = get(
        h,
        &format!("/api/v1/notifications{query}"),
        Some(&member.token),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.json()
}

fn kinds(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|n| n["type"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_mention_notifies() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &alice, "status=hi%20%40bob").await;
    let list = notifications(&h, &bob, "").await;
    assert_eq!(kinds(&list), vec!["mention"]);
    assert_eq!(list[0]["status"]["id"], status["id"]);
    assert_eq!(list[0]["account"]["id"], alice.account_id());
}

#[tokio::test]
async fn a_favourite_notifies_the_author_only() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &alice).await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &alice.token,
        "",
    )
    .await;
    let list = notifications(&h, &bob, "").await;
    assert_eq!(kinds(&list), vec!["favourite"]);
    assert_eq!(list[0]["status"]["id"], id);
    assert_eq!(notifications(&h, &carol, "").await, json!([]));
}

#[tokio::test]
async fn a_reblog_notifies_with_the_original() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    post(
        &h,
        &format!("/api/v1/statuses/{id}/reblog"),
        &alice.token,
        "",
    )
    .await;
    let list = notifications(&h, &bob, "").await;
    assert_eq!(kinds(&list), vec!["reblog"]);
    assert_eq!(list[0]["status"]["id"], id);
}

#[tokio::test]
async fn own_actions_do_not_notify() {
    let h = on().await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=me%20%40bob").await);
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &bob.token,
        "",
    )
    .await;
    post(&h, &format!("/api/v1/statuses/{id}/reblog"), &bob.token, "").await;
    assert_eq!(notifications(&h, &bob, "").await, json!([]));
}

#[tokio::test]
async fn ids_sort_by_time_across_kinds() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    follow(&h, &carol, &bob).await;
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &alice.token,
        "",
    )
    .await;
    let list = notifications(&h, &bob, "").await;
    assert_eq!(kinds(&list), vec!["favourite", "follow"]);
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["id"].as_str().unwrap())
        .collect();
    assert!(ids[0] > ids[1]);
    // Paging by the newer id finds the older.
    let older = notifications(&h, &bob, &format!("?max_id={}", ids[0].replace('|', "%7C"))).await;
    assert_eq!(kinds(&older), vec!["follow"]);
}

#[tokio::test]
async fn follow_ids_keep_their_shape() {
    let h = on().await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &carol, &bob).await;
    let list = notifications(&h, &bob, "").await;
    let id = list[0]["id"].as_str().unwrap();
    assert_eq!(id.split('|').count(), 3, "{id}");
    assert!(id.ends_with(&format!("|follow|{}", carol.account_id())));
}

#[tokio::test]
async fn types_filter_the_new_kinds() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=hi").await);
    post_status(&h, &alice, "status=%40bob%20hey").await;
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &alice.token,
        "",
    )
    .await;
    let only = notifications(&h, &bob, "?types[]=favourite").await;
    assert_eq!(kinds(&only), vec!["favourite"]);
    let without = notifications(&h, &bob, "?exclude_types[]=favourite").await;
    assert_eq!(kinds(&without), vec!["mention"]);
}

#[tokio::test]
async fn with_the_switch_off_only_follow_kinds_appear() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let status = post_status(&h, &bob, "status=hi").await;
    follow(&h, &carol, &bob).await;
    publish(
        &h,
        &alice,
        &json!({"type": "Like", "object": iri_of(&status)}),
    )
    .await;
    assert_eq!(kinds(&notifications(&h, &bob, "").await), vec!["follow"]);
}
