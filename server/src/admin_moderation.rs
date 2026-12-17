//! The console's moderation pages (spec 2026-12-18, M8): the reports queue
//! and a report's detail, a reported attachment, the actions taken from a
//! report or a member, and the moderation log with restore and retry.
//!
//! Every route is registered always and answers 404 with instance
//! moderation off, so the router's shape doesn't change with the switch.
//! Every route is admin-only, through [`require_admin`]; every POST is on
//! `SAME_ORIGIN_FORMS`. The writes themselves live in [`crate::moderation`];
//! this module reads, renders and maps errors (spec M11).

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::body::Bytes;
use axum::extract::rejection::{FormRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use brolly_identity::db::User;
use brolly_mastodon::translate;
use brolly_solid::hold;
use brolly_store::resources::PodRead;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::admin::{Tab, console_tabs, member, not_found, require_admin, server_error};
use crate::moderation::{self, ActionError};
use crate::moderation_db::{self as db, ActionRow, ReportRow, Resolution};
use crate::{AppState, Chrome, render};

/// Reports on one page of the queue.
const REPORTS_PAGE: i64 = 50;
/// Rows on one page of the log.
const LOG_PAGE: i64 = 100;
/// A `pending` row older than this was interrupted (spec M8).
const INTERRUPTED_AFTER: time::Duration = time::Duration::minutes(15);
/// The prior actions a report's detail shows.
const PRIOR_ACTIONS: i64 = 10;
/// The sentence for an IRI outside the report (spec M11).
const NOT_IN_REPORT: &str = "that post isn't part of this report";

/// A time as the console shows it: to the minute, UTC.
fn when(t: OffsetDateTime) -> String {
    let t = t.to_offset(time::UtcOffset::UTC);
    format!("{} {:02}:{:02} UTC", t.date(), t.hour(), t.minute())
}

/// How long ago, roughly.
fn age(t: OffsetDateTime) -> String {
    let elapsed = OffsetDateTime::now_utc() - t;
    if elapsed.whole_days() >= 1 {
        format!("{} day(s)", elapsed.whole_days())
    } else if elapsed.whole_hours() >= 1 {
        format!("{} hour(s)", elapsed.whole_hours())
    } else if elapsed.whole_minutes() >= 1 {
        format!("{} minute(s)", elapsed.whole_minutes())
    } else {
        "just now".to_string()
    }
}

fn parse_before(before: Option<&str>) -> Option<OffsetDateTime> {
    before
        .and_then(|b| OffsetDateTime::parse(b, &time::format_description::well_known::Rfc3339).ok())
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn query_string(pairs: &[(&str, &str)]) -> String {
    let mut out = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        out.append_pair(k, v);
    }
    out.finish()
}

/// The admin, or the response that ends the request; 404 first with
/// moderation off, whoever asks.
async fn moderator(state: &AppState, headers: &HeaderMap, path: &str) -> Result<User, Response> {
    if !state.instance_moderation {
        return Err(not_found());
    }
    require_admin(state, headers, path).await
}

fn report_id(id: Result<Path<String>, PathRejection>) -> Option<Uuid> {
    id.ok().and_then(|Path(id)| Uuid::parse_str(&id).ok())
}

async fn find_user(state: &AppState, id: Option<Uuid>) -> Result<Option<User>, Response> {
    let Some(id) = id else {
        return Ok(None);
    };
    brolly_identity::db::find_by_id(&state.pool, id)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "moderation member lookup failed");
            server_error()
        })
}

// --- the queue -------------------------------------------------------------------

