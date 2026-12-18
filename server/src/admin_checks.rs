//! The one write path's readiness check (stage 4c-b, Task 4.2): what an
//! admin reads before turning `ONE_WRITE_PATH` on, and the one remedy for
//! a member whose pod and repo have drifted.
//!
//! `GET /admin/checks/write-path` reads, and changes nothing:
//!
//! - the dirty marks (how many, and the oldest);
//! - repos whose last commit was never announced;
//! - repos never relocated to `/~/at/`;
//! - for every repo row, inactive members included, up to [`MAX_MEMBERS`]:
//!   a pod on disk, its storage root, its head against the mirror, and
//!   drift by the recovery pass's own rules (a record resource the MST
//!   lacks; an MST record whose reserved place the pod lacks), plus MST
//!   records with no `$type`.
//!
//! It says "Ready" only when every check passed and nothing was left
//! unchecked. Pod reads run one member at a time on a blocking thread, and
//! take no member lock: the page is a snapshot, and a write landing during
//! the scan can show as drift that the next load no longer shows. One scan
//! runs at a time.
//!
//! `POST /admin/checks/write-path/rebuild/{username}` is the remedy: under
//! the member lock, mark the member dirty and drop their pod head
//! ([`head::forget`]), so the recovery pass rebuilds their records from
//! the repo and prunes what the repo does not hold.

use std::collections::HashSet;

use askama::Template;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use brolly_atproto::{blocks::PodBlocks, books, head, ingest, resync};
use brolly_identity::{db, routing};
use brolly_store::reserved::Class;
use brolly_store::resources::PodRead;
use uuid::Uuid;

use crate::admin::{Tab, console_tabs, not_found, require_admin, server_error};
use crate::{AppState, Chrome, render};

/// The page's path.
pub const PATH: &str = "/admin/checks/write-path";

/// How many members one load checks. Past it the page says how many were
/// not checked, and is never "Ready".
pub const MAX_MEMBERS: i64 = 2000;

/// One scan at a time: a second load while one runs is told to wait.
static SCANNING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One member with something wrong.
pub struct Finding {
    pub username: String,
    pub problems: Vec<String>,
}

#[derive(Template)]
#[template(path = "admin/checks.html")]
struct ChecksPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    ready: bool,
    switch_on: bool,
    dirty: i64,
    oldest_dirty: Option<String>,
    unannounced: i64,
    unrelocated: i64,
    checked: usize,
    not_checked: i64,
    findings: Vec<Finding>,
}

/// `GET /admin/checks/write-path`.
pub async fn write_path(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state, &headers, PATH).await {
        return response;
    }
    let Ok(_scan) = SCANNING.try_lock() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "A check is already running. Try again in a moment.",
        )
            .into_response();
    };
    let page = match scan(&state).await {
        Ok(page) => page,
        Err(e) => {
            tracing::error!(error = %e, "the write-path check could not read the books");
            return server_error();
        }
    };
    let mut response = render(&ChecksPage {
        chrome: state.chrome(),
        tabs: console_tabs(&state, PATH).await,
        switch_on: state.one_write_path,
        ready: page.ready,
        dirty: page.dirty,
        oldest_dirty: page.oldest_dirty,
        unannounced: page.unannounced,
        unrelocated: page.unrelocated,
        checked: page.checked,
        not_checked: page.not_checked,
        findings: page.findings,
    });
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// What a scan found, before the chrome.
struct Scanned {
    ready: bool,
    dirty: i64,
    oldest_dirty: Option<String>,
    unannounced: i64,
    unrelocated: i64,
    checked: usize,
    not_checked: i64,
    findings: Vec<Finding>,
}

