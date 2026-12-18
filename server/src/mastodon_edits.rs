//! Editing a post (Mastodon Tier 2, spec 2026-12-18, T3): `PUT
//! /api/v1/statuses/{id}`, the history and the source.
//!
//! The note is rewritten in place, same IRI, and every earlier version is
//! kept beside it in `/~/edits/{status-id}`, readable by exactly the note's
//! audience. Delivery is `outbox::deliver_update`'s (R1–R4).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_identity::db::User;
use brolly_identity::webid;
use brolly_mastodon::{compose, edits, status_id, translate};
use brolly_store::resources::PodRead;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::mastodon_api::{error, not_found};
use crate::mastodon_tier_2::tier_2_member;
use crate::social::{self, Renderer};

/// An edit's body: the composer's fields, less the audience.
#[derive(Deserialize, Default)]
pub struct EditForm {
    status: Option<String>,
    spoiler_text: Option<String>,
    sensitive: Option<Value>,
    language: Option<String>,
    media_ids: Option<Vec<String>>,
    media_attributes: Option<Vec<MediaAttribute>>,
}

#[derive(Deserialize, Default, Clone)]
pub struct MediaAttribute {
    id: Option<String>,
    description: Option<String>,
}

fn flag(value: Option<&Value>) -> Option<bool> {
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

/// The body, as JSON or a form. A form's repeated keys are read by hand.
fn edit_form(headers: &HeaderMap, body: &[u8]) -> EditForm {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|c| c.contains("json"));
    if json {
        return serde_json::from_slice(body).unwrap_or_default();
    }
    let mut form = EditForm::default();
    let mut ids = Vec::new();
    let mut attributes: Vec<MediaAttribute> = Vec::new();
    for (key, value) in form_urlencoded::parse(body) {
        let value = value.into_owned();
        match key.as_ref() {
            "status" => form.status = Some(value),
            "spoiler_text" => form.spoiler_text = Some(value),
            "sensitive" => form.sensitive = Some(Value::String(value)),
            "language" => form.language = Some(value),
            "media_ids" | "media_ids[]" => ids.push(value),
            "media_attributes[][id]" => attributes.push(MediaAttribute {
                id: Some(value),
                description: None,
            }),
            "media_attributes[][description]" => {
                if let Some(last) = attributes.last_mut().filter(|a| a.description.is_none()) {
                    last.description = Some(value);
                }
            }
            _ => {}
        }
    }
    form.media_ids = Some(ids);
    form.media_attributes = Some(attributes);
    form
}

/// The history document's quads, read from `store`.
fn history_of(store: &impl PodRead, doc: &str) -> Vec<edits::EditVersion> {
    edits::read_history(
        store
            .quads_for_pattern(
                None,
                None,
                None,
                Some(oxigraph_model::GraphNameRef::NamedNode(
                    oxigraph_model::NamedNode::new_unchecked(doc).as_ref(),
                )),
            )
            .filter_map(Result::ok),
        doc,
    )
}

/// Addressed to `actor` already, in `to` or `cc`?
fn addressed(note: &Value, actor: &str) -> bool {
    ["to", "cc"].iter().any(|field| match note.get(*field) {
        Some(Value::String(s)) => s == actor,
        Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(actor)),
        _ => false,
    })
}

fn push_to(note: &mut Value, field: &str, actor: &str) {
    match note.get_mut(field) {
        Some(Value::Array(items)) => items.push(json!(actor)),
        Some(Value::String(s)) => {
            let first = s.clone();
            note[field] = json!([first, actor]);
        }
        _ => note[field] = json!([actor]),
    }
}

