//! Mastodon Tier 1's search and directory (spec 2026-12-17, T10).
//!
//! Search reads only what the viewer may already see: members by username
//! (Postgres) or, for those listed in the directory, by display name; tags
//! from the public index; and statuses from the viewer's own pod, what they
//! wrote and what was delivered to them (D11). The directory lists only
//! members who opted in explicitly (D10).

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, Uri};
use axum::response::{IntoResponse, Response};
use brolly_activitypub::follows;
use brolly_identity::db::User;
use brolly_identity::{extract, webid};
use brolly_mastodon::{status_id, translate};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::mastodon_api::{not_found, wrong_host};
use crate::mastodon_social::{maybe_signed_in, signed_in};
use crate::social::Renderer;

#[derive(Deserialize, Default)]
pub struct DirectoryQuery {
    offset: Option<usize>,
    limit: Option<usize>,
    order: Option<String>,
}

/// `GET /api/v1/directory` (spec T10): members who opted in, public.
pub async fn directory(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<DirectoryQuery>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let viewer = match maybe_signed_in(&state, &headers, &method, &uri, None).await {
        Ok(viewer) => viewer,
        Err(refused) => return refused,
    };
    let entries = state.directory.entries(&state).await;
    let mut listed: Vec<_> = entries.iter().filter(|e| e.listed).collect();
    if query.order.as_deref() == Some("new") {
        listed.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    } else {
        listed.sort_by(|a, b| {
            b.last_status_at
                .cmp(&a.last_status_at)
                .then_with(|| b.created_at.cmp(&a.created_at))
        });
    }
    let limit = query.limit.unwrap_or(40).clamp(1, 80);
    let mut renderer = Renderer::new(&state, viewer.as_ref());
    // A limited account is left out for those who don't follow it (spec
    // 2026-12-18, M6), before the offset applies.
    let limits = crate::moderation::limit_filter(&state, viewer.as_ref()).await;
    listed.retain(|entry| !limits.hides(&webid::actor(&entry.username, &state.base_domain)));
    let mut accounts = Vec::new();
    for entry in listed.into_iter().skip(query.offset.unwrap_or(0)) {
        if accounts.len() == limit {
            break;
        }
        let actor = webid::actor(&entry.username, &state.base_domain);
        if renderer.blocked(&actor).await {
            continue;
        }
        if let Some(author) = renderer.author(&actor).await {
            accounts.push(translate::account(&author, &state.base_domain));
        }
    }
    Json(accounts).into_response()
}

#[derive(Deserialize, Default)]
pub struct SearchQuery {
    q: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
    following: Option<String>,
    account_id: Option<String>,
}

fn truthy(value: Option<&str>) -> bool {
    matches!(value, Some("true" | "1" | "on"))
}

/// How many inbox and outbox entries a status search reads.
const STATUS_WINDOW: usize = 2000;

/// What a query names outright (spec T10): a local status by URL, a local
/// member by URL or handle, or a remote URL or handle, which resolves to
/// nothing (federation is off) and stops the search there.
enum Resolved {
    Status(String),
    Account(String),
    Nothing,
}

fn resolve(state: &AppState, q: &str) -> Option<Resolved> {
    if q.starts_with("https://") || q.starts_with("http://") {
        let Ok(url) = url::Url::parse(q) else {
            return Some(Resolved::Nothing);
        };
        let Some(username) = url
            .host_str()
            .and_then(|host| extract::subdomain_user(host, &state.base_domain))
        else {
            return Some(Resolved::Nothing);
        };
        let path = url.path();
        if let Some(ulid) = path.strip_prefix("/~/notes/")
            && status_id::is_note_id(ulid)
        {
            return Some(Resolved::Status(status_id::note_iri(
                ulid,
                &username,
                &state.base_domain,
            )));
        }
        if matches!(path, "/" | "/actor" | "/profile") {
            return Some(Resolved::Account(username));
        }
        return Some(Resolved::Nothing);
    }
    // A handle: `@u@domain` or `u@domain` names a domain; ours resolves.
    let bare = q.trim_start_matches('@');
    if let Some((user, domain)) = bare.split_once('@') {
        if domain.eq_ignore_ascii_case(&state.base_domain) {
            return Some(Resolved::Account(user.to_lowercase()));
        }
        return Some(Resolved::Nothing);
    }
    None
}