struct ReportListRow {
    id: String,
    /// The target's name, or `None` when the account is deleted.
    target: Option<String>,
    reporter: String,
    category: String,
    posts: usize,
    age: String,
    resolution: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/reports.html")]
struct ReportsPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    rows: Vec<ReportListRow>,
    resolved: bool,
    /// The next page's query string.
    next: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct ReportsQuery {
    #[serde(default)]
    resolved: Option<String>,
    #[serde(default)]
    before: Option<String>,
}

/// `GET /admin/reports` — open reports, newest first (`?resolved=1` for
/// resolved ones).
pub async fn reports(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<ReportsQuery>, QueryRejection>,
) -> Response {
    if let Err(response) = moderator(&state, &headers, "/admin/reports").await {
        return response;
    }
    let Query(query) = query.unwrap_or_default();
    let resolved = query
        .resolved
        .as_deref()
        .is_some_and(|r| !r.is_empty() && r != "0");
    let before = parse_before(query.before.as_deref());
    let rows = if resolved {
        db::resolved_reports(&state.pool, before, REPORTS_PAGE).await
    } else {
        db::open_reports(&state.pool, before, REPORTS_PAGE).await
    };
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "the reports queue failed");
            return server_error();
        }
    };
    let next = (rows.len() as i64 == REPORTS_PAGE)
        .then(|| rows.last().map(|r| r.created_at))
        .flatten()
        .map(|t| {
            let t = rfc3339(t);
            if resolved {
                query_string(&[("resolved", "1"), ("before", &t)])
            } else {
                query_string(&[("before", &t)])
            }
        });
    let rows = rows
        .into_iter()
        .map(|r| ReportListRow {
            id: r.id.to_string(),
            target: r.target_id.and(r.target_name.clone()),
            reporter: r
                .reporter_name
                .clone()
                .map_or_else(|| "a deleted account".to_string(), |n| format!("@{n}")),
            category: r.category.clone(),
            posts: r.status_iris.len(),
            age: age(r.created_at),
            resolution: r.resolution.clone(),
        })
        .collect();
    render(&ReportsPage {
        chrome: state.chrome(),
        tabs: console_tabs(&state, "/admin/reports").await,
        rows,
        resolved,
        next,
    })
}

// --- a report's detail -----------------------------------------------------------

struct AttachmentView {
    href: String,
    label: String,
    /// The author deleted it: neither its live place nor the hold has it.
    gone: bool,
}

struct StatusView {
    iri: String,
    /// The state now (spec M2): live, edited, removed, deleted.
    now: String,
    /// The removal, for a link to the log.
    removal: Option<String>,
    /// Still live: it can be removed.
    removable: bool,
    /// The snapshot's HTML, sanitized.
    content: String,
    spoiler: String,
    visibility: String,
    created: String,
    attachments: Vec<AttachmentView>,
    /// The snapshot couldn't be taken, or was purged.
    snapshot: bool,
    /// What a remove just did to this one.
    outcome: Option<String>,
}

pub(crate) struct ActionView {
    id: String,
    when: String,
    moderator: String,
    action: String,
    target: Option<String>,
    subject: Option<String>,
    reason: String,
    outcome: String,
    error: Option<String>,
    report: Option<String>,
    restore: bool,
    retry: Option<String>,
    interrupted: bool,
    reversed: bool,
}

impl ActionView {
    fn of(row: &ActionRow, now: OffsetDateTime) -> Self {
        let removal = row.action == "remove_post";
        let interrupted = row.outcome == "pending" && now - row.created_at > INTERRUPTED_AFTER;
        let retry = (removal && (row.outcome == "failed" || interrupted))
            .then(
                || match (&row.target_name, &row.subject_iri, row.target_id) {
                    (Some(name), Some(iri), Some(_)) => {
                        let mut pairs = vec![("iri", iri.as_str())];
                        let report = row.report_id.map(|r| r.to_string());
                        if let Some(report) = &report {
                            pairs.push(("report", report));
                        }
                        Some(format!(
                            "/admin/users/{name}/remove?{}",
                            query_string(&pairs)
                        ))
                    }
                    _ => None,
                },
            )
            .flatten();
        ActionView {
            id: row.id.to_string(),
            when: when(row.created_at),
            moderator: row.moderator_name.clone(),
            action: row.action.clone(),
            target: row.target_name.clone(),
            subject: row.subject_iri.clone(),
            reason: row.reason.clone(),
            outcome: row.outcome.clone(),
            error: row.error.clone(),
            report: row.report_id.map(|r| r.to_string()),
            restore: removal
                && row.outcome == "done"
                && row.reversed_by.is_none()
                && row.target_id.is_some(),
            retry,
            interrupted,
            reversed: row.reversed_by.is_some(),
        }
    }
}

