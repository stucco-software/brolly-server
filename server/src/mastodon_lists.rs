//! Lists (Mastodon Tier 2, spec 2026-12-18, T5): `/~/settings/lists.ttl`
//! and the list timelines read from the member's own inbox.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_activitypub::follows::{self, Role};
use brolly_identity::db::User;
use brolly_identity::webid;
use brolly_mastodon::settings::{Lists, MastodonList};
use brolly_mastodon::{instance, timeline, translate};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::mastodon_api::{
    authenticated, cursor_for, error, not_found, page_limit, stub, with_links, wrong_host,
};
use crate::mastodon_tier_2::{body_of, limit_reached, tier_2_member};
use crate::social::{self, Renderer};
use crate::tier_2;

/// How many lists a member may have (spec S3).
pub const MAX_LISTS: usize = 50;
/// How many accounts one list may hold.
pub const MAX_LIST_ACCOUNTS: usize = 500;

const POLICIES: [&str; 3] = ["followed", "list", "none"];

fn list_json(list: &MastodonList) -> Value {
    json!({
        "id": list.id,
        "title": list.title,
        "replies_policy": list.replies_policy,
        "exclusive": list.exclusive,
    })
}

fn lists_of(state: &AppState, user: &User) -> Option<Lists> {
    let pod = state.stores.pod(user.id).ok()?;
    Some(tier_2::lists(
        &pod.read_store(),
        &social::root_of(state, user),
    ))
}

fn settings_changed(state: &AppState, user: &User) {
    social::emit(
        state,
        social::Event::SettingsChanged {
            member: user.id,
            filters: false,
        },
    );
}

/// `GET /api/v1/lists` (spec T5). With the switch off, today's stub.
pub async fn lists(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if !state.mastodon_tier_2 {
        if wrong_host(&state, &headers) {
            return not_found();
        }
        if let Err(refused) = authenticated(&state, &headers, &method, &uri).await {
            return refused;
        }
        return stub(instance::LISTS_OFF);
    }
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    match lists_of(&state, &user) {
        Some(lists) => Json(lists.lists.iter().map(list_json).collect::<Vec<_>>()).into_response(),
        None => tier_2::failed(),
    }
}

#[derive(Deserialize, Default)]
pub struct ListForm {
    title: Option<String>,
    replies_policy: Option<String>,
    exclusive: Option<Value>,
}

fn flag(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => Some(matches!(s.as_str(), "true" | "1" | "on")),
        _ => None,
    }
}

fn invalid(message: &str) -> Response {
    error(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// `POST /api/v1/lists` (spec T5).
pub async fn create_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let form: ListForm = body_of(&headers, &body);
    let title = form.title.unwrap_or_default();
    if title.trim().is_empty() {
        return invalid("Validation failed: Title can't be blank");
    }
    let policy = form.replies_policy.unwrap_or_else(|| "list".into());
    if !POLICIES.contains(&policy.as_str()) {
        return invalid("Validation failed: Replies policy is not included in the list");
    }
    let list = MastodonList {
        id: uuid::Uuid::new_v4().to_string(),
        title,
        replies_policy: policy,
        exclusive: flag(form.exclusive.as_ref()).unwrap_or(false),
        members: Vec::new(),
        created: social::now_stamp(),
    };
    let created = tier_2::update_lists(&state, &user, |lists| {
        if lists.lists.len() >= MAX_LISTS {
            return Err(limit_reached());
        }
        lists.lists.push(list.clone());
        Ok(())
    });
    if let Err(refused) = created {
        return refused;
    }
    Json(list_json(&list)).into_response()
}

/// `GET /api/v1/lists/{id}` (spec T5).
pub async fn get_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    match lists_of(&state, &user).as_ref().and_then(|l| l.get(&id)) {
        Some(list) => Json(list_json(list)).into_response(),
        None => not_found(),
    }
}

/// `PUT /api/v1/lists/{id}` (spec T5).
pub async fn update_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let form: ListForm = body_of(&headers, &body);
    if let Some(policy) = &form.replies_policy
        && !POLICIES.contains(&policy.as_str())
    {
        return invalid("Validation failed: Replies policy is not included in the list");
    }
    if form.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
        return invalid("Validation failed: Title can't be blank");
    }
    let changed = tier_2::update_lists(&state, &user, |lists| {
        let Some(list) = lists.lists.iter_mut().find(|l| l.id == id) else {
            return Err(not_found());
        };
        if let Some(title) = &form.title {
            list.title = title.clone();
        }
        if let Some(policy) = &form.replies_policy {
            list.replies_policy = policy.clone();
        }
        if let Some(exclusive) = flag(form.exclusive.as_ref()) {
            list.exclusive = exclusive;
        }
        Ok(list.clone())
    });
    match changed {
        Ok(list) => {
            settings_changed(&state, &user);
            Json(list_json(&list)).into_response()
        }
        Err(refused) => refused,
    }
}

