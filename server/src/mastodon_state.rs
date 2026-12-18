//! Mastodon Tier 1's member state (spec 2026-12-17): markers, preferences,
//! conversations and what a member did with their notifications, kept in
//! their pod's `/~/settings/mastodon.ttl` (T13).

use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_identity::db::User;
use brolly_identity::webid;
use brolly_mastodon::settings::{ConversationMark, Marker, MastodonSettings};
use brolly_mastodon::{instance, oauth, status_id, translate};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::mastodon_api::{
    authenticated, error, not_found, notifications_for, render_notification, repeated, stub,
    with_links, wrong_host,
};
use crate::mastodon_social::signed_in;
use crate::social::{self, Renderer};

/// The timelines a marker may name.
const TIMELINES: [&str; 2] = ["home", "notifications"];

/// Change a member's Mastodon settings under their pod's write lock.
#[allow(clippy::result_large_err)] // a `Response` is the refusal, as in pod.rs
fn update_settings<T>(
    state: &AppState,
    user: &User,
    change: impl FnOnce(&mut MastodonSettings) -> T,
) -> Result<T, Response> {
    let failed = || {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Something went wrong. Try again.",
        )
    };
    let pod = state.stores.pod(user.id).map_err(|_| failed())?;
    let root = social::root_of(state, user);
    pod.write(|w| {
        let mut settings = social::mastodon_settings(w, &root);
        let before = settings.clone();
        let out = change(&mut settings);
        if settings != before {
            social::write_mastodon_settings(w, &root, &settings)?;
        }
        Ok(out)
    })
    .map_err(|e| {
        tracing::error!(error = %e, "a settings write failed");
        failed()
    })
}

/// A member's Mastodon settings, read.
fn settings_of(state: &AppState, user: &User) -> MastodonSettings {
    match state.stores.pod(user.id) {
        Ok(pod) => social::mastodon_settings(&pod.read_store(), &social::root_of(state, user)),
        Err(_) => MastodonSettings::default(),
    }
}

// --- markers (spec T13) ----------------------------------------------------------

fn marker_json(marker: &Marker) -> Value {
    json!({
        "last_read_id": marker.last_read_id,
        "version": marker.version,
        "updated_at": marker.updated_at,
    })
}

/// `GET /api/v1/markers` (spec T13). Off: the old stub, behind the same
/// checks the stub made.
pub async fn markers(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    RawQuery(query): RawQuery,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !state.mastodon_tier_1 {
        return stub(instance::MARKERS_OFF);
    }
    if !oauth::has_scope(&grant.scopes, "read:statuses") {
        return error(StatusCode::FORBIDDEN, "This action requires read scope");
    }
    let wanted = repeated(query.as_deref(), "timeline");
    let settings = settings_of(&state, &user);
    let mut out = serde_json::Map::new();
    for marker in &settings.markers {
        if wanted.is_empty() || wanted.contains(&marker.timeline) {
            out.insert(marker.timeline.clone(), marker_json(marker));
        }
    }
    Json(Value::Object(out)).into_response()
}

/// The `last_read_id` per timeline a `POST /api/v1/markers` body sets, as a
/// form (`home[last_read_id]=…`) or JSON (`{"home":{"last_read_id":…}}`).
fn marker_updates(content_type: &str, body: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if content_type.contains("json") {
        if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) {
            for timeline in TIMELINES {
                if let Some(id) = map.get(timeline).and_then(|t| t["last_read_id"].as_str()) {
                    out.insert(timeline.to_string(), id.to_string());
                }
            }
        }
    } else {
        for (key, value) in form_urlencoded::parse(body) {
            for timeline in TIMELINES {
                if key == format!("{timeline}[last_read_id]") {
                    out.insert(timeline.to_string(), value.to_string());
                }
            }
        }
    }
    out
}

