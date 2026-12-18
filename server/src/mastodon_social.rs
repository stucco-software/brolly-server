//! Mastodon Tier 1's social endpoints (spec 2026-12-17): favourites, boosts,
//! pins, threads, account statuses and the tag timeline.
//!
//! Every handler here starts from the switch: with
//! `AppState::mastodon_tier_1` off it answers exactly what the path answered
//! before (spec T14), the wildcard's JSON 404 or the old stub.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_identity::db::{self, User};
use brolly_identity::webid;
use brolly_mastodon::settings::Pin;
use brolly_mastodon::{instance, oauth, status_id, translate};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::mastodon_api::{
    authenticated, error, not_found, optional_viewer, stub, with_links, wrong_host,
};
use crate::social::{self, Renderer};

const PUBLIC: &str = "https://www.w3.org/ns/activitystreams#Public";

/// A member signed in with `scope`, or the refusal to answer.
pub(crate) async fn signed_in(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    scope: &str,
) -> Result<User, Response> {
    let (user, grant, _) = authenticated(state, headers, method, uri).await?;
    if !oauth::has_scope(&grant.scopes, scope) {
        let kind = scope.split(':').next().unwrap_or("read");
        return Err(error(
            StatusCode::FORBIDDEN,
            &format!("This action requires {kind} scope"),
        ));
    }
    Ok(user)
}

/// The viewer of an optional-auth read (spec T14): anonymous without a
/// credential, 401 for a bad one, and a valid token lacking `scope` reads as
/// anonymous. `scope` of `None` takes any valid token.
pub(crate) async fn maybe_signed_in(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    scope: Option<&str>,
) -> Result<Option<User>, Response> {
    Ok(optional_viewer(state, headers, method, uri)
        .await?
        .filter(|(_, grant, _)| scope.is_none_or(|s| oauth::has_scope(&grant.scopes, s)))
        .map(|(user, _, _)| user))
}

/// The status a Mastodon id names, if its owner is active, it exists, and
/// the renderer's viewer may read it (spec U1): owner, IRI and note. 404
/// otherwise, never a 403 that confirms it exists.
pub(crate) async fn resolve_status(
    state: &AppState,
    renderer: &mut Renderer<'_>,
    id: &str,
) -> Result<(User, String, Value), Response> {
    let (note_id, owner) = status_id::decode(id).ok_or_else(not_found)?;
    let owner = match db::find_by_id(&state.pool, owner).await {
        Ok(Some(user)) if user.is_active() => user,
        _ => return Err(not_found()),
    };
    let iri = status_id::note_iri(&note_id, &owner.username, &state.base_domain);
    let (_, note) = renderer.readable(&iri).await.ok_or_else(not_found)?;
    Ok((owner, iri, note))
}

/// Publish an activity as `user` through the one write path.
async fn publish_as(state: &AppState, user: &User, activity: &Value) -> Result<(), Response> {
    let actor = webid::actor(&user.username, &state.base_domain);
    crate::outbox::deliver(state, user, &actor, activity)
        .await
        .map_err(|_| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong. Try again.",
            )
        })
}

fn activity_iri(state: &AppState, user: &User, id: &str) -> String {
    format!(
        "https://{}.{}/~/activities/{id}",
        user.username, state.base_domain
    )
}

/// Undo each of the viewer's own activities.
async fn undo_all(state: &AppState, user: &User, activities: Vec<String>) -> Result<(), Response> {
    let actor = webid::actor(&user.username, &state.base_domain);
    for undone in activities {
        let undo = json!({
            "type": "Undo",
            "id": activity_iri(state, user, &uuid::Uuid::new_v4().to_string()),
            "actor": actor,
            "object": undone,
            "published": social::now_stamp(),
        });
        publish_as(state, user, &undo).await?;
    }
    Ok(())
}

/// Render a note for the answer to a write.
async fn answer(renderer: &mut Renderer<'_>, owner: &User, note: &Value) -> Response {
    let author = renderer.author_of_user(owner).await;
    match renderer.status(note, &author).await {
        Some(status) => Json(status).into_response(),
        None => not_found(),
    }
}

