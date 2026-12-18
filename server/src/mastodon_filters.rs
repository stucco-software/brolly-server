//! Content filters (Mastodon Tier 2, spec 2026-12-18, T7): the v2 API and
//! the deprecated v1 one over `/~/settings/filters.ttl`. Matching is
//! `brolly_mastodon::filter`'s; applying is the renderer's.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_identity::db::User;
use brolly_mastodon::instance;
use brolly_mastodon::settings::{Filter, FilterKeyword, FilterStatus, Filters};
use serde_json::{Value, json};

use crate::AppState;
use crate::mastodon_api::{authenticated, error, not_found, stub, wrong_host};
use crate::mastodon_tier_2::{limit_reached, status_id_of, tier_2_member};
use crate::social;
use crate::tier_2;

/// Caps (spec S3).
pub const MAX_FILTERS: usize = 100;
pub const MAX_KEYWORDS: usize = 100;
pub const MAX_STATUSES: usize = 100;

const CONTEXTS: [&str; 5] = ["home", "notifications", "public", "thread", "account"];
const ACTIONS: [&str; 3] = ["warn", "hide", "blur"];

/// A body as flat key/value pairs (a form) or JSON.
struct Body {
    json: Option<Value>,
    pairs: Vec<(String, String)>,
}

impl Body {
    fn of(headers: &HeaderMap, bytes: &[u8]) -> Body {
        let is_json = headers
            .get(header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .is_some_and(|c| c.contains("json"));
        if is_json {
            Body {
                json: Some(serde_json::from_slice(bytes).unwrap_or_default()),
                pairs: Vec::new(),
            }
        } else {
            Body {
                json: None,
                pairs: form_urlencoded::parse(bytes)
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect(),
            }
        }
    }

    fn text(&self, name: &str) -> Option<String> {
        match &self.json {
            Some(json) => match &json[name] {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            },
            None => self
                .pairs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone()),
        }
    }

    fn flag(&self, name: &str) -> Option<bool> {
        self.text(name)
            .map(|v| matches!(v.as_str(), "true" | "1" | "on"))
    }

    fn list(&self, name: &str) -> Option<Vec<String>> {
        match &self.json {
            Some(json) => json[name].as_array().map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            }),
            None => {
                let bracketed = format!("{name}[]");
                let values: Vec<String> = self
                    .pairs
                    .iter()
                    .filter(|(k, _)| *k == name || *k == bracketed)
                    .map(|(_, v)| v.clone())
                    .collect();
                (!values.is_empty()).then_some(values)
            }
        }
    }

    /// `name[][field]` (a new entry when a field repeats) or `name[i][field]`
    /// in a form; an array of objects in JSON.
    fn nested(&self, name: &str) -> Vec<BTreeMap<String, String>> {
        if let Some(json) = &self.json {
            return json[name]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .map(|o| {
                    o.iter()
                        .filter_map(|(k, v)| {
                            let v = match v {
                                Value::String(s) => s.clone(),
                                Value::Bool(b) => b.to_string(),
                                Value::Number(n) => n.to_string(),
                                _ => return None,
                            };
                            Some((k.clone(), v))
                        })
                        .collect()
                })
                .collect();
        }
        let prefix = format!("{name}[");
        let mut indexed: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        let mut sequential: Vec<BTreeMap<String, String>> = Vec::new();
        for (key, value) in &self.pairs {
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            let Some((index, field)) = rest.split_once("][") else {
                continue;
            };
            let field = field.trim_end_matches(']').to_string();
            if index.is_empty() {
                match sequential.last_mut() {
                    Some(last) if !last.contains_key(&field) => {
                        last.insert(field, value.clone());
                    }
                    _ => sequential.push(BTreeMap::from([(field, value.clone())])),
                }
            } else {
                indexed
                    .entry(index.to_string())
                    .or_default()
                    .insert(field, value.clone());
            }
        }
        sequential.extend(indexed.into_values());
        sequential
    }
}

fn truthy(value: Option<&String>) -> bool {
    value.is_some_and(|v| matches!(v.as_str(), "true" | "1" | "on"))
}

