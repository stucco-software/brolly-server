//! Mastodon Tier 2 (spec 2026-12-18): lists (T5) and content filters (T7).
//! Every test names its switches in its own harness.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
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

async fn new_list(h: &Harness, m: &Member, form: &str) -> String {
    let reply = post(h, "/api/v1/lists", &m.token, form).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.json()["id"].as_str().unwrap().to_string()
}

async fn add(h: &Harness, m: &Member, list: &str, other: &Member) -> Reply {
    post(
        h,
        &format!("/api/v1/lists/{list}/accounts"),
        &m.token,
        &format!("account_ids[]={}", other.account_id()),
    )
    .await
}

fn contents(statuses: &Value) -> Vec<String> {
    statuses
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            let s = if s["reblog"].is_object() {
                &s["reblog"]
            } else {
                s
            };
            s["content"].as_str().unwrap_or_default().to_string()
        })
        .collect()
}

fn has(statuses: &Value, text: &str) -> bool {
    contents(statuses).iter().any(|c| c.contains(text))
}

// --- Task 5.1: lists ---------------------------------------------------------------

#[tokio::test]
async fn create_rename_and_delete_a_list() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = post(
        &h,
        "/api/v1/lists",
        &alice.token,
        "title=Friends&replies_policy=followed&exclusive=true",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let list = reply.json();
    assert_eq!(list["title"], "Friends");
    assert_eq!(list["replies_policy"], "followed");
    assert_eq!(list["exclusive"], true);
    let id = list["id"].as_str().unwrap();

    let renamed = call(
        &h,
        "PUT",
        &format!("/api/v1/lists/{id}"),
        Some(&alice.token),
        Some("title=Pals"),
    )
    .await;
    assert_eq!(renamed.status, StatusCode::OK, "{}", renamed.body);
    assert_eq!(renamed.json()["title"], "Pals");
    assert_eq!(renamed.json()["replies_policy"], "followed");

    let all = get(&h, "/api/v1/lists", Some(&alice.token)).await.json();
    assert_eq!(all.as_array().unwrap().len(), 1);
    assert_eq!(all[0]["title"], "Pals");

    let gone = delete(&h, &format!("/api/v1/lists/{id}"), &alice.token).await;
    assert_eq!(gone.status, StatusCode::OK);
    let one = get(&h, &format!("/api/v1/lists/{id}"), Some(&alice.token)).await;
    assert_eq!(one.status, StatusCode::NOT_FOUND);

    // A blank title is refused.
    let blank = post(&h, "/api/v1/lists", &alice.token, "title=").await;
    assert_eq!(blank.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn add_and_remove_members() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let list = new_list(&h, &alice, "title=Friends").await;
    let added = add(&h, &alice, &list, &bob).await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    let accounts = get(
        &h,
        &format!("/api/v1/lists/{list}/accounts"),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(accounts.as_array().unwrap().len(), 1);
    assert_eq!(accounts[0]["id"], bob.account_id());
    let all = get(
        &h,
        &format!("/api/v1/lists/{list}/accounts?limit=0"),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(all.as_array().unwrap().len(), 1);

    let removed = call(
        &h,
        "DELETE",
        &format!("/api/v1/lists/{list}/accounts"),
        Some(&alice.token),
        Some(&format!("account_ids[]={}", bob.account_id())),
    )
    .await;
    assert_eq!(removed.status, StatusCode::OK, "{}", removed.body);
    let accounts = get(
        &h,
        &format!("/api/v1/lists/{list}/accounts"),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(accounts, json!([]));
}

#[tokio::test]
async fn adding_someone_not_followed_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let list = new_list(&h, &alice, "title=Friends").await;
    let reply = add(&h, &alice, &list, &bob).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.json()["error"],
        "Validation failed: You must follow this account first"
    );
}

#[tokio::test]
async fn the_list_timeline_shows_members_posts_and_boosts() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let dave = member(&h, "dave").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &alice, &carol).await;
    let list = new_list(&h, &alice, "title=Friends").await;
    add(&h, &alice, &list, &bob).await;
    post_status(&h, &bob, "status=from+bob").await;
    post_status(&h, &carol, "status=from+carol").await;
    let daves = post_status(&h, &dave, "status=from+dave").await;
    let boosted = post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", id_of(&daves)),
        &bob.token,
        "",
    )
    .await;
    assert_eq!(boosted.status, StatusCode::OK, "{}", boosted.body);

    let timeline = get(
        &h,
        &format!("/api/v1/timelines/list/{list}"),
        Some(&alice.token),
    )
    .await;
    assert_eq!(timeline.status, StatusCode::OK, "{}", timeline.body);
    let timeline = timeline.json();
    assert!(has(&timeline, "from bob"), "{timeline}");
    assert!(has(&timeline, "from dave"), "the boost: {timeline}");
    assert!(!has(&timeline, "from carol"), "{timeline}");

    // Someone else's list is not found.
    let theirs = get(
        &h,
        &format!("/api/v1/timelines/list/{list}"),
        Some(&carol.token),
    )
    .await;
    assert_eq!(theirs.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn replies_policy_followed_list_none() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let dave = member(&h, "dave").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &alice, &carol).await;
    let to_carol = post_status(&h, &carol, "status=carol+speaks").await;
    let to_dave = post_status(&h, &dave, "status=dave+speaks").await;
    post_status(
        &h,
        &bob,
        &format!("status=reply+to+carol&in_reply_to_id={}", id_of(&to_carol)),
    )
    .await;
    post_status(
        &h,
        &bob,
        &format!("status=reply+to+dave&in_reply_to_id={}", id_of(&to_dave)),
    )
    .await;

    let followed = new_list(&h, &alice, "title=a&replies_policy=followed").await;
    let listed = new_list(&h, &alice, "title=b&replies_policy=list").await;
    let none = new_list(&h, &alice, "title=c&replies_policy=none").await;
    for list in [&followed, &listed, &none] {
        assert_eq!(add(&h, &alice, list, &bob).await.status, StatusCode::OK);
    }
    let read = |list: String| {
        let h = &h;
        let token = alice.token.clone();
        async move {
            get(h, &format!("/api/v1/timelines/list/{list}"), Some(&token))
                .await
                .json()
        }
    };
    let f = read(followed).await;
    assert!(has(&f, "reply to carol"), "{f}");
    assert!(!has(&f, "reply to dave"), "{f}");
    let l = read(listed).await;
    assert!(!has(&l, "reply to carol"), "carol is not on the list: {l}");
    assert!(!has(&l, "reply to dave"), "{l}");
    let n = read(none).await;
    assert!(!has(&n, "reply to"), "{n}");
}