/// `DELETE /api/v1/lists/{id}` (spec T5).
pub async fn delete_list(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let removed = tier_2::update_lists(&state, &user, |lists| {
        let before = lists.lists.len();
        lists.lists.retain(|l| l.id != id);
        if lists.lists.len() == before {
            return Err(not_found());
        }
        Ok(())
    });
    match removed {
        Ok(()) => {
            settings_changed(&state, &user);
            Json(json!({})).into_response()
        }
        Err(refused) => refused,
    }
}

#[derive(Deserialize, Default)]
pub struct AccountsQuery {
    limit: Option<usize>,
    max_id: Option<usize>,
}

/// `GET /api/v1/lists/{id}/accounts` (spec T5): Link paged; `limit=0` is
/// every account.
pub async fn list_accounts(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    Query(query): Query<AccountsQuery>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Some(list) = lists_of(&state, &user).and_then(|l| l.get(&id).cloned()) else {
        return not_found();
    };
    let mut renderer = Renderer::new(&state, Some(&user));
    let mut accounts = Vec::new();
    for member in &list.members {
        if let Some(author) = renderer.author(member).await {
            accounts.push(translate::account(&author, &state.base_domain));
        }
    }
    let limit = match query.limit {
        Some(0) => accounts.len().max(1),
        Some(n) => n.clamp(1, 80),
        None => 40,
    };
    crate::mastodon_tier_2::paged_by_offset(
        &state,
        &format!("/api/v1/lists/{id}/accounts"),
        accounts,
        query.max_id,
        limit,
    )
}

/// The `account_ids[]` of a form or JSON body.
fn account_ids(headers: &HeaderMap, body: &[u8]) -> Vec<String> {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|c| c.contains("json"));
    if json {
        let value: Value = serde_json::from_slice(body).unwrap_or_default();
        return value["account_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    crate::mastodon_api::repeated(std::str::from_utf8(body).ok(), "account_ids")
}

/// `POST /api/v1/lists/{id}/accounts` (spec T5): each must be followed and
/// not blocked.
pub async fn add_accounts(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        return tier_2::failed();
    };
    let me = webid::actor(&user.username, &state.base_domain);
    let mut actors = Vec::new();
    let mut renderer = Renderer::new(&state, Some(&user));
    for account in account_ids(&headers, &body) {
        let Some(other) = crate::mastodon_api::member(&state, &account).await else {
            return not_found();
        };
        let them = webid::actor(&other.username, &state.base_domain);
        if renderer.blocked(&them).await {
            return invalid("Validation failed: You can't add a blocked account to a list");
        }
        if follows::edge(&pod.read_store(), &me, Role::Following, &them).is_none() {
            return invalid("Validation failed: You must follow this account first");
        }
        actors.push(them);
    }
    let added = tier_2::update_lists(&state, &user, |lists| {
        let Some(list) = lists.lists.iter_mut().find(|l| l.id == id) else {
            return Err(not_found());
        };
        for actor in &actors {
            if !list.members.contains(actor) {
                if list.members.len() >= MAX_LIST_ACCOUNTS {
                    return Err(limit_reached());
                }
                list.members.push(actor.clone());
            }
        }
        Ok(())
    });
    match added {
        Ok(()) => {
            settings_changed(&state, &user);
            Json(json!({})).into_response()
        }
        Err(refused) => refused,
    }
}

/// `DELETE /api/v1/lists/{id}/accounts` (spec T5).
pub async fn remove_accounts(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut ids = account_ids(&headers, &body);
    // DELETE bodies are rare in clients; the query works too.
    ids.extend(crate::mastodon_api::repeated(uri.query(), "account_ids"));
    let mut actors = Vec::new();
    for account in ids {
        if let Some(other) = crate::mastodon_api::member(&state, &account).await {
            actors.push(webid::actor(&other.username, &state.base_domain));
        }
    }
    let removed = tier_2::update_lists(&state, &user, |lists| {
        let Some(list) = lists.lists.iter_mut().find(|l| l.id == id) else {
            return Err(not_found());
        };
        list.members.retain(|m| !actors.contains(m));
        Ok(())
    });
    match removed {
        Ok(()) => {
            settings_changed(&state, &user);
            Json(json!({})).into_response()
        }
        Err(refused) => refused,
    }
}