/// The scan: everything but the chrome.
async fn scan(state: &AppState) -> Result<Scanned, sqlx::Error> {
    let (dirty, oldest): (i64, Option<time::OffsetDateTime>) =
        sqlx::query_as("SELECT count(*), min(marked_at) FROM atproto_dirty_repos")
            .fetch_one(&state.pool)
            .await?;
    let (unannounced,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM atproto_repos WHERE announced_rev IS NULL OR announced_rev < rev",
    )
    .fetch_one(&state.pool)
    .await?;
    let (unrelocated,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM atproto_repos WHERE relocated_at IS NULL")
            .fetch_one(&state.pool)
            .await?;
    let (total,): (i64,) = sqlx::query_as("SELECT count(*) FROM atproto_repos")
        .fetch_one(&state.pool)
        .await?;
    let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT r.user_id, u.username, r.root_cid, r.rev
           FROM atproto_repos r JOIN users u ON u.id = r.user_id
          ORDER BY u.username
          LIMIT $1",
    )
    .bind(MAX_MEMBERS)
    .fetch_all(&state.pool)
    .await?;
    let checked = rows.len();
    let mut findings = Vec::new();
    for (user_id, username, root_cid, rev) in rows {
        let problems = member(state, user_id, &username, &root_cid, &rev).await;
        if !problems.is_empty() {
            findings.push(Finding { username, problems });
        }
    }
    let not_checked = total - checked as i64;
    let ready = dirty == 0
        && unannounced == 0
        && unrelocated == 0
        && findings.is_empty()
        && not_checked <= 0;
    Ok(Scanned {
        ready,
        dirty,
        oldest_dirty: oldest.map(|t| t.to_string()),
        unannounced,
        unrelocated,
        checked,
        not_checked: not_checked.max(0),
        findings,
    })
}

/// What is wrong with one member, if anything.
async fn member(
    state: &AppState,
    user_id: Uuid,
    username: &str,
    root_cid: &str,
    rev: &str,
) -> Vec<String> {
    let mut problems = Vec::new();
    if !state.stores.pod_exists(user_id) {
        problems.push("no pod on disk".to_string());
        return problems;
    }
    // The MST: every key, and whether each record has a `$type`.
    let mst = match mst_records(state, user_id, root_cid).await {
        Ok(records) => records,
        Err(e) => {
            problems.push(format!("the repo could not be read: {e}"));
            return problems;
        }
    };
    let storage = routing::storage_root(username, &state.base_domain);
    let stores = std::sync::Arc::clone(&state.stores);
    let (root_cid, rev) = (root_cid.to_string(), rev.to_string());
    let read = tokio::task::spawn_blocking(move || {
        pod_problems(&stores, user_id, &storage, &root_cid, &rev, &mst)
    })
    .await;
    match read {
        Ok(Ok(found)) => problems.extend(found),
        Ok(Err(e)) => problems.push(format!("the pod could not be read: {e}")),
        Err(e) => problems.push(format!("the pod check did not finish: {e}")),
    }
    problems
}

/// One MST record: its key, and whether it carries a `$type`.
struct MstRecord {
    collection: String,
    rkey: String,
    typed: bool,
}

async fn mst_records(
    state: &AppState,
    user_id: Uuid,
    root_cid: &str,
) -> Result<Vec<MstRecord>, String> {
    let root = atrium_repo::Cid::try_from(root_cid).map_err(|e| e.to_string())?;
    let mut blocks = PodBlocks::new(state.stores.repo_blocks(user_id).map_err(|e| e.to_string())?);
    let records = resync::records(&mut blocks, root)
        .await
        .map_err(|e| e.to_string())?;
    Ok(records
        .into_iter()
        .map(|record| MstRecord {
            typed: record
                .value
                .as_ref()
                .is_ok_and(|value| value.get("$type").and_then(|t| t.as_str()).is_some()),
            collection: record.collection,
            rkey: record.rkey,
        })
        .collect())
}