fn invalid(message: &str) -> Response {
    error(StatusCode::UNPROCESSABLE_ENTITY, message)
}

fn expires_at(body: &Body) -> Option<Option<String>> {
    let raw = body.text("expires_in")?;
    if raw.trim().is_empty() {
        return Some(None);
    }
    let seconds: i64 = raw.trim().parse().ok()?;
    let at = time::OffsetDateTime::now_utc() + time::Duration::seconds(seconds);
    Some(
        at.format(&time::format_description::well_known::Rfc3339)
            .ok(),
    )
}

fn keyword_json(k: &FilterKeyword) -> Value {
    json!({"id": k.id, "keyword": k.keyword, "whole_word": k.whole_word})
}

async fn status_json(state: &AppState, s: &FilterStatus) -> Value {
    json!({"id": s.id, "status_id": status_id_of(state, &s.status).await})
}

async fn filter_json(state: &AppState, f: &Filter) -> Value {
    let mut statuses = Vec::new();
    for s in &f.statuses {
        statuses.push(status_json(state, s).await);
    }
    json!({
        "id": f.id,
        "title": f.title,
        "context": f.context,
        "expires_at": f.expires_at,
        "filter_action": f.action,
        "keywords": f.keywords.iter().map(keyword_json).collect::<Vec<_>>(),
        "statuses": statuses,
    })
}

/// A `FilterResult` (spec T7) for one match.
pub(crate) async fn result_json(
    state: &AppState,
    m: &brolly_mastodon::filter::Matched<'_>,
) -> Value {
    let mut filter = filter_json(state, m.filter).await;
    // Mastodon sends the filter without its keywords and statuses here.
    filter["keywords"] = json!([]);
    filter["statuses"] = json!([]);
    // `status_matches` names the matched statuses by their Mastodon ids.
    let mut status_matches = Vec::new();
    for entry in m
        .statuses
        .iter()
        .filter_map(|id| m.filter.statuses.iter().find(|s| s.id == *id))
    {
        if let Some(id) = status_id_of(state, &entry.status).await {
            status_matches.push(id);
        }
    }
    json!({
        "filter": filter,
        "keyword_matches": m.keywords,
        "status_matches": status_matches,
    })
}

fn filters_of(state: &AppState, user: &User) -> Option<Filters> {
    let pod = state.stores.pod(user.id).ok()?;
    Some(tier_2::filters(
        &pod.read_store(),
        &social::root_of(state, user),
    ))
}

fn changed(state: &AppState, user: &User) {
    social::emit(
        state,
        social::Event::SettingsChanged {
            member: user.id,
            filters: true,
        },
    );
}

/// The off answer for a stubbed list: today's, after auth.
async fn off_list(state: &AppState, headers: &HeaderMap, method: &Method, uri: &Uri) -> Response {
    if wrong_host(state, headers) {
        return not_found();
    }
    if let Err(refused) = authenticated(state, headers, method, uri).await {
        return refused;
    }
    stub(instance::FILTERS_OFF)
}

/// Read `contexts` and `filter_action` from a body, validated.
#[allow(clippy::result_large_err)]
fn contexts_of(body: &Bytesish) -> Result<Option<Vec<String>>, Response> {
    let Some(contexts) = body.list("context") else {
        return Ok(None);
    };
    if contexts.is_empty() || contexts.iter().any(|c| !CONTEXTS.contains(&c.as_str())) {
        return Err(invalid("Validation failed: Context is invalid"));
    }
    Ok(Some(contexts))
}

type Bytesish = Body;

fn keyword_from(attributes: &BTreeMap<String, String>) -> Option<FilterKeyword> {
    let keyword = attributes.get("keyword")?.trim().to_string();
    (!keyword.is_empty()).then(|| FilterKeyword {
        id: uuid::Uuid::now_v7().to_string(),
        keyword,
        whole_word: attributes
            .get("whole_word")
            .is_none_or(|v| matches!(v.as_str(), "true" | "1" | "on")),
    })
}

// --- v2 ----------------------------------------------------------------------------