struct ReportHead {
    id: String,
    target: Option<String>,
    reporter: String,
    category: String,
    comment: String,
    filed: String,
    forwarded: bool,
    resolution: Option<String>,
    resolved: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/report.html")]
struct ReportPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    report: ReportHead,
    statuses: Vec<StatusView>,
    prior: Vec<ActionView>,
    /// Any reported status still live, so the remove form shows.
    any_removable: bool,
    open: bool,
    error: Option<String>,
    notice: Option<String>,
}

/// Where a member's pod keeps `iri` now: its live place, else the hold.
/// The resource's blob, when it is a binary.
fn binary_at(
    state: &AppState,
    user: &User,
    iri: &str,
) -> Option<brolly_store::resources::BlobMeta> {
    let root = crate::social::root_of(state, user);
    let rel = iri.strip_prefix(&root)?;
    // Only the member's own pod, never the hold named directly.
    if rel.starts_with(hold::MODERATION) {
        return None;
    }
    let pod = state.stores.pod(user.id).ok()?;
    let read = pod.read_store();
    let held = format!("{root}{}{rel}", hold::HELD);
    [iri.to_string(), held]
        .iter()
        .find_map(|at| read.meta(at).ok().flatten().and_then(|m| m.blob))
}

/// The attachments a snapshot carries: (url, label).
fn attachments_of(object: &Value) -> Vec<(String, String)> {
    let items: Vec<&Value> = match &object["attachment"] {
        Value::Array(items) => items.iter().collect(),
        item @ Value::Object(_) => vec![item],
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|a| {
            let url = a["url"].as_str()?.to_string();
            let label = a["name"]
                .as_str()
                .filter(|n| !n.trim().is_empty())
                .or_else(|| a["mediaType"].as_str())
                .unwrap_or("attachment")
                .to_string();
            Some((url, label))
        })
        .collect()
}