/// The pod's half: its storage root, its head against the mirror, and
/// drift by the pass's rules.
fn pod_problems(
    stores: &brolly_store::StoreManager,
    user_id: Uuid,
    storage: &str,
    root_cid: &str,
    rev: &str,
    mst: &[MstRecord],
) -> Result<Vec<String>, brolly_store::StoreError> {
    let mut problems = Vec::new();
    let pod = stores.pod(user_id)?;
    let (pod_head, has_root, resources) = pod.read(|r| {
        Ok((
            head::read(r)?,
            r.meta(storage)?.is_some(),
            resync::record_resources(r, storage)?,
        ))
    })?;
    if !has_root {
        problems.push("the pod has no storage root".to_string());
    }
    match pod_head {
        None => problems.push("the pod has no head".to_string()),
        Some(h) if h.root != root_cid || h.rev.as_str() != rev => problems.push(format!(
            "the pod head ({}) is not the mirror ({rev})",
            h.rev.as_str()
        )),
        Some(_) => {}
    }
    let keys: HashSet<String> = mst
        .iter()
        .map(|r| format!("{}/{}", r.collection, r.rkey))
        .collect();
    let extra = resources
        .iter()
        .filter(|(key, _)| !keys.contains(key))
        .count();
    if extra > 0 {
        problems.push(format!("{extra} record resource(s) the repo does not hold"));
    }
    let in_pod: HashSet<&str> = resources.iter().map(|(key, _)| key.as_str()).collect();
    let mut missing = 0usize;
    for record in mst {
        let key = format!("{}/{}", record.collection, record.rkey);
        if in_pod.contains(key.as_str()) || record.rkey.is_empty() {
            continue;
        }
        let resource = ingest::resource_iri(storage, &record.collection, &record.rkey);
        // A record with no reserved place is left where it is, as the pass
        // leaves it: not drift.
        if pod.classify(&resource)? == Class::Reserved {
            missing += 1;
        }
    }
    if missing > 0 {
        problems.push(format!("{missing} record(s) the pod does not hold"));
    }
    let untyped = mst.iter().filter(|r| !r.typed).count();
    if untyped > 0 {
        problems.push(format!("{untyped} record(s) with no $type"));
    }
    Ok(problems)
}

/// `POST /admin/checks/write-path/rebuild/{username}`: mark the member
/// dirty and drop their pod head, so the recovery pass rebuilds them.
pub async fn rebuild(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, PATH).await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let Ok(Path(username)) = username else {
        return not_found();
    };
    let user = match db::find_by_username(&state.pool, &username).await {
        Ok(Some(user)) => user,
        Ok(None) => return not_found(),
        Err(e) => {
            tracing::error!(error = %e, "rebuild: the member could not be read");
            return server_error();
        }
    };
    match brolly_atproto::state::load(&state.pool, user.id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(),
        Err(e) => {
            tracing::error!(error = %e, "rebuild: the repo row could not be read");
            return server_error();
        }
    }
    if !state.stores.pod_exists(user.id) {
        return not_found();
    }
    // Under the member lock, so no write is between its snapshot and its
    // pod write when the head goes. The mark first (H4's order): a pod
    // with no head and no mark would wait for a write to catch it up.
    let _held = state.member_locks.lock(user.id).await;
    if let Err(e) = books::mark_dirty(&state.pool, user.id).await {
        tracing::error!(error = %e, member = %user.username, "rebuild: the dirty mark could not be written");
        return server_error();
    }
    let stores = std::sync::Arc::clone(&state.stores);
    let id = user.id;
    let dropped = tokio::task::spawn_blocking(move || {
        let pod = stores.pod(id)?;
        pod.write(head::forget)
    })
    .await;
    match dropped {
        Ok(Ok(_)) => {
            tracing::info!(admin = %admin.username, member = %user.username, "a rebuild was asked for from the write-path check");
            Redirect::to(PATH).into_response()
        }
        Ok(Err(e)) => {
            tracing::error!(error = %e, member = %user.username, "rebuild: the pod head could not be dropped");
            server_error()
        }
        Err(e) => {
            tracing::error!(error = %e, "rebuild: the task did not finish");
            server_error()
        }
    }
}
