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
use axum::routing::{delete, get, post};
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
    let (profile, media, tier_1) = match state.stores.pod(user.id) {
        Ok(pod) => {
            let read = pod.read_store();
            let webid = webid::webid(&user.username, &state.base_domain);
            let document = webid::profile_document(&user.username, &state.base_domain);
            // Mastodon Tier 1 (spec T7): the counts, from the same pod.
            let tier_1 = state.mastodon_tier_1.then(|| {
                let actor = webid::actor(&user.username, &state.base_domain);
                let outbox = webid::outbox(&user.username, &state.base_domain);
                let (statuses, newest) =
                    brolly_store::collection::count_in(&read, &outbox, &["Create"], true);
                AccountFacts {
                    listed: brolly_solid::profile::listed_in_directory(&read, &webid, &document),
                    followers: follows::followers(&read, &actor),
                    following: follows::following(&read, &actor),
                    statuses,
                    newest,
                }
            });
            (
                brolly_solid::profile::read(&read, &webid, &document),
                brolly_solid::profile::media(&read, &webid, &document),
                tier_1,
            )
        }
        Err(_) => (
            brolly_solid::profile::Profile::blank(),
            brolly_solid::profile::Media::default(),
            None,
        ),
    };
    let mut author = translate::Author {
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
        avatar: media.depiction,
        // Stage 4d, P8: `as:image`, only with media on.
        header: state.media_sync.then_some(media.image).flatten(),
        ..Default::default()
    };
    if let Some(facts) = tier_1 {
        author.tier_1 = true;
        author.listed = facts.listed;
        author.statuses_count = facts.statuses;
        author.last_status_at = facts.newest.map(|t| t.chars().take(10).collect());
        let mut actors = facts.followers;
        let followers_len = actors.len();
        actors.extend(facts.following);
        let active = active_local(state, &actors).await;
        author.followers_count = active[..followers_len].iter().filter(|a| **a).count() as u64;
        author.following_count = active[followers_len..].iter().filter(|a| **a).count() as u64;
        author.created_at = created_at(state, user).await;
    }
    // Instance moderation (spec M6): limited, for everyone but the account
    // itself, which callers that know the viewer clear.
    if state.instance_moderation {
        author.limited = crate::moderation::limited(state).await.contains(&user.id);
    }
    author
}

/// What an Account shows with Tier 1 on (spec T7), read with the profile.
struct AccountFacts {
    listed: bool,
    followers: Vec<String>,
    following: Vec<String>,
    statuses: u64,
    newest: Option<String>,
}

/// For each actor, is it a local, active member? One query for all.
async fn active_local(state: &AppState, actors: &[String]) -> Vec<bool> {
    let names: Vec<Option<String>> = actors.iter().map(|a| local_username(state, a)).collect();
    let wanted: Vec<String> = names.iter().flatten().cloned().collect();
    let active: std::collections::HashSet<String> = if wanted.is_empty() {
        Default::default()
    } else {
        sqlx::query_as::<_, (String,)>(
            "SELECT username FROM users WHERE username = ANY($1) AND status = 'active'",
        )
        .bind(&wanted)
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(u,)| u)
        .collect()
    };
    names
        .into_iter()
        .map(|n| n.is_some_and(|n| active.contains(&n)))
        .collect()
}