#[tokio::test]
async fn an_exclusive_lists_members_leave_home() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &alice, &carol).await;
    let list = new_list(&h, &alice, "title=Quiet&exclusive=true").await;
    add(&h, &alice, &list, &bob).await;
    post_status(&h, &bob, "status=from+bob").await;
    post_status(&h, &carol, "status=from+carol").await;
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token))
        .await
        .json();
    assert!(!has(&home, "from bob"), "{home}");
    assert!(has(&home, "from carol"), "{home}");
    let listed = get(
        &h,
        &format!("/api/v1/timelines/list/{list}"),
        Some(&alice.token),
    )
    .await
    .json();
    assert!(has(&listed, "from bob"), "{listed}");
}

#[tokio::test]
async fn unfollowing_removes_from_every_list() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &bob).await;
    follow(&h, &alice, &carol).await;
    let one = new_list(&h, &alice, "title=one").await;
    let two = new_list(&h, &alice, "title=two").await;
    for list in [&one, &two] {
        add(&h, &alice, list, &bob).await;
        add(&h, &alice, list, &carol).await;
    }
    let unfollowed = post(
        &h,
        &format!("/api/v1/accounts/{}/unfollow", bob.account_id()),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(unfollowed.status, StatusCode::OK, "{}", unfollowed.body);
    // A block severs too.
    let blocked = post(
        &h,
        &format!("/api/v1/accounts/{}/block", carol.account_id()),
        &alice.token,
        "",
    )
    .await;
    assert_eq!(blocked.status, StatusCode::OK, "{}", blocked.body);
    for list in [&one, &two] {
        let accounts = get(
            &h,
            &format!("/api/v1/lists/{list}/accounts"),
            Some(&alice.token),
        )
        .await
        .json();
        assert_eq!(accounts, json!([]), "{list}");
    }
}

#[tokio::test]
async fn accounts_lists_names_the_lists() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let one = new_list(&h, &alice, "title=one").await;
    new_list(&h, &alice, "title=two").await;
    add(&h, &alice, &one, &bob).await;
    let lists = get(
        &h,
        &format!("/api/v1/accounts/{}/lists", bob.account_id()),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(lists.as_array().unwrap().len(), 1);
    assert_eq!(lists[0]["title"], "one");
    // Bob's own view of himself names none of alice's lists.
    let his = get(
        &h,
        &format!("/api/v1/accounts/{}/lists", bob.account_id()),
        Some(&bob.token),
    )
    .await
    .json();
    assert_eq!(his, json!([]));
}