/// The accounts half of a search (spec T10): username prefix, then display
/// name among listed members; exact first; blocks dropped either way.
async fn search_accounts(
    state: &AppState,
    renderer: &mut Renderer<'_>,
    viewer: &User,
    q: &str,
    following_only: bool,
    offset: usize,
    limit: usize,
) -> Vec<Value> {
    let needle = q.trim_start_matches('@').to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let escaped = needle
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let mut names: Vec<String> = sqlx::query_as::<_, (String,)>(
        "SELECT username FROM users WHERE status = 'active' AND username LIKE $1 || '%' ORDER BY username LIMIT 200",
    )
    .bind(&escaped)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(u,)| u)
    .collect();
    for entry in state.directory.entries(state).await.iter() {
        if entry.listed
            && entry.display_name.to_lowercase().contains(&needle)
            && !names.contains(&entry.username)
        {
            names.push(entry.username.clone());
        }
    }
    // Exact first, then by username.
    names.sort_by_key(|n| (*n != needle, n.clone()));
    let followed: Vec<String> = if following_only {
        match state.stores.pod(viewer.id) {
            Ok(pod) => follows::following(
                &pod.read_store(),
                &webid::actor(&viewer.username, &state.base_domain),
            ),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let limits = crate::moderation::limit_filter(state, Some(viewer)).await;
    let mut out = Vec::new();
    let mut skipped = 0;
    for name in names {
        if out.len() == limit {
            break;
        }
        let actor = webid::actor(&name, &state.base_domain);
        if following_only && !followed.contains(&actor) {
            continue;
        }
        // A limited account only by its exact name, for those who don't
        // follow it (spec 2026-12-18, M6).
        if name != needle && limits.hides(&actor) {
            continue;
        }
        if renderer.blocked(&actor).await {
            continue;
        }
        let Some(author) = renderer.author(&actor).await else {
            continue;
        };
        if skipped < offset {
            skipped += 1;
            continue;
        }
        out.push(translate::account(&author, &state.base_domain));
    }
    out
}

/// A note's searchable text: its source when it has one, else its HTML
/// with the tags stripped.
fn text_of(note: &Value) -> String {
    if let Some(source) = note["source"]["content"].as_str() {
        return source.to_string();
    }
    let html = note["content"].as_str().unwrap_or_default();
    let mut text = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            c if !in_tag => text.push(c),
            _ => {}
        }
    }
    text
}

/// The statuses half (spec T10): notes in the viewer's own pod.
async fn search_statuses(
    state: &AppState,
    renderer: &mut Renderer<'_>,
    viewer: &User,
    q: &str,
    author: Option<uuid::Uuid>,
    offset: usize,
    limit: usize,
) -> Vec<Value> {
    let needle = q.to_lowercase();
    let candidates: Vec<String> = {
        let Ok(pod) = state.stores.pod(viewer.id) else {
            return Vec::new();
        };
        let read = pod.read_store();
        let mut entries = Vec::new();
        for collection in [
            webid::outbox(&viewer.username, &state.base_domain),
            webid::inbox(&viewer.username, &state.base_domain),
        ] {
            entries.extend(brolly_store::collection::timeline(
                &read,
                &collection,
                &["Create"],
                STATUS_WINDOW,
                None,
            ));
        }
        entries.sort_by(|a, b| b.received_at.cmp(&a.received_at));
        entries.truncate(STATUS_WINDOW);
        let mut seen = std::collections::HashSet::new();
        entries
            .into_iter()
            .filter_map(|entry| {
                let activity = brolly_store::collection::read_record(&read, &entry.activity)?;
                let note = activity.get("object").filter(|o| o.is_object())?;
                let iri = note["id"].as_str()?.to_string();
                text_of(note)
                    .to_lowercase()
                    .contains(&needle)
                    .then_some(iri)
            })
            .filter(|iri| seen.insert(iri.clone()))
            .collect()
    };
    let limits = crate::moderation::limit_filter(state, Some(viewer)).await;
    let mut out = Vec::new();
    let mut skipped = 0;
    for iri in candidates {
        if out.len() == limit {
            break;
        }
        let Some((owner, note)) = renderer.readable(&iri).await else {
            continue;
        };
        if limits.hides(&webid::actor(&owner.username, &state.base_domain)) {
            continue;
        }
        if author.is_some_and(|a| a != owner.id) {
            continue;
        }
        if skipped < offset {
            skipped += 1;
            continue;
        }
        let rendered_author = renderer.author_of_user(&owner).await;
        if let Some(status) = renderer.status(&note, &rendered_author).await {
            out.push(status);
        }
    }
    out
}

