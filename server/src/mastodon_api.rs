//! The Mastodon Client API.
//!
//! **Everything under `/api/` answers JSON, including its failures.** The
//! predecessor let unmatched `/api/v*` paths fall through to the Solid/LDP
//! router, so a client polling an endpoint we had not built got RDF or an HTML
//! error page back. Clients cannot parse that; they surface it as an
//! unexplained failure, and the member sees a broken tab with no reason.
//!
//! The catch-all is mounted as a wildcard route rather than as the app's
//! fallback, because the app's fallback belongs to the pod's default-deny
//! (ADR 0010). Axum matches literal segments before wildcards, so this cannot
//! shadow a real endpoint — a test asserts it anyway, since "cannot shadow" is
//! exactly the kind of claim that stops being true.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use brolly_activitypub::follows::{self, Role};
use brolly_identity::db::{self, User};
use brolly_identity::{Via, extract, webid};
use brolly_mastodon::oauth::Grant;
use brolly_mastodon::{compose, instance, oauth, status_id, timeline, translate};
use brolly_store::StoreError;
use brolly_store::resources::{Pod, PodRead};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;

/// Default and maximum page sizes, matching Mastodon's.
pub(crate) const DEFAULT_LIMIT: usize = 20;
pub(crate) const MAX_LIMIT: usize = 40;

pub(crate) fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(instance::error(message))).into_response()
}

/// Mastodon's own 404 body, used everywhere a record is missing.
pub(crate) fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "Record not found")
}

pub(crate) fn unauthorized() -> Response {
    error(
        StatusCode::UNAUTHORIZED,
        "The access token is invalid or expired",
    )
}

fn host_of(headers: &HeaderMap) -> &str {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
}

/// The Client API is apex-only, like the OAuth surface it authenticates with.
pub(crate) fn wrong_host(state: &AppState, headers: &HeaderMap) -> bool {
    extract::subdomain_user(host_of(headers), &state.base_domain).is_some()
}

/// What a verified Solid session may do here: everything a Mastodon app
/// granted every scope could (ADR 0025). One sign-in is the decision; a
/// narrower grant would make the member log in twice for the same account.
const SOLID_SCOPES: &str = "read write follow push";
/// Stands in for the Mastodon app a bearer grant names.
const SOLID_CLIENT: &str = "solid-oidc";

/// Resolve the request's credential to the member holding it, with the
/// grant it acts under and the scheme it came by.
///
/// A Mastodon bearer token, as before; or a DPoP-bound Solid-OIDC token with
/// its proof, verified by `pod::solid_member`, for a **local, active member**
/// only. A linked or foreign WebID verifies there as a remote subject with no
/// account here, and is refused: the social surface acts *as* an account.
///
/// The refusal is the answer to send. A bearer token, or no credential, gets
/// Mastodon's JSON 401, as Mastodon clients expect. A Solid credential gets
/// the pod's answer for the same failure (H2, H3): a `DPoP` challenge naming
/// the token or the proof, or a 500 when the failure was ours.
///
/// Credential parsing goes through `identity::extract` — the only place in the
/// workspace permitted to read an `Authorization` header, enforced by
/// `tests/architecture.rs`.
pub(crate) async fn authenticated(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
) -> Result<(User, Grant, Via), Response> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok());
    match extract::credential(authorization, None) {
        Some(brolly_identity::Credential::Bearer(token)) => {
            let grant = oauth::verify_token(&state.pool, &token)
                .await
                .ok()
                .flatten()
                .ok_or_else(unauthorized)?;
            match db::find_by_id(&state.pool, grant.user_id).await {
                Ok(Some(user)) if user.is_active() => Ok((user, grant, Via::MastodonBearer)),
                _ => Err(unauthorized()),
            }
        }
        Some(brolly_identity::Credential::Dpop { .. }) => {
            // The proof's `htu` is the apex URL without its query (RFC 9449
            // §4.3): the Client API is apex-only (`wrong_host`).
            let apex = format!("https://{}", state.base_domain);
            let url = format!("{apex}{}", uri.path());
            let user = crate::pod::solid_member(state, headers, method, &url)
                .await
                .map_err(|refused| crate::pod::unauthorized(refused, &apex))?;
            let grant = Grant {
                user_id: user.id,
                client_id: SOLID_CLIENT.to_string(),
                scopes: SOLID_SCOPES.to_string(),
            };
            Ok((user, grant, Via::SolidDpop))
        }
        _ => Err(unauthorized()),
    }
}

/// The credential, if the request carries one, for an endpoint a stranger
/// may also call (spec U1).
///
/// No `Authorization` header is anonymous: `Ok(None)`. A credential that is
/// presented and fails is refused exactly as [`authenticated`] refuses it,
/// never quietly downgraded: a client whose token expired should learn so.
pub(crate) async fn optional_viewer(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
) -> Result<Option<(User, Grant, Via)>, Response> {
    if !headers.contains_key(header::AUTHORIZATION) {
        return Ok(None);
    }
    authenticated(state, headers, method, uri).await.map(Some)
}

/// Build the `Author` the translation layer needs.
pub(crate) async fn author_for(state: &AppState, user: &User) -> translate::Author {
    // The depiction is read beside the profile's own fields (spec 4, H6): it
    // is member data the profile form does not own, so it never rides in
    // `Profile` — and the one read of the pod covers both.
    let (profile, depiction) = match state.stores.pod(user.id) {
        Ok(pod) => {
            let read = pod.read_store();
            let webid = webid::webid(&user.username, &state.base_domain);
            let document = webid::profile_document(&user.username, &state.base_domain);
            (
                brolly_solid::profile::read(&read, &webid, &document),
                brolly_solid::profile::depiction(&read, &webid, &document),
            )
        }
        Err(_) => (brolly_solid::profile::Profile::blank(), None),
    };
    translate::Author {
        user_id: user.id,
        username: user.username.clone(),
        display_name: profile.display_name,
        bio: profile.bio,
        // Read, not hardcoded. These were accepted and ignored before, so an
        // account that said it was locked rendered as locked and behaved as
        // open.
        locked: profile.locked,
        bot: profile.bot,
        discoverable: profile.discoverable,
        created_at: String::new(),
        // H6: emitted with no access check — the IRI is a pointer, not bytes,
        // and the bytes stay WAC-guarded at their own address.
        avatar: depiction,
    }
}

/// The username behind an actor IRI, if it is one of ours.
pub(crate) fn local_username(state: &AppState, actor: &str) -> Option<String> {
    // An actor IRI is `https://<user>.<base>/actor`; the WebID helper already
    // knows how to read a username out of one of ours, and returns None for
    // anything remote.
    actor
        .strip_suffix("/actor")
        .map(|base| format!("{base}/profile#me"))
        .and_then(|webid| webid::local_username(&webid, &state.base_domain))
}

/// Resolve an actor IRI to a local member, if it is one.
pub(crate) async fn local_author(state: &AppState, actor: &str) -> Option<translate::Author> {
    let username = local_username(state, actor)?;
    // The public timeline is unauthenticated, and this is where each note's
    // author is resolved for it — a disabled account's posts must vanish
    // here, since nothing upstream of this filters by status.
    let user = db::find_by_username(&state.pool, &username)
        .await
        .ok()
        .flatten()
        .filter(User::is_active)?;
    Some(author_for(state, &user).await)
}

