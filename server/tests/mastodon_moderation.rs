//! Mastodon Tier 1's moderation (spec 2026-12-17, T11, T12): blocks, mutes
//! and domain blocks in the member's pod, their enforcement everywhere a
//! member reads, and reports to the instance.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::*;

fn sid(status: &Value) -> String {
    status["id"].as_str().unwrap().to_string()
}

async fn act(h: &Harness, actor: &Member, other: &Member, action: &str, form: &str) -> Reply {
    post(
        h,
        &format!("/api/v1/accounts/{}/{action}", other.account_id()),
        &actor.token,
        form,
    )
    .await
}

async fn relationship(h: &Harness, viewer: &Member, other: &Member) -> Value {
    let reply = get(
        h,
        &format!("/api/v1/accounts/relationships?id[]={}", other.account_id()),
        Some(&viewer.token),
    )
    .await;
    reply.json()[0].clone()
}

fn follows_edge(h: &Harness, owner: &Member, other: &Member) -> bool {
    use brolly_activitypub::follows::{self, Role};
    let pod = h.stores.pod(owner.id).unwrap();
    let read = pod.read_store();
    [
        Role::Following,
        Role::Follower,
        Role::Pending,
        Role::Requested,
    ]
    .into_iter()
    .any(|role| follows::edge(&read, &owner.actor(), role, &other.actor()).is_some())
}

fn inbox_actors(h: &Harness, member: &Member) -> Vec<String> {
    let pod = h.stores.pod(member.id).unwrap();
    let read = pod.read_store();
    brolly_store::collection::members(&read, &member.inbox())
        .iter()
        .filter_map(|a| brolly_store::collection::read_record(&read, a))
        .filter_map(|r| r["actor"].as_str().map(str::to_string))
        .collect()
}

fn home_ids(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect()
}

// --- Task 6.1: stored and listed ---------------------------------------------

#[tokio::test]
async fn block_removes_follows_both_ways() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &bob, &alice).await;
    let blocked = act(&h, &alice, &bob, "block", "").await;
    assert_eq!(blocked.status, StatusCode::OK, "{}", blocked.body);
    assert_eq!(blocked.json()["blocking"], true);
    assert_eq!(blocked.json()["following"], false);
    assert!(!follows_edge(&h, &alice, &bob));
    assert!(!follows_edge(&h, &bob, &alice));
}

#[tokio::test]
async fn block_purges_both_inboxes() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &bob, &alice).await;
    post_status(&h, &bob, "status=from%20bob").await;
    post_status(&h, &alice, "status=from%20alice").await;
    assert!(inbox_actors(&h, &alice).contains(&bob.actor()));
    assert!(inbox_actors(&h, &bob).contains(&alice.actor()));
    act(&h, &alice, &bob, "block", "").await;
    assert!(!inbox_actors(&h, &alice).contains(&bob.actor()));
    assert!(!inbox_actors(&h, &bob).contains(&alice.actor()));
}

#[tokio::test]
async fn block_purge_leaves_no_embedded_note_graph() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let note = iri_of(&post_status(&h, &bob, "status=from%20bob").await);
    assert!(
        record(&h, &alice, &note).is_some(),
        "the copy was delivered"
    );
    act(&h, &alice, &bob, "block", "").await;
    assert!(record(&h, &alice, &note).is_none(), "the copy remains");
    assert!(record(&h, &bob, &note).is_some(), "bob's own note stays");
}

#[tokio::test]
async fn unblock_restores_nothing() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    act(&h, &alice, &bob, "block", "").await;
    let unblocked = act(&h, &alice, &bob, "unblock", "").await;
    assert_eq!(unblocked.json()["blocking"], false);
    assert_eq!(unblocked.json()["following"], false);
}

#[tokio::test]
async fn mute_with_duration_expires() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    // An expired mute, written through the helper.
    let pod = h.stores.pod(alice.id).unwrap();
    let root = format!("https://alice.{BASE}/~/");
    let moderation = brolly_mastodon::settings::Moderation {
        mutes: vec![brolly_mastodon::settings::Mute {
            key: "m1".into(),
            agent: bob.actor(),
            created: "2020-01-01T00:00:00.000000000Z".into(),
            expires: Some("2020-01-02T00:00:00.000000000Z".into()),
            hide_notifications: true,
        }],
        ..Default::default()
    };
    pod.write(|w| brolly_server::social::write_moderation(w, &root, &moderation))
        .unwrap();
    assert_eq!(relationship(&h, &alice, &bob).await["muting"], false);
    // A live one with a duration.
    let muted = act(&h, &alice, &bob, "mute", "duration=3600").await;
    assert_eq!(muted.json()["muting"], true);
    let list = get(&h, "/api/v1/mutes", Some(&alice.token)).await.json();
    assert!(list[0]["mute_expires_at"].is_string(), "{list}");
}