/// `POST /api/v1/statuses/{id}/favourite` (spec T3).
pub async fn favourite(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:favourites").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(&state, Some(&user));
    let (owner, iri, note) = match resolve_status(&state, &mut renderer, &id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    if social::own_of(&state, &user, "Like", &iri).is_empty() {
        let like = json!({
            "type": "Like",
            "id": activity_iri(&state, &user, &uuid::Uuid::new_v4().to_string()),
            "actor": webid::actor(&user.username, &state.base_domain),
            "object": iri,
            "to": [webid::actor(&owner.username, &state.base_domain)],
            "published": social::now_stamp(),
        });
        if let Err(failed) = publish_as(&state, &user, &like).await {
            return failed;
        }
    }
    answer(&mut renderer, &owner, &note).await
}

/// `POST /api/v1/statuses/{id}/unfavourite` (spec T3, T4).
pub async fn unfavourite(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:favourites").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(&state, Some(&user));
    let (owner, iri, note) = match resolve_status(&state, &mut renderer, &id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let likes = social::own_of(&state, &user, "Like", &iri);
    if let Err(failed) = undo_all(&state, &user, likes).await {
        return failed;
    }
    answer(&mut renderer, &owner, &note).await
}

#[derive(Deserialize, Default)]
struct ReblogForm {
    visibility: Option<String>,
}

fn reblog_form(headers: &HeaderMap, body: &[u8]) -> ReblogForm {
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

/// `to` and `cc` for a boost, as compose addresses a post (spec T3).
fn boost_audience(visibility: &str, followers: &str) -> (Vec<String>, Vec<String>) {
    match visibility {
        "unlisted" => (vec![followers.into()], vec![PUBLIC.into()]),
        "private" => (vec![followers.into()], vec![]),
        _ => (vec![PUBLIC.into()], vec![followers.into()]),
    }
}

/// `POST /api/v1/statuses/{id}/reblog` (spec T3): answers the boost.
pub async fn reblog(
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
    let user = match signed_in(&state, &headers, &method, &uri, "write:statuses").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(&state, Some(&user));
    let (owner, iri, note) = match resolve_status(&state, &mut renderer, &id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let target_visibility = translate::visibility_of(&note);
    let allowed = match target_visibility {
        "public" | "unlisted" => true,
        "private" => owner.id == user.id,
        _ => false,
    };
    if !allowed {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Reblog of private status is not allowed",
        );
    }
    let booster = renderer.author_of_user(&user).await;
    let existing = social::own_of(&state, &user, "Announce", &iri);
    let announce = match existing.first() {
        Some(existing) => {
            let pod = match state.stores.pod(user.id) {
                Ok(pod) => pod,
                Err(_) => return not_found(),
            };
            let record = brolly_store::collection::read_record(&pod.read_store(), existing);
            match record {
                Some(record) => record,
                None => return not_found(),
            }
        }
        None => {
            let form = reblog_form(&headers, &body);
            let visibility = form
                .visibility
                .as_deref()
                .filter(|v| matches!(*v, "public" | "unlisted" | "private"))
                .unwrap_or("public");
            // Boosting your own followers-only post never widens it: the
            // Announce names the post's IRI, so it stays followers-only too.
            let visibility = if target_visibility == "private" {
                "private"
            } else {
                visibility
            };
            let followers = webid::followers(&user.username, &state.base_domain);
            let (to, cc) = boost_audience(visibility, &followers);
            let announce = json!({
                "type": "Announce",
                "id": activity_iri(&state, &user, &status_id::mint_note_id()),
                "actor": webid::actor(&user.username, &state.base_domain),
                "object": iri,
                "to": to,
                "cc": cc,
                "published": social::now_stamp(),
            });
            if let Err(failed) = publish_as(&state, &user, &announce).await {
                return failed;
            }
            announce
        }
    };
    match renderer.boost(&announce, &booster).await {
        Some(status) => Json(status).into_response(),
        // A boost from before Tier 1 has no status id: answer the original.
        None => answer(&mut renderer, &owner, &note).await,
    }
}

/// `POST /api/v1/statuses/{id}/unreblog` (spec T3, T4): `id` is the
/// original's; answers the original.
pub async fn unreblog(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:statuses").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(&state, Some(&user));
    let (owner, iri, note) = match resolve_status(&state, &mut renderer, &id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let announces = social::own_of(&state, &user, "Announce", &iri);
    if let Err(failed) = undo_all(&state, &user, announces).await {
        return failed;
    }
    answer(&mut renderer, &owner, &note).await
}

enum PinOutcome {
    Done,
    Full,
}

/// `POST /api/v1/statuses/{id}/pin` (spec T13).
pub async fn pin(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    pin_or_unpin(state, headers, method, uri, id, true).await
}

/// `POST /api/v1/statuses/{id}/unpin` (spec T13).
pub async fn unpin(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    pin_or_unpin(state, headers, method, uri, id, false).await
}

async fn pin_or_unpin(
    state: AppState,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    id: String,
    pinning: bool,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let user = match signed_in(&state, &headers, &method, &uri, "write:accounts").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(&state, Some(&user));
    let (owner, iri, note) = match resolve_status(&state, &mut renderer, &id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    if owner.id != user.id {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Someone else's post cannot be pinned",
        );
    }
    if pinning && translate::visibility_of(&note) == "direct" {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Direct posts cannot be pinned",
        );
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let root = social::root_of(&state, &user);
    let key = status_id::ulid_of(&iri).unwrap_or_default().to_string();
    let now = social::now_stamp();
    let outcome = pod.write(|w| {
        let mut settings = social::mastodon_settings(w, &root);
        let before = settings.pins.clone();
        // A deleted note's pin is dropped on the next pin write (spec T13).
        settings
            .pins
            .retain(|pin| brolly_store::collection::read_record(w, &pin.status).is_some());
        let pinned = settings.pins.iter().any(|pin| pin.status == iri);
        if pinning && !pinned {
            if settings.pins.len() >= instance::MAX_PINNED_STATUSES {
                return Ok(PinOutcome::Full);
            }
            settings.pins.insert(
                0,
                Pin {
                    key: key.clone(),
                    status: iri.clone(),
                    created: now.clone(),
                },
            );
        } else if !pinning {
            settings.pins.retain(|pin| pin.status != iri);
        }
        if settings.pins != before {
            social::write_mastodon_settings(w, &root, &settings)?;
        }
        Ok(PinOutcome::Done)
    });
    match outcome {
        Ok(PinOutcome::Done) => {}
        Ok(PinOutcome::Full) => {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Validation failed: You have already pinned the maximum number of posts",
            );
        }
        Err(e) => {
            tracing::error!(error = %e, "pin write failed");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong. Try again.",
            );
        }
    }
    let mut renderer = Renderer::new(&state, Some(&user));
    answer(&mut renderer, &owner, &note).await
}

#[derive(Deserialize, Default)]
pub struct PageQuery {
    limit: Option<usize>,
    max_id: Option<String>,
    since_id: Option<String>,
}

/// `GET /api/v1/statuses/{id}/favourited_by` (spec T3).
pub async fn favourited_by(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    who_did(
        state,
        headers,
        method,
        uri,
        id,
        query,
        "Like",
        "favourited_by",
    )
    .await
}

/// `GET /api/v1/statuses/{id}/reblogged_by` (spec T3).
pub async fn reblogged_by(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    Query(query): Query<PageQuery>,
) -> Response {
    who_did(
        state,
        headers,
        method,
        uri,
        id,
        query,
        "Announce",
        "reblogged_by",
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn who_did(
    state: AppState,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    id: String,
    query: PageQuery,
    kind: &str,
    list: &str,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let viewer = match maybe_signed_in(&state, &headers, &method, &uri, None).await {
        Ok(viewer) => viewer,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(&state, viewer.as_ref());
    let (owner, iri, _) = match resolve_status(&state, &mut renderer, &id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let limit = query.limit.unwrap_or(40).clamp(1, 80);
    // The actors, newest first, bound before any await.
    let entries: Vec<(String, String)> = {
        let Ok(pod) = state.stores.pod(owner.id) else {
            return not_found();
        };
        let read = pod.read_store();
        let inbox = webid::inbox(&owner.username, &state.base_domain);
        brolly_store::collection::by_object(&read, &inbox, &[kind], &iri)
            .into_iter()
            .filter(|e| query.max_id.as_ref().is_none_or(|m| e.received_at < *m))
            .filter(|e| query.since_id.as_ref().is_none_or(|s| e.received_at > *s))
            .filter_map(|e| {
                let record = brolly_store::collection::read_record(&read, &e.activity)?;
                Some((record["actor"].as_str()?.to_string(), e.received_at))
            })
            .collect()
    };
    let mut accounts = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut last = None;
    for (actor, received) in entries {
        if accounts.len() == limit {
            break;
        }
        last = Some(received);
        if !seen.insert(actor.clone()) {
            continue;
        }
        if renderer.blocked(&actor).await {
            continue;
        }
        if let Some(author) = renderer.author(&actor).await {
            accounts.push(translate::account(&author, &state.base_domain));
        }
    }
    let next = (accounts.len() == limit).then(|| {
        format!(
            "https://{}/api/v1/statuses/{id}/{list}?limit={limit}&max_id={}",
            state.base_domain,
            last.unwrap_or_default()
        )
    });
    with_links(Json(accounts).into_response(), next, None)
}

/// `GET /api/v1/favourites` (spec T3). Off: the old stub, behind the same
/// host and credential checks the stub made.
pub async fn favourites(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<PageQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !state.mastodon_tier_1 {
        return stub(instance::FAVOURITES_OFF);
    }
    if !oauth::has_scope(&grant.scopes, "read:favourites") {
        return error(StatusCode::FORBIDDEN, "This action requires read scope");
    }
    let limit = crate::mastodon_api::page_limit(query.limit);
    let likes: Vec<(String, String)> = {
        let Ok(pod) = state.stores.pod(user.id) else {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
        };
        let read = pod.read_store();
        let outbox = webid::outbox(&user.username, &state.base_domain);
        brolly_store::collection::timeline(
            &read,
            &outbox,
            &["Like"],
            limit,
            query.max_id.as_deref(),
        )
        .into_iter()
        .filter_map(|e| {
            let record = brolly_store::collection::read_record(&read, &e.activity)?;
            Some((record["object"].as_str()?.to_string(), e.received_at))
        })
        .collect()
    };
    let full = likes.len() == limit;
    let last = likes.last().map(|(_, received)| received.clone());
    let mut renderer = Renderer::new(&state, Some(&user));
    let mut statuses = Vec::new();
    for (target, _) in likes {
        if let Some((owner, note)) = renderer.readable(&target).await {
            let author = renderer.author_of_user(&owner).await;
            if let Some(status) = renderer.status(&note, &author).await {
                statuses.push(status);
            }
        }
    }
    let next = full.then(|| {
        format!(
            "https://{}/api/v1/favourites?limit={limit}&max_id={}",
            state.base_domain,
            last.unwrap_or_default()
        )
    });
    with_links(Json(statuses).into_response(), next, None)
}

/// `GET /api/v1/featured_tags` (spec T14) with Tier 2 off: clients call it
/// on profile load. Empty with Tier 1 on, the wildcard's 404 off. Tier 2's
/// answer is `mastodon_tier_2::own_featured_tags`.
pub(crate) async fn own_featured_tags_tier_1(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(state, headers) {
        return not_found();
    }
    if let Err(refused) = authenticated(state, headers, method, uri).await {
        return refused;
    }
    stub("[]")
}

/// `GET /api/v1/accounts/{id}/featured_tags` (spec T14), public: as above.
pub(crate) async fn account_featured_tags_tier_1(
    state: &AppState,
    headers: &HeaderMap,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(state, headers) {
        return not_found();
    }
    stub("[]")
}

#[derive(Deserialize, Default)]
pub struct TagQuery {
    limit: Option<usize>,
    max_id: Option<String>,
    only_media: Option<String>,
}

fn truthy(value: Option<&str>) -> bool {
    matches!(value, Some("true" | "1" | "on"))
}

/// The `published` of the note a status id names, as the tag timeline's
/// cursor.
pub(crate) async fn published_of(state: &AppState, id: &str) -> Option<String> {
    let (note_id, owner) = status_id::decode(id)?;
    let owner = db::find_by_id(&state.pool, owner).await.ok().flatten()?;
    let iri = status_id::note_iri(&note_id, &owner.username, &state.base_domain);
    let pod = state.stores.pod(owner.id).ok()?;
    let note = brolly_store::collection::read_record(&pod.read_store(), &iri)?;
    note["published"].as_str().map(str::to_string)
}

/// `GET /api/v1/timelines/tag/{hashtag}` (spec T6): public notes carrying
/// the tag, newest first, from the index; each page dereferenced from its
/// authors' pods.
pub async fn tag_timeline(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(hashtag): Path<String>,
    Query(query): Query<TagQuery>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let viewer = match maybe_signed_in(&state, &headers, &method, &uri, None).await {
        Ok(viewer) => viewer,
        Err(refused) => return refused,
    };
    let tag = brolly_mastodon::mention::tag_name(&hashtag);
    let limit = crate::mastodon_api::page_limit(query.limit);
    let before = match query.max_id.as_deref() {
        Some(id) => match published_of(&state, id).await {
            Some(published) => Some(published),
            None => return Json(Vec::<Value>::new()).into_response(),
        },
        None => None,
    };
    let only_media = truthy(query.only_media.as_deref());
    // With only_media, read a wider window so a page of media posts fills.
    let window = if only_media { limit * 4 } else { limit };
    let iris = brolly_store::index::public_note_iris_tagged(
        state.stores.instance(),
        &tag,
        window,
        before.as_deref(),
    );
    let mut renderer = Renderer::new(&state, viewer.as_ref()).in_context("public");
    let limits = crate::moderation::limit_filter(&state, viewer.as_ref()).await;
    let mut statuses = Vec::new();
    for (iri, _) in iris {
        if statuses.len() == limit {
            break;
        }
        let Some((owner, note)) = renderer.readable(&iri).await else {
            continue;
        };
        // A limited account stays off the tag timeline for those who don't
        // follow it (spec 2026-12-18, M6).
        if limits.hides(&webid::actor(&owner.username, &state.base_domain)) {
            continue;
        }
        if only_media && note["attachment"].as_array().is_none_or(Vec::is_empty) {
            continue;
        }
        if renderer.muted(&webid::actor(&owner.username, &state.base_domain)) {
            continue;
        }
        let author = renderer.author_of_user(&owner).await;
        if let Some(status) = renderer.status(&note, &author).await {
            statuses.push(status);
        }
    }
    let next = (statuses.len() == limit)
        .then(|| {
            statuses
                .last()
                .and_then(|s| s["id"].as_str().map(str::to_string))
        })
        .flatten()
        .map(|last| {
            format!(
                "https://{}/api/v1/timelines/tag/{tag}?limit={limit}&max_id={last}",
                state.base_domain
            )
        });
    with_links(Json(statuses).into_response(), next, None)
}

/// How far a thread is followed (spec T5).
const MAX_ANCESTORS: usize = 40;
const MAX_DESCENDANTS: usize = 200;
const MAX_DEPTH: usize = 20;

/// `GET /api/v1/statuses/{id}/context` (spec T5): ancestors oldest first,
/// descendants depth-first, each read-checked for the viewer.
pub async fn context(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let viewer = match maybe_signed_in(&state, &headers, &method, &uri, Some("read:statuses")).await
    {
        Ok(viewer) => viewer,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(&state, viewer.as_ref()).in_context("thread");
    let (_, iri, note) = match resolve_status(&state, &mut renderer, &id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };

    // Up, stopping at the first gap: missing, remote or unreadable.
    let mut ancestors = Vec::new();
    let mut parent = note["inReplyTo"].as_str().map(str::to_string);
    while let Some(up) = parent.take() {
        if ancestors.len() == MAX_ANCESTORS {
            break;
        }
        let Some((owner, parent_note)) = renderer.readable(&up).await else {
            break;
        };
        parent = parent_note["inReplyTo"].as_str().map(str::to_string);
        ancestors.push((owner, parent_note));
    }
    ancestors.reverse();

    // Down, depth-first, each reply after its parent, siblings by date.
    let mut descendants = Vec::new();
    let mut seen = std::collections::HashSet::from([iri.clone()]);
    let mut stack = Vec::new();
    push_replies(&state, &mut renderer, &iri, 1, &mut seen, &mut stack).await;
    while let Some((at, owner, reply, depth)) = stack.pop() {
        if descendants.len() >= MAX_DESCENDANTS {
            break;
        }
        descendants.push((owner, reply));
        if depth < MAX_DEPTH {
            push_replies(&state, &mut renderer, &at, depth + 1, &mut seen, &mut stack).await;
        }
    }

    let mut rendered_ancestors = Vec::new();
    for (owner, note) in ancestors {
        let author = renderer.author_of_user(&owner).await;
        if let Some(status) = renderer.status(&note, &author).await {
            rendered_ancestors.push(status);
        }
    }
    let mut rendered_descendants = Vec::new();
    for (owner, note) in descendants {
        let author = renderer.author_of_user(&owner).await;
        if let Some(status) = renderer.status(&note, &author).await {
            rendered_descendants.push(status);
        }
    }
    Json(json!({"ancestors": rendered_ancestors, "descendants": rendered_descendants}))
        .into_response()
}

type Pending = (String, User, Value, usize);

/// Push the readable replies to `parent` onto the walk, newest first, so the
/// oldest is taken next.
async fn push_replies(
    state: &AppState,
    renderer: &mut Renderer<'_>,
    parent: &str,
    depth: usize,
    seen: &mut std::collections::HashSet<String>,
    stack: &mut Vec<Pending>,
) {
    let replies = brolly_store::index::replies_of(state.stores.instance(), parent);
    let mut children = Vec::new();
    for reply in replies {
        if !seen.insert(reply.clone()) {
            continue;
        }
        if let Some((owner, note)) = renderer.readable(&reply).await {
            children.push((reply, owner, note, depth));
        }
    }
    children.sort_by(|a, b| {
        b.2["published"]
            .as_str()
            .unwrap_or_default()
            .cmp(a.2["published"].as_str().unwrap_or_default())
    });
    stack.extend(children);
}

#[derive(Deserialize, Default)]
pub struct AccountStatusesQuery {
    limit: Option<usize>,
    max_id: Option<String>,
    since_id: Option<String>,
    min_id: Option<String>,
    exclude_replies: Option<String>,
    exclude_reblogs: Option<String>,
    only_media: Option<String>,
    pinned: Option<String>,
    tagged: Option<String>,
}

/// How far back a profile's paging cursor is looked up.
const PROFILE_WINDOW: usize = 1000;

/// `GET /api/v1/accounts/{id}/statuses` (spec T7): the member's posts and
/// boosts from their outbox, newest first, each read-checked for the viewer.
pub async fn account_statuses(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    Query(query): Query<AccountStatusesQuery>,
) -> Response {
    if !state.mastodon_tier_1 || wrong_host(&state, &headers) {
        return not_found();
    }
    let viewer = match maybe_signed_in(&state, &headers, &method, &uri, Some("read:statuses")).await
    {
        Ok(viewer) => viewer,
        Err(refused) => return refused,
    };
    let Some(owner) = crate::mastodon_api::member(&state, &id).await else {
        return not_found();
    };
    let Ok(pod) = state.stores.pod(owner.id) else {
        return not_found();
    };
    let mut renderer = Renderer::new(&state, viewer.as_ref()).in_context("account");
    // A block either way empties the list (spec T11).
    if renderer
        .blocked(&webid::actor(&owner.username, &state.base_domain))
        .await
    {
        return Json(Vec::<Value>::new()).into_response();
    }

    if truthy(query.pinned.as_deref()) {
        let pins = {
            let root = social::root_of(&state, &owner);
            social::mastodon_settings(&pod.read_store(), &root).pins
        };
        let mut statuses = Vec::new();
        for pin in pins {
            if let Some((owner, note)) = renderer.readable(&pin.status).await {
                let author = renderer.author_of_user(&owner).await;
                if let Some(status) = renderer.status(&note, &author).await {
                    statuses.push(status);
                }
            }
        }
        return Json(statuses).into_response();
    }

    let limit = crate::mastodon_api::page_limit(query.limit);
    let outbox = webid::outbox(&owner.username, &state.base_domain);
    let own_base = format!("https://{}.{}/", owner.username, state.base_domain);
    let tagged = query
        .tagged
        .as_deref()
        .map(brolly_mastodon::mention::tag_name);
    let exclude_replies = truthy(query.exclude_replies.as_deref());
    let exclude_reblogs = truthy(query.exclude_reblogs.as_deref());
    let only_media = truthy(query.only_media.as_deref());
    let rows = {
        let read = pod.read_store();
        let window =
            brolly_mastodon::timeline::home_with(&read, &outbox, PROFILE_WINDOW, None, true);
        let upper = match query.max_id.as_deref() {
            Some(max_id) => match crate::mastodon_api::cursor_for(&window, max_id) {
                Some(cursor) => Some(cursor),
                None => return Json(Vec::<Value>::new()).into_response(),
            },
            None => None,
        };
        let lower = query
            .min_id
            .as_deref()
            .or(query.since_id.as_deref())
            .and_then(|id| crate::mastodon_api::cursor_for(&window, id));
        window
            .into_iter()
            .filter(|row| upper.as_ref().is_none_or(|u| row.cursor < *u))
            .filter(|row| lower.as_ref().is_none_or(|l| row.cursor > *l))
            .filter(|row| {
                if row.boost_of.is_some() {
                    return !exclude_reblogs && !only_media && tagged.is_none();
                }
                let note = &row.note;
                if exclude_replies
                    && let Some(parent) = note["inReplyTo"].as_str()
                    && !parent.starts_with(&own_base)
                {
                    return false;
                }
                if only_media && note["attachment"].as_array().is_none_or(Vec::is_empty) {
                    return false;
                }
                if let Some(tag) = &tagged {
                    let has = note["tag"].as_array().into_iter().flatten().any(|t| {
                        t["type"] == "Hashtag"
                            && t["name"]
                                .as_str()
                                .is_some_and(|n| brolly_mastodon::mention::tag_name(n) == *tag)
                    });
                    if !has {
                        return false;
                    }
                }
                true
            })
            .collect::<Vec<_>>()
    };
    // `min_id` pages forward: the oldest rows newer than it, taken from the
    // old end and answered newest first.
    let forward = query.min_id.is_some();
    let rows: Vec<_> = if forward {
        rows.into_iter().rev().collect()
    } else {
        rows
    };

    let mut statuses = Vec::new();
    for row in rows {
        if statuses.len() == limit {
            break;
        }
        let status = if row.boost_of.is_some() {
            let Some(activity_iri) = row.activity["id"].as_str() else {
                continue;
            };
            if !social::can_read(
                &state,
                &owner,
                &pod,
                renderer.viewer(),
                activity_iri,
                &row.activity,
            ) {
                continue;
            }
            renderer.row(&row).await
        } else {
            let Some(iri) = row.note["id"].as_str() else {
                continue;
            };
            match renderer.readable(iri).await {
                Some((owner, note)) => {
                    let author = renderer.author_of_user(&owner).await;
                    renderer.status(&note, &author).await
                }
                None => None,
            }
        };
        if let Some(status) = status {
            statuses.push(status);
        }
    }
    if forward {
        statuses.reverse();
    }
    let base = format!(
        "https://{}/api/v1/accounts/{id}/statuses?limit={limit}",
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