// --- instance ------------------------------------------------------------------

async fn counts(state: &AppState) -> (i64, i64) {
    let users = sqlx::query_as::<_, (i64,)>("SELECT count(*) FROM users WHERE status = 'active'")
        .fetch_one(&state.pool)
        .await
        .map(|(n,)| n)
        .unwrap_or_default();
    let posts = brolly_store::index::count_notes(state.stores.instance()).unwrap_or_default();
    (users, posts)
}

pub async fn instance_v1(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (users, posts) = counts(&state).await;
    Json(instance::instance_v1(
        &state.base_domain,
        &state.instance_name,
        &state.instance_description,
        users,
        posts,
    ))
    .into_response()
}

pub async fn instance_v2(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (users, posts) = counts(&state).await;
    Json(instance::instance_v2(
        &state.base_domain,
        &state.instance_name,
        &state.instance_description,
        users,
        posts,
    ))
    .into_response()
}

// --- accounts ------------------------------------------------------------------

pub async fn verify_credentials(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, _, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    let author = author_for(&state, &user).await;
    let mut account = translate::account(&author, &state.base_domain);
    // `source` appears only on your own account, and clients read it to
    // populate the preferences panel.
    account["source"] = json!({
        "privacy": "public",
        "sensitive": false,
        "language": Value::Null,
        "note": account["note"].clone(),
        "fields": [],
    });
    Json(account).into_response()
}

pub async fn account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let Some(user_id) = translate::account_id_to_uuid(&id) else {
        return not_found();
    };
    match db::find_by_id(&state.pool, user_id).await {
        Ok(Some(user)) if user.is_active() => {
            let author = author_for(&state, &user).await;
            Json(translate::account(&author, &state.base_domain)).into_response()
        }
        _ => not_found(),
    }
}

/// Pull a repeated query parameter out of a raw query string.
///
/// Clients send `id[]=a&id[]=b`, and some send `id=a&id=b`. Neither folds into
/// a `Vec` through `serde_urlencoded`, which is what axum's `Query` uses — the
/// bracket form is a *different key*, and the bare form keeps only one value.
/// So the query is parsed directly and both spellings are accepted.
pub(crate) fn repeated(query: Option<&str>, name: &str) -> Vec<String> {
    let bracketed = format!("{name}[]");
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == name || *key == bracketed)
        .map(|(_, value)| value.into_owned())
        .collect()
}

/// The user an account id names, whatever their status.
async fn account_user(state: &AppState, id: &str) -> Option<User> {
    let uuid = translate::account_id_to_uuid(id)?;
    db::find_by_id(&state.pool, uuid).await.ok().flatten()
}

/// The active member an account id names. A disabled account answers as one
/// that isn't there, as it does everywhere else on the Client API.
pub(crate) async fn member(state: &AppState, id: &str) -> Option<User> {
    account_user(state, id).await.filter(User::is_active)
}

/// Mastodon's Relationship entity between `viewer` and `other`, read from the
/// viewer's own #social graph in `pod`: their pod is the source of truth for
/// whom they follow, who follows them, and what is waiting either way (BR3).
/// `other_id` is echoed as the client sent it; with no `other`, or no pod,
/// every field is false.
pub(crate) fn relationship(
    state: &AppState,
    viewer: &User,
    pod: Option<&Pod>,
    other_id: &str,
    other: Option<&User>,
) -> Value {
    let (following, followed_by, requested, requested_by) = match (other, pod) {
        (Some(other), Some(pod)) => {
            let read = pod.read_store();
            let me = webid::actor(&viewer.username, &state.base_domain);
            let them = webid::actor(&other.username, &state.base_domain);
            let has = |role| follows::edge(&read, &me, role, &them).is_some();
            (
                has(Role::Following),
                has(Role::Follower),
                has(Role::Requested),
                has(Role::Pending),
            )
        }
        _ => (false, false, false, false),
    };
    json!({
        "id": other_id,
        "following": following,
        "showing_reblogs": following,
        "notifying": false,
        "followed_by": followed_by,
        "blocking": false,
        "blocked_by": false,
        "muting": false,
        "muting_notifications": false,
        "requested": requested,
        "requested_by": requested_by,
        "domain_blocking": false,
        "endorsed": false,
        "note": "",
    })
}

/// `GET /api/v1/accounts/relationships`
///
/// Clients call this constantly — every profile view, and every timeline render
/// that shows a follow button. The predecessor had it missing entirely, so it
/// hit the JSON-404 catch-all and every follow button rendered in the wrong
/// state until the member interacted with it.
pub async fn relationships(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, _, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };

    // An id that names no active member answers the empty relationship, as
    // Mastodon does for an account you have nothing to do with. The viewer's
    // pod is opened once, for every id.
    let pod = state.stores.pod(user.id).ok();
    let mut relationships = Vec::new();
    for id in repeated(query.as_deref(), "id") {
        let other = member(&state, &id).await;
        relationships.push(relationship(
            &state,
            &user,
            pod.as_deref(),
            &id,
            other.as_ref(),
        ));
    }
    Json(relationships).into_response()
}

#[derive(Deserialize)]
pub struct LookupQuery {
    acct: String,
}

/// `GET /api/v1/accounts/lookup?acct=` — public, as Mastodon's is: the
/// handle is already public through WebFinger. `name`, `@name` or
/// `name@{base_domain}` finds a local active member; a remote handle is a
/// 404 until the instance federates.
pub async fn lookup_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<LookupQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let acct = q.acct.trim_start_matches('@');
    let username = match acct.split_once('@') {
        Some((name, host)) if host.eq_ignore_ascii_case(&state.base_domain) => name,
        Some(_) => return not_found(),
        None => acct,
    };
    match db::find_by_username(&state.pool, username).await {
        Ok(Some(user)) if user.is_active() => Json(translate::account(
            &author_for(&state, &user).await,
            &state.base_domain,
        ))
        .into_response(),
        _ => not_found(),
    }
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    limit: Option<usize>,
    max_id: Option<usize>,
}

/// Default and maximum page sizes for the follow lists, matching Mastodon's.
const LIST_DEFAULT: usize = 40;
const LIST_MAX: usize = 80;

