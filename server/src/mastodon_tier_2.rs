//! Mastodon Tier 2's small features (spec 2026-12-18, T1, T2, T6):
//! bookmarks, account notes, thread mutes, followed tags, featured tags and
//! endorsements.
//!
//! Every handler starts from the switch: with `AppState::mastodon_tier_2`
//! off it answers exactly what the path answered before (S1), the wildcard's
//! JSON 404 or the old stub.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use brolly_identity::db::User;

use brolly_mastodon::{instance, status_id};
use brolly_store::resources::{Content, PodRead};
use oxigraph_model::{GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, Term};
use serde::Deserialize;
use serde_json::Value;

use crate::AppState;
use crate::mastodon_api::{authenticated, error, not_found, stub, with_links, wrong_host};
use crate::mastodon_social::{resolve_status, signed_in};
use crate::social::{self, Renderer};
use crate::tier_2;

/// The member a Tier 2 route serves, with `scope`, or the refusal: the
/// wildcard's 404 with the switch off or on the wrong host.
pub(crate) async fn tier_2_member(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    scope: &str,
) -> Result<User, Response> {
    if !state.mastodon_tier_2 || wrong_host(state, headers) {
        return Err(not_found());
    }
    signed_in(state, headers, method, uri, scope).await
}

/// A note as a Status for the viewer, or 404.
pub(crate) async fn answer_status(
    renderer: &mut Renderer<'_>,
    owner: &User,
    note: &Value,
) -> Response {
    let author = renderer.author_of_user(owner).await;
    match renderer.status(note, &author).await {
        Some(status) => Json(status).into_response(),
        None => not_found(),
    }
}

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

/// One `<{doc}#it> p o` triple in the document's own graph.
pub(crate) fn it_triple(doc: &str, predicate: &str, object: Term) -> Quad {
    Quad::new(
        NamedOrBlankNode::NamedNode(iri(&format!("{doc}#it"))),
        iri(predicate),
        object,
        GraphName::NamedNode(iri(doc)),
    )
}

pub(crate) fn literal(value: &str) -> Term {
    Term::Literal(Literal::new_simple_literal(value))
}

pub(crate) fn link(value: &str) -> Term {
    Term::NamedNode(iri(value))
}

// --- bookmarks (spec T1) ------------------------------------------------------------

/// How many bookmark resources the listing reads, newest first by name
/// (R: the cap is recorded in the spec).
pub const BOOKMARKS_LISTED: usize = 5000;

/// `POST /api/v1/statuses/{id}/bookmark` (spec T1).
pub async fn bookmark(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    bookmark_or_not(&state, &headers, &method, &uri, &id, true).await
}

/// `POST /api/v1/statuses/{id}/unbookmark` (spec T1).
pub async fn unbookmark(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    bookmark_or_not(&state, &headers, &method, &uri, &id, false).await
}

async fn bookmark_or_not(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    id: &str,
    on: bool,
) -> Response {
    let user = match tier_2_member(state, headers, method, uri, "write:bookmarks").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(state, Some(&user)).in_context("thread");
    // Unbookmarking an unreadable status still removes the bookmark (spec
    // T1), then answers 404.
    let (found, note_iri) = match resolve_status(state, &mut renderer, id).await {
        Ok((owner, iri, note)) => (Some((owner, note)), iri),
        Err(refused) => {
            if on {
                return refused;
            }
            match note_iri_of(state, id).await {
                Some(iri) => (None, iri),
                None => return refused,
            }
        }
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        return tier_2::failed();
    };
    let container = tier_2::bookmarks_container(state, &user);
    let root = social::root_of(state, &user);
    let written = pod.write(|w| {
        let existing = tier_2::bookmarks_of(&*w, &container, &note_iri);
        if on {
            if existing.is_empty() {
                let name = format!("{}-{id}", status_id::mint_note_id());
                let doc = format!("{container}{name}");
                let quads = vec![
                    it_triple(
                        &doc,
                        brolly_domain::vocab::RDF_TYPE,
                        link(brolly_domain::vocab::BROLLY_BOOKMARK),
                    ),
                    it_triple(&doc, brolly_domain::vocab::BROLLY_STATUS, link(&note_iri)),
                    it_triple(
                        &doc,
                        brolly_domain::vocab::DCTERMS_CREATED,
                        literal(&social::now_stamp()),
                    ),
                ];
                w.put(&doc, Content::Rdf(&quads))?;
                brolly_store::type_index::register(
                    w,
                    &root,
                    brolly_domain::vocab::BROLLY_BOOKMARK,
                    &container,
                    "mastodon-bookmarks",
                )?;
            }
        } else {
            for doc in existing {
                w.remove(&doc)?;
            }
        }
        Ok(())
    });
    if let Err(e) = written {
        tracing::error!(error = %e, "a bookmark write failed");
        return tier_2::failed();
    }
    match found {
        Some((owner, note)) => answer_status(&mut renderer, &owner, &note).await,
        None => not_found(),
    }
}