/// `POST /api/v1/markers` (spec T13). Off: the wildcard's 404, first.
pub async fn save_markers(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:statuses").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let updates = marker_updates(content_type, &body);
    let now = social::now_stamp();
    let written = update_settings(&state, &user, |settings| {
        let mut out = serde_json::Map::new();
        for (timeline, id) in &updates {
            let index = match settings
                .markers
                .iter()
                .position(|m| m.timeline == *timeline)
            {
                Some(index) => index,
                None => {
                    settings.markers.push(Marker {
                        timeline: timeline.clone(),
                        last_read_id: String::new(),
                        version: 0,
                        updated_at: now.clone(),
                    });
                    settings.markers.len() - 1
                }
            };
            let marker = &mut settings.markers[index];
            marker.last_read_id = id.clone();
            marker.version += 1;
            marker.updated_at = now.clone();
            out.insert(timeline.clone(), marker_json(marker));
        }
        out
    });
    match written {
        Ok(out) => Json(Value::Object(out)).into_response(),
        Err(refused) => refused,
    }
}

// --- preferences (spec T13) ------------------------------------------------------

/// `GET /api/v1/preferences` (spec T13).
pub async fn preferences(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "read:accounts").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let preferences = settings_of(&state, &user).preferences;
    Json(json!({
        "posting:default:visibility": preferences.visibility.as_deref().unwrap_or("public"),
        "posting:default:sensitive": preferences.sensitive.unwrap_or(false),
        "posting:default:language": preferences.language,
        "reading:expand:media": "default",
        "reading:expand:spoilers": false,
    }))
    .into_response()
}

// --- notifications by id, dismiss, clear, unread count (spec T9) ------------------

/// `GET /api/v1/notifications/{id}` (spec T9).
pub async fn notification(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "read:notifications").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let all = match notifications_for(&state, &user, &|_| true).await {
        Ok(all) => all,
        Err(refused) => return refused,
    };
    let Some(found) = all.iter().find(|n| n.id == id) else {
        return not_found();
    };
    let mut renderer = Renderer::new(&state, Some(&user)).in_context("notifications");
    match render_notification(&mut renderer, found).await {
        Some(rendered) => Json(rendered).into_response(),
        None => not_found(),
    }
}

/// `POST /api/v1/notifications/{id}/dismiss` (spec T9).
pub async fn dismiss(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:notifications").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    match update_settings(&state, &user, |settings| {
        if !settings.dismissed.contains(&id) {
            settings.dismissed.push(id);
        }
    }) {
        Ok(()) => Json(json!({})).into_response(),
        Err(refused) => refused,
    }
}

/// `POST /api/v1/notifications/clear` (spec T9): everything up to now is
/// cleared, and the dismissed set, subsumed, is emptied.
pub async fn clear(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:notifications").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let now = brolly_mastodon::settings::fixed_width(&social::now_stamp());
    match update_settings(&state, &user, |settings| {
        settings.cleared_before = Some(now);
        settings.dismissed.clear();
    }) {
        Ok(()) => Json(json!({})).into_response(),
        Err(refused) => refused,
    }
}

/// The most `unread_count` counts (spec T9).
const UNREAD_CAP: usize = 100;

/// `GET /api/v1/notifications/unread_count` (spec T9): newer than the
/// `notifications` marker, capped.
pub async fn unread_count(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "read:notifications").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let marker = settings_of(&state, &user)
        .markers
        .into_iter()
        .find(|m| m.timeline == "notifications")
        .map(|m| m.last_read_id);
    let all = match notifications_for(&state, &user, &|_| true).await {
        Ok(all) => all,
        Err(refused) => return refused,
    };
    let count = all
        .iter()
        .filter(|n| marker.as_ref().is_none_or(|m| n.id > *m))
        .take(UNREAD_CAP)
        .count();
    Json(json!({"count": count})).into_response()
}

// --- conversations (spec T8) -----------------------------------------------------

/// How far up a thread a conversation's root is looked for.
const MAX_ROOT_WALK: usize = 40;
/// How many inbox and outbox entries conversations are found among.
const CONVERSATION_WINDOW: usize = 2000;

/// One direct status as the viewer holds it.
struct Direct {
    note: Value,
    received: String,
    author: String,
}

/// One conversation: its id, the root's status id, and its statuses
/// newest first.
struct Conversation {
    id: String,
    statuses: Vec<Direct>,
}

impl Conversation {
    fn latest(&self) -> &Direct {
        &self.statuses[0]
    }
}

