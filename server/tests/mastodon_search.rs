//! Mastodon Tier 1's directory and search (spec 2026-12-17, T10).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::*;

async fn update_credentials(h: &Harness, member: &Member, form: &str) -> Reply {
    let reply = call(
        h,
        "PATCH",
        "/api/v1/accounts/update_credentials",
        Some(&member.token),
        Some(form),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply
}

fn account_ids(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect()
}

/// Write the legacy `toot:discoverable true` straight into the profile, as
/// every profile save has: it is not consent.
fn legacy_discoverable(h: &Harness, member: &Member) {
    let pod = h.stores.pod(member.id).unwrap();
    let webid = brolly_identity::webid::webid(&member.username, BASE);
    let document = brolly_identity::webid::profile_document(&member.username, BASE);
    pod.write(|w| {
        let mut profile = brolly_solid::profile::read(&*w, &webid, &document);
        profile.discoverable = true;
        brolly_solid::profile::write(w, &webid, &document, &profile)
    })
    .unwrap();
}

async fn search(h: &Harness, member: &Member, query: &str) -> Value {
    let reply = get(h, &format!("/api/v2/search?{query}"), Some(&member.token)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.json()
}

// --- Task 7.1: the directory --------------------------------------------------

#[tokio::test]
async fn the_directory_lists_explicit_opt_in_only() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    update_credentials(&h, &alice, "discoverable=true").await;
    update_credentials(&h, &bob, "display_name=Bob").await;
    let list = get(&h, "/api/v1/directory", None).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert_eq!(account_ids(&list.json()), vec![alice.account_id()]);
}

#[tokio::test]
async fn a_legacy_discoverable_true_is_not_listed() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    legacy_discoverable(&h, &alice);
    let list = get(&h, "/api/v1/directory", None).await.json();
    assert_eq!(list, json!([]));
}

#[tokio::test]
async fn order_new_is_by_creation() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    update_credentials(&h, &alice, "discoverable=true").await;
    update_credentials(&h, &bob, "discoverable=true").await;
    sqlx::query("UPDATE users SET created_at = now() - interval '1 day' WHERE id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    h.state.directory.invalidate().await;
    let list = get(&h, "/api/v1/directory?order=new", None).await.json();
    assert_eq!(
        account_ids(&list),
        vec![bob.account_id(), alice.account_id()]
    );
}

#[tokio::test]
async fn order_active_is_by_last_post() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    update_credentials(&h, &alice, "discoverable=true").await;
    update_credentials(&h, &bob, "discoverable=true").await;
    post_status(&h, &bob, "status=first").await;
    post_status(&h, &alice, "status=second").await;
    h.state.directory.invalidate().await;
    let list = get(&h, "/api/v1/directory?order=active", None).await.json();
    assert_eq!(
        account_ids(&list),
        vec![alice.account_id(), bob.account_id()]
    );
}

#[tokio::test]
async fn opting_in_shows_at_once() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    assert_eq!(get(&h, "/api/v1/directory", None).await.json(), json!([]));
    update_credentials(&h, &alice, "discoverable=true").await;
    let list = get(&h, "/api/v1/directory", None).await.json();
    assert_eq!(account_ids(&list), vec![alice.account_id()]);
    update_credentials(&h, &alice, "discoverable=false").await;
    assert_eq!(get(&h, "/api/v1/directory", None).await.json(), json!([]));
}

#[tokio::test]
async fn directory_off_is_404() {
    let h = off().await;
    assert_eq!(
        get(&h, "/api/v1/directory", None).await.status,
        StatusCode::NOT_FOUND
    );
}

// --- Task 7.2: search ----------------------------------------------------------

#[tokio::test]
async fn a_username_prefix_finds_the_member() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    member(&h, "albert").await;
    member(&h, "bob").await;
    let found = search(&h, &viewer, "q=al&type=accounts").await;
    let ids = account_ids(&found["accounts"]);
    assert_eq!(ids.len(), 2);
    let exact = search(&h, &viewer, "q=alice&type=accounts").await;
    assert_eq!(account_ids(&exact["accounts"])[0], alice.account_id());
}