/// `GET /api/v1/accounts/{id}/lists` (spec T5): the viewer's lists holding
/// the account.
pub async fn account_lists(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Some(other) = crate::mastodon_api::member(&state, &id).await else {
        return not_found();
    };
    let them = webid::actor(&other.username, &state.base_domain);
    match lists_of(&state, &user) {
        Some(lists) => Json(
            lists
                .lists
                .iter()
                .filter(|l| l.members.contains(&them))
                .map(list_json)
                .collect::<Vec<_>>(),
        )
        .into_response(),
        None => tier_2::failed(),
    }
}

#[derive(Deserialize, Default)]
pub struct TimelineQuery {
    limit: Option<usize>,
    max_id: Option<String>,
    since_id: Option<String>,
    min_id: Option<String>,
}

/// The author of the note `parent` names, as an actor IRI, if local.
fn parent_actor(state: &AppState, parent: &str) -> Option<String> {
    let url = url::Url::parse(parent).ok()?;
    let username = brolly_identity::extract::subdomain_user(url.host_str()?, &state.base_domain)?;
    Some(webid::actor(&username, &state.base_domain))
}

/// Does the list's timeline show `row` (spec T5)? Its actor is a member;
/// a boost as the follow's options allow; a reply by the list's policy.
pub(crate) fn list_keeps(
    state: &AppState,
    read: &impl brolly_store::resources::PodRead,
    me: &str,
    following: &std::collections::HashSet<String>,
    list: &MastodonList,
    row: &timeline::Row,
) -> bool {
    if !list.members.contains(&row.author_actor) {
        return false;
    }
    if row.boost_of.is_some() {
        return follows::options(read, me, &row.author_actor).show_reblogs;
    }
    let Some(parent) = row.note["inReplyTo"].as_str() else {
        return true;
    };
    let parent = parent_actor(state, parent);
    match list.replies_policy.as_str() {
        "none" => false,
        "followed" => parent
            .as_ref()
            .is_some_and(|p| *p == me || following.contains(p)),
        _ => parent
            .as_ref()
            .is_some_and(|p| list.members.contains(p) || *p == row.author_actor),
    }
}

/// How far back the list timeline looks for a page.
const LIST_WINDOW: usize = 400;

/// `GET /api/v1/timelines/list/{id}` (spec T5): the home timeline's rows by
/// the list's members, boosts by them (as the follow's options allow), and
/// replies by the list's policy.
pub async fn list_timeline(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    Query(query): Query<TimelineQuery>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:lists").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        return tier_2::failed();
    };
    let Some(list) = tier_2::lists(&pod.read_store(), &social::root_of(&state, &user))
        .get(&id)
        .cloned()
    else {
        return not_found();
    };
    let me = webid::actor(&user.username, &state.base_domain);
    let inbox = webid::inbox(&user.username, &state.base_domain);
    let limit = page_limit(query.limit);
    let rows = {
        let read = pod.read_store();
        let following: std::collections::HashSet<String> =
            follows::edges(&read, &me, Role::Following)
                .into_iter()
                .map(|e| e.actor)
                .collect();
        let window = timeline::home_kinds(&read, &inbox, LIST_WINDOW, None, true, true);
        let upper = match query.max_id.as_deref() {
            Some(max_id) => match cursor_for(&window, max_id) {
                Some(cursor) => Some(cursor),
                None => return Json(Vec::<Value>::new()).into_response(),
            },
            None => None,
        };
        let lower = query
            .min_id
            .as_deref()
            .or(query.since_id.as_deref())
            .and_then(|id| cursor_for(&window, id));
        let mut rows: Vec<_> = window
            .into_iter()
            .filter(|row| upper.as_ref().is_none_or(|u| row.cursor < *u))
            .filter(|row| lower.as_ref().is_none_or(|l| row.cursor > *l))
            .filter(|row| list_keeps(&state, &read, &me, &following, &list, row))
            .collect();
        if query.min_id.is_some() {
            let excess = rows.len().saturating_sub(limit);
            rows.drain(..excess);
        } else {
            rows.truncate(limit);
        }
        rows
    };
    let mut renderer = Renderer::new(&state, Some(&user)).in_context("home");
    let mut statuses = Vec::new();
    for row in rows {
        if let Some(status) = renderer.timeline_row(&row).await {
            statuses.push(status);
        }
    }
    let base = format!(
        "https://{}/api/v1/timelines/list/{id}?limit={limit}",
        state.base_domain
    );
    let next = (statuses.len() == limit)
        .then(|| statuses.last().and_then(|s| s["id"].as_str()))
        .flatten()
        .map(|last| format!("{base}&max_id={last}"));
    let prev = statuses
        .first()
        .and_then(|s| s["id"].as_str())
        .map(|first| format!("{base}&min_id={first}"));
    with_links(Json(statuses).into_response(), next, prev)
}