/// `PUT /api/v1/statuses/{id}` (spec T3): edit the viewer's own post.
pub async fn edit_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:statuses").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Some((note_id, owner)) = status_id::decode(&id) else {
        return not_found();
    };
    // Someone else's status is not found, as for a delete.
    if owner != user.id {
        return not_found();
    }
    let _held = state.member_locks.lock(user.id).await;
    let Ok(pod) = state.stores.pod(user.id) else {
        return crate::tier_2::failed();
    };
    let base = format!("https://{}.{}", user.username, state.base_domain);
    let note_iri = status_id::note_iri(&note_id, &user.username, &state.base_domain);
    let Some(note) = brolly_store::collection::read_record(&pod.read_store(), &note_iri) else {
        // A boost's status id names its Announce: not editable.
        let activity = format!("{base}/~/activities/{note_id}");
        if brolly_store::collection::read_record(&pod.read_store(), &activity)
            .is_some_and(|a| a["type"] == "Announce")
        {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Validation failed: A boost cannot be edited",
            );
        }
        return not_found();
    };
    let Some(doc) = crate::outbox::edits_document(&user, &state.base_domain, &note_iri) else {
        return not_found();
    };
    let mut versions = history_of(&pod.read_store(), &doc);
    if versions.len() + 1 >= edits::MAX_VERSIONS {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Validation failed: This status has been edited too many times",
        );
    }

    let form = edit_form(&headers, &body);
    let poll = crate::mastodon_api::compose_params(&headers, &body).poll;
    let media_ids = form.media_ids.clone().unwrap_or_default();
    let mut attachments =
        match crate::mastodon_api::resolve_attachments(&state, &user, &pod, &media_ids) {
            Ok(attachments) => attachments,
            Err(refused) => return refused,
        };
    for attribute in form.media_attributes.clone().unwrap_or_default() {
        let Some(media_id) = attribute.id.as_deref() else {
            continue;
        };
        let Some((local, _)) = status_id::decode(media_id) else {
            continue;
        };
        let url = format!("{base}/~/media/{local}");
        if let Some(attachment) = attachments.iter_mut().find(|a| a.url == url) {
            attachment.description = attribute.description.clone();
        }
    }
    if let Some(poll) = &poll
        && let Err(why) = brolly_mastodon::poll::validate(poll, !attachments.is_empty())
    {
        return error(StatusCode::UNPROCESSABLE_ENTITY, &why);
    }
    let text = form.status.clone().unwrap_or_default();
    let mentions = social::resolve_mentions(&state, &text).await;
    let visibility = translate::visibility_of(&note).to_string();
    let composition = compose::Composition {
        text,
        spoiler_text: form.spoiler_text.clone().unwrap_or_default(),
        sensitive: flag(form.sensitive.as_ref()).unwrap_or(false),
        language: form
            .language
            .clone()
            .filter(|l| !l.is_empty())
            .or_else(|| translate::note_language(&note)),
        visibility: visibility.clone(),
        in_reply_to: note["inReplyTo"].as_str().map(str::to_string),
        attachments,
        tier_1: true,
        mentions: mentions.clone(),
        base_domain: state.base_domain.clone(),
    };
    if let Err(e) = compose::validate(&composition) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, &e.to_string());
    }

    let actor = webid::actor(&user.username, &state.base_domain);
    let followers = webid::followers(&user.username, &state.base_domain);
    let published = note["published"].as_str().unwrap_or_default().to_string();
    let now = social::now_stamp();
    let mut fresh = compose::note(&composition, &actor, &followers, &published);
    fresh["updated"] = json!(now);
    // Polls (spec T4): the same options keep the poll and its votes; new
    // options start it again, and votes from before are ignored.
    if let Some(poll) = &poll {
        let at = time::OffsetDateTime::now_utc();
        if brolly_mastodon::poll::is_question(&note)
            && brolly_mastodon::poll::same_options(&note, poll)
        {
            brolly_mastodon::poll::into_question(
                &mut fresh,
                poll,
                at,
                brolly_mastodon::poll::started_at(&note),
            );
            fresh["endTime"] = note["endTime"].clone();
            fresh[brolly_mastodon::poll::HIDE_TOTALS] =
                note[brolly_mastodon::poll::HIDE_TOTALS].clone();
        } else {
            brolly_mastodon::poll::into_question(&mut fresh, poll, at, Some(&now));
        }
    }
    // The audience is the post's (Mastodon's rule); a newly mentioned
    // member is added so they receive it.
    let mut edited = brolly_activitypub::processor::with_content_of(&note, &fresh);
    let mut new_mentions = Vec::new();
    for mention in &mentions {
        if mention.actor == actor || addressed(&edited, &mention.actor) {
            continue;
        }
        let field = if visibility == "direct" { "to" } else { "cc" };
        push_to(&mut edited, field, &mention.actor);
        new_mentions.push(mention.actor.clone());
    }

    let n = versions.len() + 1;
    versions.push(edits::version_of(&note, n));
    let history = edits::encode_history(&versions, &doc);
    let update = json!({
        "type": "Update",
        "id": format!("{base}/~/activities/{}", status_id::mint_note_id()),
        "actor": actor,
        "published": now,
        "to": edited["to"].clone(),
        "cc": edited["cc"].clone(),
        "object": edited.clone(),
    });
    match crate::outbox::deliver_update(&state, &user, &update, &history, &new_mentions).await {
        Ok(()) => {}
        Err(crate::outbox::DeliverError::MediaGone) => {
            return error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Validation failed: Media attachment not found",
            );
        }
        Err(crate::outbox::DeliverError::Refused(_)) => return not_found(),
        Err(crate::outbox::DeliverError::Failed) => return crate::tier_2::failed(),
    }

    let mut renderer = Renderer::new(&state, Some(&user));
    let author = renderer.author_of_user(&user).await;
    match renderer.status(&edited, &author).await {
        Some(status) => Json(status).into_response(),
        None => crate::tier_2::failed(),
    }
}