async fn report_page<'a>(
    state: &'a AppState,
    report: &ReportRow,
    outcomes: &HashMap<String, String>,
    error: Option<String>,
    notice: Option<String>,
) -> Result<ReportPage<'a>, Response> {
    let target = find_user(state, report.target_id).await?;
    let evidence = db::evidence(&state.pool, report.id).await.map_err(|e| {
        tracing::error!(error = %e, "reading report evidence failed");
        server_error()
    })?;
    let snapshots: HashMap<&str, &Value> = evidence
        .iter()
        .map(|e| (e.iri.as_str(), &e.object))
        .collect();
    let author = match &target {
        Some(user) => crate::mastodon_api::author_for(state, user).await,
        None => translate::Author {
            username: report
                .target_name
                .clone()
                .unwrap_or_else(|| "deleted".to_string()),
            ..Default::default()
        },
    };
    let mut statuses = Vec::with_capacity(report.status_iris.len());
    for iri in &report.status_iris {
        let snapshot = snapshots
            .get(iri.as_str())
            .copied()
            .filter(|o| o.get("unavailable").is_none());
        // Now (spec M2): a server-side read of the member's pod, not
        // `can_read` as the admin.
        let live = target.as_ref().and_then(|user| {
            let pod = state.stores.pod(user.id).ok()?;
            brolly_store::collection::read_record(&pod.read_store(), iri)
        });
        let (now, removal) = match (&target, &live) {
            (None, _) => ("account deleted".to_string(), None),
            (Some(_), Some(live)) => match snapshot {
                Some(snapshot) if snapshot != live => {
                    ("live, edited since the report".to_string(), None)
                }
                _ => ("live".to_string(), None),
            },
            (Some(_), None) => match db::done_removal_of(&state.pool, iri).await {
                Ok(Some(action)) => (
                    "removed by a moderator".to_string(),
                    Some(action.to_string()),
                ),
                Ok(None) => ("deleted by the author".to_string(), None),
                Err(e) => {
                    tracing::error!(error = %e, "reading a removal failed");
                    return Err(server_error());
                }
            },
        };
        let mut view = StatusView {
            iri: iri.clone(),
            now,
            removal,
            removable: live.is_some(),
            content: String::new(),
            spoiler: String::new(),
            visibility: String::new(),
            created: String::new(),
            attachments: Vec::new(),
            snapshot: snapshot.is_some(),
            outcome: outcomes.get(iri).cloned(),
        };
        if let Some(object) = snapshot {
            // When reported: the snapshot through the same translation and
            // sanitizer as any status.
            match translate::try_status(object, &author, &state.base_domain) {
                Some(status) => {
                    view.content = status["content"].as_str().unwrap_or_default().to_string();
                    view.spoiler = status["spoiler_text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    view.visibility = status["visibility"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    view.created = status["created_at"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                }
                None => {
                    view.content = brolly_mastodon::sanitize::html(
                        object["content"].as_str().unwrap_or_default(),
                    );
                }
            }
            view.attachments = attachments_of(object)
                .into_iter()
                .map(|(url, label)| AttachmentView {
                    gone: target
                        .as_ref()
                        .is_none_or(|user| binary_at(state, user, &url).is_none()),
                    href: format!(
                        "/admin/reports/{}/media?{}",
                        report.id,
                        query_string(&[("iri", &url)])
                    ),
                    label,
                })
                .collect();
        }
        statuses.push(view);
    }
    let prior = match report.target_id {
        Some(target) => db::actions_for_target(&state.pool, target, PRIOR_ACTIONS)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "reading prior actions failed");
                server_error()
            })?,
        None => Vec::new(),
    };
    let now = OffsetDateTime::now_utc();
    Ok(ReportPage {
        chrome: state.chrome(),
        tabs: console_tabs(state, "/admin/reports").await,
        report: ReportHead {
            id: report.id.to_string(),
            target: target.as_ref().map(|t| t.username.clone()),
            reporter: report
                .reporter_name
                .clone()
                .map_or_else(|| "a deleted account".to_string(), |n| format!("@{n}")),
            category: report.category.clone(),
            comment: report.comment.clone(),
            filed: when(report.created_at),
            forwarded: report.forward,
            resolution: report.resolution.clone(),
            resolved: report.resolved_at.map(|at| match &report.resolver_name {
                Some(by) => format!("{} by @{by}", when(at)),
                None => when(at),
            }),
        },
        any_removable: statuses.iter().any(|s| s.removable),
        statuses,
        prior: prior.iter().map(|row| ActionView::of(row, now)).collect(),
        open: report.resolved_at.is_none(),
        error,
        notice,
    })
}

async fn load_report(state: &AppState, id: Option<Uuid>) -> Result<ReportRow, Response> {
    let Some(id) = id else {
        return Err(not_found());
    };
    match db::report(&state.pool, id).await {
        Ok(Some(report)) => Ok(report),
        Ok(None) => Err(not_found()),
        Err(e) => {
            tracing::error!(error = %e, "reading a report failed");
            Err(server_error())
        }
    }
}

async fn show_report(
    state: &AppState,
    report: &ReportRow,
    status: StatusCode,
    outcomes: &HashMap<String, String>,
    error: Option<String>,
    notice: Option<String>,
) -> Response {
    match report_page(state, report, outcomes, error, notice).await {
        Ok(page) => (status, render(&page)).into_response(),
        Err(response) => response,
    }
}