/// `GET /api/v2/filters` (spec T7). Off: today's stub.
pub async fn v2_filters(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if !state.mastodon_tier_2 {
        return off_list(&state, &headers, &method, &uri).await;
    }
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Some(filters) = filters_of(&state, &user) else {
        return tier_2::failed();
    };
    let mut out = Vec::new();
    for f in &filters.filters {
        out.push(filter_json(&state, f).await);
    }
    Json(out).into_response()
}

/// `POST /api/v2/filters` (spec T7).
pub async fn v2_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    bytes: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let body = Body::of(&headers, &bytes);
    let title = body.text("title").unwrap_or_default();
    if title.trim().is_empty() {
        return invalid("Validation failed: Title can't be blank");
    }
    let context = match contexts_of(&body) {
        Ok(Some(context)) => context,
        Ok(None) => return invalid("Validation failed: Context can't be blank"),
        Err(refused) => return refused,
    };
    let action = body.text("filter_action").unwrap_or_else(|| "warn".into());
    if !ACTIONS.contains(&action.as_str()) {
        return invalid("Validation failed: Filter action is invalid");
    }
    let keywords: Vec<FilterKeyword> = body
        .nested("keywords_attributes")
        .iter()
        .filter_map(keyword_from)
        .collect();
    if keywords.len() > MAX_KEYWORDS {
        return limit_reached();
    }
    let filter = Filter {
        id: uuid::Uuid::new_v4().to_string(),
        title,
        context,
        action,
        expires_at: expires_at(&body).flatten(),
        keywords,
        statuses: Vec::new(),
        created: social::now_stamp(),
    };
    let written = tier_2::update_filters(&state, &user, |filters| {
        if filters.filters.len() >= MAX_FILTERS {
            return Err(limit_reached());
        }
        filters.filters.push(filter.clone());
        Ok(())
    });
    if let Err(refused) = written {
        return refused;
    }
    changed(&state, &user);
    Json(filter_json(&state, &filter).await).into_response()
}

/// `GET /api/v2/filters/{id}` (spec T7).
pub async fn v2_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    match filters_of(&state, &user).as_ref().and_then(|f| f.get(&id)) {
        Some(filter) => Json(filter_json(&state, filter).await).into_response(),
        None => not_found(),
    }
}

/// `PUT /api/v2/filters/{id}` (spec T7), with `keywords_attributes`' add,
/// change and `_destroy`.
pub async fn v2_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    bytes: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let body = Body::of(&headers, &bytes);
    let context = match contexts_of(&body) {
        Ok(context) => context,
        Err(refused) => return refused,
    };
    let action = body.text("filter_action");
    if action.as_deref().is_some_and(|a| !ACTIONS.contains(&a)) {
        return invalid("Validation failed: Filter action is invalid");
    }
    let title = body.text("title");
    if title.as_deref().is_some_and(|t| t.trim().is_empty()) {
        return invalid("Validation failed: Title can't be blank");
    }
    let expires = expires_at(&body);
    let attributes = body.nested("keywords_attributes");
    let updated = tier_2::update_filters(&state, &user, |filters| {
        let Some(filter) = filters.filters.iter_mut().find(|f| f.id == id) else {
            return Err(not_found());
        };
        if let Some(title) = &title {
            filter.title = title.clone();
        }
        if let Some(context) = &context {
            filter.context = context.clone();
        }
        if let Some(action) = &action {
            filter.action = action.clone();
        }
        if let Some(expires) = &expires {
            filter.expires_at = expires.clone();
        }
        for attribute in &attributes {
            match attribute.get("id") {
                Some(keyword_id) => {
                    if truthy(attribute.get("_destroy")) {
                        filter.keywords.retain(|k| k.id != *keyword_id);
                    } else if let Some(k) = filter.keywords.iter_mut().find(|k| k.id == *keyword_id)
                    {
                        if let Some(word) =
                            attribute.get("keyword").filter(|w| !w.trim().is_empty())
                        {
                            k.keyword = word.trim().to_string();
                        }
                        if let Some(whole) = attribute.get("whole_word") {
                            k.whole_word = matches!(whole.as_str(), "true" | "1" | "on");
                        }
                    }
                }
                None => {
                    if let Some(keyword) = keyword_from(attribute) {
                        if filter.keywords.len() >= MAX_KEYWORDS {
                            return Err(limit_reached());
                        }
                        filter.keywords.push(keyword);
                    }
                }
            }
        }
        Ok(filter.clone())
    });
    match updated {
        Ok(filter) => {
            changed(&state, &user);
            Json(filter_json(&state, &filter).await).into_response()
        }
        Err(refused) => refused,
    }
}