/// The note IRI a status id names, whatever its state.
pub(crate) async fn note_iri_of(state: &AppState, id: &str) -> Option<String> {
    let (note_id, owner) = status_id::decode(id)?;
    let owner = brolly_identity::db::find_by_id(&state.pool, owner)
        .await
        .ok()
        .flatten()?;
    Some(status_id::note_iri(
        &note_id,
        &owner.username,
        &state.base_domain,
    ))
}

#[derive(Deserialize, Default)]
pub struct PageQuery {
    limit: Option<usize>,
    max_id: Option<String>,
    min_id: Option<String>,
    since_id: Option<String>,
}

/// `GET /api/v1/bookmarks` (spec T1): newest first, paged by resource
/// name. Off: the old stub, behind the same checks it made.
pub async fn bookmarks(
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
    if !state.mastodon_tier_2 {
        return stub(instance::BOOKMARKS_OFF);
    }
    if !brolly_mastodon::oauth::has_scope(&grant.scopes, "read:bookmarks") {
        return error(StatusCode::FORBIDDEN, "This action requires read scope");
    }
    let limit = crate::mastodon_api::page_limit(query.limit);
    let container = tier_2::bookmarks_container(&state, &user);
    let entries: Vec<(String, String)> = {
        let Ok(pod) = state.stores.pod(user.id) else {
            return tier_2::failed();
        };
        let read = pod.read_store();
        let mut names: Vec<String> = read
            .members(&container)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|m| m.strip_prefix(&container).map(str::to_string))
            .collect();
        names.sort_by(|a, b| b.cmp(a));
        names.truncate(BOOKMARKS_LISTED);
        names
            .into_iter()
            .filter(|n| query.max_id.as_ref().is_none_or(|max| n < max))
            .filter(|n| query.since_id.as_ref().is_none_or(|since| n > since))
            .filter(|n| query.min_id.as_ref().is_none_or(|min| n > min))
            .filter_map(|name| {
                let doc = format!("{container}{name}");
                let status = bookmark_target(&read, &doc)?;
                Some((name, status))
            })
            .collect()
    };
    // `min_id` pages forward: the oldest newer than it.
    let entries: Vec<(String, String)> = if query.min_id.is_some() {
        let mut e = entries;
        let excess = e.len().saturating_sub(limit);
        e.drain(..excess);
        e
    } else {
        entries
    };
    let mut renderer = Renderer::new(&state, Some(&user));
    let mut statuses = Vec::new();
    let mut first = None;
    let mut last = None;
    for (name, target) in entries {
        if statuses.len() == limit {
            break;
        }
        // Unreadable or deleted ones are skipped, not removed (spec T1).
        if let Some((owner, note)) = renderer.readable(&target).await {
            let author = renderer.author_of_user(&owner).await;
            if let Some(status) = renderer.status(&note, &author).await {
                statuses.push(status);
                first.get_or_insert(name.clone());
                last = Some(name);
            }
        }
    }
    let base = format!(
        "https://{}/api/v1/bookmarks?limit={limit}",
        state.base_domain
    );
    let next = (statuses.len() == limit)
        .then_some(last)
        .flatten()
        .map(|last| format!("{base}&max_id={last}"));
    let prev = first.map(|first| format!("{base}&min_id={first}"));
    with_links(Json(statuses).into_response(), next, prev)
}

/// The note a bookmark resource names.
fn bookmark_target(read: &impl PodRead, doc: &str) -> Option<String> {
    use oxigraph_model::{GraphNameRef, NamedNodeRef, NamedOrBlankNodeRef};
    let subject = format!("{doc}#it");
    read.quads_for_pattern(
        Some(NamedOrBlankNodeRef::NamedNode(NamedNodeRef::new_unchecked(
            &subject,
        ))),
        Some(NamedNodeRef::new_unchecked(
            brolly_domain::vocab::BROLLY_STATUS,
        )),
        None,
        Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(doc))),
    )
    .filter_map(Result::ok)
    .find_map(|q| match q.object {
        Term::NamedNode(n) => Some(n.as_str().to_string()),
        _ => None,
    })
}

// --- account notes (spec T2) --------------------------------------------------------

/// The longest account note (spec S3, T16).
pub const MAX_NOTE: usize = 2000;

#[derive(Deserialize, Default)]
pub struct NoteForm {
    comment: Option<String>,
}

/// A form or JSON body, as Mastodon clients send either.
pub(crate) fn body_of<T: serde::de::DeserializeOwned + Default>(
    headers: &HeaderMap,
    body: &[u8],
) -> T {
    let json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|c| c.contains("json"));
    if json {
        serde_json::from_slice(body).unwrap_or_default()
    } else {
        serde_urlencoded::from_bytes(body).unwrap_or_default()
    }
}

