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