/// `GET /api/v1/accounts/{id}/followers` and `/following` — public, as the
/// actor's collections are. Newest first; `max_id` is an offset into that
/// list, opaque to clients, which follow the `Link` header's `next`.
async fn follow_list(
    state: &AppState,
    headers: &HeaderMap,
    id: &str,
    q: ListQuery,
    role: Role,
    list: &str,
) -> Response {
    if wrong_host(state, headers) {
        return not_found();
    }
    let Some(user) = member(state, id).await else {
        return not_found();
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let me = webid::actor(&user.username, &state.base_domain);
    // Bound before the loop, so no read of the pod is held across its awaits.
    let all = follows::edges(&pod.read_store(), &me, role);
    let limit = q.limit.unwrap_or(LIST_DEFAULT).clamp(1, LIST_MAX);
    let start = q.max_id.unwrap_or(0).min(all.len());
    let mut accounts = Vec::new();
    for edge in all.iter().skip(start).take(limit) {
        if let Some(author) = local_author(state, &edge.actor).await {
            accounts.push(translate::account(&author, &state.base_domain));
        }
    }
    let mut response = Json(accounts).into_response();
    let next = start + limit;
    if next < all.len() {
        let link = format!(
            "<https://{}/api/v1/accounts/{id}/{list}?limit={limit}&max_id={next}>; rel=\"next\"",
            state.base_domain
        );
        if let Ok(value) = header::HeaderValue::from_str(&link) {
            response.headers_mut().insert(header::LINK, value);
        }
    }
    response
}

/// `GET /api/v1/accounts/{id}/followers` — who follows the member, as their
/// `/followers` collection publishes it. A request still waiting is not a
/// follower, and a disabled member is not listed.
pub async fn account_followers(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ListQuery>,
) -> Response {
    follow_list(&state, &headers, &id, q, Role::Follower, "followers").await
}

/// `GET /api/v1/accounts/{id}/following` — whom the member follows. A follow
/// still waiting on approval is not listed until it is accepted.
pub async fn account_following(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<ListQuery>,
) -> Response {
    follow_list(&state, &headers, &id, q, Role::Following, "following").await
}

/// `POST /api/v1/accounts/{id}/follow` — publish a Follow from the viewer's
/// outbox, through the one delivery path. Following someone you already
/// follow, or have asked to, sends nothing new.
pub async fn follow_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    follow_or_unfollow(&state, &headers, &method, &uri, &id, true).await
}

/// `POST /api/v1/accounts/{id}/unfollow` — Undo the Follow behind the
/// viewer's edge (following or requested), named by the id the edge kept.
pub async fn unfollow_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    follow_or_unfollow(&state, &headers, &method, &uri, &id, false).await
}

/// Follow or unfollow, as the viewer: one `Follow` or `Undo`, published from
/// their outbox like any other activity, so both sides change the way they
/// would for a client of the outbox (BR2). Answers the Relationship as it
/// stands after, which is what a Mastodon app redraws its button from: a
/// locked account answers `requested`, not `following`.
async fn follow_or_unfollow(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    id: &str,
    follow: bool,
) -> Response {
    if wrong_host(state, headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(state, headers, method, uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:follows") {
        return error(StatusCode::FORBIDDEN, "This action requires follow scope");
    }
    // A disabled account can't be followed, but can be unfollowed: the
    // viewer's side is theirs to clear, whatever became of the other.
    let Some(target) = account_user(state, id)
        .await
        .filter(|target| !follow || target.is_active())
    else {
        return not_found();
    };
    if target.id == user.id {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "You can't follow yourself",
        );
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let me = webid::actor(&user.username, &state.base_domain);
    let them = webid::actor(&target.username, &state.base_domain);
    let (following, requested) = {
        let read = pod.read_store();
        (
            follows::edge(&read, &me, Role::Following, &them),
            follows::edge(&read, &me, Role::Requested, &them),
        )
    };

    // A follow recorded before BR5 kept no Follow, so there is nothing to
    // Undo: both sides are dropped directly, each in its own pod.
    let legacy = !follow
        && following
            .as_ref()
            .or(requested.as_ref())
            .is_some_and(|e| e.via.is_none());
    if legacy {
        let mine = pod.write(|w| {
            follows::remove(w, &me, Role::Following, &them)?;
            follows::remove(w, &me, Role::Requested, &them)
        });
        let theirs = state.stores.pod(target.id).map(|theirs| {
            theirs.write(|w| {
                follows::remove(w, &them, Role::Follower, &me)?;
                follows::remove(w, &them, Role::Pending, &me)
            })
        });
        if let Err(e) = mine.and(theirs.and_then(|written| written)) {
            tracing::error!(error = %e, "dropping a legacy follow failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
        return Json(relationship(state, &user, Some(&pod), id, Some(&target))).into_response();
    }

    let activity = if follow {
        (following.is_none() && requested.is_none())
            .then(|| json!({"type": "Follow", "object": them}))
    } else {
        following
            .or(requested)
            .and_then(|e| e.via)
            .map(|via| json!({"type": "Undo", "object": via}))
    };
    if let Some(body) = activity {
        let base = format!("https://{}.{}", user.username, state.base_domain);
        let activity = crate::outbox::as_activity_now(&body, &me, &base);
        if let Err(e) = crate::outbox::deliver(state, &user, &me, &activity).await {
            tracing::error!(error = ?e, "delivering the {} failed", body["type"]);
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Delivery failed");
        }
    }
    Json(relationship(state, &user, Some(&pod), id, Some(&target))).into_response()
}

// --- timelines -----------------------------------------------------------------

#[derive(Deserialize, Default)]
pub struct TimelineQuery {
    limit: Option<usize>,
    max_id: Option<String>,
}

pub(crate) fn page_limit(requested: Option<usize>) -> usize {
    requested.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT)
}

/// `GET /api/v1/timelines/home` — the viewer's own inbox (D6).
pub async fn home_timeline(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<TimelineQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "read:statuses") {
        return error(StatusCode::FORBIDDEN, "This action requires read scope");
    }

    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };

    // `max_id` is a status id; the cursor the collection pages on is receipt
    // time. Translating between them is a lookup of the row it names.
    let cursor = query.max_id.as_deref().and_then(|id| {
        let inbox = webid::inbox(&user.username, &state.base_domain);
        timeline::home(&pod.read_store(), &inbox, MAX_LIMIT * 4, None)
            .into_iter()
            .find(|row| {
                status_id::note_id_from_iri(row.note["id"].as_str().unwrap_or_default())
                    .and_then(|note| status_id::encode(note, user.id))
                    .is_some_and(|encoded| encoded == id)
            })
            .map(|row| row.cursor)
    });

    let inbox = webid::inbox(&user.username, &state.base_domain);
    let rows = timeline::home(
        &pod.read_store(),
        &inbox,
        page_limit(query.limit),
        cursor.as_deref(),
    );

    let mut statuses = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(author) = local_author(&state, &row.author_actor).await
            && let Some(status) = translate::try_status(&row.note, &author, &state.base_domain)
        {
            statuses.push(status);
        }
    }
    Json(statuses).into_response()
}

/// `GET /api/v1/timelines/public` — the server index (ADR 0005 R1).
pub async fn public_timeline(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<TimelineQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }

    let iris = match brolly_store::index::public_note_iris(
        state.stores.instance(),
        page_limit(query.limit),
        None,
    ) {
        Ok(iris) => iris,
        Err(e) => {
            tracing::error!(error = %e, "public timeline query failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Timeline unavailable");
        }
    };

    // Dereference only this page, from each author's own pod (D5).
    let mut notes = Vec::with_capacity(iris.len());
    for iri in &iris {
        notes.push(fetch_note(&state, iri).await);
    }
    let mut index = notes.into_iter();
    let rows = timeline::public(&iris, |_| index.next().flatten());

    let mut statuses = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(author) = local_author(&state, &row.author_actor).await
            && let Some(status) = translate::try_status(&row.note, &author, &state.base_domain)
        {
            statuses.push(status);
        }
    }
    Json(statuses).into_response()
}

