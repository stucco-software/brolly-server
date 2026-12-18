//! Mastodon Tier 1's moderation endpoints (spec 2026-12-17, T11, T12):
//! blocks, mutes, domain blocks and reports.
//!
//! Blocks, mutes and domain blocks are the member's choices and live in
//! their pod (`/~/settings/moderation.ttl`); a report is the instance's
//! moderation data and lives in Postgres. Every handler answers the
//! wildcard's 404 with the switch off (spec T14).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_activitypub::follows::{self, Role};
use brolly_activitypub::inbox;
use brolly_identity::db::User;
use brolly_identity::webid;
use brolly_mastodon::settings::{Block, DomainBlock, Moderation, Mute};
use brolly_mastodon::{status_id, translate};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::mastodon_api::{
    error, member, not_found, relationship, repeated, with_links, wrong_host,
};
use crate::mastodon_social::signed_in;
use crate::social::{self, Renderer};

fn failed() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Try again.",
    )
}

/// Change a member's moderation document under their pod's write lock.
#[allow(clippy::result_large_err)] // a `Response` is the refusal, as in pod.rs
fn update_moderation<T>(
    state: &AppState,
    user: &User,
    change: impl FnOnce(&mut Moderation) -> T,
) -> Result<T, Response> {
    let pod = state.stores.pod(user.id).map_err(|_| failed())?;
    let root = social::root_of(state, user);
    let now = social::now_stamp();
    let mut changed = false;
    let out = pod
        .write(|w| {
            let mut moderation = social::moderation(w, &root, &now);
            let before = moderation.clone();
            let out = change(&mut moderation);
            if moderation != before {
                social::write_moderation(w, &root, &moderation)?;
                changed = true;
            }
            Ok(out)
        })
        .map_err(|e| {
            tracing::error!(error = %e, "a moderation write failed");
            failed()
        })?;
    // Spec R9: a live connection re-reads the viewer's blocks and mutes.
    if changed {
        social::emit(
            state,
            social::Event::SettingsChanged {
                member: user.id,
                filters: false,
            },
        );
    }
    Ok(out)
}

/// The other member an account id names, who is not the viewer.
async fn other_member(state: &AppState, user: &User, id: &str) -> Result<User, Response> {
    let other = member(state, id).await.ok_or_else(not_found)?;
    if other.id == user.id {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Account is invalid",
        ));
    }
    Ok(other)
}

/// The Relationship between the viewer and `other`, as it stands now.
fn relationship_now(state: &AppState, user: &User, id: &str, other: &User) -> Response {
    let pod = state.stores.pod(user.id).ok();
    Json(relationship(state, user, pod.as_deref(), id, Some(other))).into_response()
}

/// Drop every follow edge `owner` holds with `other`, and every activity
/// `other` sent from `owner`'s inbox (spec T11's block).
fn sever(
    state: &AppState,
    owner: &User,
    other_actor: &str,
) -> Result<(), brolly_store::StoreError> {
    let pod = state.stores.pod(owner.id)?;
    let me = webid::actor(&owner.username, &state.base_domain);
    let inbox_iri = webid::inbox(&owner.username, &state.base_domain);
    let root = social::root_of(state, owner);
    pod.write(|w| {
        for role in [
            Role::Following,
            Role::Follower,
            Role::Pending,
            Role::Requested,
        ] {
            follows::remove(w, &me, role, other_actor)?;
        }
        inbox::purge_actor(w, &inbox_iri, other_actor)
            .map_err(|e| brolly_store::StoreError::Backend(e.to_string()))?;
        if state.mastodon_tier_2 {
            crate::tier_2::drop_from_lists(w, &root, other_actor)?;
        }
        Ok(())
    })
}

/// `POST /api/v1/accounts/{id}/block` (spec T11): the block, then every
/// follow between the two and each one's activities in the other's inbox
/// go, in both pods, with nothing delivered.
pub async fn block(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:blocks").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let other = match other_member(&state, &user, &id).await {
        Ok(other) => other,
        Err(refused) => return refused,
    };
    let them = webid::actor(&other.username, &state.base_domain);
    let me = webid::actor(&user.username, &state.base_domain);
    let now = social::now_stamp();
    let added = update_moderation(&state, &user, |moderation| {
        if !moderation.blocks(&them) {
            moderation.blocks.insert(
                0,
                Block {
                    key: uuid::Uuid::new_v4().to_string(),
                    agent: them.clone(),
                    created: now,
                },
            );
        }
    });
    if let Err(refused) = added {
        return refused;
    }
    for (owner, other_actor) in [(&user, them.as_str()), (&other, me.as_str())] {
        if let Err(e) = sever(&state, owner, other_actor) {
            tracing::error!(error = %e, "severing across a block failed");
            return failed();
        }
    }
    state.directory.invalidate().await;
    relationship_now(&state, &user, &id, &other)
}