/// The account's creation, RFC 3339 (spec T7).
async fn created_at(state: &AppState, user: &User) -> String {
    sqlx::query_as::<_, (time::OffsetDateTime,)>("SELECT created_at FROM users WHERE id = $1")
        .bind(user.id)
        .fetch_one(&state.pool)
        .await
        .ok()
        .and_then(|(t,)| {
            t.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_default()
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

/// The local, active member a note's `inReplyTo` names by its host, if any
/// (spec U2).
async fn parent_owner(state: &AppState, note: &Value) -> Option<uuid::Uuid> {
    let parent = note["inReplyTo"].as_str()?;
    let host = parent.strip_prefix("https://")?.split('/').next()?;
    let username = extract::subdomain_user(host, &state.base_domain)?;
    db::find_by_username(&state.pool, &username)
        .await
        .ok()
        .flatten()
        .filter(User::is_active)
        .map(|user| user.id)
}

/// Render a stored note as a Status, with what the server resolves about it:
/// the parent's owner, so a reply to someone else names them (spec U2).
/// Every status this surface answers goes through here.
pub(crate) async fn render(
    state: &AppState,
    note: &Value,
    author: &translate::Author,
) -> Option<Value> {
    let context = translate::Context {
        parent_owner: parent_owner(state, note).await,
        ..Default::default()
    };
    translate::try_status_with(note, author, &state.base_domain, &context)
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

/// The switches the instance entities reflect (spec 2026-12-18, T10).
async fn tiers(state: &AppState) -> instance::Tiers {
    instance::Tiers {
        tier_1: state.mastodon_tier_1,
        tier_2: state.mastodon_tier_2,
        streaming: state
            .mastodon_streaming
            .then(|| format!("wss://{}", state.base_domain)),
        vapid_key: crate::push::vapid_public(state).await,
    }
}

pub async fn instance_v1(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (users, posts) = counts(&state).await;
    Json(instance::instance_v1_for(
        &state.base_domain,
        &state.instance_name,
        &state.instance_description,
        users,
        posts,
        &tiers(&state).await,
    ))
    .into_response()
}

pub async fn instance_v2(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (users, posts) = counts(&state).await;
    Json(instance::instance_v2_for(
        &state.base_domain,
        &state.instance_name,
        &state.instance_description,
        users,
        posts,
        &tiers(&state).await,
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
    let mut author = author_for(&state, &user).await;
    // The account itself never reads as limited (spec M6).
    author.limited = false;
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
    // Mastodon Tier 1 (spec T7, T13): the member's posting defaults, the
    // bio as text, pending follow requests, and no role.
    if state.mastodon_tier_1 {
        let (preferences, pending) = match state.stores.pod(user.id) {
            Ok(pod) => {
                let read = pod.read_store();
                let root = crate::social::root_of(&state, &user);
                let actor = webid::actor(&user.username, &state.base_domain);
                (
                    crate::social::mastodon_settings(&read, &root).preferences,
                    follows::edges(&read, &actor, Role::Pending).len(),
                )
            }
            Err(_) => (Default::default(), 0),
        };
        account["source"]["privacy"] = json!(preferences.visibility.as_deref().unwrap_or("public"));
        account["source"]["sensitive"] = json!(preferences.sensitive.unwrap_or(false));
        account["source"]["language"] = json!(preferences.language);
        account["source"]["note"] = json!(author.bio);
        account["source"]["follow_requests_count"] = json!(pending);
        account["role"] = Value::Null;
    }
    Json(account).into_response()
}

pub async fn account(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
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
            let mut author = author_for(&state, &user).await;
            // Instance moderation (spec M6): the account itself, signed in,
            // doesn't read as limited. A credential that doesn't verify is
            // anonymous here, as this route never refused one.
            if author.limited
                && let Ok(Some((viewer, _, _))) =
                    optional_viewer(&state, &headers, &method, &uri).await
                && viewer.id == user.id
            {
                author.limited = false;
            }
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
    // Mastodon Tier 1 (spec T11): the viewer's blocks and mutes, and
    // whether the other's document blocks the viewer (only the boolean
    // leaves the server).
    let (blocking, blocked_by, muting, muting_notifications) = match (other, pod) {
        (Some(other), Some(pod)) if state.mastodon_tier_1 => {
            let now = crate::social::now_stamp();
            let mine = crate::social::moderation(
                &pod.read_store(),
                &crate::social::root_of(state, viewer),
                &now,
            );
            let me = webid::actor(&viewer.username, &state.base_domain);
            let them = webid::actor(&other.username, &state.base_domain);
            let mute = mine.mute_of(&them);
            (
                mine.blocks(&them),
                crate::social::author_blocks(state, other, &me),
                mute.is_some(),
                mute.is_some_and(|m| m.hide_notifications),
            )
        }
        _ => (false, false, false, false),
    };
    let mut answer = json!({
        "id": other_id,
        "following": following,
        "showing_reblogs": following,
        "notifying": false,
        "followed_by": followed_by,
        "blocking": blocking,
        "blocked_by": blocked_by,
        "muting": muting,
        "muting_notifications": muting_notifications,
        "requested": requested,
        "requested_by": requested_by,
        "domain_blocking": false,
        "endorsed": false,
        "note": "",
    });
    // Mastodon Tier 2 (spec 2026-12-18, T10): the note, the follow's
    // options and whether the viewer endorses them, from the viewer's pod.
    if state.mastodon_tier_2
        && let (Some(other), Some(pod)) = (other, pod)
    {
        crate::tier_2::relationship_fields(
            state,
            viewer,
            pod,
            other,
            following || requested,
            &mut answer,
        );
    }
    answer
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
    body: axum::body::Bytes,
) -> Response {
    // Mastodon Tier 2 (spec 2026-12-18, T2): the follow's options. Off,
    // they are ignored, as before.
    let options = state
        .mastodon_tier_2
        .then(|| crate::tier_2::follow_options_from(&headers, &body));
    follow_or_unfollow_with(&state, &headers, &method, &uri, &id, true, options).await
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
    follow_or_unfollow_with(state, headers, method, uri, id, follow, None).await
}

/// [`follow_or_unfollow`], with a follow's options (Tier 2, spec T2): set
/// on the viewer's edge, and, when already following or requested, the
/// only change (no new `Follow`).
async fn follow_or_unfollow_with(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    id: &str,
    follow: bool,
    options: Option<follows::FollowOptions>,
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
    // Mastodon Tier 1 (spec T11): no follow across a block, either way.
    if follow
        && state.mastodon_tier_1
        && crate::social::blocks_between(
            state,
            &user,
            &webid::actor(&target.username, &state.base_domain),
        )
        .await
    {
        return error(StatusCode::FORBIDDEN, "This action is not allowed");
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
        let root = crate::social::root_of(state, &user);
        let mine = pod.write(|w| {
            follows::remove(w, &me, Role::Following, &them)?;
            follows::remove(w, &me, Role::Requested, &them)?;
            if state.mastodon_tier_2 {
                crate::tier_2::drop_from_lists(w, &root, &them)?;
            }
            Ok(())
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
    if follow && let Some(options) = options {
        let held = {
            let read = pod.read_store();
            follows::edge(&read, &me, Role::Following, &them).is_some()
                || follows::edge(&read, &me, Role::Requested, &them).is_some()
        };
        if held {
            if let Err(e) = pod.write(|w| follows::set_options(w, &me, &them, &options)) {
                tracing::error!(error = %e, "writing the follow's options failed");
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Something went wrong. Try again.",
                );
            }
            crate::social::emit(
                state,
                crate::social::Event::SettingsChanged {
                    member: user.id,
                    filters: false,
                },
            );
        }
    }
    Json(relationship(state, &user, Some(&pod), id, Some(&target))).into_response()
}

// --- timelines -----------------------------------------------------------------

#[derive(Deserialize, Default)]
pub struct TimelineQuery {
    limit: Option<usize>,
    max_id: Option<String>,
    since_id: Option<String>,
    min_id: Option<String>,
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

    // The ids are status ids; the cursor the collection pages on is receipt
    // time. Translating between them is a lookup of the row an id names, by
    // its ULID alone (spec U5): the owner half is the author's, and encoding
    // every row with the viewer's uuid matched only the viewer's own posts,
    // so page two was page one again.
    let inbox = webid::inbox(&user.username, &state.base_domain);
    let limit = page_limit(query.limit);
    // Mastodon Tier 2 (spec 2026-12-18, T6): the followed tags, and where a
    // `max_id` naming a tag hit (not an inbox row) pages from.
    let followed_tags: Vec<String> = if state.mastodon_tier_2 {
        let root = crate::social::root_of(&state, &user);
        crate::social::mastodon_settings(&pod.read_store(), &root)
            .followed_tags
            .into_iter()
            .map(|t| t.tag)
            .collect()
    } else {
        Vec::new()
    };
    let tag_cursor = match query.max_id.as_deref() {
        Some(max_id) if !followed_tags.is_empty() => {
            crate::mastodon_social::published_of(&state, max_id).await
        }
        _ => None,
    };
    let rows = {
        let read = pod.read_store();
        let boosts = state.mastodon_tier_1;
        let updates = state.mastodon_tier_2;
        let window = |before: Option<&str>| {
            timeline::home_kinds(&read, &inbox, MAX_LIMIT * 4, before, boosts, updates)
        };
        let upper = match query.max_id.as_deref() {
            Some(max_id) => match cursor_for(&window(None), max_id) {
                Some(cursor) => Some(cursor),
                None => match &tag_cursor {
                    Some(cursor) => Some(cursor.clone()),
                    // A `max_id` we can't place ends the scroll. Answering
                    // page one again is the loop this fixes.
                    None => return Json(Vec::<Value>::new()).into_response(),
                },
            },
            None => None,
        };
        // `min_id` pages forward from the id (the oldest newer rows);
        // `since_id` is the newest rows newer than it. Either bounds below.
        let lower = query
            .min_id
            .as_deref()
            .or(query.since_id.as_deref())
            .and_then(|id| cursor_for(&window(None), id));
        let rows = match lower {
            Some(lower) => {
                let mut newer: Vec<_> = window(upper.as_deref())
                    .into_iter()
                    .filter(|row| row.cursor.as_str() > lower.as_str())
                    .collect();
                if query.min_id.is_some() {
                    let excess = newer.len().saturating_sub(limit);
                    newer.drain(..excess);
                } else {
                    newer.truncate(limit);
                }
                newer
            }
            None => timeline::home_kinds(&read, &inbox, limit, upper.as_deref(), boosts, updates),
        };
        // Tier 2 (spec T6): public notes carrying a followed tag, from the
        // index, not already in the viewer's pod (delivered or their own),
        // merged by time. At most the newest 400 hits per request.
        if followed_tags.is_empty() {
            rows
        } else {
            let mut hits: Vec<(String, String)> = Vec::new();
            for tag in &followed_tags {
                hits.extend(brolly_store::index::public_note_iris_tagged(
                    state.stores.instance(),
                    tag,
                    TAG_HITS,
                    upper.as_deref(),
                ));
            }
            hits.sort_by(|a, b| b.1.cmp(&a.1));
            hits.dedup_by(|a, b| a.0 == b.0);
            hits.truncate(TAG_HITS);
            let lower = query
                .min_id
                .as_deref()
                .or(query.since_id.as_deref())
                .and_then(|id| cursor_for(&rows, id));
            let own_root = crate::social::root_of(&state, &user);
            let mut merged = rows;
            for (iri, published) in hits {
                if lower
                    .as_ref()
                    .is_some_and(|l| published.as_str() <= l.as_str())
                {
                    continue;
                }
                // Already an inbox row (spec T6): a note delivered to the
                // viewer is held in their pod outside their own root. Their
                // own tagged notes aren't inbox rows and do merge.
                if !iri.starts_with(&own_root)
                    && brolly_store::collection::read_record(&read, &iri).is_some()
                {
                    continue;
                }
                merged.push(timeline::Row {
                    note: Value::String(iri),
                    author_actor: String::new(),
                    cursor: published,
                    boost_of: None,
                    activity: Value::Null,
                });
            }
            merged.sort_by_key(|row| {
                std::cmp::Reverse(brolly_mastodon::settings::fixed_width(&row.cursor))
            });
            if query.min_id.is_some() {
                let excess = merged.len().saturating_sub(limit);
                merged.drain(..excess);
            } else {
                merged.truncate(limit);
            }
            merged
        }
    };

    let mut renderer = crate::social::Renderer::new(&state, Some(&user)).in_context("home");
    let limits = if followed_tags.is_empty() {
        crate::moderation::LimitFilter::none()
    } else {
        crate::moderation::limit_filter(&state, Some(&user)).await
    };
    let mut statuses = Vec::with_capacity(rows.len());
    for mut row in rows {
        // A followed tag's hit is read now, through the access check.
        if let Value::String(iri) = &row.note {
            let Some((owner, note)) = renderer.readable(&iri.clone()).await else {
                continue;
            };
            row.author_actor = webid::actor(&owner.username, &state.base_domain);
            if limits.hides(&row.author_actor) {
                continue;
            }
            row.note = note;
        }
        // Mastodon Tier 2 (spec 2026-12-18, T2, T5): the follow's options
        // and exclusive lists.
        if let Some(viewer) = renderer.viewer_state()
            && !crate::tier_2::home_keeps(viewer, &row)
        {
            continue;
        }
        if let Some(status) = renderer.timeline_row(&row).await {
            statuses.push(status);
        }
    }
    Json(statuses).into_response()
}

/// How many followed-tag hits home reads per request (spec T6).
const TAG_HITS: usize = 400;

/// The paging cursor of the row a status id names, compared by ULID alone
/// (spec U5), against each row's note id. `None` when the id doesn't decode
/// or no row in `rows` matches.
pub(crate) fn cursor_for(rows: &[timeline::Row], status: &str) -> Option<String> {
    let (ulid, _) = status_id::decode(status)?;
    rows.iter()
        .find(|row| {
            // A boost row (Tier 1) is named by its activity's ULID.
            let id = if row.boost_of.is_some() {
                &row.activity["id"]
            } else {
                &row.note["id"]
            };
            id.as_str()
                .and_then(status_id::ulid_of)
                .is_some_and(|row_ulid| row_ulid == ulid)
        })
        .map(|row| row.cursor.clone())
}

/// `GET /api/v1/timelines/public` — the server index (ADR 0005 R1).
pub async fn public_timeline(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<TimelineQuery>,
) -> Response {
    if wrong_host(&state, &headers) {
        return not_found();
    }
    // With Tier 1 a signed-in viewer sees their own flags (spec T1) and,
    // later, their blocks applied (T11). Off, the credential is not read,
    // as before: a bad token on this public route was never an error.
    let viewer = if state.mastodon_tier_1 {
        match optional_viewer(&state, &headers, &method, &uri).await {
            Ok(viewer) => viewer.map(|(user, _, _)| user),
            Err(refused) => return refused,
        }
    } else if state.instance_moderation {
        // Who follows a limited account (spec M6). A credential that doesn't
        // verify is anonymous, as this route never refused one off.
        optional_viewer(&state, &headers, &method, &uri)
            .await
            .ok()
            .flatten()
            .map(|(user, _, _)| user)
    } else {
        None
    };
    let limits = crate::moderation::limit_filter(&state, viewer.as_ref()).await;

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

    let mut renderer = crate::social::Renderer::new(&state, viewer.as_ref()).in_context("public");
    let mut statuses = Vec::with_capacity(rows.len());
    for row in rows {
        // A limited account's posts stay off the public timeline for those
        // who don't follow it (spec M6).
        if limits.hides(&row.author_actor) {
            continue;
        }
        if let Some(status) = renderer.timeline_row(&row).await {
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

/// Take the unlisted notes indexed before spec U4 off the public timeline,
/// once per index (`index::forget_unlisted`'s marker), before the server
/// listens. Returns how many it forgot.
///
/// Every member is resolved, active or not: a disabled member's unlisted
/// note is hidden today, but would be listed again on re-enable. The sweep
/// reads each pointer's note from its owner's pod off the async runtime.
pub async fn sweep_unlisted(state: &AppState) -> Result<usize, String> {
    let members: std::collections::HashMap<String, uuid::Uuid> =
        sqlx::query_as::<_, (String, uuid::Uuid)>("SELECT username, id FROM users")
            .fetch_all(&state.pool)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .collect();
    let stores = std::sync::Arc::clone(&state.stores);
    let base_domain = state.base_domain.clone();
    let now = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        brolly_store::index::forget_unlisted(stores.instance(), &now, |iri| {
            let host = iri.strip_prefix("https://")?.split('/').next()?;
            let username = extract::subdomain_user(host, &base_domain)?;
            let pod = stores.pod(*members.get(&username)?).ok()?;
            brolly_store::collection::read_record(&pod.read_store(), iri)
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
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
    let mut renderer = crate::social::Renderer::new(&state, viewer.as_ref())
        .in_context("thread")
        .keeping_hidden();
    let record = brolly_store::collection::read_record(&pod.read_store(), &iri);
    let Some(note) = record else {
        // With Tier 1 a boost has a status id too (spec T2): the same ULID
        // under `/~/activities/`.
        if state.mastodon_tier_1 {
            let activity_iri = format!(
                "https://{}.{}/~/activities/{note_id}",
                user.username, state.base_domain
            );
            let activity = brolly_store::collection::read_record(&pod.read_store(), &activity_iri);
            if let Some(activity) = activity
                && activity["type"] == "Announce"
                && crate::social::can_read(
                    &state,
                    &user,
                    &pod,
                    viewer.as_ref(),
                    &activity_iri,
                    &activity,
                )
            {
                let booster = renderer.author_of_user(&user).await;
                let blocked = renderer
                    .blocked(&webid::actor(&user.username, &state.base_domain))
                    .await;
                if !blocked && let Some(status) = renderer.boost(&activity, &booster).await {
                    return Json(status).into_response();
                }
            }
        }
        return not_found();
    };
    if !crate::social::can_read(&state, &user, &pod, viewer.as_ref(), &iri, &note) {
        return not_found();
    }
    // Mastodon Tier 1 (spec T11): a block either way is U1's 404.
    if renderer
        .blocked(&webid::actor(&user.username, &state.base_domain))
        .await
    {
        return not_found();
    }

    let author = renderer.author_of_user(&user).await;
    match renderer.status(&note, &author).await {
        Some(status) => Json(status).into_response(),
        None => not_found(),
    }
}

// --- media ---------------------------------------------------------------------

/// Where a member's uploads live inside their pod.
fn media_iri(username: &str, base_domain: &str, id: &str) -> String {
    format!("https://{username}.{base_domain}/~/media/{id}")
}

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
    // Media (stage 4d, P3, P9): queued first, due in a day, so the cleanup
    // finds the bytes whatever happens below; marked inside the write; and
    // queued again after it (below).
    let marked = state.media_sync;
    let digest = staged.digest().to_string();
    if marked
        && let Err(e) = crate::media::queue(
            &state.pool,
            user.id,
            std::slice::from_ref(&digest),
            time::OffsetDateTime::now_utc() + time::Duration::hours(24),
            false,
        )
        .await
    {
        tracing::error!(error = %e, user = %user.id, "a media upload could not be queued");
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Upload failed");
    }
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
            let mark =
                marked.then(|| brolly_store::media::Mark::now(brolly_store::media::Via::Mastodon));
            // With media off, a `.meta` only when there is alt text, as before.
            if alt.is_some() || mark.is_some() {
                let quads = brolly_store::media::description(
                    &*w,
                    &write_iri,
                    alt.as_deref(),
                    mark.as_ref(),
                )?;
                w.set_description(&write_iri, &quads)?;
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
    // Queued again now the file is there: a cleanup that judged an earlier
    // row for the same bytes between the first queue and the write may have
    // dropped it, and this file must not be left with none.
    if marked
        && let Err(e) = crate::media::queue(
            &state.pool,
            user.id,
            std::slice::from_ref(&digest),
            time::OffsetDateTime::now_utc() + time::Duration::hours(24),
            false,
        )
        .await
    {
        // `brolly-admin media requeue` finds it again from the mark.
        tracing::warn!(error = %e, user = %user.id, "a media upload was not queued again after its write");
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
            description: brolly_store::media::alt(r, iri),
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
            // The description is the `.meta`'s content, about the upload
            // (spec 5d, H6); the builder keeps any mark (stage 4d, P3).
            let quads = brolly_store::media::description(&*w, &iri, Some(text), None)?;
            w.set_description(&iri, &quads)?;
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

#[derive(Deserialize, Default, Clone)]
pub struct StatusForm {
    pub(crate) status: Option<String>,
    pub(crate) spoiler_text: Option<String>,
    pub(crate) sensitive: Option<bool>,
    pub(crate) language: Option<String>,
    pub(crate) visibility: Option<String>,
    pub(crate) in_reply_to_id: Option<String>,
}

/// A compose request, parsed (plan conflict 5): what `create_status`, a
/// scheduled post's publication and nothing else hand to [`post_status`].
#[derive(Default, Clone)]
pub(crate) struct ComposeParams {
    pub(crate) form: StatusForm,
    pub(crate) media_ids: Vec<String>,
    /// Mastodon Tier 2 (spec T4): the poll asked for, dropped with the
    /// switch off.
    pub(crate) poll: Option<brolly_mastodon::poll::PollParams>,
    /// Mastodon Tier 2 (spec T8): when to publish instead of now.
    pub(crate) scheduled_at: Option<String>,
}

fn flag_of(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::String(s) => matches!(s.as_str(), "true" | "1" | "on"),
        _ => false,
    }
}

fn seconds_of(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Parse a compose body, JSON or form, as today, plus Tier 2's `poll` and
/// `scheduled_at`.
pub(crate) fn compose_params(headers: &HeaderMap, body: &[u8]) -> ComposeParams {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let json = content_type.contains("json");
    let form: StatusForm = if json {
        serde_json::from_slice(body).unwrap_or_default()
    } else {
        serde_urlencoded::from_bytes(body).unwrap_or_default()
    };
    let media_ids = repeated(std::str::from_utf8(body).ok(), "media_ids");
    let (poll, scheduled_at) = if json {
        let value: Value = serde_json::from_slice(body).unwrap_or_default();
        let poll = value.get("poll").filter(|p| p.is_object()).map(|p| {
            brolly_mastodon::poll::PollParams {
                options: p["options"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                expires_in: seconds_of(&p["expires_in"]),
                multiple: flag_of(&p["multiple"]),
                hide_totals: flag_of(&p["hide_totals"]),
            }
        });
        let scheduled_at = value["scheduled_at"].as_str().map(str::to_string);
        (poll, scheduled_at)
    } else {
        let mut poll = brolly_mastodon::poll::PollParams::default();
        let mut asked = false;
        let mut scheduled_at = None;
        for (key, value) in form_urlencoded::parse(body) {
            let value = value.into_owned();
            match key.as_ref() {
                "poll[options][]" | "poll[options]" => {
                    asked = true;
                    poll.options.push(value);
                }
                "poll[expires_in]" => {
                    asked = true;
                    poll.expires_in = seconds_of(&Value::String(value));
                }
                "poll[multiple]" => poll.multiple = flag_of(&Value::String(value)),
                "poll[hide_totals]" => poll.hide_totals = flag_of(&Value::String(value)),
                "scheduled_at" => scheduled_at = Some(value),
                _ => {}
            }
        }
        (asked.then_some(poll), scheduled_at)
    };
    ComposeParams {
        form,
        media_ids,
        poll,
        scheduled_at,
    }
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
    let mut params = compose_params(&headers, &body);
    // Mastodon Tier 2 (spec T8): a post for later waits in the pod. With
    // the switch off `scheduled_at` is ignored, as today.
    if let Some(at) = params.scheduled_at.take().filter(|_| state.mastodon_tier_2) {
        return match crate::mastodon_scheduled::schedule(&state, &user, params, &at).await {
            Ok(scheduled) => Json(scheduled).into_response(),
            Err(refused) => refused,
        };
    }
    match post_status(&state, &user, params, None).await {
        Ok(status) => (StatusCode::OK, Json(status)).into_response(),
        Err(refused) => refused,
    }
}

/// Compose and publish a status as `user` (plan conflict 5): the body of
/// `create_status`, shared with scheduled posts. `note_id` is the note's
/// ULID when the caller chose it (a scheduled post's), else one is minted.
/// The Status back, or the refusal.
pub(crate) async fn post_status(
    state: &AppState,
    user: &User,
    params: ComposeParams,
    note_id: Option<String>,
) -> Result<Value, Response> {
    let ComposeParams {
        form,
        media_ids,
        poll,
        ..
    } = params;
    let Ok(pod) = state.stores.pod(user.id) else {
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable"));
    };
    let attachments = resolve_attachments(state, user, &pod, &media_ids)?;
    // Mastodon Tier 2 (spec T4): a poll, refused with media; dropped, as
    // today, with the switch off.
    let poll = poll.filter(|_| state.mastodon_tier_2);
    if let Some(poll) = &poll
        && let Err(why) = brolly_mastodon::poll::validate(poll, !attachments.is_empty())
    {
        return Err(error(StatusCode::UNPROCESSABLE_ENTITY, &why));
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

    let text = form.status.unwrap_or_default();
    // Mastodon Tier 1 (spec T6, T13): the mentioned members, resolved in one
    // query, and the member's posting defaults from their pod.
    let (mentions, preferences) = if state.mastodon_tier_1 {
        let preferences = {
            let root = crate::social::root_of(state, user);
            crate::social::mastodon_settings(&pod.read_store(), &root).preferences
        };
        (
            crate::social::resolve_mentions(state, &text).await,
            preferences,
        )
    } else {
        (Vec::new(), Default::default())
    };
    let composition = compose::Composition {
        text,
        spoiler_text: form.spoiler_text.unwrap_or_default(),
        sensitive: form.sensitive.or(preferences.sensitive).unwrap_or(false),
        language: form.language.or(preferences.language),
        visibility: form
            .visibility
            .or(preferences.visibility)
            .unwrap_or_else(|| "public".into()),
        in_reply_to: in_reply_to_iri,
        attachments,
        tier_1: state.mastodon_tier_1,
        mentions,
        base_domain: state.base_domain.clone(),
    };

    if let Err(e) = compose::validate(&composition) {
        return Err(error(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string()));
    }

    let actor = webid::actor(&user.username, &state.base_domain);
    let followers = webid::followers(&user.username, &state.base_domain);
    let published = time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();

    let mut note = compose::note(&composition, &actor, &followers, &published);
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let note_id = note_id.unwrap_or_else(status_id::mint_note_id);
    note["id"] = json!(format!("{base}/~/notes/{note_id}"));
    if let Some(poll) = &poll {
        brolly_mastodon::poll::into_question(
            &mut note,
            poll,
            time::OffsetDateTime::now_utc(),
            None,
        );
    }

    let activity = json!({
        "type": "Create",
        "id": format!("{base}/~/activities/{}", uuid::Uuid::new_v4()),
        "actor": actor,
        "published": published,
        "to": note["to"].clone(),
        "cc": note["cc"].clone(),
        "object": note.clone(),
    });

    match crate::outbox::deliver(state, user, &actor, &activity).await {
        Ok(()) => {}
        Err(crate::outbox::DeliverError::Refused(refusal)) => {
            return Err(error(StatusCode::BAD_REQUEST, refusal.describe()));
        }
        // Stage 4d, P8: the cleanup took an attachment since it resolved.
        Err(crate::outbox::DeliverError::MediaGone) => {
            return Err(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Validation failed: Media attachment not found",
            ));
        }
        Err(crate::outbox::DeliverError::Failed) => {
            return Err(error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong. Try again.",
            ));
        }
    }

    let mut renderer = crate::social::Renderer::new(state, Some(user));
    let author = renderer.author_of_user(user).await;
    match renderer.status(&note, &author).await {
        Some(status) => Ok(status),
        None => Err(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not render status",
        )),
    }
}

/// Resolve each media id, and refuse any that is not this member's. An
/// attachment silently dropped here is the exact defect being closed.
#[allow(clippy::result_large_err)]
pub(crate) fn resolve_attachments(
    state: &AppState,
    user: &User,
    pod: &Pod,
    media_ids: &[String],
) -> Result<Vec<compose::Attachment>, Response> {
    let not_found = || {
        error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Media attachment not found",
        )
    };
    let mut attachments = Vec::new();
    for media_id in media_ids {
        let Some((local_id, owner)) = status_id::decode(media_id) else {
            return Err(not_found());
        };
        if owner != user.id {
            return Err(not_found());
        }
        let iri = media_iri(&user.username, &state.base_domain, &local_id);
        let Ok(Some(upload)) = media(pod, &iri) else {
            return Err(not_found());
        };
        attachments.push(compose::Attachment {
            media_type: upload.media_type,
            description: upload.description,
            url: iri,
        });
    }
    Ok(attachments)
}

/// An attachment as AS2 for a medium at `iri`, from its pod metadata (an
/// edit history version names media by pointer, spec T3).
pub(crate) fn attachment_at(pod: &Pod, iri: &str) -> Option<Value> {
    let upload = media(pod, iri).ok().flatten()?;
    Some(json!({
        "type": "Document",
        "mediaType": upload.media_type,
        "url": iri,
        "name": upload.description,
    }))
}

/// Why [`delete_note`] deleted nothing.
#[derive(Debug)]
pub(crate) enum DeleteNoteError {
    /// No note at that IRI.
    NotFound,
    /// The author's pod could not be opened.
    Unavailable,
    /// Delivery refused the `Delete`, with why.
    Refused(&'static str),
    /// Delivery failed.
    Failed,
}

/// Delete `author`'s note at `note_iri` the way `DELETE
/// /api/v1/statuses/{id}` does: a `Delete` addressed where the note went,
/// through [`crate::outbox::deliver`], which takes the outbox entry and its
/// carrier, recipients' copies, index and reply pointers, and the composer's
/// media with it. Answers the note as it was. No auth and no `is_active`
/// check: the handler authorizes its caller, and a moderator's removal
/// (spec 2026-12-18, M4) runs it for a suspended author too.
pub(crate) async fn delete_note(
    state: &AppState,
    author: &User,
    note_iri: &str,
) -> Result<Value, DeleteNoteError> {
    let Ok(pod) = state.stores.pod(author.id) else {
        return Err(DeleteNoteError::Unavailable);
    };
    // Read before the deletion: the Delete is addressed where the publication
    // went, and the response is the deleted status the client is about to
    // remove from its UI. A status that isn't there is a 404, not a 200 that
    // deleted nothing.
    let Some(note) = brolly_store::collection::read_record(&pod.read_store(), note_iri) else {
        return Err(DeleteNoteError::NotFound);
    };

    let base = format!("https://{}.{}", author.username, state.base_domain);
    let actor = webid::actor(&author.username, &state.base_domain);
    let activity = json!({
        "type": "Delete",
        "id": format!("{base}/~/activities/{}", uuid::Uuid::new_v4()),
        "actor": actor,
        "to": note.get("to").cloned().unwrap_or_else(|| json!([])),
        "cc": note.get("cc").cloned().unwrap_or_else(|| json!([])),
        "object": note_iri,
    });

    match crate::outbox::deliver(state, author, &actor, &activity).await {
        Ok(()) => Ok(note),
        Err(crate::outbox::DeliverError::Refused(refusal)) => {
            Err(DeleteNoteError::Refused(refusal.describe()))
        }
        Err(crate::outbox::DeliverError::Failed | crate::outbox::DeliverError::MediaGone) => {
            Err(DeleteNoteError::Failed)
        }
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
    let note = match delete_note(&state, &user, &iri).await {
        Ok(note) => note,
        Err(DeleteNoteError::NotFound) => return not_found(),
        Err(DeleteNoteError::Unavailable) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
        }
        Err(DeleteNoteError::Refused(refusal)) => {
            return error(StatusCode::BAD_REQUEST, refusal);
        }
        Err(DeleteNoteError::Failed) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong. Try again.",
            );
        }
    };

    let author = author_for(&state, &user).await;
    match render(&state, &note, &author).await {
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
    /// Posting defaults (Mastodon Tier 1, spec T13): JSON's nested `source`,
    /// kept loose so a shape we don't expect never fails the whole parse.
    source: Option<Value>,
    /// The same, as a form's bracket keys.
    #[serde(rename = "source[privacy]")]
    source_privacy: Option<String>,
    #[serde(rename = "source[sensitive]")]
    source_sensitive: Option<String>,
    #[serde(rename = "source[language]")]
    source_language: Option<String>,
}

/// `source` in an `update_credentials` body (spec T13).
#[derive(Deserialize, Default, Clone)]
pub struct SourceUpdate {
    privacy: Option<String>,
    sensitive: Option<serde_json::Value>,
    language: Option<String>,
}

impl CredentialsUpdate {
    /// The posting defaults this update sets, whichever body shape carried
    /// them: `(privacy, sensitive, language)`.
    fn source(&self) -> (Option<String>, Option<bool>, Option<String>) {
        let nested: SourceUpdate = self
            .source
            .clone()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let privacy = self
            .source_privacy
            .clone()
            .or(nested.privacy)
            .filter(|p| matches!(p.as_str(), "public" | "unlisted" | "private"));
        let sensitive =
            self.source_sensitive
                .as_deref()
                .and_then(flag_value)
                .or(match nested.sensitive {
                    Some(Value::Bool(b)) => Some(b),
                    Some(Value::String(s)) => flag_value(&s),
                    _ => None,
                });
        let language = self
            .source_language
            .clone()
            .or(nested.language)
            .filter(|l| !l.trim().is_empty());
        (privacy, sensitive, language)
    }
}

/// axum's default body limit: today's bound on `update_credentials`' JSON
/// and form bodies, kept under the route's larger multipart limit.
pub(crate) const FORM_LIMIT: usize = 2 * 1024 * 1024;
/// One multipart text field's bound (stage 4d, P8).
const TEXT_FIELD_LIMIT: usize = 64 * 1024;

/// The body, read as today (buffered) or left whole for the multipart reader.
enum CredentialsBody {
    Buffered(axum::body::Bytes),
    Multipart(Box<axum::extract::Request>),
}

/// A multipart update's images, staged and typed (stage 4d, P8).
#[derive(Default)]
struct CredentialFiles {
    avatar: Option<(brolly_store::blobs::Staged, String)>,
    header: Option<(brolly_store::blobs::Staged, String)>,
}

impl CredentialFiles {
    fn is_empty(&self) -> bool {
        self.avatar.is_none() && self.header.is_none()
    }
}

/// Today's parse, unchanged: `contains("json")` is JSON, anything else a
/// form, each defaulting to "nothing set".
fn parse_update(content_type: &str, body: &[u8]) -> CredentialsUpdate {
    if content_type.contains("json") {
        serde_json::from_slice(body).unwrap_or_default()
    } else {
        serde_urlencoded::from_bytes(body).unwrap_or_default()
    }
}

/// A multipart flag's value.
fn flag_value(text: &str) -> Option<bool> {
    match text.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// Read a multipart `update_credentials` (stage 4d, P8): the text fields,
/// bounded, and each image streamed into the blob store under the upload
/// limit and the quota. Anything else is skipped, drained within the
/// route's bound.
async fn read_credentials_multipart(
    state: &AppState,
    user: &User,
    request: axum::extract::Request,
) -> Result<(CredentialsUpdate, CredentialFiles), Response> {
    use axum::extract::FromRequest as _;
    let mut multipart = axum::extract::Multipart::from_request(request, state)
        .await
        .map_err(IntoResponse::into_response)?;
    let blobs = state
        .stores
        .blobs(user.id)
        .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed"))?;
    let read_failed = |e: axum::extract::multipart::MultipartError| {
        over_limit(&e).unwrap_or_else(|| error(e.status(), &e.body_text()))
    };
    let mut update = CredentialsUpdate::default();
    let mut files = CredentialFiles::default();
    let mut room = crate::pod::quota_room(state, user).await;
    while let Some(mut field) = multipart.next_field().await.map_err(read_failed)? {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "display_name" | "note" | "locked" | "bot" | "discoverable" | "source[privacy]"
            | "source[sensitive]" | "source[language]" => {
                let mut text = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(read_failed)? {
                    if text.len() + chunk.len() > TEXT_FIELD_LIMIT {
                        return Err(error(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            &format!("Validation failed: {name} is too long"),
                        ));
                    }
                    text.extend_from_slice(&chunk);
                }
                let text = String::from_utf8_lossy(&text).into_owned();
                match name.as_str() {
                    "display_name" => update.display_name = Some(text),
                    "note" => update.note = Some(text),
                    "locked" => update.locked = flag_value(&text),
                    "bot" => update.bot = flag_value(&text),
                    "source[privacy]" => update.source_privacy = Some(text),
                    "source[sensitive]" => update.source_sensitive = Some(text),
                    "source[language]" => update.source_language = Some(text),
                    _ => update.discoverable = flag_value(&text),
                }
            }
            "avatar" | "header" => {
                let label = if name == "avatar" { "Avatar" } else { "Header" };
                let media_type = field
                    .content_type()
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let bare = brolly_domain::syntax::media_type_of(&media_type);
                if !brolly_domain::media::is_allowed_media_type(bare) || !bare.starts_with("image/")
                {
                    return Err(error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        &format!("Validation failed: {label} content type is invalid"),
                    ));
                }
                let limits = crate::upload::Limits {
                    size: state.max_upload_bytes as u64,
                    quota_room: room,
                };
                let chunks = futures_util::stream::unfold(field, |mut field| async move {
                    field.chunk().await.transpose().map(|chunk| (chunk, field))
                });
                let staged =
                    match crate::upload::stream_blob(Box::pin(chunks), &blobs, limits, None, |_| {
                        Ok(())
                    })
                    .await
                    {
                        Ok(staged) => staged,
                        Err(crate::upload::UploadError::Interrupted(e)) => {
                            return Err(read_failed(e));
                        }
                        Err(crate::upload::UploadError::TooLarge { .. }) => {
                            return Err(error(
                                StatusCode::PAYLOAD_TOO_LARGE,
                                "Request payload is too large",
                            ));
                        }
                        Err(crate::upload::UploadError::OverQuota) => {
                            return Err(error(
                                StatusCode::INSUFFICIENT_STORAGE,
                                "The pod is at its quota",
                            ));
                        }
                        Err(crate::upload::UploadError::Idle) => {
                            return Err(error(StatusCode::REQUEST_TIMEOUT, "Upload stalled"));
                        }
                        Err(e) => {
                            tracing::error!(error = ?e, "a profile image upload failed");
                            return Err(error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed"));
                        }
                    };
                if staged.byte_size() == 0 {
                    continue;
                }
                // The second image has the room the first left.
                room = room.map(|r| r.saturating_sub(staged.byte_size()));
                let recorded = brolly_domain::media::recorded_type(&media_type);
                if name == "avatar" {
                    files.avatar = Some((staged, recorded));
                } else {
                    files.header = Some((staged, recorded));
                }
            }
            _ => {}
        }
    }
    Ok((update, files))
}

/// The digest of the file `target` names in the member's pod, if it is one.
fn digest_at(r: &impl PodRead, target: &str) -> Option<String> {
    r.meta(target).ok().flatten()?.blob.map(|b| b.digest)
}

/// Replace every `<webid> predicate ?o` in the profile document with
/// `target`, or with nothing.
fn point_profile_at(
    w: &mut brolly_store::resources::PodWrite<'_>,
    webid: &str,
    document: &str,
    predicate: &str,
    target: Option<&str>,
) -> Result<(), StoreError> {
    use oxigraph_model::{GraphName, NamedNode, NamedNodeRef, NamedOrBlankNodeRef, Quad};
    let old: Vec<Quad> = w
        .quads_for_pattern(
            Some(NamedOrBlankNodeRef::NamedNode(NamedNodeRef::new_unchecked(
                webid,
            ))),
            Some(NamedNodeRef::new_unchecked(predicate)),
            None,
            Some(oxigraph_model::GraphNameRef::NamedNode(
                NamedNodeRef::new_unchecked(document),
            )),
        )
        .collect::<Result<_, _>>()
        .map_err(|e| StoreError::Backend(e.to_string()))?;
    w.remove_quads(&old)?;
    if let Some(target) = target {
        w.insert(&[Quad::new(
            NamedNode::new_unchecked(webid),
            NamedNode::new_unchecked(predicate),
            NamedNode::new_unchecked(target),
            GraphName::NamedNode(NamedNode::new_unchecked(document)),
        )])?;
    }
    Ok(())
}

/// `PATCH /api/v1/accounts/update_credentials`
///
/// Every field is optional and absent means *unchanged* — a client sending only
/// `locked` must not blank the display name it did not mention.
///
/// With media on (stage 4d, P8), a multipart body may carry `avatar` and
/// `header` images: each becomes a marked, public upload in `/~/media/`,
/// and `foaf:depiction` or `as:image` points at it. JSON and form bodies are
/// read and bounded exactly as before, in the same place: before the host
/// and the credential are checked.
pub async fn update_credentials(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    request: axum::extract::Request,
) -> Response {
    use axum::extract::FromRequest as _;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let multipart = state.media_sync && content_type.starts_with("multipart/form-data");
    // Today's extractor, in today's place: before `wrong_host` and the auth
    // check. `Limited` at FORM_LIMIT under the route's larger limit gives the
    // same `LengthLimitError` rejection, so the same 413 and text (and a body
    // that fails mid-read the same 400).
    let body = if multipart {
        CredentialsBody::Multipart(Box::new(request))
    } else {
        let limited = request
            .map(|body| axum::body::Body::new(http_body_util::Limited::new(body, FORM_LIMIT)));
        match axum::body::Bytes::from_request(limited, &state).await {
            Ok(bytes) => CredentialsBody::Buffered(bytes),
            Err(rejection) => return rejection.into_response(),
        }
    };
    if wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, grant, via) = match authenticated(&state, &headers, &method, &uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:accounts") {
        return error(StatusCode::FORBIDDEN, "This action requires write scope");
    }
    let (update, files) = match body {
        // With media off a multipart body lands here and changes nothing
        // (stage 4d, SPEC CONFLICT 7).
        CredentialsBody::Buffered(bytes) => (
            parse_update(&content_type, &bytes),
            CredentialFiles::default(),
        ),
        CredentialsBody::Multipart(request) => {
            match read_credentials_multipart(&state, &user, *request).await {
                Ok(read) => read,
                Err(refused) => return refused,
            }
        }
    };

    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let id = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);

    // Media (stage 4d, P8, P9): the new images' digests are queued due in a
    // day, before anything is placed, so the cleanup finds the bytes
    // whatever happens below. What they replace is queued due now only
    // after the write: queued before it, a cleanup tick in between would
    // judge the old file still linked and drop its row.
    if !files.is_empty() {
        let new: Vec<String> = [&files.avatar, &files.header]
            .into_iter()
            .flatten()
            .map(|(staged, _)| staged.digest().to_string())
            .collect();
        if let Err(e) = crate::media::queue(
            &state.pool,
            user.id,
            &new,
            time::OffsetDateTime::now_utc() + time::Duration::hours(24),
            false,
        )
        .await
        {
            tracing::error!(error = %e, user = %user.id, "a profile image could not be queued");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    }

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
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let subject = subject_for(&state, &user, &grant, via);
    let images = [
        (files.avatar.as_ref(), brolly_domain::vocab::FOAF_DEPICTION),
        (files.header.as_ref(), brolly_domain::vocab::AS2_IMAGE),
    ];
    // Each image is placed before the write; a `BlobMissing` (identical
    // bytes released in between) places again and retries the whole write,
    // once (P1).
    let mut written = Err(StoreError::BlobMissing);
    for _ in 0..2 {
        if let Some(e) = images
            .iter()
            .filter_map(|(file, _)| *file)
            .find_map(|(staged, _)| staged.place().err())
        {
            written = Err(e);
            break;
        }
        written = pod.write(|w| {
            // Merge onto what is stored, so an absent field is untouched rather
            // than reset. The predecessor's version of this is where `locked` went
            // to die. Read in the same write, so nothing lands in between.
            let before = brolly_solid::profile::read(&*w, &id, &document);
            let media = brolly_solid::profile::media(&*w, &id, &document);
            // What each new image replaces, read in the same write.
            let mut replaced = Vec::new();
            for (file, old) in [
                (files.avatar.as_ref(), media.depiction.as_deref()),
                (files.header.as_ref(), media.image.as_deref()),
            ] {
                if file.is_some()
                    && let Some(digest) = old.and_then(|t| digest_at(&*w, t))
                {
                    replaced.push(digest);
                }
            }
            for (file, predicate) in images {
                let Some((staged, recorded)) = file else {
                    continue;
                };
                let path = format!("/~/media/{}", status_id::mint_note_id());
                let iri = format!("{base}{path}");
                let body = brolly_solid::ldp::Body::Binary(staged.meta(recorded.clone()));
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
                let mark = brolly_store::media::Mark::now(brolly_store::media::Via::Mastodon);
                let quads = brolly_store::media::description(&*w, &iri, None, Some(&mark))?;
                w.set_description(&iri, &quads)?;
                w.put(
                    &format!("{iri}.acl"),
                    brolly_store::resources::Content::Auxiliary(&brolly_store::media::public_acl(
                        &iri, &id,
                    )),
                )?;
                point_profile_at(w, &id, &document, predicate, Some(&iri))?;
            }
            let mut profile = before.clone();
            if let Some(name) = update.display_name.clone() {
                profile.display_name = name;
            }
            if let Some(note) = update.note.clone() {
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
                // Mastodon Tier 1 (spec T10, D10): an explicit choice is the
                // directory opt-in, on a predicate of its own.
                if state.mastodon_tier_1 {
                    brolly_solid::profile::set_listed_in_directory(
                        w,
                        &id,
                        &document,
                        discoverable,
                    )?;
                }
            }
            brolly_solid::profile::write(w, &id, &document, &profile)?;
            // Mastodon Tier 1 (spec T13): posting defaults, in the member's
            // settings document. Off, `source[…]` is ignored, as before.
            let (privacy, sensitive, language) = update.source();
            if state.mastodon_tier_1
                && (privacy.is_some() || sensitive.is_some() || language.is_some())
            {
                let mut settings = crate::social::mastodon_settings(&*w, &root);
                if privacy.is_some() {
                    settings.preferences.visibility = privacy;
                }
                if sensitive.is_some() {
                    settings.preferences.sensitive = sensitive;
                }
                if language.is_some() {
                    settings.preferences.language = language;
                }
                crate::social::write_mastodon_settings(w, &root, &settings)?;
            }
            Ok((
                replaced,
                (before, media),
                (
                    brolly_solid::profile::read(&*w, &id, &document),
                    brolly_solid::profile::media(&*w, &id, &document),
                ),
            ))
        });
        if !matches!(written, Err(StoreError::BlobMissing)) {
            break;
        }
    }
    let (replaced, before, after) = match written {
        Ok(read) => read,
        Err(e) => {
            crate::profile_sync::abandon(&state, &user, ensured).await;
            tracing::error!(error = %e, "profile update failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    };
    drop(files);
    if !replaced.is_empty()
        && let Err(e) = crate::media::queue(
            &state.pool,
            user.id,
            &replaced,
            time::OffsetDateTime::now_utc(),
            false,
        )
        .await
    {
        // The cleanup's backfill (`media requeue`) finds it again.
        tracing::warn!(error = %e, user = %user.id, "a replaced profile picture was not queued for cleanup");
    }
    // Mastodon Tier 1 (spec T10): the directory shows an opt-in at once.
    if state.mastodon_tier_1 {
        state.directory.invalidate().await;
    }
    crate::profile_sync::after_edit(
        &state,
        &user,
        ensured,
        crate::profile_sync::Wrote::Replaced,
        (&before.0, &before.1),
        (&after.0, &after.1),
    )
    .await;

    let author = author_for(&state, &user).await;
    Json(translate::account(&author, &state.base_domain)).into_response()
}

/// `DELETE /api/v1/profile/avatar` (stage 4d, P8).
pub async fn delete_profile_avatar(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    clear_profile_picture(
        &state,
        &headers,
        &method,
        &uri,
        brolly_domain::vocab::FOAF_DEPICTION,
    )
    .await
}

/// `DELETE /api/v1/profile/header` (stage 4d, P8).
pub async fn delete_profile_header(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
) -> Response {
    clear_profile_picture(
        &state,
        &headers,
        &method,
        &uri,
        brolly_domain::vocab::AS2_IMAGE,
    )
    .await
}

/// The two profile `DELETE`s: with media off, the API's JSON 404 as the
/// wildcard answered before, ahead of the host and auth checks. With it on,
/// the WebID's `predicate` is removed, the old target queued due now, and
/// the account answered.
async fn clear_profile_picture(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    predicate: &str,
) -> Response {
    if !state.media_sync {
        return not_found();
    }
    if wrong_host(state, headers) {
        return not_found();
    }
    let (user, grant, _) = match authenticated(state, headers, method, uri).await {
        Ok(member) => member,
        Err(refused) => return refused,
    };
    if !oauth::has_scope(&grant.scopes, "write:accounts") {
        return error(StatusCode::FORBIDDEN, "This action requires write scope");
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable");
    };
    let id = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);
    let ensured = match crate::profile_sync::before_edit(state, &user).await {
        Ok(ensured) => ensured,
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "a profile edit's pending row could not be made; the edit is refused");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    };
    let written = pod.write(|w| {
        let before = brolly_solid::profile::read(&*w, &id, &document);
        let media = brolly_solid::profile::media(&*w, &id, &document);
        let old = if predicate == brolly_domain::vocab::FOAF_DEPICTION {
            media.depiction.clone()
        } else {
            media.image.clone()
        };
        let old_digest = old.as_deref().and_then(|t| digest_at(&*w, t));
        point_profile_at(w, &id, &document, predicate, None)?;
        Ok((
            old_digest,
            (before, media),
            (
                brolly_solid::profile::read(&*w, &id, &document),
                brolly_solid::profile::media(&*w, &id, &document),
            ),
        ))
    });
    let (old_digest, before, after) = match written {
        Ok(read) => read,
        Err(e) => {
            crate::profile_sync::abandon(state, &user, ensured).await;
            tracing::error!(error = %e, "clearing a profile picture failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    };
    if let Some(digest) = old_digest
        && let Err(e) = crate::media::queue(
            &state.pool,
            user.id,
            &[digest],
            time::OffsetDateTime::now_utc(),
            false,
        )
        .await
    {
        // The cleanup's backfill (`media requeue`) finds it again.
        tracing::warn!(error = %e, user = %user.id, "a cleared profile picture was not queued for cleanup");
    }
    crate::profile_sync::after_edit(
        state,
        &user,
        ensured,
        crate::profile_sync::Wrote::Replaced,
        (&before.0, &before.1),
        (&after.0, &after.1),
    )
    .await;
    let author = author_for(state, &user).await;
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
    let query = query.as_deref();
    let one = |name: &str| repeated(query, name).into_iter().next();
    let types = repeated(query, "types");
    let excluded = repeated(query, "exclude_types");
    let wanted = |kind: &str| {
        (types.is_empty() || types.iter().any(|t| t == kind)) && !excluded.iter().any(|t| t == kind)
    };
    let limit = page_limit(one("limit").and_then(|n| n.parse().ok()));
    let mut entries = match notifications_for(&state, &user, &wanted).await {
        Ok(entries) => entries,
        Err(refused) => return refused,
    };

    let max_id = one("max_id");
    let since_id = one("since_id");
    let min_id = one("min_id");
    entries.retain(|n| {
        max_id.as_ref().is_none_or(|max| n.id < *max)
            && since_id.as_ref().is_none_or(|since| n.id > *since)
            && min_id.as_ref().is_none_or(|min| n.id > *min)
    });
    // `min_id` pages forward from the cursor: the `limit` nearest above it,
    // still answered newest first. A notification whose status is gone is
    // dropped as it is rendered, so the page is filled past it.
    let forward = min_id.is_some();
    if forward {
        entries.reverse();
    }
    let mut renderer =
        crate::social::Renderer::new(&state, Some(&user)).in_context("notifications");
    let mut out = Vec::new();
    for notification in entries {
        if out.len() == limit {
            break;
        }
        if let Some(rendered) = render_notification(&mut renderer, &notification).await {
            out.push(rendered);
        }
    }
    if forward {
        out.reverse();
    }
    Json(out).into_response()
}

/// One notification, before rendering (spec T9).
pub(crate) struct Notification {
    /// `"{time}|{kind}|{account id}"`, with `|{activity local id}` for the
    /// activity kinds: ids sort as text by time.
    pub id: String,
    pub kind: &'static str,
    /// Fixed width, nine fraction digits.
    pub time: String,
    pub username: String,
    /// The status it is about, for the activity kinds.
    pub status: Option<String>,
    /// Instance moderation's entities (spec 2026-12-18, M7): an
    /// `AccountWarning` under `moderation_warning`, or a `Report` under
    /// `report` with its target's username under `target`. Their
    /// `target_account` is rendered with the notification.
    pub extra: Option<Value>,
}

/// Every notification `user` has of the `wanted` kinds, newest first, by
/// id. The follow kinds always; with Mastodon Tier 1 also mentions,
/// favourites and boosts from the newest 2,000 inbox entries, minus what
/// the member cleared or dismissed (spec T9).
pub(crate) async fn notifications_for(
    state: &AppState,
    user: &User,
    wanted: &(dyn Fn(&str) -> bool + Sync),
) -> Result<Vec<Notification>, Response> {
    let Ok(pod) = state.stores.pod(user.id) else {
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, "Pod unavailable"));
    };
    let me = webid::actor(&user.username, &state.base_domain);
    let tier_1 = state.mastodon_tier_1;

    // Every wanted edge and activity, by the local member it names. Bound
    // before the awaits, so no read of the pod is held across them.
    let mut found: Vec<Found> = Vec::new();
    let mut boosted: Vec<(String, String)> = Vec::new();
    let settings = {
        let read = pod.read_store();
        for (kind, role) in [
            ("follow", Role::Follower),
            ("follow_request", Role::Pending),
        ] {
            if wanted(kind) {
                for edge in follows::edges(&read, &me, role) {
                    if let Some(username) = local_username(state, &edge.actor) {
                        let time = edge.since.unwrap_or_else(|| UNDATED.to_string());
                        found.push((time, kind, username, None));
                    }
                }
            }
        }
        if tier_1 {
            // Mastodon Tier 2 (spec 2026-12-18, T2): who the member follows
            // with notifications on.
            let notify = if wanted("status") {
                notify_set(state, &read, &me)
            } else {
                Default::default()
            };
            let inbox = webid::inbox(&user.username, &state.base_domain);
            let own_notes = format!("https://{}.{}/~/notes/", user.username, state.base_domain);
            // Tier 2 (spec T3): an `Update` stored for a member the edit
            // newly mentioned is their mention.
            let kinds: &[&str] = if state.mastodon_tier_2 {
                &["Create", "Like", "Announce", "Update"]
            } else {
                &["Create", "Like", "Announce"]
            };
            let entries =
                brolly_store::collection::timeline(&read, &inbox, kinds, NOTIFICATION_WINDOW, None);
            let looking = Looking {
                me: &me,
                own_notes: &own_notes,
                notify: &notify,
                wanted,
            };
            for entry in entries {
                if let Some(one) = classify(
                    state,
                    &read,
                    &looking,
                    &entry.activity,
                    &entry.activity_type,
                    &entry.received_at,
                ) {
                    found.push(one);
                }
            }
            // Tier 2 (spec T4): the member's own polls that have ended.
            if state.mastodon_tier_2 && wanted("poll") {
                let outbox = webid::outbox(&user.username, &state.base_domain);
                let now = brolly_mastodon::settings::fixed_width(&crate::social::now_stamp());
                for entry in brolly_store::collection::timeline(
                    &read,
                    &outbox,
                    &["Create"],
                    NOTIFICATION_WINDOW,
                    None,
                ) {
                    let Some(record) =
                        brolly_store::collection::read_record(&read, &entry.activity)
                    else {
                        continue;
                    };
                    let note = &record["object"];
                    let (Some(iri), Some(end)) = (note["id"].as_str(), note["endTime"].as_str())
                    else {
                        continue;
                    };
                    let end = brolly_mastodon::settings::fixed_width(end);
                    if !brolly_mastodon::poll::is_question(note) || end > now {
                        continue;
                    }
                    let local = iri.rsplit('/').next().unwrap_or_default().to_string();
                    found.push((
                        end,
                        "poll",
                        user.username.clone(),
                        Some((local, iri.to_string())),
                    ));
                }
            }
            // Tier 2 (spec T3): the member's own boosts, to learn below
            // whether their note was edited since.
            if state.mastodon_tier_2 && wanted("update") {
                let outbox = webid::outbox(&user.username, &state.base_domain);
                for entry in brolly_store::collection::timeline(
                    &read,
                    &outbox,
                    &["Announce"],
                    NOTIFICATION_WINDOW,
                    None,
                ) {
                    if let Some(note) =
                        brolly_store::collection::read_record(&read, &entry.activity)
                            .and_then(|a| a["object"].as_str().map(str::to_string))
                    {
                        boosted.push((note, entry.received_at));
                    }
                }
            }
            let root = crate::social::root_of(state, user);
            Some(crate::social::mastodon_settings(&read, &root))
        } else {
            None
        }
    };
    // Tier 2 (spec T4): a poll the member voted in that has ended, from its
    // author, at its end.
    if state.mastodon_tier_2 && wanted("poll") {
        let voted: Vec<String> = settings
            .as_ref()
            .map(|s| s.votes.iter().map(|v| v.question.clone()).collect())
            .unwrap_or_default();
        let now = brolly_mastodon::settings::fixed_width(&crate::social::now_stamp());
        for question in voted {
            let Some(username) = url::Url::parse(&question).ok().and_then(|url| {
                url.host_str()
                    .and_then(|host| extract::subdomain_user(host, &state.base_domain))
            }) else {
                continue;
            };
            if username == user.username {
                continue;
            }
            let Ok(Some(owner)) = db::find_by_username(&state.pool, &username).await else {
                continue;
            };
            let Some(end) = state.stores.pod(owner.id).ok().and_then(|pod| {
                brolly_store::collection::read_record(&pod.read_store(), &question)
                    .and_then(|n| n["endTime"].as_str().map(str::to_string))
            }) else {
                continue;
            };
            let end = brolly_mastodon::settings::fixed_width(&end);
            if end > now {
                continue;
            }
            let local = question.rsplit('/').next().unwrap_or_default().to_string();
            found.push((end, "poll", username, Some((local, question))));
        }
    }
    // Tier 2 (spec T3): a boosted note edited after the boost is an
    // `update`, from its author, at the edit's time.
    for (note, boosted_at) in boosted {
        let Some(username) = url::Url::parse(&note).ok().and_then(|url| {
            url.host_str()
                .and_then(|host| extract::subdomain_user(host, &state.base_domain))
        }) else {
            continue;
        };
        let Ok(Some(owner)) = db::find_by_username(&state.pool, &username).await else {
            continue;
        };
        if owner.id == user.id {
            continue;
        }
        let Some(updated) = state.stores.pod(owner.id).ok().and_then(|pod| {
            brolly_store::collection::read_record(&pod.read_store(), &note)
                .and_then(|n| n["updated"].as_str().map(str::to_string))
        }) else {
            continue;
        };
        let updated = brolly_mastodon::settings::fixed_width(&updated);
        if updated <= brolly_mastodon::settings::fixed_width(&boosted_at) {
            continue;
        }
        let local = note.rsplit('/').next().unwrap_or_default().to_string();
        found.push((updated, "update", username, Some((local, note))));
    }
    finish(state, user, found, settings, wanted, true).await
}

/// The checks every notification gets, on what was found (spec T9, R9):
/// account ids (active members only), the moderation notices when
/// `notices`, cleared and dismissed, limits, blocks and mutes, muted
/// threads and filters. Newest first.
async fn finish(
    state: &AppState,
    user: &User,
    found: Vec<Found>,
    settings: Option<brolly_mastodon::settings::MastodonSettings>,
    wanted: &(dyn Fn(&str) -> bool + Sync),
    notices: bool,
) -> Result<Vec<Notification>, Response> {
    let tier_1 = state.mastodon_tier_1;
    // The ids need account ids, so the members are read in one query,
    // active only: a disabled member is no notification.
    let usernames: Vec<&str> = found.iter().map(|(_, _, name, _)| name.as_str()).collect();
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
                return Err(error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Notifications unavailable",
                ));
            }
        };
    let mut entries: Vec<Notification> = found
        .into_iter()
        .filter_map(|(time, kind, username, activity)| {
            let account = translate::encode_account_id(*ids.get(&username)?);
            let (id, status) = match activity {
                Some((local, status)) => (format!("{time}|{kind}|{account}|{local}"), Some(status)),
                None => (format!("{time}|{kind}|{account}"), None),
            };
            Some(Notification {
                id,
                kind,
                time,
                username,
                status,
                extra: None,
            })
        })
        .collect();
    // Instance moderation's notices (spec 2026-12-18, M7), merged here so
    // the list, by id, the unread count and the marker all see them.
    if state.instance_moderation && notices {
        match crate::moderation::notices_for(state, user).await {
            Ok(notices) => entries.extend(notices.into_iter().filter(|n| wanted(n.kind))),
            Err(e) => {
                tracing::error!(error = %e, "reading moderation notices failed");
                return Err(error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Notifications unavailable",
                ));
            }
        }
    }
    if let Some(settings) = settings {
        entries.retain(|n| {
            settings
                .cleared_before
                .as_ref()
                .is_none_or(|cleared| n.time > *cleared)
                && !settings.dismissed.contains(&n.id)
        });
    }
    // A limited account's mention, favourite or boost doesn't notify someone
    // who doesn't follow it (spec 2026-12-18, M6). Applied when read, so
    // lifting the limit brings them back.
    if state.instance_moderation {
        let limits = crate::moderation::limit_filter(state, Some(user)).await;
        if !limits.is_empty() {
            entries.retain(|n| {
                !(matches!(n.kind, "mention" | "favourite" | "reblog")
                    && limits.hides(&webid::actor(&n.username, &state.base_domain)))
            });
        }
    }
    // Blocked accounts never notify; muted ones don't when the mute hides
    // notifications (spec T11).
    if tier_1 {
        let mut renderer = crate::social::Renderer::new(state, Some(user));
        let mut kept = Vec::with_capacity(entries.len());
        for notification in entries {
            // The instance's own notices aren't the account's to mute.
            if notification.extra.is_some() {
                kept.push(notification);
                continue;
            }
            let actor = webid::actor(&notification.username, &state.base_domain);
            if !renderer.hides_notifications(&actor) && !renderer.blocked(&actor).await {
                kept.push(notification);
            }
        }
        entries = kept;
    }
    // Mastodon Tier 2 (spec 2026-12-18, T2, T9): a muted thread's
    // notifications are dropped here, so the list, by id, the unread count,
    // streaming and push agree.
    if state.mastodon_tier_2 {
        entries = crate::tier_2::drop_muted_threads(state, user, entries).await;
        entries = crate::tier_2::drop_filtered(state, user, entries).await;
    }
    entries.sort_by(|a, b| b.id.cmp(&a.id));
    Ok(entries)
}

/// Who the member follows with notifications on (Tier 2, spec T2).
fn notify_set(
    state: &AppState,
    read: &impl brolly_store::resources::PodRead,
    me: &str,
) -> std::collections::HashSet<String> {
    if !state.mastodon_tier_2 {
        return Default::default();
    }
    follows::edges(read, me, Role::Following)
        .into_iter()
        .filter(|e| follows::options(read, me, &e.actor).notify)
        .map(|e| e.actor)
        .collect()
}

/// The one notification an inbox entry makes for `user`, with every check
/// the list applies (spec R9): what a live event resolves to, in one
/// entry's cost.
pub(crate) async fn notification_from_entry(
    state: &AppState,
    user: &User,
    activity_iri: &str,
    activity_type: &str,
    received_at: &str,
) -> Option<Notification> {
    if !state.mastodon_tier_1 {
        return None;
    }
    let pod = state.stores.pod(user.id).ok()?;
    let me = webid::actor(&user.username, &state.base_domain);
    let own_notes = format!("https://{}.{}/~/notes/", user.username, state.base_domain);
    let (one, settings) = {
        let read = pod.read_store();
        let notify = notify_set(state, &read, &me);
        let looking = Looking {
            me: &me,
            own_notes: &own_notes,
            notify: &notify,
            wanted: &|_| true,
        };
        let one = classify(
            state,
            &read,
            &looking,
            activity_iri,
            activity_type,
            received_at,
        );
        let root = crate::social::root_of(state, user);
        (one, crate::social::mastodon_settings(&read, &root))
    };
    finish(state, user, vec![one?], Some(settings), &|_| true, false)
        .await
        .ok()?
        .into_iter()
        .next()
}

/// The `follow` or `follow_request` notification a follow edge makes, with
/// the list's checks (spec R9).
pub(crate) async fn notification_for_follow(
    state: &AppState,
    user: &User,
    follower: &str,
    pending: bool,
) -> Option<Notification> {
    let pod = state.stores.pod(user.id).ok()?;
    let me = webid::actor(&user.username, &state.base_domain);
    let (kind, role) = if pending {
        ("follow_request", Role::Pending)
    } else {
        ("follow", Role::Follower)
    };
    let username = local_username(state, follower)?;
    let (since, settings) = {
        let read = pod.read_store();
        let edge = follows::edge(&read, &me, role, follower)?;
        let root = crate::social::root_of(state, user);
        let settings = state
            .mastodon_tier_1
            .then(|| crate::social::mastodon_settings(&read, &root));
        (edge.since.unwrap_or_else(|| UNDATED.to_string()), settings)
    };
    finish(
        state,
        user,
        vec![(since, kind, username, None)],
        settings,
        &|_| true,
        false,
    )
    .await
    .ok()?
    .into_iter()
    .next()
}

/// What one inbox entry is classified against (spec R9).
struct Looking<'a> {
    me: &'a str,
    own_notes: &'a str,
    notify: &'a std::collections::HashSet<String>,
    wanted: &'a (dyn Fn(&str) -> bool + Sync),
}

/// One inbox entry as a notification, before the checks every notification
/// gets (spec R9): the list's loop and the event path both call it.
fn classify(
    state: &AppState,
    read: &impl brolly_store::resources::PodRead,
    looking: &Looking<'_>,
    activity_iri: &str,
    activity_type: &str,
    received_at: &str,
) -> Option<Found> {
    let edited = activity_type == "Update";
    let mut kind = match activity_type {
        "Create" | "Update" => "mention",
        "Like" => "favourite",
        "Announce" => "reblog",
        _ => return None,
    };
    let maybe_status = kind == "mention" && !looking.notify.is_empty();
    if !(looking.wanted)(kind) && !maybe_status {
        return None;
    }
    let activity = brolly_store::collection::read_record(read, activity_iri)?;
    let actor = activity["actor"].as_str()?;
    if actor == looking.me {
        return None;
    }
    let status = if kind == "mention" {
        let note = &activity["object"];
        // Votes are never statuses (Tier 2, spec T4).
        if state.mastodon_tier_2 && brolly_mastodon::translate::is_vote(note) {
            return None;
        }
        let names_me = note["tag"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|t| t["type"] == "Mention" && t["href"] == looking.me);
        if !names_me || !(looking.wanted)("mention") {
            // Tier 2 (spec T2): a post by someone followed with
            // notifications on, not a reply, is a `status`.
            if !edited
                && looking.notify.contains(actor)
                && note.get("inReplyTo").is_none_or(Value::is_null)
            {
                kind = "status";
            } else {
                return None;
            }
        }
        note["id"].as_str().map(str::to_string)
    } else {
        // Checked on the string before anything is read.
        activity["object"]
            .as_str()
            .filter(|o| o.starts_with(looking.own_notes))
            .map(str::to_string)
    };
    let (Some(status), Some(username)) = (status, local_username(state, actor)) else {
        return None;
    };
    let local = activity_iri
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_string();
    let time = brolly_mastodon::settings::fixed_width(received_at);
    Some((time, kind, username, Some((local, status))))
}

/// A notification as found: time, kind, the member's username, and for an
/// activity kind its local id and status.
type Found = (String, &'static str, String, Option<(String, String)>);

/// How many inbox entries the activity kinds are found among (spec T9).
const NOTIFICATION_WINDOW: usize = 2000;

/// A notification as Mastodon's entity; `None` when its account or status
/// is gone, or the status is no longer readable.
pub(crate) async fn render_notification(
    renderer: &mut crate::social::Renderer<'_>,
    notification: &Notification,
) -> Option<Value> {
    let member = renderer.user(&notification.username).await?;
    let author = renderer.author_of_user(&member).await;
    let account = translate::account(&author, renderer.base_domain());
    let mut rendered = json!({
        "id": notification.id,
        "type": notification.kind,
        "created_at": millis(&notification.time),
        "account": account,
    });
    if let Some(extra) = &notification.extra {
        if let Some(warning) = extra.get("moderation_warning") {
            let mut warning = warning.clone();
            warning["target_account"] = rendered["account"].clone();
            rendered["moderation_warning"] = warning;
        }
        if let Some(report) = extra.get("report") {
            // A report whose target is gone has no notification (M7).
            let target = renderer.user(extra["target"].as_str()?).await?;
            let target = renderer.author_of_user(&target).await;
            let mut report = report.clone();
            report["target_account"] = translate::account(&target, renderer.base_domain());
            rendered["report"] = report;
        }
    }
    if let Some(status) = &notification.status {
        let (owner, note) = renderer.readable(status).await?;
        let status_author = renderer.author_of_user(&owner).await;
        rendered["status"] = renderer.status(&note, &status_author).await?;
    }
    Some(rendered)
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
/// Set a `Link` header naming the next page (and, when given, the previous
/// one), as Mastodon clients page by (spec T3).
pub(crate) fn with_links(
    mut response: Response,
    next: Option<String>,
    prev: Option<String>,
) -> Response {
    let mut parts = Vec::new();
    if let Some(next) = next {
        parts.push(format!("<{next}>; rel=\"next\""));
    }
    if let Some(prev) = prev {
        parts.push(format!("<{prev}>; rel=\"prev\""));
    }
    if !parts.is_empty()
        && let Ok(value) = header::HeaderValue::from_str(&parts.join(", "))
    {
        response.headers_mut().insert(header::LINK, value);
    }
    response
}

pub async fn unmatched() -> Response {
    not_found()
}

/// A route for the methods `served` names; every other method answers the
/// wildcard's JSON 404 (spec T14), never axum's 405, so neither a wrong
/// method nor the off switch can tell a client the path exists.
pub(crate) fn only(
    served: axum::routing::MethodRouter<AppState>,
    methods: &[Method],
) -> axum::routing::MethodRouter<AppState> {
    use axum::routing::MethodFilter;
    [
        (Method::GET, MethodFilter::GET),
        (Method::POST, MethodFilter::POST),
        (Method::PUT, MethodFilter::PUT),
        (Method::PATCH, MethodFilter::PATCH),
        (Method::DELETE, MethodFilter::DELETE),
    ]
    .into_iter()
    .filter(|(method, _)| !methods.contains(method))
    .fold(served, |router, (_, filter)| router.on(filter, unmatched))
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
        .route(
            "/api/v1/accounts/{id}/statuses",
            only(
                get(crate::mastodon_social::account_statuses),
                &[Method::GET],
            ),
        )
        .route("/api/v1/accounts/{id}/followers", get(account_followers))
        .route("/api/v1/accounts/{id}/following", get(account_following))
        .route("/api/v1/accounts/{id}/follow", post(follow_account))
        .route(
            "/api/v1/accounts/{id}/block",
            only(post(crate::mastodon_moderation::block), &[Method::POST]),
        )
        .route(
            "/api/v1/accounts/{id}/unblock",
            only(post(crate::mastodon_moderation::unblock), &[Method::POST]),
        )
        .route(
            "/api/v1/accounts/{id}/mute",
            only(post(crate::mastodon_moderation::mute), &[Method::POST]),
        )
        .route(
            "/api/v1/accounts/{id}/unmute",
            only(post(crate::mastodon_moderation::unmute), &[Method::POST]),
        )
        .route(
            "/api/v1/blocks",
            only(get(crate::mastodon_moderation::blocks), &[Method::GET]),
        )
        .route(
            "/api/v1/mutes",
            only(get(crate::mastodon_moderation::mutes), &[Method::GET]),
        )
        .route(
            "/api/v1/domain_blocks",
            only(
                get(crate::mastodon_moderation::domain_blocks)
                    .post(crate::mastodon_moderation::block_domain)
                    .delete(crate::mastodon_moderation::unblock_domain),
                &[Method::GET, Method::POST, Method::DELETE],
            ),
        )
        .route(
            "/api/v1/directory",
            only(get(crate::mastodon_search::directory), &[Method::GET]),
        )
        .route(
            "/api/v2/search",
            only(get(crate::mastodon_search::search), &[Method::GET]),
        )
        .route(
            "/api/v1/accounts/search",
            only(get(crate::mastodon_search::accounts_search), &[Method::GET]),
        )
        .route(
            "/api/v1/reports",
            only(post(crate::mastodon_moderation::report), &[Method::POST]),
        )
        .route("/api/v1/accounts/{id}/unfollow", post(unfollow_account))
        .route("/api/v1/timelines/home", get(home_timeline))
        .route("/api/v1/timelines/public", get(public_timeline))
        .route(
            "/api/v1/timelines/tag/{hashtag}",
            only(get(crate::mastodon_social::tag_timeline), &[Method::GET]),
        )
        .route(
            "/api/v1/statuses/{id}",
            get(status)
                .delete(delete_status)
                .put(crate::mastodon_edits::edit_status),
        )
        .route(
            "/api/v1/polls/{id}",
            only(get(crate::mastodon_polls::get_poll), &[Method::GET]),
        )
        .route(
            "/api/v1/polls/{id}/votes",
            only(post(crate::mastodon_polls::vote), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/history",
            only(get(crate::mastodon_edits::status_history), &[Method::GET]),
        )
        .route(
            "/api/v1/statuses/{id}/source",
            only(get(crate::mastodon_edits::status_source), &[Method::GET]),
        )
        .route("/api/v1/statuses", post(create_status))
        .route("/api/v1/media", upload.clone())
        .route("/api/v2/media", upload)
        .route("/api/v1/media/{id}", get(get_media).put(update_media))
        // Two images and the text fields (stage 4d, P8): the multipart path
        // is bounded as a whole; JSON and form bodies keep FORM_LIMIT inside.
        .route(
            "/api/v1/accounts/update_credentials",
            axum::routing::patch(update_credentials).layer(axum::extract::DefaultBodyLimit::max(
                2 * max_upload_bytes + FORM_LIMIT,
            )),
        )
        // Registered always; with media off each answers the wildcard's 404
        // first (stage 4d, P8). Every other method keeps the wildcard's 404,
        // never axum's 405.
        .route(
            "/api/v1/profile/avatar",
            axum::routing::delete(delete_profile_avatar)
                .get(unmatched)
                .post(unmatched)
                .put(unmatched)
                .patch(unmatched),
        )
        .route(
            "/api/v1/profile/header",
            axum::routing::delete(delete_profile_header)
                .get(unmatched)
                .post(unmatched)
                .put(unmatched)
                .patch(unmatched),
        )
        .route("/api/v1/follow_requests", get(follow_requests))
        .route("/api/v1/notifications", get(notifications))
        .route(
            "/api/v1/follow_requests/{id}/authorize",
            post(authorize_follow),
        )
        .route("/api/v1/follow_requests/{id}/reject", post(reject_follow))
        // Mastodon Tier 1 (spec T14): registered always; each handler answers
        // what the path answered before when the switch is off.
        .route(
            "/api/v1/favourites",
            only(get(crate::mastodon_social::favourites), &[Method::GET]),
        )
        .route(
            "/api/v1/conversations",
            only(get(crate::mastodon_state::conversations), &[Method::GET]),
        )
        .route(
            "/api/v1/conversations/{id}",
            only(
                axum::routing::delete(crate::mastodon_state::delete_conversation),
                &[Method::DELETE],
            ),
        )
        .route(
            "/api/v1/conversations/{id}/read",
            only(
                post(crate::mastodon_state::read_conversation),
                &[Method::POST],
            ),
        )
        .route(
            "/api/v1/preferences",
            only(get(crate::mastodon_state::preferences), &[Method::GET]),
        )
        .route(
            "/api/v1/notifications/clear",
            only(post(crate::mastodon_state::clear), &[Method::POST]),
        )
        .route(
            "/api/v1/notifications/unread_count",
            only(get(crate::mastodon_state::unread_count), &[Method::GET]),
        )
        .route(
            "/api/v1/notifications/{id}",
            only(get(crate::mastodon_state::notification), &[Method::GET]),
        )
        .route(
            "/api/v1/notifications/{id}/dismiss",
            only(post(crate::mastodon_state::dismiss), &[Method::POST]),
        )
        .route(
            "/api/v1/markers",
            only(
                get(crate::mastodon_state::markers).post(crate::mastodon_state::save_markers),
                &[Method::GET, Method::POST],
            ),
        )
        .route(
            "/api/v1/statuses/{id}/favourite",
            only(post(crate::mastodon_social::favourite), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/unfavourite",
            only(post(crate::mastodon_social::unfavourite), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/reblog",
            only(post(crate::mastodon_social::reblog), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/unreblog",
            only(post(crate::mastodon_social::unreblog), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/pin",
            only(post(crate::mastodon_social::pin), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/unpin",
            only(post(crate::mastodon_social::unpin), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/context",
            only(get(crate::mastodon_social::context), &[Method::GET]),
        )
        .route(
            "/api/v1/statuses/{id}/favourited_by",
            only(get(crate::mastodon_social::favourited_by), &[Method::GET]),
        )
        .route(
            "/api/v1/statuses/{id}/reblogged_by",
            only(get(crate::mastodon_social::reblogged_by), &[Method::GET]),
        )
        // Mastodon Tier 2 (spec 2026-12-18, T11): registered always; each
        // handler answers what the path answered before with the switch off.
        .route(
            "/api/v1/statuses/{id}/bookmark",
            only(post(crate::mastodon_tier_2::bookmark), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/unbookmark",
            only(post(crate::mastodon_tier_2::unbookmark), &[Method::POST]),
        )
        .route(
            "/api/v1/bookmarks",
            only(get(crate::mastodon_tier_2::bookmarks), &[Method::GET]),
        )
        .route(
            "/api/v1/accounts/{id}/note",
            only(post(crate::mastodon_tier_2::account_note), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/mute",
            only(post(crate::mastodon_tier_2::mute_thread), &[Method::POST]),
        )
        .route(
            "/api/v1/statuses/{id}/unmute",
            only(post(crate::mastodon_tier_2::unmute_thread), &[Method::POST]),
        )
        .route(
            "/api/v1/followed_tags",
            only(get(crate::mastodon_tier_2::followed_tags), &[Method::GET]),
        )
        .route(
            "/api/v1/tags/{name}",
            only(get(crate::mastodon_tier_2::get_tag), &[Method::GET]),
        )
        .route(
            "/api/v1/tags/{name}/follow",
            only(post(crate::mastodon_tier_2::follow_tag), &[Method::POST]),
        )
        .route(
            "/api/v1/tags/{name}/unfollow",
            only(post(crate::mastodon_tier_2::unfollow_tag), &[Method::POST]),
        )
        .route(
            "/api/v1/featured_tags",
            only(
                get(crate::mastodon_tier_2::own_featured_tags)
                    .post(crate::mastodon_tier_2::feature_tag),
                &[Method::GET, Method::POST],
            ),
        )
        .route(
            "/api/v1/featured_tags/suggestions",
            only(
                get(crate::mastodon_tier_2::featured_tag_suggestions),
                &[Method::GET],
            ),
        )
        .route(
            "/api/v1/featured_tags/{id}",
            only(
                delete(crate::mastodon_tier_2::unfeature_tag),
                &[Method::DELETE],
            ),
        )
        .route(
            "/api/v1/accounts/{id}/featured_tags",
            only(
                get(crate::mastodon_tier_2::account_featured_tags),
                &[Method::GET],
            ),
        )
        .route(
            "/api/v1/accounts/{id}/pin",
            only(post(crate::mastodon_tier_2::endorse), &[Method::POST]),
        )
        .route(
            "/api/v1/accounts/{id}/unpin",
            only(post(crate::mastodon_tier_2::unendorse), &[Method::POST]),
        )
        .route(
            "/api/v1/endorsements",
            only(get(crate::mastodon_tier_2::endorsements), &[Method::GET]),
        )
        .route(
            "/api/v1/accounts/{id}/endorsements",
            only(
                get(crate::mastodon_tier_2::account_endorsements),
                &[Method::GET],
            ),
        )
        .route(
            "/api/v1/push/subscription",
            only(
                get(crate::push::current)
                    .post(crate::push::subscribe)
                    .put(crate::push::change)
                    .delete(crate::push::unsubscribe),
                &[Method::GET, Method::POST, Method::PUT, Method::DELETE],
            ),
        )
        .route(
            "/api/v1/streaming",
            only(get(crate::streaming::connect), &[Method::GET]),
        )
        .route(
            "/api/v1/streaming/",
            only(get(crate::streaming::connect), &[Method::GET]),
        )
        .route(
            "/api/v1/streaming/health",
            only(get(crate::streaming::health), &[Method::GET]),
        )
        .route(
            "/api/v1/scheduled_statuses",
            only(get(crate::mastodon_scheduled::list), &[Method::GET]),
        )
        .route(
            "/api/v1/scheduled_statuses/{id}",
            only(
                get(crate::mastodon_scheduled::get_one)
                    .put(crate::mastodon_scheduled::reschedule)
                    .delete(crate::mastodon_scheduled::cancel),
                &[Method::GET, Method::PUT, Method::DELETE],
            ),
        )
        .route(
            "/api/v1/lists",
            only(
                get(crate::mastodon_lists::lists).post(crate::mastodon_lists::create_list),
                &[Method::GET, Method::POST],
            ),
        )
        .route(
            "/api/v1/lists/{id}",
            only(
                get(crate::mastodon_lists::get_list)
                    .put(crate::mastodon_lists::update_list)
                    .delete(crate::mastodon_lists::delete_list),
                &[Method::GET, Method::PUT, Method::DELETE],
            ),
        )
        .route(
            "/api/v1/lists/{id}/accounts",
            only(
                get(crate::mastodon_lists::list_accounts)
                    .post(crate::mastodon_lists::add_accounts)
                    .delete(crate::mastodon_lists::remove_accounts),
                &[Method::GET, Method::POST, Method::DELETE],
            ),
        )
        .route(
            "/api/v1/accounts/{id}/lists",
            only(get(crate::mastodon_lists::account_lists), &[Method::GET]),
        )
        .route(
            "/api/v1/timelines/list/{id}",
            only(get(crate::mastodon_lists::list_timeline), &[Method::GET]),
        )
        .route(
            "/api/v2/filters",
            only(
                get(crate::mastodon_filters::v2_filters).post(crate::mastodon_filters::v2_create),
                &[Method::GET, Method::POST],
            ),
        )
        .route(
            "/api/v2/filters/{id}",
            only(
                get(crate::mastodon_filters::v2_get)
                    .put(crate::mastodon_filters::v2_update)
                    .delete(crate::mastodon_filters::v2_delete),
                &[Method::GET, Method::PUT, Method::DELETE],
            ),
        )
        .route(
            "/api/v2/filters/{id}/keywords",
            only(
                get(crate::mastodon_filters::v2_keywords)
                    .post(crate::mastodon_filters::v2_add_keyword),
                &[Method::GET, Method::POST],
            ),
        )
        .route(
            "/api/v2/filters/keywords/{id}",
            only(
                get(crate::mastodon_filters::v2_get_keyword)
                    .put(crate::mastodon_filters::v2_update_keyword)
                    .delete(crate::mastodon_filters::v2_delete_keyword),
                &[Method::GET, Method::PUT, Method::DELETE],
            ),
        )
        .route(
            "/api/v2/filters/{id}/statuses",
            only(
                get(crate::mastodon_filters::v2_statuses)
                    .post(crate::mastodon_filters::v2_add_status),
                &[Method::GET, Method::POST],
            ),
        )
        .route(
            "/api/v2/filters/statuses/{id}",
            only(
                get(crate::mastodon_filters::v2_get_status)
                    .delete(crate::mastodon_filters::v2_delete_status),
                &[Method::GET, Method::DELETE],
            ),
        )
        .route(
            "/api/v1/filters",
            only(
                get(crate::mastodon_filters::v1_filters).post(crate::mastodon_filters::v1_create),
                &[Method::GET, Method::POST],
            ),
        )
        .route(
            "/api/v1/filters/{id}",
            only(
                get(crate::mastodon_filters::v1_get)
                    .put(crate::mastodon_filters::v1_update)
                    .delete(crate::mastodon_filters::v1_delete),
                &[Method::GET, Method::PUT, Method::DELETE],
            ),
        );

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
