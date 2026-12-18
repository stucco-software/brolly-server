//! The admin console: who runs this instance, and how they got that way.
//!
//! Plan §4.1 describes this audience as "low traffic, high consequence", and
//! §4.4 schedules it against phases 5–7. See
//! `docs/specs/2026-09-09-admin-console.md` for the surface and its slices.
//!
//! Two things live here that are easy to conflate. **Authorization** is
//! [`require_admin`], which decides whether a request may see any of this.
//! **Bootstrap** is [`bootstrap`], which answers the question an operator asks
//! before there is anybody to authorize: a brand new instance has no admin, no
//! invite, and no way to register, so something has to break the cycle.

use askama::Template;
use axum::Form;
use axum::extract::rejection::{FormRejection, PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use brolly_domain::media::{format_size, parse_size};
use brolly_identity::db::{self, DbError, User};
use serde::Deserialize;

use crate::auth::session_user;
use crate::solid_oidc;
use crate::{AppState, Chrome, render};

/// The role an invite or a user carries to reach this console.
pub const ADMIN: &str = "admin";
/// The role everyone else has. Registration's default.
pub const MEMBER: &str = "member";

// --- bootstrap ---------------------------------------------------------------

/// Give a brand new instance a way in.
///
/// Registration is invite-only and invites come from an admin, so an instance
/// with no users has no path to its first one. The predecessor solved this with
/// `MYCORRIZA_ADMIN_PASSWORD` in the environment, which leaves a live
/// credential sitting in the deployment config forever.
///
/// This mints a single-use admin invite and logs it instead. It is better on
/// three counts: nothing durable is stored outside the database, the code is
/// useless the moment it is redeemed, and reading it needs log access rather
/// than a shell — which is what a platform deploy actually gives you.
///
/// The alternative considered and rejected was opening registration while the
/// instance is empty. That leaves a window in which whoever finds the URL first
/// owns the instance, and the window is exactly as long as the operator's
/// attention span.
///
/// Called on every start; does nothing once anyone has registered.
pub async fn bootstrap(pool: &sqlx::PgPool) -> Result<(), DbError> {
    if db::count_users(pool).await? > 0 {
        return Ok(());
    }

    let code = db::create_invite(pool, None, 1, None, Some(ADMIN)).await?;

    // `warn` rather than `info`: on a default filter this is the one line an
    // operator must not scroll past, and an instance with no admin is a real
    // if temporary problem.
    tracing::warn!(
        invite = %code,
        "no accounts yet — register with this invite to claim the instance; \
         it grants admin, is good for one use, and is shown on every start \
         until somebody registers"
    );
    Ok(())
}

// --- authorization -----------------------------------------------------------

/// Resolve an admin, or explain why not.
///
/// Anonymous visitors are redirected to log in and back, so a bookmarked admin
/// URL still leads somewhere. A signed-in member who is not an admin gets
/// **404, not 403**: 403 confirms both that the surface exists and that they
/// found a real URL, which on an instance whose admin set is one person is a
/// disclosure with nothing on the other side of the trade.
pub(crate) async fn require_admin(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
) -> Result<User, Response> {
    match session_user(state, headers).await {
        Some(user) if user.is_admin() => Ok(user),
        Some(_) => Err(not_found()),
        None => {
            let query: String = form_urlencoded::Serializer::new(String::new())
                .append_pair("next", path)
                .finish();
            Err(Redirect::to(&format!("/login?{query}")).into_response())
        }
    }
}

/// What a member sees at any of these paths, and what an admin sees at a
/// mistyped one. Deliberately identical to the router's own miss.
pub(crate) fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found").into_response()
}

pub(crate) fn server_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Try again.",
    )
        .into_response()
}

/// One tab in the console.
pub struct Tab {
    pub href: &'static str,
    pub label: String,
    pub current: bool,
}

fn tabs(current: &str) -> Vec<Tab> {
    [
        ("/admin", "Overview"),
        ("/admin/users", "Members"),
        ("/admin/invites", "Invites"),
        ("/admin/agents", "Agents"),
        ("/admin/integrations", "Integrations"),
        ("/admin/checks/write-path", "Write path"),
    ]
    .into_iter()
    .map(|(href, label)| Tab {
        href,
        label: label.to_string(),
        current: href == current,
    })
    .collect()
}

/// The console's tabs, with instance moderation's two (spec 2026-12-18, M8)
/// when it is on: "Reports (n)" with the open count, and "Moderation log".
pub(crate) async fn console_tabs(state: &AppState, current: &str) -> Vec<Tab> {
    let mut tabs = tabs(current);
    if state.instance_moderation {
        let open = crate::moderation_db::count_open(&state.pool)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "counting open reports failed");
                0
            });
        tabs.push(Tab {
            href: "/admin/reports",
            label: format!("Reports ({open})"),
            current: current == "/admin/reports",
        });
        tabs.push(Tab {
            href: "/admin/moderation",
            label: "Moderation log".to_string(),
            current: current == "/admin/moderation",
        });
    }
    tabs
}

// --- overview ----------------------------------------------------------------

#[derive(Template)]
#[template(path = "admin/overview.html")]
struct OverviewPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    base_domain: &'a str,
    members: i64,
    admins: i64,
    /// Whether this instance delivers to remote inboxes (ADR 0016).
    ///
    /// The single most consequential fact about a deployment, and until now it
    /// was only discoverable by reading the source.
    federation: bool,
    /// Whether `did:plc` operations reach the real directory.
    plc_submit: bool,
    /// Open reports (spec 2026-12-18, M8); `None` with moderation off.
    open_reports: Option<i64>,
}