/// `GET /admin/reports/{id}`
pub async fn report(
    State(state): State<AppState>,
    headers: HeaderMap,
    id: Result<Path<String>, PathRejection>,
) -> Response {
    let id = report_id(id);
    let path = id.map_or_else(
        || "/admin/reports".to_string(),
        |id| format!("/admin/reports/{id}"),
    );
    if let Err(response) = moderator(&state, &headers, &path).await {
        return response;
    }
    let report = match load_report(&state, id).await {
        Ok(report) => report,
        Err(response) => return response,
    };
    show_report(&state, &report, StatusCode::OK, &HashMap::new(), None, None).await
}

#[derive(Deserialize, Default)]
pub struct MediaQuery {
    #[serde(default)]
    iri: String,
}

/// `GET /admin/reports/{id}/media?iri=` — a reported attachment, by a
/// server-side read from its live place or the hold, only when the report's
/// evidence names it (spec M2). Logged.
pub async fn report_media(
    State(state): State<AppState>,
    headers: HeaderMap,
    id: Result<Path<String>, PathRejection>,
    query: Result<Query<MediaQuery>, QueryRejection>,
) -> Response {
    let admin = match moderator(&state, &headers, "/admin/reports").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let report = match load_report(&state, report_id(id)).await {
        Ok(report) => report,
        Err(response) => return response,
    };
    let Ok(Query(query)) = query else {
        return not_found();
    };
    match db::evidence_iri_in(&state.pool, report.id, &query.iri).await {
        Ok(true) => {}
        Ok(false) => return not_found(),
        Err(e) => {
            tracing::error!(error = %e, "checking report evidence failed");
            return server_error();
        }
    }
    let target = match find_user(&state, report.target_id).await {
        Ok(Some(target)) => target,
        Ok(None) => return not_found(),
        Err(response) => return response,
    };
    let Some(blob) = binary_at(&state, &target, &query.iri) else {
        return not_found();
    };
    let Some((file, len)) = state
        .stores
        .blobs(target.id)
        .ok()
        .and_then(|b| b.open_blob(&blob.digest).ok().flatten())
    else {
        return not_found();
    };
    tracing::info!(admin = %admin.username, iri = %query.iri, report = %report.id, "a reported attachment was viewed");
    let bare = brolly_domain::syntax::media_type_of(&blob.media_type).to_string();
    let mut response = crate::send_file::send_file(
        file,
        len,
        headers.get(header::RANGE).and_then(|h| h.to_str().ok()),
        None,
        crate::send_file::RangeRule::Always,
        &bare,
    );
    let h = response.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

// --- acting on a report --------------------------------------------------------------

fn refusal(error: ActionError) -> (StatusCode, String) {
    match error {
        ActionError::NotFound => (
            StatusCode::BAD_REQUEST,
            moderation::NOT_REMOVABLE.to_string(),
        ),
        ActionError::Refused(why) => (StatusCode::BAD_REQUEST, why),
        ActionError::Failed(why) => (StatusCode::INTERNAL_SERVER_ERROR, why),
    }
}

/// `POST /admin/reports/{id}/remove` — `iri` (repeated; `iri[]` too) and
/// `reason`: remove each named status (spec M4), then resolve the report
/// `actioned` when every reported status is removed or gone.
pub async fn report_remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    id: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> Response {
    let admin = match moderator(&state, &headers, "/admin/reports").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let report = match load_report(&state, report_id(id)).await {
        Ok(report) => report,
        Err(response) => return response,
    };
    let mut iris = Vec::new();
    let mut reason = String::new();
    for (key, value) in form_urlencoded::parse(&body) {
        match key.as_ref() {
            "iri" | "iri[]" => iris.push(value.into_owned()),
            "reason" => reason = value.into_owned(),
            _ => {}
        }
    }
    let none = HashMap::new();
    let refuse = |status, why: &str| {
        let why = why.to_string();
        let (state, report, none) = (&state, &report, &none);
        async move { show_report(state, report, status, none, Some(why), None).await }
    };
    if iris.is_empty() {
        return refuse(StatusCode::BAD_REQUEST, "choose the posts to remove").await;
    }
    if iris.iter().any(|iri| !report.status_iris.contains(iri)) {
        return refuse(StatusCode::BAD_REQUEST, NOT_IN_REPORT).await;
    }
    let why = match moderation::reason(&reason) {
        Ok(why) => why,
        Err(e) => {
            let (status, why) = refusal(e);
            return refuse(status, &why).await;
        }
    };
    let target = match find_user(&state, report.target_id).await {
        Ok(Some(target)) => target,
        Ok(None) => {
            return refuse(StatusCode::BAD_REQUEST, "the account is deleted").await;
        }
        Err(response) => return response,
    };
    let mut outcomes = HashMap::new();
    let mut status = StatusCode::OK;
    for iri in &iris {
        let outcome = match moderation::remove_post(
            &state,
            &admin,
            Some(&target),
            iri,
            &why,
            Some(report.id),
        )
        .await
        {
            Ok(_) => "removed".to_string(),
            Err(e) => {
                let (code, why) = refusal(e);
                if code.as_u16() > status.as_u16() {
                    status = code;
                }
                why
            }
        };
        outcomes.insert(iri.clone(), outcome);
    }
    // Every reported status removed or gone: the report is answered.
    let pod = state.stores.pod(target.id);
    let all_gone = pod.as_ref().is_ok_and(|pod| {
        let read = pod.read_store();
        report
            .status_iris
            .iter()
            .all(|iri| brolly_store::collection::read_record(&read, iri).is_none())
    });
    let mut notice = None;
    if all_gone && report.resolved_at.is_none() {
        match moderation::mark_actioned(&state, &admin, report.id).await {
            Ok(_) => {
                notice = Some("Every reported post is gone; the report is resolved.".to_string())
            }
            Err(e) => tracing::error!(error = %e, "resolving a report after removal failed"),
        }
    }
    let report = match load_report(&state, Some(report.id)).await {
        Ok(report) => report,
        Err(response) => return response,
    };
    show_report(&state, &report, status, &outcomes, None, notice).await
}

#[derive(Deserialize, Default)]
pub struct ReasonForm {
    #[serde(default)]
    reason: String,
}

async fn settle(
    state: AppState,
    headers: HeaderMap,
    id: Result<Path<String>, PathRejection>,
    form: Result<Form<ReasonForm>, FormRejection>,
    resolution: Resolution,
) -> Response {
    let admin = match moderator(&state, &headers, "/admin/reports").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let report = match load_report(&state, report_id(id)).await {
        Ok(report) => report,
        Err(response) => return response,
    };
    let form = form.map(|Form(f)| f).unwrap_or_default();
    match moderation::resolve_report(&state, &admin, report.id, resolution, &form.reason).await {
        Ok(()) => Redirect::to("/admin/reports").into_response(),
        Err(ActionError::NotFound) => not_found(),
        Err(e) => {
            let (status, why) = refusal(e);
            show_report(&state, &report, status, &HashMap::new(), Some(why), None).await
        }
    }
}

/// `POST /admin/reports/{id}/dismiss`
pub async fn report_dismiss(
    State(state): State<AppState>,
    headers: HeaderMap,
    id: Result<Path<String>, PathRejection>,
    form: Result<Form<ReasonForm>, FormRejection>,
) -> Response {
    settle(state, headers, id, form, Resolution::Dismissed).await
}

/// `POST /admin/reports/{id}/resolve` — actioned, without a further action.
pub async fn report_resolve(
    State(state): State<AppState>,
    headers: HeaderMap,
    id: Result<Path<String>, PathRejection>,
    form: Result<Form<ReasonForm>, FormRejection>,
) -> Response {
    settle(state, headers, id, form, Resolution::Actioned).await
}

// --- removing any post of a member -------------------------------------------------------

#[derive(Template)]
#[template(path = "admin/remove.html")]
struct RemovePage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    username: String,
    iri: String,
    report: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct RemoveQuery {
    #[serde(default)]
    iri: Option<String>,
    #[serde(default)]
    report: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct RemoveForm {
    #[serde(default)]
    iri: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    report: String,
}

/// A report id a form or query names, kept only when the report is about
/// `target`.
async fn report_about(state: &AppState, report: Option<&str>, target: &User) -> Option<Uuid> {
    let id = Uuid::parse_str(report?.trim()).ok()?;
    let report = db::report(&state.pool, id).await.ok().flatten()?;
    (report.target_id == Some(target.id)).then_some(id)
}

async fn remove_page(
    state: &AppState,
    username: String,
    iri: String,
    report: Option<Uuid>,
    error: Option<String>,
) -> RemovePage<'_> {
    RemovePage {
        chrome: state.chrome(),
        tabs: console_tabs(state, "/admin/users").await,
        username,
        iri,
        report: report.map(|r| r.to_string()),
        error,
    }
}

/// `GET /admin/users/{username}/remove` — remove any one post of a member
/// by IRI (spec M8): how a Bluesky record is removed.
pub async fn remove_confirm(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    query: Result<Query<RemoveQuery>, QueryRejection>,
) -> Response {
    if let Err(response) = moderator(&state, &headers, "/admin/users").await {
        return response;
    }
    let Ok(Path(username)) = username else {
        return not_found();
    };
    let target = match member(&state, &username).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let Query(query) = query.unwrap_or_default();
    let report = report_about(&state, query.report.as_deref(), &target).await;
    render(
        &remove_page(
            &state,
            target.username,
            query.iri.unwrap_or_default(),
            report,
            None,
        )
        .await,
    )
}

/// `POST /admin/users/{username}/remove`
pub async fn remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    form: Result<Form<RemoveForm>, FormRejection>,
) -> Response {
    let admin = match moderator(&state, &headers, "/admin/users").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let Ok(Path(username)) = username else {
        return not_found();
    };
    let target = match member(&state, &username).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    let form = form.map(|Form(f)| f).unwrap_or_default();
    let report = report_about(&state, Some(&form.report), &target).await;
    match moderation::remove_post(
        &state,
        &admin,
        Some(&target),
        &form.iri,
        &form.reason,
        report,
    )
    .await
    {
        Ok(_) => Redirect::to(&format!(
            "/admin/moderation?{}",
            query_string(&[("member", &target.username)])
        ))
        .into_response(),
        Err(e) => {
            let (status, why) = refusal(e);
            let page = remove_page(&state, target.username, form.iri, report, Some(why)).await;
            (status, render(&page)).into_response()
        }
    }
}