/// `POST /api/v1/accounts/{id}/unblock` (spec T11): nothing removed comes
/// back.
pub async fn unblock(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:blocks").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let other = match other_member(&state, &user, &id).await {
        Ok(other) => other,
        Err(refused) => return refused,
    };
    let them = webid::actor(&other.username, &state.base_domain);
    if let Err(refused) = update_moderation(&state, &user, |moderation| {
        moderation.blocks.retain(|b| b.agent != them);
    }) {
        return refused;
    }
    relationship_now(&state, &user, &id, &other)
}

#[derive(Deserialize, Default)]
struct MuteForm {
    notifications: Option<Value>,
    duration: Option<Value>,
}

fn mute_form(headers: &HeaderMap, body: &[u8]) -> MuteForm {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|t| t.contains("json"));
    if json {
        serde_json::from_slice(body).unwrap_or_default()
    } else {
        serde_urlencoded::from_bytes(body).unwrap_or_default()
    }
}

fn as_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.as_str() {
            "true" | "1" | "on" => Some(true),
            "false" | "0" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn as_seconds(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// `POST /api/v1/accounts/{id}/mute` (spec T11): `notifications` (default
/// true) and `duration` (seconds, 0 indefinite); replaces an earlier mute.
pub async fn mute(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:mutes").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let other = match other_member(&state, &user, &id).await {
        Ok(other) => other,
        Err(refused) => return refused,
    };
    let form = mute_form(&headers, &body);
    let hide = as_bool(form.notifications.as_ref()).unwrap_or(true);
    let now = time::OffsetDateTime::now_utc();
    let expires = as_seconds(form.duration.as_ref())
        .filter(|s| *s > 0)
        .and_then(|s| {
            (now + time::Duration::seconds(s))
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .map(|t| brolly_mastodon::settings::fixed_width(&t));
    let them = webid::actor(&other.username, &state.base_domain);
    let created = social::now_stamp();
    if let Err(refused) = update_moderation(&state, &user, |moderation| {
        moderation.mutes.retain(|m| m.agent != them);
        moderation.mutes.insert(
            0,
            Mute {
                key: uuid::Uuid::new_v4().to_string(),
                agent: them.clone(),
                created,
                expires,
                hide_notifications: hide,
            },
        );
    }) {
        return refused;
    }
    relationship_now(&state, &user, &id, &other)
}

/// `POST /api/v1/accounts/{id}/unmute` (spec T11).
pub async fn unmute(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:mutes").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let other = match other_member(&state, &user, &id).await {
        Ok(other) => other,
        Err(refused) => return refused,
    };
    let them = webid::actor(&other.username, &state.base_domain);
    if let Err(refused) = update_moderation(&state, &user, |moderation| {
        moderation.mutes.retain(|m| m.agent != them);
    }) {
        return refused;
    }
    relationship_now(&state, &user, &id, &other)
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    limit: Option<usize>,
    max_id: Option<String>,
}

/// One page of accounts by entry, newest first, with `Link`.
async fn account_page(
    state: &AppState,
    user: &User,
    list: &str,
    entries: Vec<(String, String, Option<String>)>,
    query: ListQuery,
) -> Response {
    let limit = query.limit.unwrap_or(40).clamp(1, 80);
    let mut renderer = Renderer::new(state, Some(user));
    let mut out = Vec::new();
    let mut last = None;
    for (agent, created, expires) in entries
        .into_iter()
        .filter(|(_, created, _)| query.max_id.as_ref().is_none_or(|m| created < m))
    {
        if out.len() == limit {
            break;
        }
        let Some(author) = renderer.author(&agent).await else {
            continue;
        };
        let mut account = translate::account(&author, &state.base_domain);
        if list == "mutes" {
            account["mute_expires_at"] = json!(expires);
        }
        last = Some(created);
        out.push(account);
    }
    let next = (out.len() == limit).then_some(last).flatten().map(|last| {
        format!(
            "https://{}/api/v1/{list}?limit={limit}&max_id={last}",
            state.base_domain
        )
    });
    with_links(Json(out).into_response(), next, None)
}

fn moderation_of(state: &AppState, user: &User) -> Moderation {
    match state.stores.pod(user.id) {
        Ok(pod) => social::moderation(
            &pod.read_store(),
            &social::root_of(state, user),
            &social::now_stamp(),
        ),
        Err(_) => Moderation::default(),
    }
}

/// `GET /api/v1/blocks` (spec T11).
pub async fn blocks(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<ListQuery>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "read:blocks").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut entries: Vec<_> = moderation_of(&state, &user)
        .blocks
        .into_iter()
        .map(|b| (b.agent, b.created, None))
        .collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1));
    account_page(&state, &user, "blocks", entries, query).await
}