/// `DELETE /api/v2/filters/{id}` (spec T7).
pub async fn v2_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let removed = tier_2::update_filters(&state, &user, |filters| {
        let before = filters.filters.len();
        filters.filters.retain(|f| f.id != id);
        if filters.filters.len() == before {
            return Err(not_found());
        }
        Ok(())
    });
    match removed {
        Ok(()) => {
            changed(&state, &user);
            Json(json!({})).into_response()
        }
        Err(refused) => refused,
    }
}

/// `GET /api/v2/filters/{id}/keywords` (spec T7).
pub async fn v2_keywords(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    match filters_of(&state, &user).as_ref().and_then(|f| f.get(&id)) {
        Some(filter) => {
            Json(filter.keywords.iter().map(keyword_json).collect::<Vec<_>>()).into_response()
        }
        None => not_found(),
    }
}

/// `POST /api/v2/filters/{id}/keywords` (spec T7).
pub async fn v2_add_keyword(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    bytes: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let body = Body::of(&headers, &bytes);
    let mut attributes = BTreeMap::new();
    if let Some(keyword) = body.text("keyword") {
        attributes.insert("keyword".to_string(), keyword);
    }
    if let Some(whole) = body.flag("whole_word") {
        attributes.insert("whole_word".to_string(), whole.to_string());
    }
    let Some(keyword) = keyword_from(&attributes) else {
        return invalid("Validation failed: Keyword can't be blank");
    };
    let added = tier_2::update_filters(&state, &user, |filters| {
        let Some(filter) = filters.filters.iter_mut().find(|f| f.id == id) else {
            return Err(not_found());
        };
        if filter.keywords.len() >= MAX_KEYWORDS {
            return Err(limit_reached());
        }
        filter.keywords.push(keyword.clone());
        Ok(())
    });
    match added {
        Ok(()) => {
            changed(&state, &user);
            Json(keyword_json(&keyword)).into_response()
        }
        Err(refused) => refused,
    }
}

/// The filter holding keyword `id`, and the keyword.
fn find_keyword<'a>(filters: &'a Filters, id: &str) -> Option<(&'a Filter, &'a FilterKeyword)> {
    filters
        .filters
        .iter()
        .find_map(|f| f.keywords.iter().find(|k| k.id == id).map(|k| (f, k)))
}

/// `GET /api/v2/filters/keywords/{id}` (spec T7).
pub async fn v2_get_keyword(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    match filters_of(&state, &user)
        .as_ref()
        .and_then(|f| find_keyword(f, &id).map(|(_, k)| keyword_json(k)))
    {
        Some(keyword) => Json(keyword).into_response(),
        None => not_found(),
    }
}

/// `PUT /api/v2/filters/keywords/{id}` (spec T7).
pub async fn v2_update_keyword(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    bytes: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let body = Body::of(&headers, &bytes);
    let word = body.text("keyword");
    let whole = body.flag("whole_word");
    let updated = tier_2::update_filters(&state, &user, |filters| {
        let Some(keyword) = filters
            .filters
            .iter_mut()
            .flat_map(|f| f.keywords.iter_mut())
            .find(|k| k.id == id)
        else {
            return Err(not_found());
        };
        if let Some(word) = word.as_ref().filter(|w| !w.trim().is_empty()) {
            keyword.keyword = word.trim().to_string();
        }
        if let Some(whole) = whole {
            keyword.whole_word = whole;
        }
        Ok(keyword.clone())
    });
    match updated {
        Ok(keyword) => {
            changed(&state, &user);
            Json(keyword_json(&keyword)).into_response()
        }
        Err(refused) => refused,
    }
}