/// The viewer's direct statuses, from their inbox and outbox, grouped by
/// thread root, newest conversation first; hidden ones omitted.
async fn conversations_of(
    state: &AppState,
    renderer: &mut Renderer<'_>,
    user: &User,
    settings: &MastodonSettings,
) -> Vec<Conversation> {
    let mut directs: HashMap<String, Direct> = HashMap::new();
    if let Ok(pod) = state.stores.pod(user.id) {
        let read = pod.read_store();
        for collection in [
            webid::inbox(&user.username, &state.base_domain),
            webid::outbox(&user.username, &state.base_domain),
        ] {
            let entries = brolly_store::collection::timeline(
                &read,
                &collection,
                &["Create"],
                CONVERSATION_WINDOW,
                None,
            );
            for entry in entries {
                let Some(activity) = brolly_store::collection::read_record(&read, &entry.activity)
                else {
                    continue;
                };
                let note = &activity["object"];
                if !note.is_object() || translate::visibility_of(note) != "direct" {
                    continue;
                }
                let (Some(iri), Some(author)) = (note["id"].as_str(), activity["actor"].as_str())
                else {
                    continue;
                };
                directs.entry(iri.to_string()).or_insert(Direct {
                    note: note.clone(),
                    received: entry.received_at,
                    author: author.to_string(),
                });
            }
        }
    }
    // The root: up `inReplyTo` among the direct statuses, to the first gap.
    let roots: Vec<(String, String)> = directs
        .keys()
        .map(|iri| {
            let mut root = iri.clone();
            for _ in 0..MAX_ROOT_WALK {
                match directs
                    .get(&root)
                    .and_then(|d| d.note["inReplyTo"].as_str())
                    .filter(|parent| directs.contains_key(*parent))
                {
                    Some(parent) => root = parent.to_string(),
                    None => break,
                }
            }
            (iri.clone(), root)
        })
        .collect();
    let mut groups: HashMap<String, Vec<Direct>> = HashMap::new();
    for (iri, root) in roots {
        if let Some(direct) = directs.remove(&iri) {
            groups.entry(root).or_default().push(direct);
        }
    }
    let mut conversations = Vec::new();
    for (root, mut statuses) in groups {
        let Some(owner) = renderer.owner_of(&root).await else {
            continue;
        };
        let Some(id) = status_id::ulid_of(&root).and_then(|u| status_id::encode(u, owner.id))
        else {
            continue;
        };
        statuses.sort_by(|a, b| b.received.cmp(&a.received));
        let conversation = Conversation { id, statuses };
        let hidden = settings
            .conversation(&conversation.id)
            .and_then(|mark| mark.hidden_through.as_ref())
            .is_some_and(|hidden| conversation.latest().received <= *hidden);
        if !hidden {
            conversations.push(conversation);
        }
    }
    conversations.sort_by(|a, b| b.latest().received.cmp(&a.latest().received));
    conversations
}

/// A Conversation entity; `None` when its newest status no longer reads.
async fn conversation_json(
    state: &AppState,
    renderer: &mut Renderer<'_>,
    user: &User,
    settings: &MastodonSettings,
    conversation: &Conversation,
) -> Option<Value> {
    let me = webid::actor(&user.username, &state.base_domain);
    let latest = conversation.latest();
    let iri = latest.note["id"].as_str()?;
    let (owner, note) = renderer.readable(iri).await?;
    let author = renderer.author_of_user(&owner).await;
    let last_status = renderer.status(&note, &author).await?;

    let mut actors: Vec<String> = Vec::new();
    for direct in &conversation.statuses {
        actors.push(direct.author.clone());
        for field in ["to", "cc"] {
            match &direct.note[field] {
                Value::String(s) => actors.push(s.clone()),
                Value::Array(items) => {
                    actors.extend(items.iter().filter_map(Value::as_str).map(str::to_string))
                }
                _ => {}
            }
        }
    }
    actors.sort();
    actors.dedup();
    let mut accounts = Vec::new();
    for actor in actors.into_iter().filter(|a| *a != me) {
        if let Some(author) = renderer.author(&actor).await {
            accounts.push(translate::account(&author, &state.base_domain));
        }
    }
    let read_through = settings
        .conversation(&conversation.id)
        .and_then(|mark| mark.read_through.clone());
    let unread = latest.author != me && read_through.is_none_or(|read| latest.received > read);
    Some(json!({
        "id": conversation.id,
        "unread": unread,
        "accounts": accounts,
        "last_status": last_status,
    }))
}