/// `GET /admin`
pub async fn overview(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state, &headers, "/admin").await {
        return response;
    }

    let (Ok(members), Ok(admins)) = (
        db::count_users(&state.pool).await,
        db::count_admins(&state.pool).await,
    ) else {
        tracing::error!("admin overview could not count accounts");
        return server_error();
    };
    let open_reports = if state.instance_moderation {
        match crate::moderation_db::count_open(&state.pool).await {
            Ok(n) => Some(n),
            Err(e) => {
                tracing::error!(error = %e, "admin overview could not count open reports");
                return server_error();
            }
        }
    } else {
        None
    };

    render(&OverviewPage {
        chrome: state.chrome(),
        tabs: console_tabs(&state, "/admin").await,
        base_domain: &state.base_domain,
        members,
        admins,
        federation: brolly_activitypub::FEDERATION_ENABLED,
        plc_submit: state.plc_client.is_some(),
        open_reports,
    })
}

// --- members -----------------------------------------------------------------

/// One row, ready to render.
///
/// A view rather than the `UserRow` itself: `created_at` is an
/// `OffsetDateTime`, whose `Display` is a full RFC 3339 timestamp. A table of
/// those is unreadable, and date formatting is not the template's job.
struct MemberView {
    username: String,
    role: String,
    status: String,
    did: Option<String>,
    created: String,
    /// The effective quota, formatted.
    quota: String,
    /// `set by @keeper, 2026-10-26` or `set 2026-10-26`; `None` when the
    /// member is on the instance default.
    quota_note: Option<String>,
    /// What the pod holds, formatted — or `unknown` when the directory
    /// cannot be read. Not `0`: a console about to set a limit must not
    /// show a full pod as empty.
    usage: String,
    /// What the field shows: the formatted override, or the value an admin
    /// just submitted and had refused.
    quota_entered: String,
    quota_error: Option<String>,
    /// Limited by the instance's moderators (spec 2026-12-18, M6). Always
    /// false with moderation off.
    limited: bool,
}

#[derive(Template)]
#[template(path = "admin/users.html")]
struct UsersPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    members: Vec<MemberView>,
    /// Instance moderation's per-member links (spec 2026-12-18, M8).
    moderation: bool,
}

/// A size an admin submitted for one member and had refused: the row it
/// belongs to, what they typed, and why it was refused.
struct Refused<'r> {
    username: &'r str,
    entered: &'r str,
    error: &'r str,
}

/// The members page, with at most one row's field carrying a refused value
/// and its error. `None` for a plain load.
async fn users_page<'a>(
    state: &'a AppState,
    refused: Option<Refused<'_>>,
) -> Result<UsersPage<'a>, ()> {
    let rows = db::list_users(&state.pool).await.map_err(|e| {
        tracing::error!(error = %e, "admin member list failed");
    })?;
    // Every member's usage, measured off the async workers in one go.
    let usages = crate::pod::pods_bytes(state, rows.iter().map(|row| row.id).collect()).await;
    let limited = if state.instance_moderation {
        crate::moderation::limited(state).await
    } else {
        Default::default()
    };
    let members = rows
        .into_iter()
        .zip(usages)
        .map(|(row, usage)| {
            let quota = format_size(row.quota(state.pod_quota_bytes));
            let override_bytes = row.quota_bytes.map(|b| u64::try_from(b).unwrap_or(0));
            let quota_note = override_bytes.map(|_| match (row.quota_set_at, &row.quota_set_by) {
                (Some(at), Some(by)) => format!("set by @{by}, {}", at.date()),
                (Some(at), None) => format!("set {}", at.date()),
                // The CHECK says this cannot happen; say so rather than lie.
                (None, _) => "set".to_string(),
            });
            let (quota_entered, quota_error) = match &refused {
                Some(refused) if refused.username == row.username => {
                    (refused.entered.to_string(), Some(refused.error.to_string()))
                }
                _ => (override_bytes.map(format_size).unwrap_or_default(), None),
            };
            MemberView {
                usage: usage
                    .map(format_size)
                    .unwrap_or_else(|_| "unknown".to_string()),
                username: row.username,
                role: row.role,
                status: row.status,
                did: row.did_plc,
                // Date only. The time an account was created to the second has
                // never answered a question an operator was actually asking.
                created: row.created_at.date().to_string(),
                quota,
                quota_note,
                quota_entered,
                quota_error,
                limited: limited.contains(&row.id),
            }
        })
        .collect();
    Ok(UsersPage {
        chrome: state.chrome(),
        tabs: console_tabs(state, "/admin/users").await,
        members,
        moderation: state.instance_moderation,
    })
}

/// `GET /admin/users`
pub async fn users(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state, &headers, "/admin/users").await {
        return response;
    }
    match users_page(&state, None).await {
        Ok(page) => render(&page),
        Err(()) => server_error(),
    }
}

#[derive(Deserialize)]
pub struct QuotaForm {
    quota: String,
}