/// `POST /api/v1/accounts/{id}/note` (spec T2): write, or with an empty
/// comment remove, the viewer's private note on an account; the
/// Relationship back.
pub async fn account_note(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:accounts").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Some(other) = crate::mastodon_api::member(&state, &id).await else {
        return not_found();
    };
    let form: NoteForm = body_of(&headers, &body);
    let comment = form.comment.unwrap_or_default();
    if comment.chars().count() > MAX_NOTE {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: Comment is too long (maximum is 2000 characters)",
        );
    }
    let them = brolly_identity::webid::actor(&other.username, &state.base_domain);
    let key = tier_2::short_hash(&them);
    let written = tier_2::update_settings(&state, &user, |s| {
        s.notes.retain(|n| n.agent != them);
        if !comment.trim().is_empty() {
            s.notes.push(brolly_mastodon::settings::AccountNote {
                key,
                agent: them.clone(),
                comment: comment.clone(),
            });
        }
        Ok(())
    });
    if let Err(refused) = written {
        return refused;
    }
    let pod = state.stores.pod(user.id).ok();
    Json(crate::mastodon_api::relationship(
        &state,
        &user,
        pod.as_deref(),
        &id,
        Some(&other),
    ))
    .into_response()
}

// --- thread mutes (spec T2) ---------------------------------------------------------

/// How many replies the involvement check walks below a thread's root.
const THREAD_WALK: usize = 200;

/// `POST /api/v1/statuses/{id}/mute` (spec T2).
pub async fn mute_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    thread_mute(&state, &headers, &method, &uri, &id, true).await
}

/// `POST /api/v1/statuses/{id}/unmute` (spec T2).
pub async fn unmute_thread(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    thread_mute(&state, &headers, &method, &uri, &id, false).await
}

async fn thread_mute(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    id: &str,
    on: bool,
) -> Response {
    let user = match tier_2_member(state, headers, method, uri, "write:mutes").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(state, Some(&user));
    let (owner, iri, note) = match resolve_status(state, &mut renderer, id).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let root = tier_2::thread_root(state, &iri, &note).await;
    if on && !involved(state, &user, &iri, &note, &root).await {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: You are not part of this conversation",
        );
    }
    let Some(root_id) = status_id_of(state, &root).await else {
        return not_found();
    };
    let written = tier_2::update_settings(state, &user, |s| {
        s.thread_mutes.retain(|m| m.status != root);
        if on {
            s.thread_mutes.push(brolly_mastodon::settings::ThreadMute {
                root: root_id.clone(),
                status: root.clone(),
            });
        }
        Ok(())
    });
    if let Err(refused) = written {
        return refused;
    }
    social::emit(
        state,
        social::Event::SettingsChanged {
            member: user.id,
            filters: false,
        },
    );
    // A fresh renderer: the viewer's thread mutes changed.
    let mut renderer = Renderer::new(state, Some(&user));
    answer_status(&mut renderer, &owner, &note).await
}

/// The status id a local note IRI names.
pub(crate) async fn status_id_of(state: &AppState, iri: &str) -> Option<String> {
    let owner = social::owner_of_iri(state, iri).await?;
    let note_id = status_id::note_id_from_iri(iri)?;
    status_id::encode(note_id, owner.id)
}

/// Is the viewer part of the conversation (Mastodon's rule, spec T2)? They
/// wrote the status, a status above it, or a reply below the root, or the
/// status mentions them.
async fn involved(state: &AppState, user: &User, iri: &str, note: &Value, root: &str) -> bool {
    let me = brolly_identity::webid::actor(&user.username, &state.base_domain);
    let mine = format!("https://{}.{}/", user.username, state.base_domain);
    if iri.starts_with(&mine) || root.starts_with(&mine) {
        return true;
    }
    let mentioned = note["tag"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|t| t["type"] == "Mention" && t["href"] == me.as_str());
    if mentioned {
        return true;
    }
    // Up from the status.
    let mut parent = note["inReplyTo"].as_str().map(str::to_string);
    for _ in 0..tier_2::MAX_THREAD_HOPS {
        let Some(up) = parent.take() else { break };
        if up.starts_with(&mine) {
            return true;
        }
        parent = crate::mastodon_api::fetch_note(state, &up)
            .await
            .and_then(|n| n["inReplyTo"].as_str().map(str::to_string));
    }
    // Down from the root, through the reply index.
    let instance = state.stores.instance();
    let mut stack = vec![root.to_string()];
    let mut seen = 0;
    while let Some(at) = stack.pop() {
        for reply in brolly_store::index::replies_of(instance, &at) {
            if reply.starts_with(&mine) {
                return true;
            }
            seen += 1;
            if seen >= THREAD_WALK {
                return false;
            }
            stack.push(reply);
        }
    }
    false
}