/// The Conversation a direct note is in, for the viewer (spec T13's
/// `conversation` event); `None` when it is hidden or no longer reads.
pub(crate) async fn conversation_with(
    state: &AppState,
    user: &User,
    note_iri: &str,
) -> Option<Value> {
    let mut renderer = Renderer::new(state, Some(user));
    let settings = match state.stores.pod(user.id) {
        Ok(pod) => crate::social::mastodon_settings(
            &pod.read_store(),
            &crate::social::root_of(state, user),
        ),
        Err(_) => return None,
    };
    let conversations = conversations_of(state, &mut renderer, user, &settings).await;
    let conversation = conversations
        .iter()
        .find(|c| c.statuses.iter().any(|d| d.note["id"] == note_iri))?;
    conversation_json(state, &mut renderer, user, &settings, conversation).await
}

#[derive(Deserialize, Default)]
pub struct ConversationQuery {
    limit: Option<usize>,
    max_id: Option<String>,
    since_id: Option<String>,
    min_id: Option<String>,
}

/// `GET /api/v1/conversations` (spec T8). Off: the old stub, behind the same
/// checks the stub made.
pub async fn conversations(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<ConversationQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !state.mastodon_tier_1 {
        return stub(instance::CONVERSATIONS_OFF);
    }
    if !oauth::has_scope(&grant.scopes, "read:statuses") {
        return error(StatusCode::FORBIDDEN, "This action requires read scope");
    }
    let limit = crate::mastodon_api::page_limit(query.limit);
    let settings = settings_of(&state, &user);
    let mut renderer = Renderer::new(&state, Some(&user));
    let all = conversations_of(&state, &mut renderer, &user, &settings).await;
    let lower = query.min_id.as_ref().or(query.since_id.as_ref());
    let mut page: Vec<&Conversation> = all
        .iter()
        .filter(|c| {
            query
                .max_id
                .as_ref()
                .is_none_or(|m| c.latest().received < *m)
        })
        .filter(|c| lower.is_none_or(|l| c.latest().received > *l))
        .collect();
    if query.min_id.is_some() {
        page.reverse();
    }
    let mut out = Vec::new();
    let mut last = None;
    for conversation in page {
        if out.len() == limit {
            break;
        }
        if let Some(rendered) =
            conversation_json(&state, &mut renderer, &user, &settings, conversation).await
        {
            last = Some(conversation.latest().received.clone());
            out.push(rendered);
        }
    }
    if query.min_id.is_some() {
        out.reverse();
    }
    let next = (out.len() == limit).then_some(last).flatten().map(|last| {
        format!(
            "https://{}/api/v1/conversations?limit={limit}&max_id={last}",
            state.base_domain
        )
    });
    with_links(Json(out).into_response(), next, None)
}

/// `POST /api/v1/conversations/{id}/read` (spec T8).
pub async fn read_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    mark_conversation(state, headers, method, uri, id, true).await
}

/// `DELETE /api/v1/conversations/{id}` (spec T8): hidden until a newer
/// status arrives.
pub async fn delete_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    mark_conversation(state, headers, method, uri, id, false).await
}

async fn mark_conversation(
    state: AppState,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    id: String,
    read: bool,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:conversations").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let settings = settings_of(&state, &user);
    let mut renderer = Renderer::new(&state, Some(&user));
    let all = conversations_of(&state, &mut renderer, &user, &settings).await;
    let Some(conversation) = all.iter().find(|c| c.id == id) else {
        return not_found();
    };
    let latest = conversation.latest().received.clone();
    let written = update_settings(&state, &user, |settings| {
        let index = match settings.conversations.iter().position(|c| c.root == id) {
            Some(index) => index,
            None => {
                settings.conversations.push(ConversationMark {
                    root: id.clone(),
                    ..Default::default()
                });
                settings.conversations.len() - 1
            }
        };
        let mark = &mut settings.conversations[index];
        if read {
            mark.read_through = Some(latest.clone());
        } else {
            mark.hidden_through = Some(latest.clone());
        }
        settings.clone()
    });
    let settings = match written {
        Ok(settings) => settings,
        Err(refused) => return refused,
    };
    if !read {
        return Json(json!({})).into_response();
    }
    match conversation_json(&state, &mut renderer, &user, &settings, conversation).await {
        Some(rendered) => Json(rendered).into_response(),
        None => not_found(),
    }
}