#[tokio::test]
async fn the_51st_list_is_422() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    for n in 0..50 {
        new_list(&h, &alice, &format!("title=list{n}")).await;
    }
    let reply = post(&h, "/api/v1/lists", &alice.token, "title=one+too+many").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn lists_off_are_the_stub_and_404() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    let lists = get(&h, "/api/v1/lists", Some(&alice.token)).await;
    assert_eq!(lists.status, StatusCode::OK);
    assert_eq!(lists.json(), json!([]));
    let anonymous = get(&h, "/api/v1/lists", None).await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    let created = post(&h, "/api/v1/lists", &alice.token, "title=x").await;
    assert_eq!(created.status, StatusCode::NOT_FOUND);
    assert_eq!(created.json()["error"], "Record not found");
    for uri in [
        "/api/v1/lists/x",
        "/api/v1/lists/x/accounts",
        "/api/v1/timelines/list/x",
        &format!("/api/v1/accounts/{}/lists", alice.account_id()),
    ] {
        let reply = get(&h, uri, Some(&alice.token)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

// --- Task 5.2: filters -------------------------------------------------------------

async fn new_filter(h: &Harness, m: &Member, body: &Value) -> Value {
    let reply = post_json(h, "/api/v2/filters", &m.token, body).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.json()
}

#[tokio::test]
async fn v2_create_with_keywords() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = post(
        &h,
        "/api/v2/filters",
        &alice.token,
        "title=Spoilers&context[]=home&context[]=public&filter_action=hide\
         &keywords_attributes[][keyword]=finale&keywords_attributes[][whole_word]=false\
         &keywords_attributes[][keyword]=ending",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let filter = reply.json();
    assert_eq!(filter["title"], "Spoilers");
    assert_eq!(filter["context"], json!(["home", "public"]));
    assert_eq!(filter["filter_action"], "hide");
    let keywords = filter["keywords"].as_array().unwrap();
    assert_eq!(keywords.len(), 2);
    assert_eq!(keywords[0]["keyword"], "finale");
    assert_eq!(keywords[0]["whole_word"], false);
    assert_eq!(keywords[1]["keyword"], "ending");
    assert_eq!(keywords[1]["whole_word"], true);

    let listed = get(&h, "/api/v2/filters", Some(&alice.token)).await.json();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let id = filter["id"].as_str().unwrap();
    let one = get(&h, &format!("/api/v2/filters/{id}"), Some(&alice.token)).await;
    assert_eq!(one.json(), filter);

    // An unknown context is refused.
    let bad = post(
        &h,
        "/api/v2/filters",
        &alice.token,
        "title=x&context[]=elsewhere",
    )
    .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);
    // Someone else's filter is not found.
    let bob = member(&h, "bob").await;
    let theirs = get(&h, &format!("/api/v2/filters/{id}"), Some(&bob.token)).await;
    assert_eq!(theirs.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn keywords_attributes_add_change_destroy() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let filter = new_filter(
        &h,
        &alice,
        &json!({
            "title": "Words",
            "context": ["home"],
            "keywords_attributes": [{"keyword": "one"}, {"keyword": "two"}],
        }),
    )
    .await;
    let id = filter["id"].as_str().unwrap();
    let one = filter["keywords"][0]["id"].as_str().unwrap();
    let two = filter["keywords"][1]["id"].as_str().unwrap();
    let changed = call(
        &h,
        "PUT",
        &format!("/api/v2/filters/{id}"),
        Some(&alice.token),
        Some(&format!(
            "keywords_attributes[0][id]={one}&keywords_attributes[0][keyword]=uno\
             &keywords_attributes[1][id]={two}&keywords_attributes[1][_destroy]=true\
             &keywords_attributes[2][keyword]=three"
        )),
    )
    .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    let words: Vec<String> = changed.json()["keywords"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["keyword"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(words, ["uno", "three"]);

    // The keyword endpoints.
    let added = post(
        &h,
        &format!("/api/v2/filters/{id}/keywords"),
        &alice.token,
        "keyword=four&whole_word=false",
    )
    .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    let four = added.json()["id"].as_str().unwrap().to_string();
    let fetched = get(
        &h,
        &format!("/api/v2/filters/keywords/{four}"),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(fetched["keyword"], "four");
    assert_eq!(fetched["whole_word"], false);
    let gone = delete(
        &h,
        &format!("/api/v2/filters/keywords/{four}"),
        &alice.token,
    )
    .await;
    assert_eq!(gone.status, StatusCode::OK);
    let keywords = get(
        &h,
        &format!("/api/v2/filters/{id}/keywords"),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(keywords.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn filter_statuses_add_and_remove() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let his = post_status(&h, &bob, "status=hello").await;
    let filter = new_filter(&h, &alice, &json!({"title": "Him", "context": ["home"]})).await;
    let id = filter["id"].as_str().unwrap();
    let added = post(
        &h,
        &format!("/api/v2/filters/{id}/statuses"),
        &alice.token,
        &format!("status_id={}", id_of(&his)),
    )
    .await;
    assert_eq!(added.status, StatusCode::OK, "{}", added.body);
    let entry = added.json();
    assert_eq!(entry["status_id"], his["id"]);
    let entry_id = entry["id"].as_str().unwrap();
    let listed = get(
        &h,
        &format!("/api/v2/filters/{id}/statuses"),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(listed, json!([entry]));
    let one = get(
        &h,
        &format!("/api/v2/filters/statuses/{entry_id}"),
        Some(&alice.token),
    )
    .await;
    assert_eq!(one.json(), entry);
    let gone = delete(
        &h,
        &format!("/api/v2/filters/statuses/{entry_id}"),
        &alice.token,
    )
    .await;
    assert_eq!(gone.status, StatusCode::OK);
    let listed = get(
        &h,
        &format!("/api/v2/filters/{id}/statuses"),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(listed, json!([]));

    // A status the viewer can't read is not found.
    let private = post_status(&h, &bob, "status=secret&visibility=private").await;
    let refused = post(
        &h,
        &format!("/api/v2/filters/{id}/statuses"),
        &alice.token,
        &format!("status_id={}", id_of(&private)),
    )
    .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v1_lists_one_filter_per_keyword() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let filter = new_filter(
        &h,
        &alice,
        &json!({
            "title": "Words",
            "context": ["home", "thread"],
            "filter_action": "hide",
            "keywords_attributes": [{"keyword": "one"}, {"keyword": "two", "whole_word": false}],
        }),
    )
    .await;
    let v1 = get(&h, "/api/v1/filters", Some(&alice.token)).await.json();
    let v1 = v1.as_array().unwrap();
    assert_eq!(v1.len(), 2);
    assert_eq!(v1[0]["id"], filter["keywords"][0]["id"]);
    assert_eq!(v1[0]["phrase"], "one");
    assert_eq!(v1[0]["context"], json!(["home", "thread"]));
    assert_eq!(v1[0]["irreversible"], true);
    assert_eq!(v1[1]["phrase"], "two");
    assert_eq!(v1[1]["whole_word"], false);
}

#[tokio::test]
async fn v1_create_makes_a_one_keyword_v2_filter() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let reply = post(
        &h,
        "/api/v1/filters",
        &alice.token,
        "phrase=spoiler&context[]=home&irreversible=true&whole_word=false",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let v1 = reply.json();
    assert_eq!(v1["phrase"], "spoiler");
    assert_eq!(v1["irreversible"], true);
    let v2 = get(&h, "/api/v2/filters", Some(&alice.token)).await.json();
    assert_eq!(v2.as_array().unwrap().len(), 1);
    assert_eq!(v2[0]["filter_action"], "hide");
    assert_eq!(v2[0]["keywords"][0]["id"], v1["id"]);
    assert_eq!(v2[0]["keywords"][0]["keyword"], "spoiler");

    let id = v1["id"].as_str().unwrap();
    let changed = call(
        &h,
        "PUT",
        &format!("/api/v1/filters/{id}"),
        Some(&alice.token),
        Some("phrase=spoilers&irreversible=false"),
    )
    .await;
    assert_eq!(changed.status, StatusCode::OK, "{}", changed.body);
    assert_eq!(changed.json()["phrase"], "spoilers");
    assert_eq!(changed.json()["irreversible"], false);

    let gone = delete(&h, &format!("/api/v1/filters/{id}"), &alice.token).await;
    assert_eq!(gone.status, StatusCode::OK);
    let v2 = get(&h, "/api/v2/filters", Some(&alice.token)).await.json();
    assert_eq!(v2, json!([]), "the filter goes with its last keyword");
}

#[tokio::test]
async fn filters_off_are_the_stub_and_404() {
    let h = off().await;
    let alice = member(&h, "alice").await;
    for uri in ["/api/v1/filters", "/api/v2/filters"] {
        let reply = get(&h, uri, Some(&alice.token)).await;
        assert_eq!(reply.status, StatusCode::OK, "{uri}");
        assert_eq!(reply.json(), json!([]), "{uri}");
        let anonymous = get(&h, uri, None).await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "{uri}");
        let created = post(&h, uri, &alice.token, "title=x&phrase=x&context[]=home").await;
        assert_eq!(created.status, StatusCode::NOT_FOUND, "{uri}");
    }
    for uri in [
        "/api/v2/filters/x",
        "/api/v2/filters/x/keywords",
        "/api/v2/filters/keywords/x",
        "/api/v2/filters/x/statuses",
        "/api/v2/filters/statuses/x",
        "/api/v1/filters/x",
    ] {
        let reply = get(&h, uri, Some(&alice.token)).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

// --- Task 5.3: applying filters ----------------------------------------------------

async fn filter_on(h: &Harness, m: &Member, keyword: &str, context: &[&str], action: &str) {
    new_filter(
        h,
        m,
        &json!({
            "title": keyword,
            "context": context,
            "filter_action": action,
            "keywords_attributes": [{"keyword": keyword}],
        }),
    )
    .await;
}

fn find<'a>(statuses: &'a Value, text: &str) -> Option<&'a Value> {
    statuses.as_array().unwrap().iter().find(|s| {
        let s = if s["reblog"].is_object() {
            &s["reblog"]
        } else {
            s
        };
        s["content"].as_str().unwrap_or_default().contains(text)
    })
}

#[tokio::test]
async fn warn_annotates_in_home() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    filter_on(&h, &alice, "finale", &["home"], "warn").await;
    post_status(&h, &bob, "status=the+Finale+was+great").await;
    post_status(&h, &bob, "status=unrelated").await;
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token))
        .await
        .json();
    let warned = find(&home, "Finale").expect("still shown");
    let filtered = warned["filtered"].as_array().unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0]["filter"]["title"], "finale");
    assert_eq!(filtered[0]["keyword_matches"], json!(["finale"]));
    assert_eq!(filtered[0]["status_matches"], json!([]));
    let plain = find(&home, "unrelated").unwrap();
    assert!(
        plain.get("filtered").is_none() || plain["filtered"] == json!([]),
        "{plain}"
    );
}

#[tokio::test]
async fn hide_drops_in_home_and_lists() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let list = new_list(&h, &alice, "title=l").await;
    add(&h, &alice, &list, &bob).await;
    filter_on(&h, &alice, "finale", &["home"], "hide").await;
    post_status(&h, &bob, "status=the+finale").await;
    post_status(&h, &bob, "status=unrelated").await;
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token))
        .await
        .json();
    assert!(!has(&home, "finale"), "{home}");
    assert!(has(&home, "unrelated"), "{home}");
    let listed = get(
        &h,
        &format!("/api/v1/timelines/list/{list}"),
        Some(&alice.token),
    )
    .await
    .json();
    assert!(!has(&listed, "finale"), "{listed}");
    assert!(has(&listed, "unrelated"), "{listed}");
}