/// `POST /admin/users/{username}/quota` — the console's first write.
///
/// Empty clears the override; otherwise the one size grammar. A refused size
/// re-renders the list as a 400 with the message against that row and the
/// value kept, and sets nothing. Lowering a quota below what a member holds
/// refuses their next add until they are under it; it deletes nothing.
///
/// The path and the form arrive as results and are opened only after the
/// guard: axum runs extractors before the handler, so a rejection there
/// would answer a member or an anonymous caller with a 400 or 422 where
/// [`require_admin`] promises a 404 or the login redirect — and tell them
/// the route exists.
pub async fn set_quota(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    form: Result<Form<QuotaForm>, FormRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/users").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    // Only an admin learns the request was malformed.
    let (Ok(Path(username)), Ok(Form(form))) = (username, form) else {
        return (StatusCode::BAD_REQUEST, "malformed request").into_response();
    };
    let member = match db::find_by_username(&state.pool, &username).await {
        Ok(Some(member)) => member,
        Ok(None) => return not_found(),
        Err(e) => {
            tracing::error!(error = %e, "member lookup failed");
            return server_error();
        }
    };

    let entered = form.quota.trim();
    // The field is prefilled with the formatted override, so Save on an
    // untouched field posts it back. Writing it would re-stamp who set the
    // quota and when — a CLI-set value would become this admin's, today —
    // for a change nobody made. A blank field on a member with no override
    // is the same save: nothing to clear, and nothing to log as if there were.
    let unchanged = match member.quota_bytes {
        Some(b) => entered == format_size(u64::try_from(b).unwrap_or(0)),
        None => entered.is_empty(),
    };
    if unchanged {
        return Redirect::to("/admin/users").into_response();
    }
    let quota_bytes = if entered.is_empty() {
        None
    } else {
        match parse_size(entered) {
            Ok(bytes) => Some(i64::try_from(bytes).unwrap_or(i64::MAX)),
            Err(e) => {
                let error = e.to_string();
                let refused = Refused {
                    username: &username,
                    entered,
                    error: &error,
                };
                return match users_page(&state, Some(refused)).await {
                    Ok(page) => (StatusCode::BAD_REQUEST, render(&page)).into_response(),
                    Err(()) => server_error(),
                };
            }
        }
    };

    if let Err(e) = db::set_quota(&state.pool, member.id, quota_bytes, Some(admin.id)).await {
        tracing::error!(error = %e, member = %member.id, "setting a quota failed");
        return server_error();
    }
    tracing::info!(
        admin = %admin.username,
        member = %member.username,
        from = ?member.quota_bytes,
        to = ?quota_bytes,
        "quota set"
    );
    Redirect::to("/admin/users").into_response()
}

// --- agents (ADR 0021) -------------------------------------------------------
//
// The provisioning surface for non-interactive agents (ADR 0020's model):
// create the account, link the WebID, mint the id/secret pair — all while
// the server runs, because the server is the one process that already holds
// the stores' locks. The CLI keeps the same steps for scripting; this is the
// page for the operator with a browser.
//
// The security posture is the quota form's: every POST is admin-gated by
// [`require_admin`], same-origin-guarded (`SAME_ORIGIN_FORMS`), and a refusal
// re-renders as a 400 with the submitted values kept. The two secrets this
// page can show — a generated account password, a minted credential secret —
// are rendered exactly once, on the POST's own response, with `no-store`; a
// refresh re-submits and gets an error or a fresh pair, never the old one
// again.

/// What an admin submitted to one of the agent forms and why it was refused,
/// so the re-render keeps the values against the right form.
struct RefusedAgent {
    handle: String,
    webid: String,
    error: String,
}

impl RefusedAgent {
    fn new(handle: &str, webid: &str, error: impl Into<String>) -> Self {
        Self {
            handle: handle.to_string(),
            webid: webid.to_string(),
            error: error.into(),
        }
    }
}

/// One row of the links table, ready to render.
struct AgentView {
    webid: String,
    username: String,
    linked: String,
    credentials: i64,
    last_used: String,
}

#[derive(Template)]
#[template(path = "admin/agents.html")]
struct AgentsPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    links: Vec<AgentView>,
    /// A just-created account's password, shown once.
    password: Option<String>,
    /// A just-minted pair, shown once.
    pair: Option<(String, String)>,
    /// What the operator submitted and which form refused it, with why.
    handle_entered: String,
    webid_entered: String,
    error: Option<String>,
}

/// The page, assembled. `Outcome` carries what a POST just produced; a plain
/// load passes `None`s.
async fn agents_page(
    state: &AppState,
    password: Option<String>,
    pair: Option<(String, String)>,
    refused: Option<RefusedAgent>,
) -> Result<AgentsPage<'_>, ()> {
    let links = brolly_solid::oidc::store::agent_links(&state.pool)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "agent link list failed");
        })?;
    let links = links
        .into_iter()
        .map(|link| AgentView {
            webid: link.webid,
            username: link.username,
            linked: link.linked_at.date().to_string(),
            credentials: link.credentials,
            last_used: link
                .last_used_at
                .map_or_else(|| "never".to_string(), |at| at.date().to_string()),
        })
        .collect();
    let (handle_entered, webid_entered, error) = match refused {
        Some(refused) => (refused.handle, refused.webid, Some(refused.error)),
        None => (String::new(), String::new(), None),
    };
    Ok(AgentsPage {
        chrome: state.chrome(),
        tabs: console_tabs(state, "/admin/agents").await,
        links,
        password,
        pair,
        handle_entered,
        webid_entered,
        error,
    })
}

/// A rendered page that must never be cached anywhere — the two secrets this
/// page can show exist in exactly one response.
fn uncached(page: AgentsPage<'_>, status: StatusCode) -> Response {
    (
        status,
        [
            (axum::http::header::CACHE_CONTROL, "no-store"),
            (axum::http::header::PRAGMA, "no-cache"),
        ],
        render(&page),
    )
        .into_response()
}

/// `GET /admin/agents`
pub async fn agents(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state, &headers, "/admin/agents").await {
        return response;
    }
    match agents_page(&state, None, None, None).await {
        Ok(page) => render(&page),
        Err(()) => server_error(),
    }
}

#[derive(Deserialize)]
pub struct AccountForm {
    handle: String,
    email: String,
}

