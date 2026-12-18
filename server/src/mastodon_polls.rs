//! Polls (Mastodon Tier 2, spec 2026-12-18, T4): voting, counting and the
//! `Poll` entity.
//!
//! A vote is one `Create` per choice in the voter's `/~/activities/`, never
//! in their outbox collection, delivered to the poll's author only. Votes
//! are counted at read from the author's inbox, by a quad-pattern lookup on
//! `inReplyTo` (R6).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_identity::db::User;
use brolly_identity::webid;
use brolly_mastodon::{poll, status_id, translate};
use brolly_store::resources::PodRead;
use serde_json::{Value, json};

use crate::AppState;
use crate::mastodon_api::{error, not_found};
use crate::mastodon_tier_2::tier_2_member;
use crate::social::{self, Renderer};

/// The votes the author's inbox holds for `question`: each a `Create` of a
/// vote-shaped `Note` attributed to the activity's own actor (R6).
pub(crate) fn votes_on(store: &impl PodRead, inbox: &str, question: &str) -> Vec<poll::Vote> {
    let predicate = oxigraph_model::NamedNode::new_unchecked(brolly_domain::nsid::predicate(
        "as2",
        "inReplyTo",
    ));
    let literal = oxigraph_model::Literal::new_simple_literal(question);
    let mut graphs: Vec<String> = store
        .quads_for_pattern(
            None,
            Some(predicate.as_ref()),
            Some(oxigraph_model::TermRef::Literal(literal.as_ref())),
            None,
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.graph_name {
            oxigraph_model::GraphName::NamedNode(g) => Some(g.into_string()),
            _ => None,
        })
        .collect();
    graphs.sort();
    graphs.dedup();
    graphs
        .into_iter()
        .filter_map(|activity| {
            let received = brolly_store::collection::received_at(store, inbox, &activity)?;
            let record = brolly_store::collection::read_record(store, &activity)?;
            if record["type"] != "Create" {
                return None;
            }
            let object = &record["object"];
            let actor = record["actor"].as_str()?;
            if !translate::is_vote(object)
                || object["inReplyTo"].as_str() != Some(question)
                || object["attributedTo"].as_str() != Some(actor)
            {
                return None;
            }
            Some(poll::Vote {
                voter: actor.to_string(),
                choice: object["name"].as_str()?.to_string(),
                received,
            })
        })
        .collect()
}

/// The key of the voter's `#vote-` entry for `question`.
fn vote_key(question: &str) -> String {
    crate::tier_2::short_hash(question)
}

/// The viewer's choices on the poll's current version, from their settings.
fn own_votes(state: &AppState, viewer: &User, question: &str, note: &Value) -> Vec<usize> {
    let Ok(pod) = state.stores.pod(viewer.id) else {
        return Vec::new();
    };
    let settings = social::mastodon_settings(&pod.read_store(), &social::root_of(state, viewer));
    let started = poll::started_at(note).map(str::to_string);
    settings
        .votes
        .into_iter()
        .find(|v| v.question == question && v.started_at == started)
        .map(|v| v.choices)
        .unwrap_or_default()
}

/// The `Poll` entity for `note`, owned by `owner`, as `viewer` sees it.
pub(crate) fn poll_for(
    state: &AppState,
    viewer: Option<&User>,
    owner: &User,
    note: &Value,
) -> Option<Value> {
    if !poll::is_question(note) {
        return None;
    }
    let iri = note["id"].as_str()?;
    let status = status_id::encode(status_id::ulid_of(iri)?, owner.id)?;
    let pod = state.stores.pod(owner.id).ok()?;
    let inbox = webid::inbox(&owner.username, &state.base_domain);
    let tally = poll::tally(note, votes_on(&pod.read_store(), &inbox, iri));
    let now = social::now_stamp();
    let is_author = viewer.is_some_and(|v| v.id == owner.id);
    let show = note[poll::HIDE_TOTALS] != true || poll::expired(note, &now) || is_author;
    let own = viewer.map(|v| own_votes(state, v, iri, note));
    Some(poll::entity(
        &status,
        note,
        &tally,
        &now,
        show,
        own.as_deref(),
    ))
}

/// `GET /api/v1/polls/{id}` (spec T4): the poll, for whoever may read it.
pub async fn get_poll(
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
    let (owner, _, note) =
        match crate::mastodon_social::resolve_status(&state, &mut renderer, &id).await {
            Ok(found) => found,
            Err(refused) => return refused,
        };
    match poll_for(&state, viewer.as_ref(), &owner, &note) {
        Some(poll) => Json(poll).into_response(),
        None => not_found(),
    }
}