#[tokio::test]
async fn public_context_applies_to_public_and_tag() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    filter_on(&h, &alice, "finale", &["public"], "hide").await;
    post_status(&h, &bob, "status=the+finale+%23shows").await;
    let public = get(&h, "/api/v1/timelines/public", Some(&alice.token))
        .await
        .json();
    assert!(!has(&public, "finale"), "{public}");
    let tag = get(&h, "/api/v1/timelines/tag/shows", Some(&alice.token))
        .await
        .json();
    assert!(!has(&tag, "finale"), "{tag}");
    // Another viewer, and no viewer, see it.
    let anonymous = get(&h, "/api/v1/timelines/public", None).await.json();
    assert!(has(&anonymous, "finale"), "{anonymous}");
}

#[tokio::test]
async fn thread_context_applies_to_context_and_status() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    filter_on(&h, &alice, "finale", &["thread"], "hide").await;
    let root = post_status(&h, &bob, "status=a+show").await;
    let reply = post_status(
        &h,
        &bob,
        &format!("status=the+finale&in_reply_to_id={}", id_of(&root)),
    )
    .await;
    let context = get(
        &h,
        &format!("/api/v1/statuses/{}/context", id_of(&root)),
        Some(&alice.token),
    )
    .await
    .json();
    assert_eq!(context["descendants"], json!([]), "{context}");
    // By id it is still there, annotated.
    let one = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&reply)),
        Some(&alice.token),
    )
    .await;
    assert_eq!(one.status, StatusCode::OK, "{}", one.body);
    assert_eq!(one.json()["filtered"][0]["filter"]["filter_action"], "hide");
}