/// `POST /admin/agents/account` — create the service account, with a
/// generated password shown once. The same substance every signup gets
/// (`provision::account`), through the operator's door: no invite, and the
/// front end's reserved list does not apply — the instance's own
/// (`admin`, `www`, ...) still does, because a reserved handle would shadow
/// a host.
pub async fn agent_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<AccountForm>, FormRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/agents").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let Ok(Form(form)) = form else {
        return (StatusCode::BAD_REQUEST, "malformed request").into_response();
    };
    let handle = form.handle.trim();
    let email = form.email.trim();
    let email = (!email.is_empty()).then_some(email);

    match create_agent_account(&state, handle, email).await {
        Ok((_user, password)) => {
            tracing::info!(admin = %admin.username, handle, "service account created from the console");
            match agents_page(&state, Some(password), None, None).await {
                Ok(page) => uncached(page, StatusCode::OK),
                Err(()) => server_error(),
            }
        }
        Err(AgentAccountError::Handle(reason)) => refused(&state, handle, "", reason).await,
        Err(AgentAccountError::Account(e)) => refused(&state, handle, "", &e.to_string()).await,
    }
}

/// Why an agent's service account was not created.
#[derive(Debug)]
pub enum AgentAccountError {
    /// The handle failed `validate_username`; the reason is the member-facing
    /// sentence.
    Handle(&'static str),
    /// Provisioning refused it: the handle or email is taken, or the
    /// database or the pod failed.
    Account(crate::provision::AccountError),
}

/// An agent's service account (ADR 0021), as the console's
/// `POST /admin/agents/account` and the service API's `POST
/// /internal/v1/agents` (ADR 0023) both create it: the instance's username
/// rules (not the front end's reserved list), `provision::account` with a
/// generated password and the member role, and the identity event on the
/// live channel. The password is returned for the caller to show once, or
/// to drop.
pub async fn create_agent_account(
    state: &AppState,
    handle: &str,
    email: Option<&str>,
) -> Result<(db::User, String), AgentAccountError> {
    crate::auth::validate_username(handle).map_err(AgentAccountError::Handle)?;
    let password = db::generate_secret();
    let (user, event) = crate::provision::account(
        &state.pool,
        &state.stores,
        handle,
        email,
        &password,
        MEMBER,
        &state.base_domain,
        state.plc_client.as_ref(),
        state.media_sync,
    )
    .await
    .map_err(AgentAccountError::Account)?;
    if let Some(event) = event {
        let _ = state
            .commits
            .send(brolly_atproto::firehose::Event::Identity(event));
    }
    Ok((user, password))
}

#[derive(Deserialize)]
pub struct LinkForm {
    handle: String,
    webid: String,
}

/// `POST /admin/agents/link` — link a WebID to an account, after the WebID's
/// own document names this issuer. The dereference is the server's
/// production fetch (`state.webid_documents`, the same transport and cache
/// the remote verification path reads), so the console and the CLI cannot
/// disagree about what the WebID says.
pub async fn agent_link(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<LinkForm>, FormRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/agents").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let Ok(Form(form)) = form else {
        return (StatusCode::BAD_REQUEST, "malformed request").into_response();
    };
    let handle = form.handle.trim();
    let webid = form.webid.trim();

    let user = match db::find_by_username(&state.pool, handle).await {
        Ok(Some(user)) => user,
        Ok(None) => return refused(&state, handle, webid, "no such member").await,
        Err(e) => {
            tracing::error!(error = %e, "member lookup failed");
            return server_error();
        }
    };
    match solid_oidc::link_webid(
        state.webid_documents.as_ref(),
        &state.pool,
        &state.base_domain,
        &user,
        webid,
    )
    .await
    {
        Ok(_) => {
            tracing::info!(
                admin = %admin.username,
                member = %user.username,
                webid,
                "webid linked from the console"
            );
            Redirect::to("/admin/agents").into_response()
        }
        Err(e) => refused(&state, handle, webid, &e.to_string()).await,
    }
}

/// The quota form's refusal shape, for the agent forms: a 400 re-render with
/// the submitted values kept against the form they came from.
async fn refused(state: &AppState, handle: &str, webid: &str, error: &str) -> Response {
    match agents_page(
        state,
        None,
        None,
        Some(RefusedAgent::new(handle, webid, error)),
    )
    .await
    {
        Ok(page) => uncached(page, StatusCode::BAD_REQUEST),
        Err(()) => server_error(),
    }
}

#[derive(Deserialize)]
pub struct WebidForm {
    webid: String,
}

/// `POST /admin/agents/unlink` — the kill switch: the link goes, and every
/// credential minted for the WebID goes with it.
pub async fn agent_unlink(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<WebidForm>, FormRejection>,
) -> Response {
    if let Err(response) = require_admin(&state, &headers, "/admin/agents").await {
        return response;
    }
    let Ok(Form(form)) = form else {
        return (StatusCode::BAD_REQUEST, "malformed request").into_response();
    };
    let webid = form.webid.trim();

    // The link's own owner performs the unlink, so the store's scoping holds;
    // the admin is the hand, the owner is the row.
    let owner = brolly_solid::oidc::store::webid_link_owner(&state.pool, webid).await;
    let removed = match owner {
        Ok(Some(owner)) => brolly_solid::oidc::store::unlink_webid(&state.pool, owner, webid).await,
        Ok(None) => Ok(false),
        Err(e) => Err(e),
    };
    match removed {
        Ok(true) => Redirect::to("/admin/agents").into_response(),
        Ok(false) => {
            match agents_page(
                &state,
                None,
                None,
                Some(RefusedAgent::new("", webid, "that WebID is not linked")),
            )
            .await
            {
                Ok(page) => uncached(page, StatusCode::BAD_REQUEST),
                Err(()) => server_error(),
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "unlink failed");
            server_error()
        }
    }
}