/// `GET /api/v1/mutes` (spec T11), with `mute_expires_at`.
pub async fn mutes(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<ListQuery>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "read:mutes").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut entries: Vec<_> = moderation_of(&state, &user)
        .mutes
        .into_iter()
        .map(|m| (m.agent, m.created, m.expires))
        .collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1));
    account_page(&state, &user, "mutes", entries, query).await
}

#[derive(Deserialize, Default)]
struct DomainForm {
    domain: Option<String>,
}

/// `GET /api/v1/domain_blocks` (spec T11): the domains, as strings.
pub async fn domain_blocks(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "read:blocks").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let domains: Vec<String> = moderation_of(&state, &user)
        .domains
        .into_iter()
        .map(|d| d.domain)
        .collect();
    Json(domains).into_response()
}

fn domain_of(headers: &HeaderMap, uri: &Uri, body: &[u8]) -> Option<String> {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|t| t.contains("json"));
    let form: DomainForm = if json {
        serde_json::from_slice(body).unwrap_or_default()
    } else {
        serde_urlencoded::from_bytes(body).unwrap_or_default()
    };
    form.domain
        .or_else(|| repeated(uri.query(), "domain").into_iter().next())
        .map(|d| d.trim().trim_end_matches('.').to_lowercase())
        .filter(|d| !d.is_empty())
}

/// `POST /api/v1/domain_blocks` (spec T11): stored and listed; enforced by
/// nothing until federation. The instance's own domain is refused.
pub async fn block_domain(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    domain_change(state, headers, method, uri, body, true).await
}

/// `DELETE /api/v1/domain_blocks` (spec T11).
pub async fn unblock_domain(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    domain_change(state, headers, method, uri, body, false).await
}

async fn domain_change(
    state: AppState,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
    add: bool,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:blocks").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let invalid = || {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Domain is invalid",
        )
    };
    let Some(domain) = domain_of(&headers, &uri, &body) else {
        return invalid();
    };
    let base = state.base_domain.to_lowercase();
    if add && (domain == base || domain.ends_with(&format!(".{base}"))) {
        return invalid();
    }
    let created = social::now_stamp();
    match update_moderation(&state, &user, |moderation| {
        if add {
            if !moderation.domains.iter().any(|d| d.domain == domain) {
                moderation.domains.insert(
                    0,
                    DomainBlock {
                        key: uuid::Uuid::new_v4().to_string(),
                        domain,
                        created,
                    },
                );
            }
        } else {
            moderation.domains.retain(|d| d.domain != domain);
        }
    }) {
        Ok(()) => Json(json!({})).into_response(),
        Err(refused) => refused,
    }
}

// --- reports (spec T12) ----------------------------------------------------------

#[derive(Deserialize, Default)]
struct ReportForm {
    account_id: Option<String>,
    comment: Option<String>,
    category: Option<String>,
    forward: Option<Value>,
    status_ids: Option<Vec<String>>,
}

/// The longest report comment, in characters.
const MAX_COMMENT: usize = 1000;