/// Read one note out of its author's pod, given its IRI.
pub(crate) async fn fetch_note(state: &AppState, iri: &str) -> Option<Value> {
    // The host names the owner, and only a host under our base domain names
    // one of ours (spec U1, M6): splitting off the first label would read
    // `alice.elsewhere.example` as alice.
    let host = iri.strip_prefix("https://")?.split('/').next()?;
    let username = extract::subdomain_user(host, &state.base_domain)?;
    // Same reasoning as local_author: `public_note_iris` is a store-index
    // query with no notion of account status, so a disabled member's note
    // must be dropped here, at the point it is fetched by owner.
    let user = db::find_by_username(&state.pool, &username)
        .await
        .ok()
        .flatten()
        .filter(User::is_active)?;
    let pod = state.stores.pod(user.id).ok()?;
    brolly_store::collection::read_record(&pod.read_store(), iri)
}

// --- statuses ------------------------------------------------------------------

/// `GET /api/v1/statuses/{id}`
///
/// The id decodes to a note identifier and an owner, so this is a decode plus a
/// primary-key lookup — no index, no routing table (ADR 0015).
///
/// Answered only to who may read the note through the pod (spec U1): this
/// read uses the server's own handle, so the check WAC would make is made
/// here. A refusal is Mastodon's 404, never a 403 that confirms the status
/// exists. Optionally authenticated: no credential is anonymous, a failing
/// one is a 401, and a valid one without `read:statuses` reads as anonymous
/// (Mastodon needs no scope to read a public status).
pub async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let viewer = match optional_viewer(&state, &headers, &method, &uri).await {
        Ok(viewer) => viewer
            .filter(|(_, grant, _)| oauth::has_scope(&grant.scopes, "read:statuses"))
            .map(|(user, _, _)| user),
        Err(refused) => return refused,
    };
    let Some((note_id, owner)) = status_id::decode(&id) else {
        return not_found();
    };
    let Ok(Some(user)) = db::find_by_id(&state.pool, owner).await else {
        return not_found();
    };
    if !user.is_active() {
        return not_found();
    }

    let iri = status_id::note_iri(&note_id, &user.username, &state.base_domain);
    let Ok(pod) = state.stores.pod(user.id) else {
        return not_found();
    };
    let Some(note) = brolly_store::collection::read_record(&pod.read_store(), &iri) else {
        return not_found();
    };
    if !crate::social::can_read(&state, &user, &pod, viewer.as_ref(), &iri) {
        return not_found();
    }

    let author = author_for(&state, &user).await;
    match translate::try_status(&note, &author, &state.base_domain) {
        Some(status) => Json(status).into_response(),
        None => not_found(),
    }
}

// --- media ---------------------------------------------------------------------

/// Where a member's uploads live inside their pod.
fn media_iri(username: &str, base_domain: &str, id: &str) -> String {
    format!("https://{username}.{base_domain}/~/media/{id}")
}

/// Alt text, stored on the media resource itself.
///
/// It has to live somewhere the resource can be read back from *before* it is
/// attached, because `PUT /api/v1/media/{id}` is how clients set a description
/// while the composer is still open.
const ALT_TEXT: &str = "https://brolly.id/ns#altText";

/// The `Subject` a member's own API call acts as.
///
/// Built so media writes go through the same WAC evaluation as every other
/// write (§2.8: one authorization layer under every protocol). Bypassing it
/// here would make the Mastodon surface the one place authorization is not
/// checked, which is exactly the shape of the predecessor's problem.
fn subject_for(state: &AppState, user: &User, grant: &Grant, via: Via) -> brolly_identity::Subject {
    brolly_identity::Subject::local(
        user.id,
        user.did_plc.clone().unwrap_or_default(),
        webid::webid(&user.username, &state.base_domain),
        brolly_identity::Scope::parse(&grant.scopes),
        // What the grant came by, so the audit trail stays true.
        via,
    )
}

fn media_json(id: &str, url: &str, media_type: &str, description: Option<&str>) -> Value {
    let kind = match media_type.split('/').next().unwrap_or_default() {
        "image" => "image",
        "video" => "video",
        "audio" => "audio",
        _ => "unknown",
    };
    json!({
        "id": id,
        "type": kind,
        "url": url,
        "preview_url": url,
        "remote_url": Value::Null,
        "description": description,
        "blurhash": Value::Null,
        "meta": json!({}),
    })
}

/// The 413 for a multipart read that failed because the body limit was
/// exceeded (spec 4, H3) — axum's own status and text for it, via
/// `MultipartError`. `None` for every other read failure, which keep the
/// handler's existing shapes below.
fn over_limit(e: &axum::extract::multipart::MultipartError) -> Option<Response> {
    (e.status() == StatusCode::PAYLOAD_TOO_LARGE).then(|| error(e.status(), &e.body_text()))
}