#[tokio::test]
async fn mute_notifications_false_is_recorded() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let muted = act(&h, &alice, &bob, "mute", "notifications=false").await;
    assert_eq!(muted.json()["muting"], true);
    assert_eq!(muted.json()["muting_notifications"], false);
    let muted = act(&h, &alice, &bob, "mute", "").await;
    assert_eq!(muted.json()["muting_notifications"], true);
    let unmuted = act(&h, &alice, &bob, "unmute", "").await;
    assert_eq!(unmuted.json()["muting"], false);
}

#[tokio::test]
async fn relationships_report_all_five_fields() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    act(&h, &bob, &alice, "block", "").await;
    let seen = relationship(&h, &alice, &bob).await;
    assert_eq!(seen["blocked_by"], true);
    assert_eq!(seen["blocking"], false);
    assert_eq!(seen["muting"], false);
    assert_eq!(seen["muting_notifications"], false);
    assert_eq!(seen["domain_blocking"], false);
    let theirs = relationship(&h, &bob, &alice).await;
    assert_eq!(theirs["blocking"], true);
    assert_eq!(theirs["blocked_by"], false);
}

#[tokio::test]
async fn blocks_and_mutes_list_with_link_headers() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let mut others = Vec::new();
    for name in ["bob", "carol", "dave"] {
        let other = member(&h, name).await;
        act(&h, &alice, &other, "block", "").await;
        act(&h, &alice, &other, "mute", "").await;
        others.push(other);
    }
    for list in ["blocks", "mutes"] {
        let page = get(&h, &format!("/api/v1/{list}?limit=2"), Some(&alice.token)).await;
        assert_eq!(page.status, StatusCode::OK, "{}", page.body);
        assert_eq!(page.json().as_array().unwrap().len(), 2);
        assert_eq!(page.json()[0]["id"], others[2].account_id(), "newest first");
        assert!(page.link().is_some(), "{list}");
    }
}

#[tokio::test]
async fn domain_blocks_store_list_and_remove() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let added = post(
        &h,
        "/api/v1/domain_blocks",
        &alice.token,
        "domain=spam.example",
    )
    .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    let list = get(&h, "/api/v1/domain_blocks", Some(&alice.token))
        .await
        .json();
    assert_eq!(list, json!(["spam.example"]));
    let removed = call(
        &h,
        "DELETE",
        "/api/v1/domain_blocks",
        Some(&alice.token),
        Some("domain=spam.example"),
    )
    .await;
    assert_eq!(removed.status, StatusCode::OK);
    let list = get(&h, "/api/v1/domain_blocks", Some(&alice.token))
        .await
        .json();
    assert_eq!(list, json!([]));
}

#[tokio::test]
async fn domain_block_of_the_own_domain_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = post(
        &h,
        "/api/v1/domain_blocks",
        &alice.token,
        &format!("domain={BASE}"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn moderation_off_routes_are_404_and_relationship_fields_false() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    for action in ["block", "unblock", "mute", "unmute"] {
        assert_eq!(
            act(&h, &alice, &bob, action, "").await.status,
            StatusCode::NOT_FOUND
        );
    }
    for uri in ["/api/v1/blocks", "/api/v1/mutes", "/api/v1/domain_blocks"] {
        assert_eq!(
            get(&h, uri, Some(&alice.token)).await.status,
            StatusCode::NOT_FOUND
        );
    }
    let reports = post(&h, "/api/v1/reports", &alice.token, "").await;
    assert_eq!(reports.status, StatusCode::NOT_FOUND);
    // A block written while on reads as nothing off.
    let on = h.switched(true);
    act(&on, &alice, &bob, "block", "").await;
    let seen = relationship(&h, &alice, &bob).await;
    assert_eq!(seen["blocking"], false);
    assert_eq!(seen["blocked_by"], false);
}

// --- Task 6.2: enforcement ---------------------------------------------------

#[tokio::test]
async fn a_blocked_members_post_is_not_delivered() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    act(&h, &alice, &bob, "block", "").await;
    let note = iri_of(&post_status(&h, &bob, "status=hey%20%40alice").await);
    assert!(record(&h, &alice, &note).is_none());
    assert!(!inbox_actors(&h, &alice).contains(&bob.actor()));
}