/// `GET /api/v2/search` (spec T10).
pub async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<SearchQuery>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "read:search").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let q = query.q.as_deref().unwrap_or_default().trim().to_string();
    let limit = crate::mastodon_api::page_limit(query.limit);
    let offset = query.offset.unwrap_or(0);
    let wants = |kind: &str| query.kind.as_deref().is_none_or(|k| k == kind);
    let mut renderer = Renderer::new(&state, Some(&user));
    let mut accounts = Vec::new();
    let mut statuses = Vec::new();
    let mut hashtags = Vec::new();
    if q.is_empty() {
        return Json(json!({"accounts": [], "statuses": [], "hashtags": []})).into_response();
    }
    match resolve(&state, &q) {
        Some(Resolved::Status(iri)) => {
            if wants("statuses")
                && let Some((owner, note)) = renderer.readable(&iri).await
            {
                let author = renderer.author_of_user(&owner).await;
                statuses.extend(renderer.status(&note, &author).await);
            }
        }
        Some(Resolved::Account(username)) => {
            let actor = webid::actor(&username, &state.base_domain);
            if wants("accounts")
                && !renderer.blocked(&actor).await
                && let Some(author) = renderer.author(&actor).await
            {
                accounts.push(translate::account(&author, &state.base_domain));
            }
        }
        Some(Resolved::Nothing) => {}
        None => {
            if wants("accounts") {
                accounts = search_accounts(
                    &state,
                    &mut renderer,
                    &user,
                    &q,
                    truthy(query.following.as_deref()),
                    offset,
                    limit,
                )
                .await;
            }
            if wants("hashtags") {
                let prefix = brolly_mastodon::mention::tag_name(&q);
                if !prefix.is_empty() {
                    hashtags = brolly_store::index::tags_with_prefix(
                        state.stores.instance(),
                        &prefix,
                        limit,
                    )
                    .into_iter()
                    .map(|name| {
                        json!({
                            "name": name,
                            "url": format!("https://{}/tags/{name}", state.base_domain),
                            "history": [],
                        })
                    })
                    .collect();
                }
            }
            if wants("statuses") {
                let author = query
                    .account_id
                    .as_deref()
                    .and_then(translate::account_id_to_uuid);
                statuses =
                    search_statuses(&state, &mut renderer, &user, &q, author, offset, limit).await;
            }
        }
    }
    Json(json!({"accounts": accounts, "statuses": statuses, "hashtags": hashtags})).into_response()
}

/// `GET /api/v1/accounts/search` (spec T10): the accounts half.
pub async fn accounts_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<SearchQuery>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "read:accounts").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let q = query.q.as_deref().unwrap_or_default().trim().to_string();
    let limit = query.limit.unwrap_or(40).clamp(1, 80);
    let mut renderer = Renderer::new(&state, Some(&user));
    let accounts = match resolve(&state, &q) {
        Some(Resolved::Account(username)) => {
            let actor = webid::actor(&username, &state.base_domain);
            match renderer.author(&actor).await {
                Some(author) if !renderer.blocked(&actor).await => {
                    vec![translate::account(&author, &state.base_domain)]
                }
                _ => Vec::new(),
            }
        }
        Some(_) => Vec::new(),
        None => {
            search_accounts(
                &state,
                &mut renderer,
                &user,
                &q,
                truthy(query.following.as_deref()),
                query.offset.unwrap_or(0),
                limit,
            )
            .await
        }
    };
    Json(accounts).into_response()
}