/// `POST /api/v1/media` and `/api/v2/media`
pub async fn upload_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    mut multipart: axum::extract::Multipart,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, via) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:media") {
        return error(StatusCode::FORBIDDEN, "This action requires write scope");
    }

    let Ok(blobs) = state.stores.blobs(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed");
    };
    let mut staged: Option<brolly_store::blobs::Staged> = None;
    let mut unsupported: Option<String> = None;
    let mut media_type = String::new();
    let mut description: Option<String> = None;
    // The body limit (spec 4, H3) can fail at either multipart read — a
    // field's headers or its bytes — and a read that fails on it is axum's own
    // 413, caught here so it doesn't fall through to "File can't be blank"
    // below, which would answer a question the client didn't ask. Every other
    // read failure keeps the old shape: the loop ends, the 422 takes it.
    let mut refused: Option<Response> = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => {
                refused = over_limit(&e);
                break;
            }
        };
        match field.name().unwrap_or_default() {
            "file" => {
                media_type = field
                    .content_type()
                    .unwrap_or("application/octet-stream")
                    .to_string();
                // An attachment is media (ADR 0018, "Two lists, one gate"):
                // the pod's gate stores documents too, so this is the one path
                // that checks the media list on its own, now before a byte is
                // read (stage 4d, P1).
                let bare = brolly_domain::syntax::media_type_of(&media_type);
                if !brolly_domain::media::is_allowed_media_type(bare) {
                    unsupported = Some(bare.to_string());
                    break;
                }
                // The pod's quota, the same one a Solid write is held to: same
                // pod, same disk, whichever protocol wrote. Enforced as the
                // bytes arrive, with the upload limit (stage 4d, P1).
                let limits = crate::upload::Limits {
                    size: state.max_upload_bytes as u64,
                    quota_room: crate::pod::quota_room(&state, &user).await,
                };
                let chunks = futures_util::stream::unfold(field, |mut field| async move {
                    field.chunk().await.transpose().map(|chunk| (chunk, field))
                });
                match crate::upload::stream_blob(Box::pin(chunks), &blobs, limits, None, |_| Ok(()))
                    .await
                {
                    Ok(s) => staged = Some(s),
                    Err(crate::upload::UploadError::Interrupted(e)) => {
                        // Not a limit: "File can't be blank" below, as before.
                        refused = over_limit(&e);
                        break;
                    }
                    // The route's limit bounds the whole body, so it fires (as
                    // `Interrupted`, above) before the file alone can pass the
                    // same number; this is the backstop, answering the same.
                    Err(crate::upload::UploadError::TooLarge { .. }) => {
                        refused = Some(error(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            "Request payload is too large",
                        ));
                        break;
                    }
                    Err(crate::upload::UploadError::OverQuota) => {
                        refused = Some(error(
                            StatusCode::INSUFFICIENT_STORAGE,
                            "The pod is at its quota",
                        ));
                        break;
                    }
                    Err(crate::upload::UploadError::Idle) => {
                        refused = Some(error(StatusCode::REQUEST_TIMEOUT, "Upload stalled"));
                        break;
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, "media upload failed");
                        refused = Some(error(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed"));
                        break;
                    }
                }
            }
            "description" => description = field.text().await.ok(),
            _ => {}
        }
    }
    if let Some(refused) = refused {
        return refused;
    }
    // The same 415 the gate used to give, naming what was sent and what an
    // attachment may be.
    if let Some(bare_type) = unsupported {
        return error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &format!(
                "{bare_type} is not a type an attachment may be; attachments may be: {}",
                brolly_domain::media::ALLOWED_MEDIA_TYPES.join(", ")
            ),
        );
    }
    let Some(staged) = staged.filter(|s| s.byte_size() > 0) else {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: File can't be blank",
        );
    };

    let id = status_id::mint_note_id();
    let path = format!("/~/media/{id}");
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let iri = media_iri(&user.username, &state.base_domain, &id);
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let subject = subject_for(&state, &user, &grant, via);
    let alt = description.clone().filter(|d| !d.trim().is_empty());

    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };

    // The bytes are already staged; `with_placement` places them and runs the
    // write in one blocking step. The resource and its alt text commit in one
    // write, so a client never reads back an upload without the description
    // it was sent with. The multipart awaits are all behind us, so nothing
    // here holds the lock across one. A `BlobMissing` (identical bytes
    // released by a delete between the two) places again and retries, once
    // (spec 5a, R12).
    let recorded = brolly_domain::media::recorded_type(&media_type);
    let write_iri = iri.clone();
    let stored = crate::upload::with_placement(staged, user.id, move |staged| {
        let body = brolly_solid::ldp::Body::Binary(staged.meta(recorded.clone()));
        pod.write(|w| {
            // Not an HTTP precondition: this upload is a Mastodon call, not an
            // LDP one.
            brolly_solid::ldp::put_in(
                w,
                &base,
                &path,
                &subject,
                &body,
                &root,
                &brolly_solid::conditional::Preconditions::NONE,
            )
            .map_err(|e| match e {
                brolly_solid::ldp::LdpError::BlobMissing => StoreError::BlobMissing,
                e => StoreError::Backend(e.to_string()),
            })?;
            if let Some(text) = alt.as_deref() {
                w.set_description(&write_iri, &[alt_text_quad(&write_iri, text)])?;
            }
            Ok(())
        })
        .map_err(brolly_solid::ldp::LdpError::from)
    })
    .await;
    let stored = match stored {
        Ok((_staged, stored)) => stored,
        Err(e) => {
            tracing::error!(error = %e, "media upload panicked");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed");
        }
    };
    if let Err(e) = stored {
        // The allow-list refusal is the client's to fix, not ours to log: the
        // 415's body is the error's own Display, which carries the list (spec
        // 4, H2) — the same answer the LDP surface gives, in this API's own
        // error shape. A backstop; the media check above answers first.
        if let e @ brolly_solid::ldp::LdpError::ContentTypeNotAllowed(_) = &e {
            return error(StatusCode::UNSUPPORTED_MEDIA_TYPE, &e.to_string());
        }
        tracing::error!(error = %e, "media upload failed");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed");
    }

    let media_id = status_id::encode(&id, user.id).unwrap_or(id);
    (
        StatusCode::OK,
        Json(media_json(
            &media_id,
            &iri,
            &media_type,
            description.as_deref(),
        )),
    )
        .into_response()
}

/// The triple recording an upload's alt text, in its `.meta`'s graph — the
/// description is the `.meta`'s content, about the upload (spec 5d, H6),
/// which is why a member writing their own `.meta` can change it.
fn alt_text_quad(iri: &str, text: &str) -> oxigraph_model::Quad {
    use oxigraph_model::{GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, Term};
    Quad::new(
        NamedOrBlankNode::NamedNode(NamedNode::new_unchecked(iri)),
        NamedNode::new_unchecked(ALT_TEXT),
        Term::Literal(Literal::new_simple_literal(text)),
        GraphName::NamedNode(NamedNode::new_unchecked(format!("{iri}.meta"))),
    )
}

fn alt_text(pod: &impl PodRead, iri: &str) -> Option<String> {
    brolly_store::collection::literal_in(pod, iri, ALT_TEXT, &format!("{iri}.meta"))
}

/// True when a stored binary's type is one an attachment may be. The
/// recorded type may carry a `charset`, so the bare type is what is matched.
fn is_attachment_type(recorded: &str) -> bool {
    brolly_domain::media::is_allowed_media_type(brolly_domain::syntax::media_type_of(recorded))
}

/// What the Mastodon API shows of an upload.
struct Media {
    media_type: String,
    description: Option<String>,
}

/// The upload at `iri`, or `None` if there's no media there.
///
/// One snapshot. The media type comes from the pod's resource metadata, which
/// the server records and no client write reaches. Only the alt text is read
/// from the upload's `.meta` — its description, the member's to write
/// (spec 5d, H6).
///
/// A binary whose type is not media is no upload (ADR 0018): a media id is an
/// encoding, not a capability, so a member can Solid-`PUT` a document at a
/// note-shaped path under `/~/media/` and name it. Compose and the media API
/// resolve through here, and `update_media` asks the same question
/// ([`is_attachment_type`]) before it writes alt text, so an attachment is
/// media however it got there.
fn media(pod: &Pod, iri: &str) -> Result<Option<Media>, StoreError> {
    pod.read(|r| {
        let Some(blob) = r.meta(iri)?.and_then(|meta| meta.blob) else {
            return Ok(None);
        };
        if !is_attachment_type(&blob.media_type) {
            return Ok(None);
        }
        Ok(Some(Media {
            // Bare: an attachment's type is what federates, and a charset
            // is the pod's business, not the post's.
            media_type: brolly_domain::syntax::media_type_of(&blob.media_type).to_string(),
            description: alt_text(r, iri),
        }))
    })
}

/// `PUT /api/v1/media/{id}` — set or change alt text.
///
/// Works before *and* after the media is attached, because a client keeps the
/// composer open while the member types a description.
pub async fn update_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:media") {
        return error(StatusCode::FORBIDDEN, "This action requires write scope");
    }

    let Some((local_id, owner)) = status_id::decode(&id) else {
        return not_found();
    };
    // Mastodon's semantics: someone else's attachment is *not found*, not
    // forbidden — a 403 would confirm it exists.
    if owner != user.id {
        return not_found();
    }

    #[derive(Deserialize, Default)]
    struct Update {
        description: Option<String>,
    }
    let update: Update = serde_urlencoded::from_bytes(&body)
        .or_else(|_| serde_json::from_slice(&body))
        .unwrap_or_default();

    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let iri = media_iri(&user.username, &state.base_domain, &local_id);

    // Checking it's an upload and adding the alt text are one write, so the
    // upload can't be deleted in between. The description replaces whatever
    // was there and changes the version, like any other edit.
    if let Some(text) = update.description.as_deref() {
        let appended = pod.write(|w| {
            let upload = w.meta(&iri)?.and_then(|meta| meta.blob);
            if !upload.is_some_and(|blob| is_attachment_type(&blob.media_type)) {
                return Ok(false);
            }
            w.set_description(&iri, &[alt_text_quad(&iri, text)])?;
            Ok(true)
        });
        match appended {
            Ok(true) => {}
            Ok(false) => return not_found(),
            Err(e) => {
                tracing::error!(error = %e, "storing alt text failed");
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not save the description",
                );
            }
        }
    }

    match media(&pod, &iri) {
        Ok(Some(upload)) => Json(media_json(
            &id,
            &iri,
            &upload.media_type,
            upload.description.as_deref(),
        ))
        .into_response(),
        _ => not_found(),
    }
}