// --- the moderation log ----------------------------------------------------------------------

#[derive(Template)]
#[template(path = "admin/moderation.html")]
struct LogPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    rows: Vec<ActionView>,
    member: Option<String>,
    next: Option<String>,
}

#[derive(Deserialize, Default)]
pub struct LogQuery {
    #[serde(default)]
    member: Option<String>,
    #[serde(default)]
    before: Option<String>,
}

/// `GET /admin/moderation` — the audit log, newest first, 100 a page,
/// `?member=` for one member.
pub async fn moderation_log(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<LogQuery>, QueryRejection>,
) -> Response {
    if let Err(response) = moderator(&state, &headers, "/admin/moderation").await {
        return response;
    }
    let Query(query) = query.unwrap_or_default();
    let member_name = query.member.filter(|m| !m.trim().is_empty());
    let member_id = match &member_name {
        Some(name) => match brolly_identity::db::find_by_username(&state.pool, name).await {
            Ok(Some(user)) => Some(user.id),
            // Nobody by that name: an empty log, not everyone's.
            Ok(None) => Some(Uuid::nil()),
            Err(e) => {
                tracing::error!(error = %e, "moderation log member lookup failed");
                return server_error();
            }
        },
        None => None,
    };
    let before = parse_before(query.before.as_deref());
    let rows = match db::actions(&state.pool, member_id, before, LOG_PAGE).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "the moderation log failed");
            return server_error();
        }
    };
    let next = (rows.len() as i64 == LOG_PAGE)
        .then(|| rows.last().map(|r| r.created_at))
        .flatten()
        .map(|t| {
            let t = rfc3339(t);
            match &member_name {
                Some(m) => query_string(&[("member", m), ("before", &t)]),
                None => query_string(&[("before", &t)]),
            }
        });
    let now = OffsetDateTime::now_utc();
    render(&LogPage {
        chrome: state.chrome(),
        tabs: console_tabs(&state, "/admin/moderation").await,
        rows: rows.iter().map(|row| ActionView::of(row, now)).collect(),
        member: member_name,
        next,
    })
}

