//! Scheduled statuses (Mastodon Tier 2, spec 2026-12-18, T8, R11).
//!
//! The post waits in the member's pod at `/~/scheduled/{ulid}`, owner-only
//! (the pod root's default): its due time, the compose request's params as
//! JSON and a `brolly:attachment` link to each medium, which is also what
//! keeps the media cleanup off them (a linked medium is kept). Postgres
//! holds only the due-queue: `scheduled_statuses (id, user_id, due_at, …)`.
//! The pod is the truth: the listing re-inserts a missing row, and the
//! minute pass deletes a row whose resource is gone.

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use brolly_identity::db::{self, User};
use brolly_mastodon::{instance, status_id, translate};
use brolly_store::resources::{Content, PodRead};
use oxigraph_model::{GraphName, NamedNode, NamedOrBlankNode, Quad, Term};
use serde::Deserialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::AppState;
use crate::mastodon_api::{
    ComposeParams, StatusForm, authenticated, error, not_found, stub, with_links, wrong_host,
};
use crate::mastodon_tier_2::{it_triple, link, literal, tier_2_member};
use crate::social;
use crate::tier_2;

/// How far ahead a post must be scheduled (Mastodon's 5 minutes).
pub const MIN_AHEAD: time::Duration = time::Duration::minutes(5);
/// How many a member may have scheduled (Mastodon's).
pub const MAX_SCHEDULED: usize = 300;
/// How many may fall due on one UTC day (Mastodon's).
pub const MAX_PER_DAY: usize = 25;
/// Attempts before a post stops being tried.
pub const MAX_ATTEMPTS: i32 = 5;
/// Rows claimed per pass.
const PER_PASS: i64 = 50;
/// The pass's own budget (R11).
const BUDGET: std::time::Duration = std::time::Duration::from_secs(20);

/// One scheduled post as the pod holds it.
#[derive(Debug, Clone)]
pub struct Scheduled {
    pub id: String,
    /// RFC 3339, UTC.
    pub due: String,
    /// The compose params, Mastodon's `params` shape.
    pub params: Value,
    pub media: Vec<String>,
}

/// Where a member's scheduled posts live.
pub fn container(state: &AppState, user: &User) -> String {
    format!("{}scheduled/", social::root_of(state, user))
}

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

/// A scheduled post as its document's quads.
pub fn encode(doc: &str, s: &Scheduled) -> Vec<Quad> {
    use brolly_domain::vocab;
    let mut quads = vec![
        Quad::new(
            NamedOrBlankNode::NamedNode(iri(&format!("{doc}#it"))),
            iri(vocab::RDF_TYPE),
            Term::NamedNode(iri(vocab::BROLLY_SCHEDULED_STATUS)),
            GraphName::NamedNode(iri(doc)),
        ),
        it_triple(doc, vocab::BROLLY_SCHEDULED_AT, literal(&s.due)),
        it_triple(doc, vocab::BROLLY_PARAMS, literal(&s.params.to_string())),
    ];
    for medium in &s.media {
        quads.push(it_triple(doc, vocab::BROLLY_ATTACHMENT, link(medium)));
    }
    quads
}

fn read_one(store: &impl PodRead, doc: &str) -> Option<Scheduled> {
    use brolly_domain::vocab;
    use oxigraph_model::{GraphNameRef, NamedNodeRef};
    let id = doc.rsplit('/').next()?.to_string();
    let mut due = None;
    let mut params = None;
    let mut media = Vec::new();
    for quad in store
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(doc))),
        )
        .filter_map(Result::ok)
    {
        let object = match &quad.object {
            Term::NamedNode(n) => n.as_str().to_string(),
            Term::Literal(l) => l.value().to_string(),
            _ => continue,
        };
        match quad.predicate.as_str() {
            vocab::BROLLY_SCHEDULED_AT => due = Some(object),
            vocab::BROLLY_PARAMS => params = serde_json::from_str(&object).ok(),
            vocab::BROLLY_ATTACHMENT => media.push(object),
            _ => {}
        }
    }
    media.sort();
    Some(Scheduled {
        id,
        due: due?,
        params: params?,
        media,
    })
}