#[tokio::test]
async fn account_context() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    filter_on(&h, &alice, "finale", &["account"], "hide").await;
    post_status(&h, &bob, "status=the+finale").await;
    post_status(&h, &bob, "status=unrelated").await;
    let statuses = get(
        &h,
        &format!("/api/v1/accounts/{}/statuses", bob.account_id()),
        Some(&alice.token),
    )
    .await
    .json();
    assert!(!has(&statuses, "finale"), "{statuses}");
    assert!(has(&statuses, "unrelated"), "{statuses}");
    // Home isn't the account context.
    follow(&h, &alice, &bob).await;
    post_status(&h, &bob, "status=another+finale").await;
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token))
        .await
        .json();
    assert!(has(&home, "another finale"), "{home}");
}

#[tokio::test]
async fn hide_drops_the_notification() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    filter_on(&h, &alice, "finale", &["notifications"], "hide").await;
    post_status(&h, &bob, "status=%40alice+the+finale").await;
    post_status(&h, &bob, "status=%40alice+hello").await;
    let notifications = get(&h, "/api/v1/notifications", Some(&alice.token))
        .await
        .json();
    let mentions: Vec<&Value> = notifications
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["type"] == "mention")
        .collect();
    assert_eq!(mentions.len(), 1, "{notifications}");
    assert!(
        mentions[0]["status"]["content"]
            .as_str()
            .unwrap()
            .contains("hello")
    );
}