/// `POST /admin/agents/credentials` — mint a pair for a linked WebID and
/// show it once: the id and the secret, on this response, `no-store`.
pub async fn agent_credentials(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<WebidForm>, FormRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/agents").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let Ok(Form(form)) = form else {
        return (StatusCode::BAD_REQUEST, "malformed request").into_response();
    };
    let webid = form.webid.trim();

    match brolly_solid::oidc::store::issue_client_credentials(&state.pool, webid).await {
        Ok((id, secret)) => {
            // The id is public; the secret never rides a log line.
            tracing::info!(admin = %admin.username, webid, credential = %id, "credentials minted from the console");
            match agents_page(&state, None, Some((id, secret)), None).await {
                Ok(page) => uncached(page, StatusCode::OK),
                Err(()) => server_error(),
            }
        }
        Err(e) => refused(&state, "", webid, &format!("{e} — is the WebID linked?")).await,
    }
}

// --- invites -----------------------------------------------------------------
//
// Codes are stored hashed, so the list can never show one. A minted code is
// visible exactly once, on the POST's own `no-store` response; an admin who
// navigates away has lost it and mints another. Rows are identified by hash,
// which is URL-safe and irreversible. The CLI's rule carries over unchanged:
// an admin invite is single-use, and the console refuses rather than coerces.

/// One row of the invites table, ready to render.
struct InviteView {
    code_hash: String,
    /// `@username`, or "the instance" for the CLI and the bootstrap.
    inviter: String,
    created: String,
    expires: String,
    uses: i32,
    max_uses: i32,
    admin: bool,
    /// `revoked`, `spent`, `expired` or `open`.
    state: &'static str,
}

#[derive(Template)]
#[template(path = "admin/invites.html")]
struct InvitesPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    invites: Vec<InviteView>,
    /// A just-minted code, shown once.
    minted: Option<String>,
    /// Where an invitee registers: the apex's `/register`.
    register_url: String,
    uses_entered: String,
    expires_entered: String,
    admin_entered: bool,
    error: Option<String>,
}

async fn invites_page<'a>(
    state: &'a AppState,
    minted: Option<String>,
    refused: Option<(&InviteForm, String)>,
) -> Result<InvitesPage<'a>, ()> {
    let rows = db::list_invites(&state.pool).await.map_err(|e| {
        tracing::error!(error = %e, "invite list failed");
    })?;
    let now = time::OffsetDateTime::now_utc();
    let invites = rows
        .into_iter()
        .map(|row| InviteView {
            state: if row.revoked_at.is_some() {
                "revoked"
            } else if row.uses >= row.max_uses {
                "spent"
            } else if row.expires_at.is_some_and(|at| at <= now) {
                "expired"
            } else {
                "open"
            },
            inviter: row
                .inviter
                .map_or_else(|| "the instance".to_string(), |name| format!("@{name}")),
            created: row.created_at.date().to_string(),
            expires: row
                .expires_at
                .map_or_else(|| "never".to_string(), |at| at.date().to_string()),
            uses: row.uses,
            max_uses: row.max_uses,
            admin: row.grants_role.as_deref() == Some(ADMIN),
            code_hash: row.code_hash,
        })
        .collect();
    let (uses_entered, expires_entered, admin_entered, error) = match refused {
        Some((form, error)) => (
            form.uses.clone(),
            form.expires_days.clone(),
            form.admin.is_some(),
            Some(error),
        ),
        None => ("1".to_string(), String::new(), false, None),
    };
    Ok(InvitesPage {
        chrome: state.chrome(),
        tabs: console_tabs(state, "/admin/invites").await,
        invites,
        minted,
        register_url: format!("https://{}/register", state.base_domain),
        uses_entered,
        expires_entered,
        admin_entered,
        error,
    })
}

fn uncached_invites(page: InvitesPage<'_>, status: StatusCode) -> Response {
    (
        status,
        [
            (axum::http::header::CACHE_CONTROL, "no-store"),
            (axum::http::header::PRAGMA, "no-cache"),
        ],
        render(&page),
    )
        .into_response()
}

/// `GET /admin/invites`
pub async fn invites(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state, &headers, "/admin/invites").await {
        return response;
    }
    match invites_page(&state, None, None).await {
        Ok(page) => render(&page),
        Err(()) => server_error(),
    }
}

#[derive(Deserialize)]
pub struct InviteForm {
    #[serde(default)]
    uses: String,
    #[serde(default)]
    expires_days: String,
    /// A checkbox: present when ticked, absent otherwise.
    admin: Option<String>,
}

/// What the form asks for, or why not: uses, expiry and the role granted.
fn parse_invite(form: &InviteForm) -> Result<(i32, Option<time::Duration>, bool), String> {
    let uses = match form.uses.trim() {
        "" => 1,
        uses => match uses.parse::<i32>() {
            Ok(n) if n > 0 => n,
            _ => return Err("Uses must be a whole number, 1 or more.".into()),
        },
    };
    let expires = match form.expires_days.trim() {
        "" => None,
        days => match days.parse::<i64>() {
            Ok(n) if n > 0 => Some(time::Duration::days(n)),
            _ => return Err("Expiry must be a whole number of days, or blank for never.".into()),
        },
    };
    let admin = form.admin.is_some();
    if admin && uses != 1 {
        return Err("Admin invites are single-use. Set uses to 1.".into());
    }
    Ok((uses, expires, admin))
}