/// Every scheduled post in the member's pod, by id (oldest first), found by
/// a pattern lookup on the type (no listing).
pub fn read_all(store: &impl PodRead, container: &str) -> Vec<Scheduled> {
    use oxigraph_model::{NamedNodeRef, TermRef};
    let mut docs: Vec<String> = store
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::RDF_TYPE)),
            Some(TermRef::NamedNode(NamedNodeRef::new_unchecked(
                brolly_domain::vocab::BROLLY_SCHEDULED_STATUS,
            ))),
            None,
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.graph_name {
            GraphName::NamedNode(g) => Some(g.as_str().to_string()),
            _ => None,
        })
        .filter(|g| g.starts_with(container))
        .collect();
    docs.sort();
    docs.dedup();
    docs.iter().filter_map(|d| read_one(store, d)).collect()
}

/// Mastodon's `params` for a compose request.
fn params_json(params: &ComposeParams) -> Value {
    let form = &params.form;
    json!({
        "text": form.status,
        "spoiler_text": form.spoiler_text,
        "sensitive": form.sensitive,
        "language": form.language,
        "visibility": form.visibility,
        "in_reply_to_id": form.in_reply_to_id,
        "media_ids": if params.media_ids.is_empty() { Value::Null } else { json!(params.media_ids) },
        "poll": params.poll.as_ref().map(|p| json!({
            "options": p.options,
            "expires_in": p.expires_in,
            "multiple": p.multiple,
            "hide_totals": p.hide_totals,
        })),
        "scheduled_at": Value::Null,
        "application_id": Value::Null,
        "idempotency": Value::Null,
        "with_rate_limit": false,
    })
}

