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