#[tokio::test]
async fn a_display_name_finds_only_discoverable_members() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    update_credentials(&h, &alice, "display_name=Zebra%20One&discoverable=true").await;
    update_credentials(&h, &bob, "display_name=Zebra%20Two").await;
    let found = search(&h, &viewer, "q=zebra&type=accounts").await;
    assert_eq!(account_ids(&found["accounts"]), vec![alice.account_id()]);
}

#[tokio::test]
async fn a_local_status_url_resolves_when_readable() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    let status = post_status(&h, &alice, "status=findme").await;
    let found = search(&h, &viewer, &format!("q={}", iri_of(&status))).await;
    assert_eq!(found["statuses"][0]["id"], status["id"]);
}

#[tokio::test]
async fn a_local_status_url_does_not_resolve_when_unreadable() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    let status = post_status(&h, &alice, "status=secret&visibility=private").await;
    let found = search(&h, &viewer, &format!("q={}", iri_of(&status))).await;
    assert_eq!(found["statuses"], json!([]));
}

#[tokio::test]
async fn a_remote_handle_resolves_nothing() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    member(&h, "alice").await;
    let found = search(&h, &viewer, "q=%40alice%40elsewhere.example").await;
    assert_eq!(
        found,
        json!({"accounts": [], "statuses": [], "hashtags": []})
    );
    let local = search(&h, &viewer, &format!("q=%40alice%40{BASE}")).await;
    assert_eq!(local["accounts"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn statuses_come_only_from_the_viewers_pod() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &viewer, &alice).await;
    let delivered = post_status(&h, &alice, "status=Pineapple%20delivered").await;
    let own = post_status(&h, &viewer, "status=my%20pineapple").await;
    post_status(&h, &bob, "status=pineapple%20elsewhere").await;
    let found = search(&h, &viewer, "q=PINEAPPLE&type=statuses").await;
    let ids: Vec<&str> = found["statuses"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 2, "{found}");
    assert!(ids.contains(&delivered["id"].as_str().unwrap()));
    assert!(ids.contains(&own["id"].as_str().unwrap()));
    let by_alice = search(
        &h,
        &viewer,
        &format!(
            "q=pineapple&type=statuses&account_id={}",
            alice.account_id()
        ),
    )
    .await;
    assert_eq!(by_alice["statuses"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn hashtags_by_prefix() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    post_status(&h, &alice, "status=%23Rustacean%20%23rust%20%23ruby").await;
    let found = search(&h, &viewer, "q=%23rus&type=hashtags").await;
    let names: Vec<&str> = found["hashtags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["rust", "rustacean"]);
}

#[tokio::test]
async fn following_true_keeps_followed_accounts() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    member(&h, "albert").await;
    follow(&h, &viewer, &alice).await;
    let found = search(&h, &viewer, "q=al&type=accounts&following=true").await;
    assert_eq!(account_ids(&found["accounts"]), vec![alice.account_id()]);
}

#[tokio::test]
async fn blocked_accounts_are_not_found() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    post(
        &h,
        &format!("/api/v1/accounts/{}/block", viewer.account_id()),
        &alice.token,
        "",
    )
    .await;
    let found = search(&h, &viewer, "q=alice&type=accounts").await;
    assert_eq!(found["accounts"], json!([]));
}

#[tokio::test]
async fn accounts_search_endpoint() {
    let h = on().await;
    let viewer = member(&h, "viewer").await;
    let alice = member(&h, "alice").await;
    let found = get(&h, "/api/v1/accounts/search?q=ali", Some(&viewer.token)).await;
    assert_eq!(found.status, StatusCode::OK, "{}", found.body);
    assert_eq!(account_ids(&found.json()), vec![alice.account_id()]);
}

#[tokio::test]
async fn search_off_is_404() {
    let h = off().await;
    let viewer = member(&h, "viewer").await;
    for uri in ["/api/v2/search?q=a", "/api/v1/accounts/search?q=a"] {
        assert_eq!(
            get(&h, uri, Some(&viewer.token)).await.status,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
}