/// `POST /admin/invites` — mint an invite and show its code, once.
pub async fn mint_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    form: Result<Form<InviteForm>, FormRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/invites").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let Ok(Form(form)) = form else {
        return (StatusCode::BAD_REQUEST, "malformed request").into_response();
    };
    let (uses, expires, grants_admin) = match parse_invite(&form) {
        Ok(parsed) => parsed,
        Err(error) => {
            return match invites_page(&state, None, Some((&form, error))).await {
                Ok(page) => uncached_invites(page, StatusCode::BAD_REQUEST),
                Err(()) => server_error(),
            };
        }
    };
    let grants = grants_admin.then_some(ADMIN);
    match db::create_invite(&state.pool, Some(admin.id), uses, expires, grants).await {
        Ok(code) => {
            // The code never rides a log line.
            tracing::info!(admin = %admin.username, uses, grants_admin, "invite minted from the console");
            match invites_page(&state, Some(code), None).await {
                Ok(page) => uncached_invites(page, StatusCode::OK),
                Err(()) => server_error(),
            }
        }
        Err(e) => {
            tracing::error!(error = %e, "invite mint failed");
            server_error()
        }
    }
}

/// `POST /admin/invites/{code_hash}/revoke`. Revoking an unknown or
/// already-revoked invite changes nothing and lands on the list all the same.
pub async fn revoke_invite(
    State(state): State<AppState>,
    headers: HeaderMap,
    code_hash: Result<Path<String>, PathRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/invites").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let Ok(Path(code_hash)) = code_hash else {
        return not_found();
    };
    match db::revoke_invite_by_hash(&state.pool, &code_hash).await {
        Ok(n) => {
            if n > 0 {
                tracing::info!(admin = %admin.username, invite = %code_hash, "invite revoked from the console");
            }
            Redirect::to("/admin/invites").into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "invite revoke failed");
            server_error()
        }
    }
}

// --- disable, enable, delete -------------------------------------------------
//
// Disable and delete each go through a confirmation page that says exactly
// what will happen; delete also asks for the username typed out, because it
// cannot be undone. Enable is a direct POST: it only gives back what disable
// took, minus the credentials. An admin can never act on themselves or on
// the last active admin — the console must not lock out the person using it
// or leave the instance with nobody able to run it.

#[derive(Template)]
#[template(path = "admin/confirm.html")]
struct ConfirmPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    heading: String,
    /// What will happen, one consequence per entry.
    consequences: Vec<&'static str>,
    action: String,
    button: &'static str,
    /// The username to type out, for an action that cannot be undone.
    typed: Option<String>,
    error: Option<String>,
    /// Instance moderation (spec 2026-12-18, D7): a reason field, and the
    /// report the action answers. Both off with moderation off, so the page
    /// is today's.
    reason_field: bool,
    report: Option<uuid::Uuid>,
}

async fn confirm_page<'a>(
    state: &'a AppState,
    action: Action,
    username: &str,
    error: Option<String>,
    report: Option<uuid::Uuid>,
) -> ConfirmPage<'a> {
    let (heading, consequences, button, typed) = match action {
        Action::Disable => (
            format!("Disable @{username}?"),
            vec![
                "They are signed out everywhere and can't sign in.",
                "Every app they authorised loses access — Solid, Bluesky and Mastodon apps, and agent credentials.",
                "Their pod, profile, posts and repository stop being served. Relays are told the account is taken down.",
                "Nothing is deleted. Enabling them again restores everything except app access; they sign their apps in again.",
            ],
            "Disable",
            None,
        ),
        Action::Limit => (
            format!("Limit @{username}?"),
            vec![
                "Their posts leave the public and tag timelines, the directory and search for anyone who doesn't follow them.",
                "Their mentions, favourites and boosts don't notify anyone who doesn't follow them.",
                "Followers see them as before. Nothing is deleted, and they can still post.",
                "They are told, with the reason. Unlimit them from the members page.",
            ],
            "Limit",
            None,
        ),
        Action::Delete => (
            format!("Delete @{username}?"),
            vec![
                "Their pod and everything in it are deleted from this server.",
                "Their account, sessions and every app authorisation are deleted.",
                "Relays are told the account is gone.",
                "This can't be undone. Export first if anything should be kept.",
            ],
            "Delete permanently",
            Some(username.to_string()),
        ),
    };
    ConfirmPage {
        chrome: state.chrome(),
        tabs: console_tabs(state, "/admin/users").await,
        heading,
        consequences,
        action: format!("/admin/users/{username}/{}", action.verb()),
        button,
        typed,
        error,
        reason_field: state.instance_moderation,
        report: report.filter(|_| state.instance_moderation),
    }
}

/// The optional fields a moderation form carries (spec 2026-12-18, D7):
/// the typed confirmation for delete, a reason, and the report answered.
/// Every field is optional, so a POST with no body still works.
#[derive(Deserialize, Default)]
pub struct ModerationForm {
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    report: String,
}

impl ModerationForm {
    fn report(&self) -> Option<uuid::Uuid> {
        uuid::Uuid::parse_str(self.report.trim()).ok()
    }
}

/// `?report=` on a confirmation page.
#[derive(Deserialize, Default)]
pub struct ReportQuery {
    #[serde(default)]
    report: Option<String>,
}

impl ReportQuery {
    fn id(query: Result<Query<ReportQuery>, QueryRejection>) -> Option<uuid::Uuid> {
        query
            .ok()
            .and_then(|Query(q)| q.report)
            .and_then(|r| uuid::Uuid::parse_str(r.trim()).ok())
    }
}

#[derive(Clone, Copy)]
enum Action {
    Disable,
    Delete,
    /// Instance moderation's limit (spec 2026-12-18, M6).
    Limit,
}