/// The compose request back from its `params`.
pub(crate) fn params_from(value: &Value) -> ComposeParams {
    let text = |k: &str| value[k].as_str().map(str::to_string);
    ComposeParams {
        form: StatusForm {
            status: text("text"),
            spoiler_text: text("spoiler_text"),
            sensitive: value["sensitive"].as_bool(),
            language: text("language"),
            visibility: text("visibility"),
            in_reply_to_id: text("in_reply_to_id"),
        },
        media_ids: value["media_ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        poll: value["poll"]
            .as_object()
            .map(|p| brolly_mastodon::poll::PollParams {
                options: p
                    .get("options")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect(),
                expires_in: p.get("expires_in").and_then(Value::as_i64),
                multiple: p.get("multiple").and_then(Value::as_bool).unwrap_or(false),
                hide_totals: p
                    .get("hide_totals")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            }),
        scheduled_at: None,
    }
}

fn stamp(at: OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// Mastodon's millisecond `scheduled_at`.
fn millis(due: &str) -> String {
    match OffsetDateTime::parse(due, &Rfc3339) {
        Ok(at) => {
            let at = at.to_offset(time::UtcOffset::UTC);
            format!(
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
                at.year(),
                u8::from(at.month()),
                at.day(),
                at.hour(),
                at.minute(),
                at.second(),
                at.millisecond()
            )
        }
        Err(_) => due.to_string(),
    }
}

fn entity(state: &AppState, user: &User, s: &Scheduled) -> Value {
    let attachments: Vec<Value> = match state.stores.pod(user.id) {
        Ok(pod) => s
            .media
            .iter()
            .filter_map(|m| crate::mastodon_api::attachment_at(&pod, m))
            .collect(),
        Err(_) => Vec::new(),
    };
    json!({
        "id": s.id,
        "scheduled_at": millis(&s.due),
        "params": s.params,
        "media_attachments": translate::media_attachments(&json!({"attachment": attachments})),
    })
}

fn invalid(message: &str) -> Response {
    error(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// Parse and check a `scheduled_at`.
#[allow(clippy::result_large_err)]
fn due_of(raw: &str) -> Result<OffsetDateTime, Response> {
    let at = OffsetDateTime::parse(raw.trim(), &Rfc3339)
        .map_err(|_| invalid("Validation failed: Scheduled at is invalid"))?;
    if at < OffsetDateTime::now_utc() + MIN_AHEAD {
        return Err(invalid(
            "Validation failed: Scheduled at The scheduled date must be in the future",
        ));
    }
    Ok(at)
}

/// The limits (Mastodon's), over what the pod holds besides `except`.
#[allow(clippy::result_large_err)]
fn within_limits(
    held: &[Scheduled],
    due: OffsetDateTime,
    except: Option<&str>,
) -> Result<(), Response> {
    let others: Vec<&Scheduled> = held
        .iter()
        .filter(|s| except.is_none_or(|e| s.id != e))
        .collect();
    if others.len() >= MAX_SCHEDULED {
        return Err(invalid(&format!(
            "Validation failed: Scheduled at You have exceeded the limit of {MAX_SCHEDULED} scheduled posts"
        )));
    }
    let day = due.to_offset(time::UtcOffset::UTC).date();
    let same_day = others
        .iter()
        .filter_map(|s| OffsetDateTime::parse(&s.due, &Rfc3339).ok())
        .filter(|at| at.to_offset(time::UtcOffset::UTC).date() == day)
        .count();
    if same_day >= MAX_PER_DAY {
        return Err(invalid(&format!(
            "Validation failed: Scheduled at You have exceeded the limit of {MAX_PER_DAY} scheduled posts for today"
        )));
    }
    Ok(())
}

async fn upsert_row(
    state: &AppState,
    user: &User,
    id: &str,
    due: OffsetDateTime,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO scheduled_statuses (id, user_id, due_at) VALUES ($1, $2, $3) \
         ON CONFLICT (id) DO UPDATE SET due_at = EXCLUDED.due_at, attempts = 0, \
         last_error = NULL, claimed_until = NULL",
    )
    .bind(id)
    .bind(user.id)
    .bind(due)
    .execute(&state.pool)
    .await
    .map(|_| ())
}

async fn delete_row(state: &AppState, id: &str) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM scheduled_statuses WHERE id = $1")
        .bind(id)
        .execute(&state.pool)
        .await
        .map(|_| ())
}

/// `POST /api/v1/statuses` with `scheduled_at` (spec T8): the post waits in
/// the pod, its due time in the queue; a `ScheduledStatus` back.
pub(crate) async fn schedule(
    state: &AppState,
    user: &User,
    params: ComposeParams,
    raw: &str,
) -> Result<Value, Response> {
    let due = due_of(raw)?;
    let pod = state.stores.pod(user.id).map_err(|_| tier_2::failed())?;
    // The request is checked as a post would be, so a bad one fails now,
    // not at its time.
    let attachments =
        crate::mastodon_api::resolve_attachments(state, user, &pod, &params.media_ids)?;
    if let Some(poll) = &params.poll
        && let Err(why) = brolly_mastodon::poll::validate(poll, !attachments.is_empty())
    {
        return Err(invalid(&why));
    }
    let text = params.form.status.as_deref().unwrap_or_default();
    if text.trim().is_empty() && attachments.is_empty() && params.poll.is_none() {
        return Err(invalid("Validation failed: Text can't be blank"));
    }
    let container = container(state, user);
    let scheduled = Scheduled {
        id: status_id::mint_note_id(),
        due: stamp(due),
        params: params_json(&params),
        media: attachments.iter().map(|a| a.url.clone()).collect(),
    };
    let doc = format!("{container}{}", scheduled.id);
    let mut refused = None;
    let written = pod.write(|w| {
        let held = read_all(&*w, &container);
        if let Err(refusal) = within_limits(&held, due, None) {
            refused = Some(refusal);
            return Ok(());
        }
        w.put(&doc, Content::Rdf(&encode(&doc, &scheduled)))
            .map(|_| ())
    });
    if let Some(refusal) = refused {
        return Err(refusal);
    }
    if let Err(e) = written {
        tracing::error!(error = %e, "writing a scheduled post failed");
        return Err(tier_2::failed());
    }
    // Pod first, then the row: a crash between leaves a resource the
    // listing re-queues.
    if let Err(e) = upsert_row(state, user, &scheduled.id, due).await {
        tracing::error!(error = %e, "queueing a scheduled post failed");
    }
    Ok(entity(state, user, &scheduled))
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    limit: Option<usize>,
    max_id: Option<String>,
    since_id: Option<String>,
    min_id: Option<String>,
}

/// `GET /api/v1/scheduled_statuses` (spec T8): from the pod, Link paged by
/// id. A resource without its row gets the row back.
pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<ListQuery>,
) -> Response {
    if !state.mastodon_tier_2 {
        if wrong_host(&state, &headers) {
            return not_found();
        }
        if let Err(refused) = authenticated(&state, &headers, &method, &uri).await {
            return refused;
        }
        return stub(instance::SCHEDULED_OFF);
    }
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:statuses").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        return tier_2::failed();
    };
    let all = read_all(&pod.read_store(), &container(&state, &user));
    requeue_missing(&state, &user, &all).await;
    let limit = query.limit.unwrap_or(20).clamp(1, 40);
    let mut page: Vec<&Scheduled> = all
        .iter()
        .rev()
        .filter(|s| query.max_id.as_deref().is_none_or(|m| s.id.as_str() < m))
        .filter(|s| query.since_id.as_deref().is_none_or(|m| s.id.as_str() > m))
        .filter(|s| query.min_id.as_deref().is_none_or(|m| s.id.as_str() > m))
        .collect();
    if query.min_id.is_some() {
        let excess = page.len().saturating_sub(limit);
        page.drain(..excess);
    } else {
        page.truncate(limit);
    }
    let out: Vec<Value> = page.iter().map(|s| entity(&state, &user, s)).collect();
    let base = format!(
        "https://{}/api/v1/scheduled_statuses?limit={limit}",
        state.base_domain
    );
    let next = (out.len() == limit)
        .then(|| page.last().map(|s| format!("{base}&max_id={}", s.id)))
        .flatten();
    let prev = page.first().map(|s| format!("{base}&min_id={}", s.id));
    with_links(Json(out).into_response(), next, prev)
}