/// `GET /api/v1/media/{id}` — clients poll this for processing state.
pub async fn get_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, _, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    let Some((local_id, owner)) = status_id::decode(&id) else {
        return not_found();
    };
    if owner != user.id {
        return not_found();
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return not_found();
    };
    let iri = media_iri(&user.username, &state.base_domain, &local_id);
    match media(&pod, &iri) {
        Ok(Some(upload)) => Json(media_json(
            &id,
            &iri,
            &upload.media_type,
            upload.description.as_deref(),
        ))
        .into_response(),
        _ => not_found(),
    }
}

// --- composition -----------------------------------------------------------------

#[derive(Deserialize, Default)]
pub struct StatusForm {
    status: Option<String>,
    spoiler_text: Option<String>,
    sensitive: Option<bool>,
    language: Option<String>,
    visibility: Option<String>,
    in_reply_to_id: Option<String>,
}

/// `POST /api/v1/statuses`
///
/// Publishes through the *same* delivery path as the outbox. The predecessor
/// had a second fan-out here that queried a table a migration had dropped, and
/// swallowed the error — so statuses were delivered to nobody, silently.
pub async fn create_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:statuses") {
        return error(StatusCode::FORBIDDEN, "This action requires write scope");
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let form: StatusForm = if content_type.contains("json") {
        serde_json::from_slice(&body).unwrap_or_default()
    } else {
        serde_urlencoded::from_bytes(&body).unwrap_or_default()
    };
    let media_ids = repeated(std::str::from_utf8(&body).ok(), "media_ids");

    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };

    // Resolve each media id, and refuse any that is not this member's. An
    // attachment silently dropped here is the exact defect being closed.
    let mut attachments = Vec::new();
    for media_id in &media_ids {
        let Some((local_id, owner)) = status_id::decode(media_id) else {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Validation failed: Media attachment not found",
            );
        };
        if owner != user.id {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Validation failed: Media attachment not found",
            );
        }
        let iri = media_iri(&user.username, &state.base_domain, &local_id);
        let Ok(Some(upload)) = media(&pod, &iri) else {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Validation failed: Media attachment not found",
            );
        };
        attachments.push(compose::Attachment {
            media_type: upload.media_type,
            description: upload.description,
            url: iri,
        });
    }

    let in_reply_to = form.in_reply_to_id.as_deref().and_then(|id| {
        let (note, owner) = status_id::decode(id)?;
        Some((note, owner))
    });
    let in_reply_to_iri = match in_reply_to {
        Some((note, owner)) => match db::find_by_id(&state.pool, owner).await {
            Ok(Some(parent)) => Some(status_id::note_iri(
                &note,
                &parent.username,
                &state.base_domain,
            )),
            _ => None,
        },
        None => None,
    };

    let composition = compose::Composition {
        text: form.status.unwrap_or_default(),
        spoiler_text: form.spoiler_text.unwrap_or_default(),
        sensitive: form.sensitive.unwrap_or(false),
        language: form.language,
        visibility: form.visibility.unwrap_or_else(|| "public".into()),
        in_reply_to: in_reply_to_iri,
        attachments,
    };

    if let Err(e) = compose::validate(&composition) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string());
    }

    let actor = webid::actor(&user.username, &state.base_domain);
    let followers = webid::followers(&user.username, &state.base_domain);
    let published = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();

    let mut note = compose::note(&composition, &actor, &followers, &published);
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let note_id = status_id::mint_note_id();
    note["id"] = json!(format!("{base}/~/notes/{note_id}"));

    let activity = json!({
        "type": "Create",
        "id": format!("{base}/~/activities/{}", uuid::Uuid::new_v4()),
        "actor": actor,
        "published": published,
        "to": note["to"].clone(),
        "cc": note["cc"].clone(),
        "object": note.clone(),
    });

    match crate::outbox::deliver(&state, &user, &actor, &activity).await {
        Ok(()) => {}
        Err(crate::outbox::DeliverError::Refused(refusal)) => {
            return error(StatusCode::BAD_REQUEST, refusal.describe());
        }
        Err(crate::outbox::DeliverError::Failed) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong. Try again.",
            );
        }
    }

    let author = author_for(&state, &user).await;
    match translate::try_status(&note, &author, &state.base_domain) {
        Some(status) => (StatusCode::OK, Json(status)).into_response(),
        None => error(StatusCode::INTERNAL_SERVER_ERROR, "Could not render status"),
    }
}

/// `DELETE /api/v1/statuses/{id}`
///
/// Drives the outbox's `Delete` path, so the note, its activity, its outbox
/// entry, the public index row, and the media the composer minted for the
/// post all go in the one write `outbox::deliver` makes (spec 4, H5). Media
/// deleted with the status is Mastodon's own semantics, and it is what keeps
/// a public post's media from quietly outliving it.
///
/// The Mastodon delete surface did not exist before spec 4 — H5 cites this
/// route, and citing a route is building it: without it the spec's
/// "deleting the status removes those resources" has no caller.
pub async fn delete_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:statuses") {
        return error(StatusCode::FORBIDDEN, "This action requires write scope");
    }

    let Some((note_id, owner)) = status_id::decode(&id) else {
        return not_found();
    };
    // Mastodon's semantics, as above: someone else's status is not found, not
    // forbidden — a 403 would confirm it exists.
    if owner != user.id {
        return not_found();
    }

    let iri = status_id::note_iri(&note_id, &user.username, &state.base_domain);
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    // Read before the deletion: the Delete is addressed where the publication
    // went, and the response is the deleted status the client is about to
    // remove from its UI. A status that isn't there is a 404, not a 200 that
    // deleted nothing.
    let Some(note) = brolly_store::collection::read_record(&pod.read_store(), &iri) else {
        return not_found();
    };

    let base = format!("https://{}.{}", user.username, state.base_domain);
    let actor = webid::actor(&user.username, &state.base_domain);
    let activity = json!({
        "type": "Delete",
        "id": format!("{base}/~/activities/{}", uuid::Uuid::new_v4()),
        "actor": actor,
        "to": note.get("to").cloned().unwrap_or_else(|| json!([])),
        "cc": note.get("cc").cloned().unwrap_or_else(|| json!([])),
        "object": iri,
    });

    match crate::outbox::deliver(&state, &user, &actor, &activity).await {
        Ok(()) => {}
        Err(crate::outbox::DeliverError::Refused(refusal)) => {
            return error(StatusCode::BAD_REQUEST, refusal.describe());
        }
        Err(crate::outbox::DeliverError::Failed) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong. Try again.",
            );
        }
    }

    let author = author_for(&state, &user).await;
    match translate::try_status(&note, &author, &state.base_domain) {
        Some(status) => (StatusCode::OK, Json(status)).into_response(),
        None => error(StatusCode::INTERNAL_SERVER_ERROR, "Could not render status"),
    }
}