/// One `StatusEdit`.
fn status_edit(
    pod: &brolly_store::resources::Pod,
    version: &edits::EditVersion,
    account: &Value,
) -> Value {
    let note = json!({
        "attachment": version
            .attachments
            .iter()
            .map(|url| {
                crate::mastodon_api::attachment_at(pod, url)
                    .unwrap_or_else(|| json!({"type": "Document", "url": url}))
            })
            .collect::<Vec<_>>(),
    });
    let media = translate::media_attachments(&note);
    let poll = (!version.poll_options.is_empty()).then(|| {
        json!({
            "options": version
                .poll_options
                .iter()
                .map(|title| json!({"title": title}))
                .collect::<Vec<_>>(),
        })
    });
    json!({
        "content": version.content,
        "spoiler_text": version.summary.clone().unwrap_or_default(),
        "sensitive": version.sensitive,
        "created_at": version.created,
        "account": account,
        "media_attachments": media,
        "emojis": [],
        "poll": poll,
    })
}

/// `GET /api/v1/statuses/{id}/history` (spec T3): every version, oldest
/// first, the current one last, for whoever may read the status.
pub async fn status_history(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    if !state.mastodon_tier_2 || crate::mastodon_api::wrong_host(&state, &headers) {
        return not_found();
    }
    let viewer = match crate::mastodon_social::maybe_signed_in(
        &state,
        &headers,
        &method,
        &uri,
        Some("read:statuses"),
    )
    .await
    {
        Ok(viewer) => viewer,
        Err(refused) => return refused,
    };
    let mut renderer = Renderer::new(&state, viewer.as_ref());
    let (owner, iri, note) =
        match crate::mastodon_social::resolve_status(&state, &mut renderer, &id).await {
            Ok(found) => found,
            Err(refused) => return refused,
        };
    let Ok(pod) = state.stores.pod(owner.id) else {
        return crate::tier_2::failed();
    };
    let author = renderer.author_of_user(&owner).await;
    let account = translate::account(&author, &state.base_domain);
    let mut versions = match crate::outbox::edits_document(&owner, &state.base_domain, &iri) {
        Some(doc) => history_of(&pod.read_store(), &doc),
        None => Vec::new(),
    };
    let n = versions.len() + 1;
    versions.push(edits::version_of(&note, n));
    Json(
        versions
            .iter()
            .map(|v| status_edit(&pod, v, &account))
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// `GET /api/v1/statuses/{id}/source` (spec T3): the text as written, for
/// its author only.
pub async fn status_source(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user: User = match tier_2_member(&state, &headers, &method, &uri, "read:statuses").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Some((note_id, owner)) = status_id::decode(&id) else {
        return not_found();
    };
    if owner != user.id {
        return not_found();
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return crate::tier_2::failed();
    };
    let iri = status_id::note_iri(&note_id, &user.username, &state.base_domain);
    let Some(note) = brolly_store::collection::read_record(&pod.read_store(), &iri) else {
        return not_found();
    };
    Json(json!({
        "id": id,
        "text": note["source"]["content"].as_str().unwrap_or_default(),
        "spoiler_text": note["summary"].as_str().unwrap_or_default(),
    }))
    .into_response()
}