// --- restore ---------------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "admin/restore.html")]
struct RestorePage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    action_id: String,
    member: String,
    subject: String,
    held: String,
    /// The held content, as JSON, when it can be restored.
    content: Option<String>,
    error: Option<String>,
}

/// The removal an action id names, or 404: unknown, or not a removal.
async fn removal(state: &AppState, id: Option<Uuid>) -> Result<ActionRow, Response> {
    let Some(id) = id else {
        return Err(not_found());
    };
    match db::action(&state.pool, id).await {
        Ok(Some(row)) if row.action == "remove_post" => Ok(row),
        Ok(_) => Err(not_found()),
        Err(e) => {
            tracing::error!(error = %e, "reading an action failed");
            Err(server_error())
        }
    }
}

async fn restore_page(
    state: &AppState,
    row: &ActionRow,
    status: StatusCode,
    error: Option<String>,
) -> Response {
    let (content, error) = match error {
        Some(error) => (None, Some(error)),
        None => match moderation::restorable(state, row.id).await {
            Ok(restorable) => (
                moderation::held_content(state, &restorable)
                    .map(|v| serde_json::to_string_pretty(&v).unwrap_or_default()),
                None,
            ),
            Err(ActionError::NotFound) => return not_found(),
            Err(e) => (None, Some(refusal(e).1)),
        },
    };
    let status = if error.is_some() && status == StatusCode::OK {
        StatusCode::BAD_REQUEST
    } else {
        status
    };
    let page = RestorePage {
        chrome: state.chrome(),
        tabs: console_tabs(state, "/admin/moderation").await,
        action_id: row.id.to_string(),
        member: row.target_name.clone().unwrap_or_default(),
        subject: row.subject_iri.clone().unwrap_or_default(),
        held: row.held_iri.clone().unwrap_or_default(),
        content,
        error,
    };
    (status, render(&page)).into_response()
}