/// `DELETE /api/v2/filters/keywords/{id}` (spec T7).
pub async fn v2_delete_keyword(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let removed = tier_2::update_filters(&state, &user, |filters| {
        let mut found = false;
        for f in &mut filters.filters {
            let before = f.keywords.len();
            f.keywords.retain(|k| k.id != id);
            found |= f.keywords.len() != before;
        }
        if found { Ok(()) } else { Err(not_found()) }
    });
    match removed {
        Ok(()) => {
            changed(&state, &user);
            Json(json!({})).into_response()
        }
        Err(refused) => refused,
    }
}

/// `GET /api/v2/filters/{id}/statuses` (spec T7).
pub async fn v2_statuses(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Some(filter) = filters_of(&state, &user).and_then(|f| f.get(&id).cloned()) else {
        return not_found();
    };
    let mut out = Vec::new();
    for s in &filter.statuses {
        out.push(status_json(&state, s).await);
    }
    Json(out).into_response()
}

/// `POST /api/v2/filters/{id}/statuses` (spec T7): the status must be one
/// the viewer may read.
pub async fn v2_add_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    bytes: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let body = Body::of(&headers, &bytes);
    let Some(status) = body.text("status_id") else {
        return invalid("Validation failed: Status can't be blank");
    };
    let mut renderer = social::Renderer::new(&state, Some(&user));
    let iri = match crate::mastodon_social::resolve_status(&state, &mut renderer, &status).await {
        Ok((_, iri, _)) => iri,
        Err(refused) => return refused,
    };
    let entry = FilterStatus {
        id: uuid::Uuid::now_v7().to_string(),
        status: iri,
    };
    let added = tier_2::update_filters(&state, &user, |filters| {
        let Some(filter) = filters.filters.iter_mut().find(|f| f.id == id) else {
            return Err(not_found());
        };
        if let Some(held) = filter.statuses.iter().find(|s| s.status == entry.status) {
            return Ok(held.clone());
        }
        if filter.statuses.len() >= MAX_STATUSES {
            return Err(limit_reached());
        }
        filter.statuses.push(entry.clone());
        Ok(entry.clone())
    });
    match added {
        Ok(entry) => {
            changed(&state, &user);
            Json(status_json(&state, &entry).await).into_response()
        }
        Err(refused) => refused,
    }
}

/// `GET /api/v2/filters/statuses/{id}` (spec T7).
pub async fn v2_get_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let found = filters_of(&state, &user).and_then(|filters| {
        filters
            .filters
            .iter()
            .flat_map(|f| f.statuses.iter())
            .find(|s| s.id == id)
            .cloned()
    });
    match found {
        Some(entry) => Json(status_json(&state, &entry).await).into_response(),
        None => not_found(),
    }
}

/// `DELETE /api/v2/filters/statuses/{id}` (spec T7).
pub async fn v2_delete_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let removed = tier_2::update_filters(&state, &user, |filters| {
        let mut found = false;
        for f in &mut filters.filters {
            let before = f.statuses.len();
            f.statuses.retain(|s| s.id != id);
            found |= f.statuses.len() != before;
        }
        if found { Ok(()) } else { Err(not_found()) }
    });
    match removed {
        Ok(()) => {
            changed(&state, &user);
            Json(json!({})).into_response()
        }
        Err(refused) => refused,
    }
}

// --- v1 ----------------------------------------------------------------------------

/// A v1 `Filter`: one per keyword (Mastodon 4's mapping); the id is the
/// keyword's.
fn v1_json(filter: &Filter, keyword: &FilterKeyword) -> Value {
    json!({
        "id": keyword.id,
        "phrase": keyword.keyword,
        "context": filter.context,
        "whole_word": keyword.whole_word,
        "expires_at": filter.expires_at,
        "irreversible": filter.action == "hide",
    })
}