// --- profile flags and follow requests ---------------------------------------------

#[derive(Deserialize, Default)]
pub struct CredentialsUpdate {
    display_name: Option<String>,
    note: Option<String>,
    locked: Option<bool>,
    bot: Option<bool>,
    discoverable: Option<bool>,
}

/// `PATCH /api/v1/accounts/update_credentials`
///
/// Every field is optional and absent means *unchanged* — a client sending only
/// `locked` must not blank the display name it did not mention.
pub async fn update_credentials(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    body: axum::body::Bytes,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:accounts") {
        return error(StatusCode::FORBIDDEN, "This action requires write scope");
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let update: CredentialsUpdate = if content_type.contains("json") {
        serde_json::from_slice(&body).unwrap_or_default()
    } else {
        serde_urlencoded::from_bytes(&body).unwrap_or_default()
    };

    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let id = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);

    // One profile (stage 4c, part e, P2): a pending row before the pod
    // write. A flag-only call changes nothing Bluesky shows and publishes
    // nothing.
    let ensured = match crate::profile_sync::before_edit(&state, &user).await {
        Ok(ensured) => ensured,
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "a profile edit's pending row could not be made; the edit is refused");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    };
    let written = pod.write(|w| {
        // Merge onto what is stored, so an absent field is untouched rather
        // than reset. The predecessor's version of this is where `locked` went
        // to die. Read in the same write, so nothing lands in between.
        let before = brolly_solid::profile::read(&*w, &id, &document);
        let mut profile = before.clone();
        if let Some(name) = update.display_name {
            profile.display_name = name;
        }
        if let Some(note) = update.note {
            profile.bio = note;
        }
        if let Some(locked) = update.locked {
            profile.locked = locked;
        }
        if let Some(bot) = update.bot {
            profile.bot = bot;
        }
        if let Some(discoverable) = update.discoverable {
            profile.discoverable = discoverable;
        }
        brolly_solid::profile::write(w, &id, &document, &profile)?;
        Ok((before, brolly_solid::profile::read(&*w, &id, &document)))
    });
    let (before, after) = match written {
        Ok(read) => read,
        Err(e) => {
            crate::profile_sync::abandon(&state, &user, ensured).await;
            tracing::error!(error = %e, "profile update failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    };
    crate::profile_sync::after_edit(
        &state,
        &user,
        ensured,
        crate::profile_sync::Wrote::Replaced,
        &before,
        &after,
    )
    .await;

    let author = author_for(&state, &user).await;
    Json(translate::account(&author, &state.base_domain)).into_response()
}

/// `GET /api/v1/follow_requests`
pub async fn follow_requests(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, _, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };

    let actor = webid::actor(&user.username, &state.base_domain);
    // Bound before the loop, so no read of the pod is held across its awaits.
    let pending = follows::pending(&pod.read_store(), &actor);
    let mut accounts = Vec::new();
    for follower in pending {
        if let Some(author) = local_author(&state, &follower).await {
            accounts.push(translate::account(&author, &state.base_domain));
        }
    }
    Json(accounts).into_response()
}

/// `POST /api/v1/follow_requests/{id}/authorize` and `/reject`.
async fn resolve_request(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    id: &str,
    approve: bool,
) -> Response {
    let (user, grant, _) = match authenticated(state, headers, method, uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:follows") {
        return error(StatusCode::FORBIDDEN, "This action requires follow scope");
    }
    let Some(requester_id) = translate::account_id_to_uuid(id) else {
        return not_found();
    };
    let Ok(Some(requester)) = db::find_by_id(&state.pool, requester_id).await else {
        return not_found();
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };

    let actor = webid::actor(&user.username, &state.base_domain);
    let follower = webid::actor(&requester.username, &state.base_domain);

    // Only a *pending* request can be resolved. Approving something nobody
    // asked for would manufacture a follower. The edge carries the request's
    // Follow, which the follower edge it becomes keeps.
    //
    // Read, dropped and (on approval) replaced in one write: a request left
    // pending *and* followed shows up twice, one that is neither has silently
    // vanished, and one withdrawn by an Undo between a read and the write
    // must not come back as a follower.
    let outcome = pod.write(|w| {
        let Some(pending) = follows::edge(&*w, &actor, Role::Pending, &follower) else {
            return Ok(None);
        };
        follows::remove(w, &actor, Role::Pending, &follower)?;
        if approve {
            follows::put(
                w,
                &actor,
                Role::Follower,
                &follower,
                &crate::outbox::edge_now(),
                pending.via.as_deref(),
            )?;
        }
        Ok(Some(pending))
    });
    let pending = match outcome {
        Ok(Some(pending)) => pending,
        Ok(None) => return not_found(),
        Err(e) => {
            tracing::error!(error = %e, "resolving a follow request failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    };

    // The follower learns the answer (BR2 (3)): an Accept or a Reject naming
    // the request's Follow, published from this member's outbox. Their side
    // changes only on its arrival.
    let answer = if approve { "Accept" } else { "Reject" };
    match pending.via {
        Some(follow) => {
            let base = format!("https://{}.{}", user.username, state.base_domain);
            let activity = crate::outbox::as_activity_now(
                &json!({"type": answer, "object": follow}),
                &actor,
                &base,
            );
            if let Err(e) = crate::outbox::deliver(state, &user, &actor, &activity).await {
                tracing::error!(error = ?e, "delivering the {answer} failed");
            }
        }
        // A request recorded before edges named their Follow (BR5): there is
        // nothing to name, so the follower is not told.
        None => tracing::warn!(%follower, "no Follow to {answer}: the request predates BR5"),
    }

    Json(relationship(state, &user, Some(&pod), id, Some(&requester))).into_response()
}

pub async fn authorize_follow(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    resolve_request(&state, &headers, &method, &uri, &id, true).await
}

pub async fn reject_follow(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    resolve_request(&state, &headers, &method, &uri, &id, false).await
}

// --- notifications -----------------------------------------------------------------

/// A notification's time for an edge recorded before BR5, which kept none:
/// the epoch, at `edge_now`'s fixed width so ids still sort as text, and an
/// undated follow is still a follow.
const UNDATED: &str = "1970-01-01T00:00:00.000000000Z";

/// An edge's time as Mastodon writes one: milliseconds. Edge times keep nine
/// fraction digits so they sort as text; a client wants three.
fn millis(time: &str) -> String {
    match (time.get(..23), time.as_bytes().get(19)) {
        (Some(head), Some(b'.')) if time.len() == UNDATED.len() && time.ends_with('Z') => {
            format!("{head}Z")
        }
        _ => time.to_string(),
    }
}

/// `GET /api/v1/notifications` — the follow kinds only: `follow` from the
/// follower edges, `follow_request` from the pending ones, newest first,
/// filtered by `types[]` and `exclude_types[]`. Mentions, favourites and the
/// rest are not built yet; answering the kinds we have is honest, and is
/// what lets a Mastodon app approve a request.
///
/// An id is `"{time}|{kind}|{account id}"`, so ids sort as text in the order
/// the list is in, and `max_id`, `since_id` and `min_id` compare them as text
/// before `limit` applies. As in Mastodon, `since_id` gives the newest page
/// above it, and `min_id` the page just above it.
pub async fn notifications(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "read:notifications") {
        return error(StatusCode::FORBIDDEN, "This action requires read scope");
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let query = query.as_deref();
    let one = |name: &str| repeated(query, name).into_iter().next();
    let types = repeated(query, "types");
    let excluded = repeated(query, "exclude_types");
    let wanted = |kind: &str| {
        (types.is_empty() || types.iter().any(|t| t == kind)) && !excluded.iter().any(|t| t == kind)
    };
    let limit = page_limit(one("limit").and_then(|n| n.parse().ok()));
    let me = webid::actor(&user.username, &state.base_domain);

    // Every wanted edge, by the local member it names. Bound before the
    // awaits, so no read of the pod is held across them.
    let mut found: Vec<(String, &str, String)> = Vec::new();
    {
        let read = pod.read_store();
        for (kind, role) in [
            ("follow", Role::Follower),
            ("follow_request", Role::Pending),
        ] {
            if wanted(kind) {
                for edge in follows::edges(&read, &me, role) {
                    if let Some(username) = local_username(&state, &edge.actor) {
                        let time = edge.since.unwrap_or_else(|| UNDATED.to_string());
                        found.push((time, kind, username));
                    }
                }
            }
        }
    }
    // The ids need account ids, so the members behind the edges are read in
    // one query, active only: a disabled follower is no notification, and
    // dropping them here keeps a page full.
    let usernames: Vec<&str> = found.iter().map(|(_, _, name)| name.as_str()).collect();
    let ids: std::collections::HashMap<String, uuid::Uuid> =
        match sqlx::query_as::<_, (String, uuid::Uuid)>(
            "SELECT username, id FROM users WHERE username = ANY($1) AND status = 'active'",
        )
        .bind(&usernames)
        .fetch_all(&state.pool)
        .await
        {
            Ok(rows) => rows.into_iter().collect(),
            Err(e) => {
                tracing::error!(error = %e, "reading the members behind notifications failed");
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Notifications unavailable",
                );
            }
        };
    let mut entries: Vec<(String, &str, String, String)> = found
        .into_iter()
        .filter_map(|(time, kind, username)| {
            let account = translate::encode_account_id(*ids.get(&username)?);
            Some((format!("{time}|{kind}|{account}"), kind, time, username))
        })
        .collect();
    entries.sort_by(|a, b| b.0.cmp(&a.0));

    let max_id = one("max_id");
    let since_id = one("since_id");
    let min_id = one("min_id");
    entries.retain(|(id, ..)| {
        max_id.as_ref().is_none_or(|max| id < max)
            && since_id.as_ref().is_none_or(|since| id > since)
            && min_id.as_ref().is_none_or(|min| id > min)
    });
    // `min_id` pages forward from the cursor: the `limit` nearest above it,
    // still answered newest first.
    let page = if min_id.is_some() {
        let skip = entries.len().saturating_sub(limit);
        entries.split_off(skip)
    } else {
        entries.truncate(limit);
        entries
    };

    let mut out = Vec::new();
    for (id, kind, time, username) in page {
        let Some(member) = db::find_by_username(&state.pool, &username)
            .await
            .ok()
            .flatten()
            .filter(User::is_active)
        else {
            continue;
        };
        let account = translate::account(&author_for(&state, &member).await, &state.base_domain);
        out.push(json!({
            "id": id,
            "type": kind,
            "created_at": millis(&time),
            "account": account,
        }));
    }
    Json(out).into_response()
}

// --- stubs and the catch-all -----------------------------------------------------

/// Endpoints that exist, are empty, and say so in JSON.
pub(crate) fn stub(body: &'static str) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

/// `/api/*` that matched nothing.
///
/// A JSON 404 rather than the pod's default-deny, so a client polling an
/// endpoint we have not built gets something it can parse. No write is faked:
/// an unimplemented POST lands here too and answers 404 rather than pretending.
pub async fn unmatched() -> Response {
    not_found()
}

/// Mount the Client API.
///
/// `max_upload_bytes` is the one upload limit (spec 4, H3), threaded from
/// `AppState` at composition so the enforced number and the advertised one
/// come from the same place. It wraps the media routes only: the rest of the
/// API takes form fields and JSON an order of magnitude smaller.
pub fn routes(max_upload_bytes: usize) -> Router<AppState> {
    // H3 (spec 4): axum's own 413 answers an over-limit upload. The limit is
    // bytes-on-the-wire, so a multipart file at exactly the limit costs its
    // framing too — accepted, per the spec, rather than fudged.
    let upload = post(upload_media).layer(axum::extract::DefaultBodyLimit::max(max_upload_bytes));
    let mut router = Router::new()
        .route("/api/v1/instance", get(instance_v1))
        .route("/api/v2/instance", get(instance_v2))
        .route(
            "/api/v1/accounts/verify_credentials",
            get(verify_credentials),
        )
        .route("/api/v1/accounts/relationships", get(relationships))
        .route("/api/v1/accounts/lookup", get(lookup_account))
        .route("/api/v1/accounts/{id}", get(account))
        .route("/api/v1/accounts/{id}/followers", get(account_followers))
        .route("/api/v1/accounts/{id}/following", get(account_following))
        .route("/api/v1/accounts/{id}/follow", post(follow_account))
        .route("/api/v1/accounts/{id}/unfollow", post(unfollow_account))
        .route("/api/v1/timelines/home", get(home_timeline))
        .route("/api/v1/timelines/public", get(public_timeline))
        .route("/api/v1/statuses/{id}", get(status).delete(delete_status))
        .route("/api/v1/statuses", post(create_status))
        .route("/api/v1/media", upload.clone())
        .route("/api/v2/media", upload)
        .route("/api/v1/media/{id}", get(get_media).put(update_media))
        .route(
            "/api/v1/accounts/update_credentials",
            axum::routing::patch(update_credentials),
        )
        .route("/api/v1/follow_requests", get(follow_requests))
        .route("/api/v1/notifications", get(notifications))
        .route(
            "/api/v1/follow_requests/{id}/authorize",
            post(authorize_follow),
        )
        .route("/api/v1/follow_requests/{id}/reject", post(reject_follow));

    // Empty reads. Behind auth, matching Mastodon — except the public ones,
    // which clients fetch before login.
    for (path, body) in brolly_mastodon::instance::EMPTY_READS {
        router = router.route(
            path,
            get(
                move |State(state): State<AppState>,
                      headers: HeaderMap,
                      method: Method,
                      uri: Uri| async move {
                    if wrong_host(&state, &headers) {
                        return not_found();
                    }
                    if let Err(refused) = authenticated(&state, &headers, &method, &uri).await {
                        return refused;
                    }
                    stub(body)
                },
            ),
        );
    }
    for (path, body) in brolly_mastodon::instance::PUBLIC_EMPTY_READS {
        router = router.route(path, get(move || async move { stub(body) }));
    }

    // Last, and a wildcard: axum matches literal segments first, so this
    // catches only what nothing else claimed.
    router.route(
        "/api/{*rest}",
        get(unmatched)
            .post(unmatched)
            .put(unmatched)
            .patch(unmatched)
            .delete(unmatched),
    )
}