#[tokio::test]
async fn a_blockers_post_is_not_delivered_to_the_blocked() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    act(&h, &alice, &bob, "block", "").await;
    post_status(&h, &alice, "status=hey%20%40bob").await;
    assert!(!inbox_actors(&h, &bob).contains(&alice.actor()));
}

#[tokio::test]
async fn follow_across_a_block_is_403() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    act(&h, &alice, &bob, "block", "").await;
    for (from, to) in [(&bob, &alice), (&alice, &bob)] {
        let reply = act(&h, from, to, "follow", "").await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
        assert!(reply.body.contains("This action is not allowed"));
    }
}

#[tokio::test]
async fn an_arriving_follow_from_a_blocked_member_is_rejected() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    act(&h, &alice, &bob, "block", "").await;
    publish(
        &h,
        &bob,
        &json!({"type": "Follow", "object": alice.actor()}),
    )
    .await;
    assert!(!follows_edge(&h, &alice, &bob), "no edge on alice's side");
    assert!(
        !follows_edge(&h, &bob, &alice),
        "the Reject cleared bob's request"
    );
}

#[tokio::test]
async fn home_hides_muted_and_their_boosts() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &alice, &carol).await;
    let bobs = sid(&post_status(&h, &bob, "status=bob").await);
    let carols = sid(&post_status(&h, &carol, "status=carol").await);
    post(
        &h,
        &format!("/api/v1/statuses/{bobs}/reblog"),
        &carol.token,
        "",
    )
    .await;
    act(&h, &alice, &bob, "mute", "").await;
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token))
        .await
        .json();
    assert_eq!(home_ids(&home), vec![carols], "{home}");
}

#[tokio::test]
async fn public_timeline_hides_blocked_when_signed_in() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let bobs = sid(&post_status(&h, &bob, "status=bob").await);
    act(&h, &alice, &bob, "block", "").await;
    let signed_in = get(&h, "/api/v1/timelines/public", Some(&alice.token))
        .await
        .json();
    assert!(!home_ids(&signed_in).contains(&bobs));
    let anonymous = get(&h, "/api/v1/timelines/public", None).await.json();
    assert!(home_ids(&anonymous).contains(&bobs));
}

#[tokio::test]
async fn account_statuses_of_a_blocker_are_empty() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post_status(&h, &alice, "status=alice").await;
    act(&h, &alice, &bob, "block", "").await;
    let list = get(
        &h,
        &format!("/api/v1/accounts/{}/statuses", alice.account_id()),
        Some(&bob.token),
    )
    .await
    .json();
    assert_eq!(list, json!([]));
}

#[tokio::test]
async fn a_blockers_status_is_404_to_the_blocked() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &alice, "status=alice").await);
    act(&h, &alice, &bob, "block", "").await;
    for uri in [
        format!("/api/v1/statuses/{id}"),
        format!("/api/v1/statuses/{id}/context"),
    ] {
        assert_eq!(
            get(&h, &uri, Some(&bob.token)).await.status,
            StatusCode::NOT_FOUND
        );
    }
    for action in ["favourite", "reblog"] {
        let reply = post(
            &h,
            &format!("/api/v1/statuses/{id}/{action}"),
            &bob.token,
            "",
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{action}");
    }
    assert_eq!(
        get(&h, &format!("/api/v1/statuses/{id}"), None)
            .await
            .status,
        StatusCode::OK,
        "anonymous still reads a public post"
    );
}

#[tokio::test]
async fn notifications_drop_blocked_and_muted_with_the_flag() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let id = sid(&post_status(&h, &alice, "status=alice").await);
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &bob.token,
        "",
    )
    .await;
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &carol.token,
        "",
    )
    .await;
    act(&h, &alice, &bob, "mute", "").await;
    act(&h, &carol, &alice, "block", "").await;
    let list = get(&h, "/api/v1/notifications", Some(&alice.token))
        .await
        .json();
    assert_eq!(list, json!([]), "{list}");
}