impl Action {
    fn verb(self) -> &'static str {
        match self {
            Action::Disable => "disable",
            Action::Delete => "delete",
            Action::Limit => "limit",
        }
    }
}

/// The member a path names, or the response that ends the request: 404 for
/// nobody (an admin, so no disclosure), 500 for a failed lookup.
pub(crate) async fn member(state: &AppState, username: &str) -> Result<User, Response> {
    match db::find_by_username(&state.pool, username).await {
        Ok(Some(member)) => Ok(member),
        Ok(None) => Err(not_found()),
        Err(e) => {
            tracing::error!(error = %e, "member lookup failed");
            Err(server_error())
        }
    }
}

/// Why an admin may not take `target` away, if they may not.
pub(crate) async fn guard(
    state: &AppState,
    admin: &User,
    target: &User,
) -> Result<Option<String>, Response> {
    if admin.id == target.id {
        return Ok(Some("You can't do this to your own account.".into()));
    }
    if target.is_admin() && target.is_active() {
        match db::count_admins(&state.pool).await {
            Ok(n) if n <= 1 => {
                return Ok(Some("This is the only active admin.".into()));
            }
            Ok(_) => {}
            Err(e) => {
                tracing::error!(error = %e, "admin count failed");
                return Err(server_error());
            }
        }
    }
    Ok(None)
}

async fn refused_action(
    state: &AppState,
    action: Action,
    username: &str,
    error: String,
    report: Option<uuid::Uuid>,
) -> Response {
    (
        StatusCode::BAD_REQUEST,
        render(&confirm_page(state, action, username, Some(error), report).await),
    )
        .into_response()
}

/// The GET half of disable and delete: the confirmation.
async fn confirm(
    state: AppState,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    action: Action,
    report: Option<uuid::Uuid>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/users").await {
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
    let error = match guard(&state, &admin, &target).await {
        Ok(error) => error,
        Err(response) => return response,
    };
    render(&confirm_page(&state, action, &target.username, error, report).await)
}

/// `GET /admin/users/{username}/disable`
pub async fn disable_confirm(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    query: Result<Query<ReportQuery>, QueryRejection>,
) -> Response {
    let report = ReportQuery::id(query);
    confirm(state, headers, username, Action::Disable, report).await
}

/// `GET /admin/users/{username}/limit` — instance moderation (spec
/// 2026-12-18, M6, M8); 404 with it off.
pub async fn limit_confirm(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    query: Result<Query<ReportQuery>, QueryRejection>,
) -> Response {
    if !state.instance_moderation {
        return not_found();
    }
    let report = ReportQuery::id(query);
    confirm(state, headers, username, Action::Limit, report).await
}