/// `GET /api/v1/filters` (spec T7). Off: today's stub.
pub async fn v1_filters(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if !state.mastodon_tier_2 {
        return off_list(&state, &headers, &method, &uri).await;
    }
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Some(filters) = filters_of(&state, &user) else {
        return tier_2::failed();
    };
    Json(
        filters
            .filters
            .iter()
            .flat_map(|f| f.keywords.iter().map(move |k| v1_json(f, k)))
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// `POST /api/v1/filters` (spec T7): a v2 filter with this one keyword.
pub async fn v1_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    bytes: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let body = Body::of(&headers, &bytes);
    let phrase = body.text("phrase").unwrap_or_default();
    if phrase.trim().is_empty() {
        return invalid("Validation failed: Phrase can't be blank");
    }
    let context = match contexts_of(&body) {
        Ok(Some(context)) => context,
        Ok(None) => return invalid("Validation failed: Context can't be blank"),
        Err(refused) => return refused,
    };
    let keyword = FilterKeyword {
        id: uuid::Uuid::now_v7().to_string(),
        keyword: phrase.trim().to_string(),
        whole_word: body.flag("whole_word").unwrap_or(true),
    };
    let filter = Filter {
        id: uuid::Uuid::new_v4().to_string(),
        title: phrase.trim().to_string(),
        context,
        action: if body.flag("irreversible").unwrap_or(false) {
            "hide".into()
        } else {
            "warn".into()
        },
        expires_at: expires_at(&body).flatten(),
        keywords: vec![keyword.clone()],
        statuses: Vec::new(),
        created: social::now_stamp(),
    };
    let written = tier_2::update_filters(&state, &user, |filters| {
        if filters.filters.len() >= MAX_FILTERS {
            return Err(limit_reached());
        }
        filters.filters.push(filter.clone());
        Ok(())
    });
    if let Err(refused) = written {
        return refused;
    }
    changed(&state, &user);
    Json(v1_json(&filter, &keyword)).into_response()
}

/// `GET /api/v1/filters/{id}` (spec T7).
pub async fn v1_get(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    match filters_of(&state, &user)
        .as_ref()
        .and_then(|f| find_keyword(f, &id).map(|(f, k)| v1_json(f, k)))
    {
        Some(filter) => Json(filter).into_response(),
        None => not_found(),
    }
}

/// `PUT /api/v1/filters/{id}` (spec T7): the keyword, and its filter's
/// context, action and expiry.
pub async fn v1_update(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    bytes: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let body = Body::of(&headers, &bytes);
    let context = match contexts_of(&body) {
        Ok(context) => context,
        Err(refused) => return refused,
    };
    let phrase = body.text("phrase");
    let whole = body.flag("whole_word");
    let irreversible = body.flag("irreversible");
    let expires = expires_at(&body);
    let updated = tier_2::update_filters(&state, &user, |filters| {
        let Some(filter) = filters
            .filters
            .iter_mut()
            .find(|f| f.keywords.iter().any(|k| k.id == id))
        else {
            return Err(not_found());
        };
        if let Some(context) = &context {
            filter.context = context.clone();
        }
        if let Some(irreversible) = irreversible {
            filter.action = if irreversible { "hide" } else { "warn" }.into();
        }
        if let Some(expires) = &expires {
            filter.expires_at = expires.clone();
        }
        let snapshot = filter.clone();
        let Some(keyword) = filter.keywords.iter_mut().find(|k| k.id == id) else {
            return Err(not_found());
        };
        if let Some(phrase) = phrase.as_ref().filter(|p| !p.trim().is_empty()) {
            keyword.keyword = phrase.trim().to_string();
        }
        if let Some(whole) = whole {
            keyword.whole_word = whole;
        }
        Ok(v1_json(&snapshot, keyword))
    });
    match updated {
        Ok(json) => {
            changed(&state, &user);
            Json(json).into_response()
        }
        Err(refused) => refused,
    }
}

/// `DELETE /api/v1/filters/{id}` (spec T7): the keyword; its filter goes
/// with its last keyword.
pub async fn v1_delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:filters").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let removed = tier_2::update_filters(&state, &user, |filters| {
        let mut found = false;
        for f in &mut filters.filters {
            let before = f.keywords.len();
            f.keywords.retain(|k| k.id != id);
            found |= f.keywords.len() != before;
        }
        if !found {
            return Err(not_found());
        }
        filters
            .filters
            .retain(|f| !f.keywords.is_empty() || !f.statuses.is_empty());
        Ok(())
    });
    match removed {
        Ok(()) => {
            changed(&state, &user);
            Json(json!({})).into_response()
        }
        Err(refused) => refused,
    }
}