#[tokio::test]
async fn a_mute_without_the_flag_keeps_notifications() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &alice, "status=alice").await);
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &bob.token,
        "",
    )
    .await;
    act(&h, &alice, &bob, "mute", "notifications=false").await;
    let list = get(&h, "/api/v1/notifications", Some(&alice.token))
        .await
        .json();
    assert_eq!(list.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn conversations_hide_blocked() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post_status(&h, &bob, "status=%40alice%20psst&visibility=direct").await;
    let before = get(&h, "/api/v1/conversations", Some(&alice.token))
        .await
        .json();
    assert_eq!(before.as_array().unwrap().len(), 1);
    act(&h, &alice, &bob, "block", "").await;
    let after = get(&h, "/api/v1/conversations", Some(&alice.token))
        .await
        .json();
    assert_eq!(after, json!([]));
}

#[tokio::test]
async fn favourited_by_drops_blocked() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let id = sid(&post_status(&h, &alice, "status=alice").await);
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &bob.token,
        "",
    )
    .await;
    post(
        &h,
        &format!("/api/v1/statuses/{id}/favourite"),
        &carol.token,
        "",
    )
    .await;
    act(&h, &carol, &bob, "block", "").await;
    let list = get(
        &h,
        &format!("/api/v1/statuses/{id}/favourited_by"),
        Some(&carol.token),
    )
    .await
    .json();
    let ids: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![carol.account_id().as_str()]);
}

#[tokio::test]
async fn context_shows_muted_but_not_blocked() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let root = sid(&post_status(&h, &alice, "status=root").await);
    let bobs = sid(&post_status(&h, &bob, &format!("status=b&in_reply_to_id={root}")).await);
    post_status(&h, &carol, &format!("status=c&in_reply_to_id={root}")).await;
    act(&h, &alice, &bob, "mute", "").await;
    act(&h, &alice, &carol, "block", "").await;
    let context = get(
        &h,
        &format!("/api/v1/statuses/{root}/context"),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(home_ids(&context["descendants"]), vec![bobs]);
}

// --- Task 6.3: reports -------------------------------------------------------

async fn report(h: &Harness, by: &Member, form: &str) -> Reply {
    post(h, "/api/v1/reports", &by.token, form).await
}

#[tokio::test]
async fn a_report_stores_a_row() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = sid(&post_status(&h, &bob, "status=spam").await);
    let reply = report(
        &h,
        &alice,
        &format!(
            "account_id={}&status_ids[]={id}&comment=nope&category=spam",
            bob.account_id()
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(reply.json()["category"], "spam");
    assert_eq!(reply.json()["target_account"]["id"], bob.account_id());
    let (target, iris, comment): (Option<uuid::Uuid>, Vec<String>, String) =
        sqlx::query_as("SELECT target_id, status_iris, comment FROM reports")
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    assert_eq!(target, Some(bob.id));
    assert_eq!(iris.len(), 1);
    assert_eq!(comment, "nope");
}

#[tokio::test]
async fn report_of_self_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = report(&h, &alice, &format!("account_id={}", alice.account_id())).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("Account is invalid"));
}

#[tokio::test]
async fn report_with_someone_elses_status_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let id = sid(&post_status(&h, &carol, "status=carol").await);
    let reply = report(
        &h,
        &alice,
        &format!("account_id={}&status_ids[]={id}", bob.account_id()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(reply.body.contains("Statuses are invalid"));
}

#[tokio::test]
async fn report_comment_over_1000_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let long = "a".repeat(1001);
    let reply = report(
        &h,
        &alice,
        &format!("account_id={}&comment={long}", bob.account_id()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn the_eleventh_report_in_an_hour_is_429() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let form = format!("account_id={}", bob.account_id());
    for n in 0..10 {
        assert_eq!(
            report(&h, &alice, &form).await.status,
            StatusCode::OK,
            "report {n}"
        );
    }
    let eleventh = report(&h, &alice, &form).await;
    assert_eq!(eleventh.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(eleventh.headers.contains_key("retry-after"));
}

#[tokio::test]
async fn reports_off_is_404_and_writes_nothing() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let reply = report(&h, &alice, &format!("account_id={}", bob.account_id())).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM reports")
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn a_report_survives_the_targets_deletion() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    report(&h, &alice, &format!("account_id={}", bob.account_id())).await;
    brolly_identity::db::delete_user(&h.db.pool, bob.id)
        .await
        .unwrap();
    let (target, actor): (Option<uuid::Uuid>, String) =
        sqlx::query_as("SELECT target_id, target_actor FROM reports")
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    assert_eq!(target, None);
    assert_eq!(actor, bob.actor());
}