/// Re-insert the row of any resource the queue lost (pod is the truth). A
/// row that exists is left as it is, attempts and all.
async fn requeue_missing(state: &AppState, user: &User, all: &[Scheduled]) {
    if all.is_empty() {
        return;
    }
    let ids: Vec<String> = all.iter().map(|s| s.id.clone()).collect();
    let present: Vec<String> =
        match sqlx::query_scalar("SELECT id FROM scheduled_statuses WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(&state.pool)
            .await
        {
            Ok(present) => present,
            Err(e) => {
                tracing::error!(error = %e, "reading the scheduled queue failed");
                return;
            }
        };
    for s in all.iter().filter(|s| !present.contains(&s.id)) {
        let Ok(due) = OffsetDateTime::parse(&s.due, &Rfc3339) else {
            continue;
        };
        if let Err(e) = sqlx::query(
            "INSERT INTO scheduled_statuses (id, user_id, due_at) VALUES ($1, $2, $3) \
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(&s.id)
        .bind(user.id)
        .bind(due)
        .execute(&state.pool)
        .await
        {
            tracing::error!(error = %e, "re-queueing a scheduled post failed");
        }
    }
}

fn find(state: &AppState, user: &User, id: &str) -> Option<Scheduled> {
    if id.contains('/') || id.is_empty() {
        return None;
    }
    let pod = state.stores.pod(user.id).ok()?;
    let doc = format!("{}{id}", container(state, user));
    read_one(&pod.read_store(), &doc)
}

/// `GET /api/v1/scheduled_statuses/{id}` (spec T8).
pub async fn get_one(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "read:statuses").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    match find(&state, &user, &id) {
        Some(s) => Json(entity(&state, &user, &s)).into_response(),
        None => not_found(),
    }
}

/// `PUT /api/v1/scheduled_statuses/{id}` (spec T8): a new time, pod then
/// row.
pub async fn reschedule(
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
    let params = crate::mastodon_api::compose_params(&headers, &body);
    let Some(raw) = params.scheduled_at else {
        return invalid("Validation failed: Scheduled at is invalid");
    };
    let due = match due_of(&raw) {
        Ok(due) => due,
        Err(refused) => return refused,
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        return tier_2::failed();
    };
    let container = container(&state, &user);
    let doc = format!("{container}{id}");
    let mut outcome: Option<Result<Scheduled, Response>> = None;
    let written = pod.write(|w| {
        let held = read_all(&*w, &container);
        let Some(mut s) = held.iter().find(|s| s.id == id).cloned() else {
            outcome = Some(Err(not_found()));
            return Ok(());
        };
        if let Err(refusal) = within_limits(&held, due, Some(&id)) {
            outcome = Some(Err(refusal));
            return Ok(());
        }
        s.due = stamp(due);
        w.put(&doc, Content::Rdf(&encode(&doc, &s)))?;
        outcome = Some(Ok(s));
        Ok(())
    });
    if let Err(e) = written {
        tracing::error!(error = %e, "rescheduling failed");
        return tier_2::failed();
    }
    match outcome {
        Some(Ok(s)) => {
            if let Err(e) = upsert_row(&state, &user, &s.id, due).await {
                tracing::error!(error = %e, "re-queueing a scheduled post failed");
            }
            Json(entity(&state, &user, &s)).into_response()
        }
        Some(Err(refused)) => refused,
        None => tier_2::failed(),
    }
}

/// `DELETE /api/v1/scheduled_statuses/{id}` (spec T8): resource, then row.
pub async fn cancel(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Path(id): Path<String>,
) -> Response {
    let user = match tier_2_member(&state, &headers, &method, &uri, "write:statuses").await {
        Ok(user) => user,
        Err(refused) => return refused,
    };
    if find(&state, &user, &id).is_none() {
        return not_found();
    }
    let doc = format!("{}{id}", container(&state, &user));
    let Ok(pod) = state.stores.pod(user.id) else {
        return tier_2::failed();
    };
    if let Err(e) = pod.write(|w| w.remove(&doc).map(|_| ())) {
        tracing::error!(error = %e, "removing a scheduled post failed");
        return tier_2::failed();
    }
    if let Err(e) = delete_row(&state, &id).await {
        tracing::error!(error = %e, "dequeueing a scheduled post failed");
    }
    Json(json!({})).into_response()
}

// --- publishing (R11) ---------------------------------------------------------------

/// The note id a scheduled post publishes under: its due time and a digest
/// of its id, so a retry after a crash finds the note already posted.
pub fn note_id_for(id: &str, due: &str) -> String {
    use sha2::Digest as _;
    let ms = OffsetDateTime::parse(due, &Rfc3339)
        .map(|at| (at.unix_timestamp_nanos() / 1_000_000).max(0) as u64)
        .unwrap_or(0);
    let digest = sha2::Sha256::digest(id.as_bytes());
    let mut randomness = [0u8; 10];
    randomness.copy_from_slice(&digest[..10]);
    status_id::new_note_id(ms, randomness)
}

/// What one pass did.
#[derive(Debug, Default, Clone, Copy)]
pub struct Published {
    pub published: usize,
    pub failed: usize,
    pub dropped: usize,
    pub waiting: usize,
}

/// Claim up to [`PER_PASS`] due rows (R11: `FOR UPDATE SKIP LOCKED`, the
/// media cleanup's precedent), so two passes never take the same one.
async fn claim(state: &AppState) -> Result<Vec<(String, uuid::Uuid)>, sqlx::Error> {
    sqlx::query_as(
        "UPDATE scheduled_statuses SET claimed_until = now() + interval '5 minutes' \
         WHERE id IN ( \
           SELECT id FROM scheduled_statuses \
           WHERE due_at <= now() AND attempts < $1 \
             AND (claimed_until IS NULL OR claimed_until < now()) \
           ORDER BY due_at, id LIMIT $2 \
           FOR UPDATE SKIP LOCKED) \
         RETURNING id, user_id",
    )
    .bind(MAX_ATTEMPTS)
    .bind(PER_PASS)
    .fetch_all(&state.pool)
    .await
}

async fn release(state: &AppState, id: &str) {
    let _ = sqlx::query("UPDATE scheduled_statuses SET claimed_until = NULL WHERE id = $1")
        .bind(id)
        .execute(&state.pool)
        .await;
}

async fn failed_attempt(state: &AppState, id: &str, why: &str) {
    let _ = sqlx::query(
        "UPDATE scheduled_statuses SET attempts = attempts + 1, last_error = $2, \
         claimed_until = NULL WHERE id = $1",
    )
    .bind(id)
    .bind(why)
    .execute(&state.pool)
    .await;
}

/// The minute pass's step (spec T8, R11): publish what is due, oldest
/// first, within its own budget.
pub async fn publish_due(state: &AppState) -> Published {
    let mut report = Published::default();
    if !state.mastodon_tier_2 {
        return report;
    }
    let started = std::time::Instant::now();
    let claimed = match claim(state).await {
        Ok(claimed) => claimed,
        Err(e) => {
            tracing::error!(error = %e, "claiming scheduled posts failed");
            return report;
        }
    };
    for (id, user_id) in claimed {
        if started.elapsed() > BUDGET {
            release(state, &id).await;
            continue;
        }
        let user = match db::find_by_id(&state.pool, user_id).await {
            Ok(Some(user)) if user.is_active() => user,
            Ok(Some(_)) => {
                // An inactive member's posts wait, unfailed.
                release(state, &id).await;
                report.waiting += 1;
                continue;
            }
            Ok(None) => {
                let _ = delete_row(state, &id).await;
                report.dropped += 1;
                continue;
            }
            Err(e) => {
                tracing::error!(error = %e, "reading a scheduled post's member failed");
                release(state, &id).await;
                continue;
            }
        };
        match publish_one(state, &user, &id).await {
            Ok(Some(())) => report.published += 1,
            Ok(None) => report.dropped += 1,
            Err(why) => {
                tracing::warn!(%id, %why, "publishing a scheduled post failed");
                failed_attempt(state, &id, &why).await;
                report.failed += 1;
            }
        }
    }
    report
}

/// Publish one scheduled post: `Ok(None)` when its resource is gone (the
/// row goes too).
async fn publish_one(state: &AppState, user: &User, id: &str) -> Result<Option<()>, String> {
    let doc = format!("{}{id}", container(state, user));
    let pod = state.stores.pod(user.id).map_err(|e| e.to_string())?;
    let Some(scheduled) = read_one(&pod.read_store(), &doc) else {
        delete_row(state, id).await.map_err(|e| e.to_string())?;
        return Ok(None);
    };
    let note_id = note_id_for(id, &scheduled.due);
    let note_iri = status_id::note_iri(&note_id, &user.username, &state.base_domain);
    let posted = brolly_store::collection::read_record(&pod.read_store(), &note_iri).is_some();
    if !posted {
        let params = params_from(&scheduled.params);
        if let Err(refused) =
            crate::mastodon_api::post_status(state, user, params, Some(note_id)).await
        {
            let status = refused.status();
            let body = axum::body::to_bytes(refused.into_body(), 4096)
                .await
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            return Err(format!("{status}: {body}"));
        }
    }
    pod.write(|w| w.remove(&doc).map(|_| ()))
        .map_err(|e| e.to_string())?;
    delete_row(state, id).await.map_err(|e| e.to_string())?;
    Ok(Some(()))
}