/// The `choices` of a vote body: a form's `choices[]` or JSON's array, of
/// numbers or numeric strings.
fn choices_of(headers: &HeaderMap, body: &[u8]) -> Option<Vec<usize>> {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|c| c.contains("json"));
    let raw: Vec<Value> = if json {
        let value: Value = serde_json::from_slice(body).ok()?;
        value["choices"].as_array()?.clone()
    } else {
        form_urlencoded::parse(body)
            .filter(|(k, _)| k == "choices[]" || k == "choices")
            .map(|(_, v)| Value::String(v.into_owned()))
            .collect()
    };
    raw.iter()
        .map(|v| match v {
            Value::Number(n) => n.as_u64().map(|n| n as usize),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        })
        .collect()
}

fn invalid(message: &str) -> Response {
    error(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// `POST /api/v1/polls/{id}/votes` (spec T4).
pub async fn vote(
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
    let mut renderer = Renderer::new(&state, Some(&user));
    let (owner, question, note) =
        match crate::mastodon_social::resolve_status(&state, &mut renderer, &id).await {
            Ok(found) => found,
            Err(refused) => return refused,
        };
    if !poll::is_question(&note) {
        return not_found();
    }
    let now = social::now_stamp();
    if poll::expired(&note, &now) {
        return invalid("Validation failed: The poll has already ended");
    }
    let (titles, multiple) = poll::options(&note);
    let Some(mut choices) = choices_of(&headers, &body) else {
        return invalid("Validation failed: Choices are invalid");
    };
    choices.sort_unstable();
    choices.dedup();
    if choices.is_empty() || choices.iter().any(|c| *c >= titles.len()) {
        return invalid("Validation failed: Choices are invalid");
    }
    if !multiple && choices.len() > 1 {
        return invalid("Validation failed: You can only choose one option");
    }

    let base = format!("https://{}.{}", user.username, state.base_domain);
    let voter = webid::actor(&user.username, &state.base_domain);
    let voter_webid = webid::webid(&user.username, &state.base_domain);
    let author = webid::actor(&owner.username, &state.base_domain);
    let author_webid = webid::webid(&owner.username, &state.base_domain);
    let activities: Vec<Value> = choices
        .iter()
        .map(|choice| {
            json!({
                "type": "Create",
                "id": format!("{base}/~/activities/{}", status_id::mint_note_id()),
                "actor": voter,
                "published": now,
                "to": [author],
                "object": {
                    "type": "Note",
                    "name": titles[*choice],
                    "inReplyTo": question,
                    "attributedTo": voter,
                    "to": [author],
                },
            })
        })
        .collect();
    let Ok(pod) = state.stores.pod(user.id) else {
        return crate::tier_2::failed();
    };
    let root = social::root_of(&state, &user);
    let started = poll::started_at(&note).map(str::to_string);
    let key = vote_key(&question);
    // R6: the already-voted check and the vote's write in one pod write.
    let written = pod.write(|w| {
        let mut settings = social::mastodon_settings(&*w, &root);
        if settings
            .votes
            .iter()
            .any(|v| v.question == question && v.started_at == started)
        {
            return Ok(false);
        }
        for activity in &activities {
            let id = activity["id"].as_str().unwrap_or_default();
            brolly_activitypub::inbox::write_record(w, id, activity)
                .map_err(|e| brolly_store::StoreError::Backend(e.to_string()))?;
            crate::outbox::write_acl(
                w,
                id,
                &voter_webid,
                &[brolly_mastodon::compose::ReadGrant::Agent(
                    author_webid.clone(),
                )],
            )?;
        }
        settings.votes.retain(|v| v.question != question);
        settings.votes.push(brolly_mastodon::settings::PollVote {
            key: key.clone(),
            question: question.clone(),
            choices: choices.clone(),
            started_at: started.clone(),
            created: now.clone(),
        });
        social::write_mastodon_settings(w, &root, &settings)?;
        Ok(true)
    });
    match written {
        Ok(true) => {}
        Ok(false) => return invalid("Validation failed: You have already voted on this poll"),
        Err(e) => {
            tracing::error!(error = %e, "storing a vote failed");
            return crate::tier_2::failed();
        }
    }
    for activity in &activities {
        crate::outbox::deliver_vote(&state, &owner, activity).await;
    }
    match poll_for(&state, Some(&user), &owner, &note) {
        Some(poll) => Json(poll).into_response(),
        None => crate::tier_2::failed(),
    }
}