/// `GET /admin/moderation/{action_id}/restore` — the confirmation, showing
/// the held content.
pub async fn restore_confirm(
    State(state): State<AppState>,
    headers: HeaderMap,
    id: Result<Path<String>, PathRejection>,
) -> Response {
    if let Err(response) = moderator(&state, &headers, "/admin/moderation").await {
        return response;
    }
    let row = match removal(&state, report_id(id)).await {
        Ok(row) => row,
        Err(response) => return response,
    };
    restore_page(&state, &row, StatusCode::OK, None).await
}

/// `POST /admin/moderation/{action_id}/restore` (spec M5).
pub async fn restore(
    State(state): State<AppState>,
    headers: HeaderMap,
    id: Result<Path<String>, PathRejection>,
    form: Result<Form<ReasonForm>, FormRejection>,
) -> Response {
    let admin = match moderator(&state, &headers, "/admin/moderation").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let row = match removal(&state, report_id(id)).await {
        Ok(row) => row,
        Err(response) => return response,
    };
    let form = form.map(|Form(f)| f).unwrap_or_default();
    match moderation::restore_post(&state, &admin, row.id, &form.reason).await {
        Ok(_) => {
            let to = match &row.target_name {
                Some(name) => format!("/admin/moderation?{}", query_string(&[("member", name)])),
                None => "/admin/moderation".to_string(),
            };
            Redirect::to(&to).into_response()
        }
        Err(ActionError::NotFound) => not_found(),
        Err(e) => {
            let (status, why) = refusal(e);
            restore_page(&state, &row, status, Some(why)).await
        }
    }
}