/// `POST /admin/users/{username}/limit`
pub async fn limit(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    form: Result<Form<ModerationForm>, FormRejection>,
) -> Response {
    if !state.instance_moderation {
        return not_found();
    }
    let admin = match require_admin(&state, &headers, "/admin/users").await {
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
    let report = form.report();
    match guard(&state, &admin, &target).await {
        Ok(None) => {}
        Ok(Some(error)) => {
            return refused_action(&state, Action::Limit, &target.username, error, report).await;
        }
        Err(response) => return response,
    }
    // A report id that names nothing is dropped, not an error.
    let report = match report {
        Some(id) => match crate::moderation_db::report(&state.pool, id).await {
            Ok(found) => found.map(|_| id),
            Err(_) => return server_error(),
        },
        None => None,
    };
    match crate::moderation::limit_account(&state, &admin, &target, &form.reason, report).await {
        Ok(_) => Redirect::to("/admin/users").into_response(),
        Err(crate::moderation::ActionError::Refused(error)) => {
            refused_action(&state, Action::Limit, &target.username, error, report).await
        }
        Err(crate::moderation::ActionError::NotFound) => not_found(),
        Err(crate::moderation::ActionError::Failed(_)) => server_error(),
    }
}

/// `POST /admin/users/{username}/unlimit`
pub async fn unlimit(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    form: Result<Form<ModerationForm>, FormRejection>,
) -> Response {
    if !state.instance_moderation {
        return not_found();
    }
    let admin = match require_admin(&state, &headers, "/admin/users").await {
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
    match crate::moderation::unlimit_account(&state, &admin, &target, &form.reason).await {
        Ok(_) => Redirect::to("/admin/users").into_response(),
        Err(crate::moderation::ActionError::Refused(error)) => {
            refused_action(&state, Action::Limit, &target.username, error, None).await
        }
        Err(crate::moderation::ActionError::NotFound) => not_found(),
        Err(crate::moderation::ActionError::Failed(_)) => server_error(),
    }
}

/// `GET /admin/users/{username}/delete`
pub async fn delete_confirm(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
) -> Response {
    confirm(state, headers, username, Action::Delete, None).await
}

/// The reason a moderation form gives, checked (spec M8), or the sentence
/// to refuse with. Empty with moderation off: the form isn't read.
fn form_reason(state: &AppState, form: &ModerationForm) -> Result<String, String> {
    if !state.instance_moderation {
        return Ok(String::new());
    }
    crate::moderation::reason(&form.reason).map_err(|e| match e {
        crate::moderation::ActionError::Refused(why) => why,
        _ => "That reason can't be used.".to_string(),
    })
}

/// `POST /admin/users/{username}/disable`
pub async fn disable(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    form: Result<Form<ModerationForm>, FormRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/users").await {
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
    match guard(&state, &admin, &target).await {
        Ok(None) => {}
        Ok(Some(error)) => {
            return refused_action(
                &state,
                Action::Disable,
                &target.username,
                error,
                form.report(),
            )
            .await;
        }
        Err(response) => return response,
    }
    let why = match form_reason(&state, &form) {
        Ok(why) => why,
        Err(error) => {
            return refused_action(
                &state,
                Action::Disable,
                &target.username,
                error,
                form.report(),
            )
            .await;
        }
    };
    match crate::provision::disable_account(&state.pool, &state.commits, &target).await {
        Ok(()) => {
            tracing::info!(admin = %admin.username, member = %target.username, "member disabled from the console");
            if state.instance_moderation {
                crate::moderation::log_suspension(&state, &admin, &target, &why, form.report())
                    .await;
            }
            Redirect::to("/admin/users").into_response()
        }
        Err(_) => server_error(),
    }
}

/// `POST /admin/users/{username}/enable`
pub async fn enable(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    form: Result<Form<ModerationForm>, FormRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/users").await {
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
    if target.is_active() {
        return Redirect::to("/admin/users").into_response();
    }
    let form = form.map(|Form(f)| f).unwrap_or_default();
    // The reason is short or dropped: enable has no page to refuse on.
    let why = if state.instance_moderation {
        crate::moderation::reason(&form.reason).unwrap_or_default()
    } else {
        String::new()
    };
    match crate::provision::enable_account(&state.pool, &state.commits, &target).await {
        Ok(()) => {
            tracing::info!(admin = %admin.username, member = %target.username, "member enabled from the console");
            if state.instance_moderation {
                crate::moderation::log_unsuspension(&state, &admin, &target, &why).await;
            }
            Redirect::to("/admin/users").into_response()
        }
        Err(_) => server_error(),
    }
}

/// `POST /admin/users/{username}/delete`
pub async fn delete(
    State(state): State<AppState>,
    headers: HeaderMap,
    username: Result<Path<String>, PathRejection>,
    form: Result<Form<ModerationForm>, FormRejection>,
) -> Response {
    let admin = match require_admin(&state, &headers, "/admin/users").await {
        Ok(admin) => admin,
        Err(response) => return response,
    };
    let (Ok(Path(username)), Ok(Form(form))) = (username, form) else {
        return (StatusCode::BAD_REQUEST, "malformed request").into_response();
    };
    let target = match member(&state, &username).await {
        Ok(target) => target,
        Err(response) => return response,
    };
    match guard(&state, &admin, &target).await {
        Ok(None) => {}
        Ok(Some(error)) => {
            return refused_action(&state, Action::Delete, &target.username, error, None).await;
        }
        Err(response) => return response,
    }
    if form.confirm.trim() != target.username {
        return refused_action(
            &state,
            Action::Delete,
            &target.username,
            format!("Type {} to confirm.", target.username),
            None,
        )
        .await;
    }
    let why = match form_reason(&state, &form) {
        Ok(why) => why,
        Err(error) => {
            return refused_action(&state, Action::Delete, &target.username, error, None).await;
        }
    };
    // The log row comes first, `pending` (spec M1): a crash mid-delete
    // leaves a trace of who started it.
    let logged = if state.instance_moderation {
        match crate::moderation::begin_account_deletion(&state, &admin, &target, &why).await {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::error!(error = %e, "logging an account deletion failed");
                return server_error();
            }
        }
    } else {
        None
    };
    let deleted =
        crate::provision::delete_account(&state.pool, &state.stores, &state.commits, &target).await;
    if let Some(id) = logged {
        crate::moderation::finish_account_deletion(&state, id, deleted.is_ok()).await;
    }
    match deleted {
        Ok(()) => {
            tracing::info!(admin = %admin.username, member = %target.username, "member deleted from the console");
            Redirect::to("/admin/users").into_response()
        }
        Err(_) => server_error(),
    }
}

// --- integrations ------------------------------------------------------------

/// Where the service API is documented. Upstream rather than
/// `BROLLY_SOURCE_URL`, which names a site, not a repository.
const SERVICE_API_DOCS: &str =
    "https://github.com/stucco-software/brolly-server/blob/main/docs/signup-api.md";

/// One front-end page brolly can hand to another app.
struct Handoff {
    variable: &'static str,
    what: &'static str,
    url: Option<String>,
}

#[derive(Template)]
#[template(path = "admin/integrations.html")]
struct IntegrationsPage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    /// Whether `BROLLY_SERVICE_TOKEN` is set. Never the token or its hash.
    service_api: bool,
    api_base: String,
    handoffs: Vec<Handoff>,
    public_registration: bool,
    signup_handed_off: bool,
    docs: &'static str,
}

/// `GET /admin/integrations` — how an app in front of the instance is wired,
/// read from the running configuration.
pub async fn integrations(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = require_admin(&state, &headers, "/admin/integrations").await {
        return response;
    }
    let front = &state.front_end;
    render(&IntegrationsPage {
        chrome: state.chrome(),
        tabs: console_tabs(&state, "/admin/integrations").await,
        service_api: front.service_token_hash.is_some(),
        api_base: format!("https://{}/internal/v1/", state.base_domain),
        handoffs: vec![
            Handoff {
                variable: "BROLLY_HOME_URL",
                what: "The instance's front page",
                url: front.home.clone(),
            },
            Handoff {
                variable: "BROLLY_SIGNUP_URL",
                what: "Signup (/register)",
                url: front.signup.clone(),
            },
            Handoff {
                variable: "BROLLY_ACCOUNT_HOME",
                what: "Profile and account deletion",
                url: front.account_home.clone(),
            },
        ],
        public_registration: state.public_registration,
        signup_handed_off: front.signup.is_some(),
        docs: SERVICE_API_DOCS,
    })
}