/// `POST /api/v1/reports` (spec T12).
pub async fn report(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:reports").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    if let Err(wait) = state
        .limiter
        .check(crate::ratelimit::Gate::Report, &user.id.to_string())
    {
        return crate::ratelimit::too_many(wait);
    }
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|t| t.contains("json"));
    let (form, status_ids) = if json {
        let form: ReportForm = serde_json::from_slice(&body).unwrap_or_default();
        let ids = form.status_ids.clone().unwrap_or_default();
        (form, ids)
    } else {
        let text = std::str::from_utf8(&body).unwrap_or_default();
        let one = |name: &str| repeated(Some(text), name).into_iter().next();
        (
            ReportForm {
                account_id: one("account_id"),
                comment: one("comment"),
                category: one("category"),
                forward: one("forward").map(Value::String),
                status_ids: None,
            },
            repeated(Some(text), "status_ids"),
        )
    };
    let invalid_account = || {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Account is invalid",
        )
    };
    let Some(account_id) = form.account_id.as_deref() else {
        return invalid_account();
    };
    let Some(target) = member(&state, account_id).await else {
        return invalid_account();
    };
    if target.id == user.id {
        return invalid_account();
    }
    let comment = form.comment.unwrap_or_default();
    if comment.chars().count() > MAX_COMMENT {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Comment is too long (maximum is 1000 characters)",
        );
    }
    let category = form
        .category
        .filter(|c| matches!(c.as_str(), "spam" | "legal" | "violation" | "other"))
        .unwrap_or_else(|| "other".into());
    let forward = as_bool(form.forward.as_ref()).unwrap_or(false);

    // Each status must be the target's and readable by the reporter.
    let mut renderer = Renderer::new(&state, Some(&user));
    let mut iris = Vec::new();
    // Instance moderation (spec M2): what each status was as the reporter
    // read it, captured with the report.
    let mut snapshots: Vec<Value> = Vec::new();
    for id in &status_ids {
        let iri = status_id::decode(id)
            .filter(|(_, owner)| *owner == target.id)
            .map(|(note, _)| status_id::note_iri(&note, &target.username, &state.base_domain));
        let readable = match &iri {
            Some(iri) => renderer.readable(iri).await.map(|(_, note)| note),
            None => None,
        };
        match (iri, readable) {
            (Some(iri), Some(note)) => {
                iris.push(iri);
                snapshots.push(note);
            }
            _ => {
                return error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Validation failed: Statuses are invalid",
                );
            }
        }
    }

    let target_actor = webid::actor(&target.username, &state.base_domain);
    let insert = sqlx::query_as::<_, (uuid::Uuid, time::OffsetDateTime)>(
        "INSERT INTO reports (id, reporter_id, target_id, target_actor, status_iris, category, comment, forward) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id, created_at",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(user.id)
    .bind(target.id)
    .bind(&target_actor)
    .bind(&iris)
    .bind(&category)
    .bind(&comment)
    .bind(forward);
    let inserted = if state.instance_moderation {
        // The report and its evidence in one transaction (spec M2).
        file_with_evidence(&state, insert, &iris, &snapshots).await
    } else {
        insert.fetch_one(&state.pool).await
    };
    let (id, created_at) = match inserted {
        Ok(row) => {
            crate::moderation::announce_report(&state, row.0, row.1).await;
            row
        }
        Err(e) => {
            tracing::error!(error = %e, "storing a report failed");
            return failed();
        }
    };
    let author = renderer.author_of_user(&target).await;
    Json(json!({
        "id": id.to_string(),
        "action_taken": false,
        "action_taken_at": Value::Null,
        "category": category,
        "comment": comment,
        "forwarded": false,
        "created_at": created_at
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
        "status_ids": status_ids,
        "rule_ids": [],
        "target_account": translate::account(&author, &state.base_domain),
    }))
    .into_response()
}

/// The report insert and each status's snapshot, in one transaction (spec
/// M2). A snapshot that can't be stored as it is stores
/// `{"unavailable": true}` rather than failing the report.
async fn file_with_evidence<'q>(
    state: &AppState,
    insert: sqlx::query::QueryAs<
        'q,
        sqlx::Postgres,
        (uuid::Uuid, time::OffsetDateTime),
        sqlx::postgres::PgArguments,
    >,
    iris: &[String],
    snapshots: &[Value],
) -> Result<(uuid::Uuid, time::OffsetDateTime), sqlx::Error> {
    let mut tx = state.pool.begin().await?;
    let row = insert.fetch_one(&mut *tx).await?;
    for (iri, note) in iris.iter().zip(snapshots) {
        let object = if note.is_object() {
            note.clone()
        } else {
            json!({"unavailable": true})
        };
        crate::moderation_db::insert_evidence(&mut tx, row.0, iri, &object).await?;
    }
    tx.commit().await?;
    Ok(row)
}