#[tokio::test]
async fn a_boost_is_matched_on_the_boosted_post() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    follow(&h, &alice, &bob).await;
    filter_on(&h, &alice, "finale", &["home"], "hide").await;
    let carols = post_status(&h, &carol, "status=the+finale").await;
    let boosted = post(
        &h,
        &format!("/api/v1/statuses/{}/reblog", id_of(&carols)),
        &bob.token,
        "",
    )
    .await;
    assert_eq!(boosted.status, StatusCode::OK);
    post_status(&h, &bob, "status=unrelated").await;
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token))
        .await
        .json();
    assert!(!has(&home, "finale"), "{home}");
    assert!(has(&home, "unrelated"), "{home}");
}

#[tokio::test]
async fn own_posts_are_never_filtered() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    filter_on(&h, &alice, "finale", &["home", "account", "thread"], "hide").await;
    // (A member's own posts don't come back to their home; the account and
    // thread contexts carry the claim.)
    let mine = post_status(&h, &alice, "status=my+finale").await;
    let account = get(
        &h,
        &format!("/api/v1/accounts/{}/statuses", alice.account_id()),
        Some(&alice.token),
    )
    .await
    .json();
    assert!(has(&account, "my finale"), "{account}");
    let one = get(
        &h,
        &format!("/api/v1/statuses/{}", id_of(&mine)),
        Some(&alice.token),
    )
    .await
    .json();
    assert!(one.get("filtered").is_none() || one["filtered"] == json!([]));
}

#[tokio::test]
async fn a_status_filter_matches_that_status() {
    let h = on().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let target = post_status(&h, &bob, "status=this+one").await;
    post_status(&h, &bob, "status=not+this").await;
    let filter = new_filter(
        &h,
        &alice,
        &json!({"title": "That", "context": ["home"], "filter_action": "warn"}),
    )
    .await;
    let id = filter["id"].as_str().unwrap();
    post(
        &h,
        &format!("/api/v2/filters/{id}/statuses"),
        &alice.token,
        &format!("status_id={}", id_of(&target)),
    )
    .await;
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token))
        .await
        .json();
    let warned = find(&home, "this one").unwrap();
    assert_eq!(
        warned["filtered"][0]["status_matches"],
        json!([target["id"]])
    );
    let other = find(&home, "not this").unwrap();
    assert!(other.get("filtered").is_none() || other["filtered"] == json!([]));
}
