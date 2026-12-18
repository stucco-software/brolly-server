//! The member dashboard: overview, profile, security, apps, export, delete.
//!
//! Plan §4.4 puts this in Phase 4. §4.1 describes this audience as needing to
//! "understand what is theirs and how to leave with it", which is why export
//! and delete are surfaces here and not a support request — a pod you cannot
//! leave with is not yours.
//!
//! Server-rendered, every form a real `<form method="post">` (§4.2). Nothing
//! here needs JavaScript.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::CookieJar;
use brolly_identity::db::{self, DbError, User};
use brolly_identity::{routing, webid};
use brolly_solid::oidc::store as oidc_store;
use brolly_solid::profile::{self, Profile};
use brolly_store::resources::PodRead;
use serde::Deserialize;

use crate::ratelimit::{Gate, too_many};
use crate::{AppState, Chrome, render};

/// One tab in the dashboard.
pub struct Tab {
    pub href: &'static str,
    pub label: &'static str,
    pub current: bool,
}

fn tabs(current: &str) -> Vec<Tab> {
    [
        ("/account", "Overview"),
        ("/account/profile", "Profile"),
        ("/account/security", "Security"),
        ("/account/apps", "Apps"),
        ("/account/export", "Export"),
        ("/account/developers", "Developers"),
        ("/account/delete", "Delete"),
    ]
    .into_iter()
    .map(|(href, label)| Tab {
        href,
        label,
        current: href == current,
    })
    .collect()
}

/// The session behind a dashboard request.
///
/// Both the user and the raw token: "log out everywhere else" needs to know
/// which session to keep.
struct Session {
    user: User,
    token: String,
}

/// Resolve the session, or send an anonymous visitor to log in and back.
async fn require_session(
    state: &AppState,
    headers: &HeaderMap,
    path: &str,
) -> Result<Session, Response> {
    let redirect = || {
        let query: String = form_urlencoded::Serializer::new(String::new())
            .append_pair("next", path)
            .finish();
        Redirect::to(&format!("/login?{query}")).into_response()
    };

    let Some(token) = crate::auth::session_token(headers) else {
        return Err(redirect());
    };
    match db::user_for_session(&state.pool, &token).await {
        Ok(Some(user)) if user.is_active() => Ok(Session { user, token }),
        Ok(_) => Err(redirect()),
        Err(e) => {
            tracing::error!(error = %e, "session lookup failed");
            Err(server_error())
        }
    }
}

fn server_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Try again.",
    )
        .into_response()
}

// --- overview ---------------------------------------------------------------

#[derive(Template)]
#[template(path = "account/overview.html")]
struct Overview<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    username: &'a str,
    webid: String,
    storage_root: String,
    did: Option<&'a str>,
    pod_bytes: u64,
    /// The effective quota: an admin's override or the instance default
    /// (`User::quota`). The meter's ceiling.
    quota_bytes: u64,
    /// 90% of it: where the meter turns.
    warn_at: u64,
    /// Both, formatted for the words beside the meter.
    used: String,
    quota: String,
    /// Whether to offer a way into the admin console.
    ///
    /// The console has no other entry point, and guessing `/admin` answers 404
    /// for a member — so without this an admin has no way to discover the
    /// surface they are responsible for.
    is_admin: bool,
    /// Instance moderation's notices to this member (spec 2026-12-18, M7);
    /// always empty with it off.
    notices: Vec<Notice>,
}

/// One moderation notice, as the dashboard shows it.
struct Notice {
    when: String,
    what: &'static str,
    reason: String,
    /// A removed post: where it was, and where in the pod it is held.
    was: Option<String>,
    held: Option<String>,
}

/// The member's moderation notices (spec M7): the same rows the Mastodon
/// `moderation_warning` notifications come from.
async fn notices(state: &AppState, user: &brolly_identity::db::User) -> Vec<Notice> {
    if !state.instance_moderation {
        return Vec::new();
    }
    let rows = match crate::moderation_db::warnings_for(&state.pool, user.id, 50).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!(error = %e, "reading moderation notices failed");
            return Vec::new();
        }
    };
    rows.into_iter()
        .map(|row| {
            let removal = row.action == "remove_post";
            Notice {
                when: row.created_at.date().to_string(),
                what: match row.action.as_str() {
                    "remove_post" => "A moderator removed a post of yours into your hold.",
                    "restore_post" => "A moderator restored a post of yours.",
                    "limit" => "A moderator limited your account: people who don't follow you won't find your posts on this instance's public places.",
                    "unlimit" => "A moderator lifted the limit on your account.",
                    "unsuspend" => "Your account was suspended, and a moderator has enabled it again.",
                    _ => "A moderator acted on your account.",
                },
                reason: row.reason,
                was: row.subject_iri.filter(|_| removal || row.action == "restore_post"),
                held: row.held_iri.filter(|_| removal),
            }
        })
        .collect()
}

/// `GET /account`
pub async fn overview(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = match require_session(&state, &headers, "/account").await {
        Ok(s) => s,
        Err(response) => return response,
    };

    let pod_bytes = crate::pod::pod_bytes(&state, session.user.id)
        .await
        .unwrap_or(0);
    let quota_bytes = session.user.quota(state.pod_quota_bytes);
    render(&Overview {
        chrome: state.chrome(),
        tabs: tabs("/account"),
        username: &session.user.username,
        webid: webid::webid(&session.user.username, &state.base_domain),
        storage_root: routing::storage_root(&session.user.username, &state.base_domain),
        did: session.user.did_plc.as_deref(),
        pod_bytes,
        quota_bytes,
        warn_at: quota_bytes / 10 * 9,
        used: brolly_domain::media::format_size(pod_bytes),
        quota: brolly_domain::media::format_size(quota_bytes),
        is_admin: session.user.is_admin(),
        notices: notices(&state, &session.user).await,
    })
}

// --- developers -------------------------------------------------------------

/// One value an app needs, with what it is for.
struct Detail {
    label: &'static str,
    value: String,
    hint: &'static str,
}

/// One protocol's worth of details.
struct DetailGroup {
    heading: &'static str,
    details: Vec<Detail>,
    /// The protocol's own documentation; this page writes none of its own.
    docs: (&'static str, &'static str),
}

#[derive(Template)]
#[template(path = "account/developers.html")]
struct Developers<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    groups: Vec<DetailGroup>,
}

/// `GET /account/developers` — where to point an app at this account.
///
/// Values, not a pitch: this is the signed-in surface, where instruction
/// belongs (`the_unauthenticated_surface_sells_nothing`). Everything is
/// derived from the username and the base domain, so it cannot drift from
/// what the server actually answers on.
pub async fn developers(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = match require_session(&state, &headers, "/account/developers").await {
        Ok(s) => s,
        Err(response) => return response,
    };
    let username = &session.user.username;
    let base = &state.base_domain;
    let apex = format!("https://{base}");
    let groups = vec![
        DetailGroup {
            heading: "Solid",
            details: vec![
                Detail {
                    label: "WebID",
                    value: webid::webid(username, base),
                    hint: "Your identity. Solid apps ask for it when you sign in.",
                },
                Detail {
                    label: "Identity provider",
                    value: apex.clone(),
                    hint: "The OpenID issuer apps sign you in with.",
                },
                Detail {
                    label: "Storage",
                    value: routing::storage_root(username, base),
                    hint: "Your pod. Everything an app stores for you lives under it.",
                },
            ],
            docs: (
                "https://solidproject.org/developers",
                "Solid developer docs",
            ),
        },
        DetailGroup {
            heading: "ATProto",
            details: vec![
                Detail {
                    label: "Bluesky handle",
                    value: crate::bluesky_account::handle_for(&session.user, base),
                    hint: "What you type to sign in to a Bluesky-compatible app. Change it \
                           to a domain you own from the app's account settings.",
                },
                Detail {
                    label: "DID",
                    value: session
                        .user
                        .did_plc
                        .clone()
                        .unwrap_or_else(|| "Not registered yet".to_string()),
                    hint: "Your permanent ATProto identifier.",
                },
                Detail {
                    label: "PDS",
                    value: apex.clone(),
                    hint: "The server that hosts your repository.",
                },
                Detail {
                    label: "Records",
                    value: format!(
                        "{}at/app.bsky.feed.post/",
                        routing::storage_root(username, base)
                    ),
                    hint: "What you write through ATProto — your posts are here — is public in \
                           your pod, one resource per record at /~/at/{collection}/{rkey}. \
                           Records change only through ATProto for now: a Solid app can read \
                           them, and its changes there are refused. A collection folder you \
                           empty and delete comes back, public again, with your next record \
                           there. /~/at/ itself lists publicly, so your collections' \
                           names (NSIDs) show, even for a collection you make private. To keep \
                           that list private, replace /~/at/.acl; delete it and the next record \
                           you write puts it back, public. The rest of your pod is your own.",
                },
            ],
            docs: ("https://atproto.com/guides/overview", "ATProto docs"),
        },
        DetailGroup {
            heading: "ActivityPub",
            details: vec![
                Detail {
                    label: "Address",
                    value: format!("@{}", webid::handle(username, base)),
                    hint: "How people find and follow you from other servers.",
                },
                Detail {
                    label: "Actor",
                    value: webid::actor(username, base),
                    hint: "Your ActivityPub actor document.",
                },
                Detail {
                    label: "Mastodon API server",
                    value: apex,
                    hint: "The server to enter in a Mastodon-compatible app.",
                },
            ],
            docs: (
                "https://docs.joinmastodon.org/client/intro/",
                "Mastodon client API docs",
            ),
        },
    ];
    render(&Developers {
        chrome: state.chrome(),
        tabs: tabs("/account/developers"),
        groups,
    })
}

// --- profile ----------------------------------------------------------------

/// The front end's account page, when it owns the profile and the account's
/// end (`BROLLY_ACCOUNT_HOME`). Checked before the session: the front end
/// has its own login, and a member sent there signed out is still where they
/// should be.
fn handed_off(state: &AppState) -> Option<Response> {
    state
        .front_end
        .account_home
        .as_deref()
        .map(|home| Redirect::to(home).into_response())
}

#[derive(Template)]
#[template(path = "account/profile.html")]
struct ProfilePage<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    webid: String,
    display_name: String,
    bio: String,
    saved: bool,
    /// The save changed what Bluesky shows, and is on its way there
    /// (stage 4c, part e).
    bluesky: bool,
}

#[derive(Deserialize)]
pub struct ProfileForm {
    display_name: String,
    bio: String,
}

#[derive(Deserialize, Default)]
pub struct Saved {
    #[serde(default)]
    saved: bool,
    /// The save changed what Bluesky shows, and is on its way there
    /// (stage 4c, part e).
    #[serde(default)]
    bluesky: bool,
}

/// `GET /account/profile`
pub async fn profile_form(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<Saved>,
) -> Response {
    if let Some(response) = handed_off(&state) {
        return response;
    }
    let session = match require_session(&state, &headers, "/account/profile").await {
        Ok(s) => s,
        Err(response) => return response,
    };

    let Ok(pod) = state.stores.pod(session.user.id) else {
        return server_error();
    };
    let id = webid::webid(&session.user.username, &state.base_domain);
    let document = webid::profile_document(&session.user.username, &state.base_domain);
    let current = profile::read(&pod.read_store(), &id, &document);

    render(&ProfilePage {
        chrome: state.chrome(),
        tabs: tabs("/account/profile"),
        webid: id,
        display_name: current.display_name,
        bio: current.bio,
        saved: query.saved,
        // Only with one profile on: with it off nothing is on its way.
        bluesky: query.bluesky && state.profile_sync,
    })
}

/// `POST /account/profile`
///
/// Writes into the pod, never into Postgres. The predecessor migrated display
/// names out of the users table on principle and added a column back seven
/// weeks later; the read that forced it belongs to the server-agent index.
pub async fn profile_submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<ProfileForm>,
) -> Response {
    if let Some(response) = handed_off(&state) {
        return response;
    }
    let session = match require_session(&state, &headers, "/account/profile").await {
        Ok(s) => s,
        Err(response) => return response,
    };

    let Ok(pod) = state.stores.pod(session.user.id) else {
        return server_error();
    };
    let id = webid::webid(&session.user.username, &state.base_domain);
    let document = webid::profile_document(&session.user.username, &state.base_domain);

    // One profile (stage 4c, part e, P2): a pending row before the pod
    // write, so a publish racing this save can't lose it.
    let ensured = match crate::profile_sync::before_edit(&state, &session.user).await {
        Ok(ensured) => ensured,
        Err(e) => {
            tracing::error!(error = %e, user = %session.user.id, "a profile edit's pending row could not be made; the edit is refused");
            return server_error();
        }
    };

    // Read before writing, in the same write, so this form edits only the two
    // fields it owns. `profile::write` replaces every predicate it manages, so
    // passing defaults for the flags would silently unlock a locked account
    // from a page that never mentions locking. What it reads back is what
    // the save left, for the comparison.
    let written = pod.write(|w| {
        let before = profile::read(&*w, &id, &document);
        let media = profile::media(&*w, &id, &document);
        profile::write(
            w,
            &id,
            &document,
            &Profile {
                display_name: form.display_name,
                bio: form.bio,
                ..before.clone()
            },
        )?;
        Ok((
            (before, media),
            (
                profile::read(&*w, &id, &document),
                profile::media(&*w, &id, &document),
            ),
        ))
    });
    match written {
        Ok((before, after)) => {
            let bluesky = crate::profile_sync::after_edit(
                &state,
                &session.user,
                ensured,
                crate::profile_sync::Wrote::Replaced,
                (&before.0, &before.1),
                (&after.0, &after.1),
            )
            .await;
            Redirect::to(if bluesky {
                "/account/profile?saved=true&bluesky=true"
            } else {
                "/account/profile?saved=true"
            })
            .into_response()
        }
        Err(e) => {
            crate::profile_sync::abandon(&state, &session.user, ensured).await;
            tracing::error!(error = %e, "profile write failed");
            server_error()
        }
    }
}

// --- security ---------------------------------------------------------------

#[derive(Template)]
#[template(path = "account/security.html")]
struct Security<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    sessions: i64,
    error: Option<&'a str>,
    saved: bool,
}

fn security_page<'a>(
    state: &'a AppState,
    error: Option<&'a str>,
    sessions: i64,
    saved: bool,
) -> Security<'a> {
    Security {
        chrome: state.chrome(),
        tabs: tabs("/account/security"),
        sessions,
        error,
        saved,
    }
}

#[derive(Deserialize)]
pub struct PasswordForm {
    current_password: String,
    new_password: String,
}

/// `GET /account/security`
pub async fn security(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<Saved>,
) -> Response {
    let session = match require_session(&state, &headers, "/account/security").await {
        Ok(s) => s,
        Err(response) => return response,
    };
    let sessions = db::count_sessions(&state.pool, session.user.id)
        .await
        .unwrap_or(0);
    render(&security_page(&state, None, sessions, query.saved))
}

/// End a member's sessions everywhere: the browser (all of them, or all but
/// `keep`), the Solid apps, the Mastodon clients, and ATProto's OAuth and
/// legacy sessions. A failure is logged and the rest still run: half the
/// sessions ended beats none.
pub(crate) async fn end_sessions(state: &AppState, user_id: uuid::Uuid, keep: Option<&str>) {
    let browser = match keep {
        Some(token) => db::revoke_other_sessions(&state.pool, user_id, token).await,
        None => db::revoke_all_sessions(&state.pool, user_id).await,
    };
    if let Err(e) = browser {
        tracing::error!(error = %e, "revoking browser sessions failed");
    }
    if let Err(e) = brolly_atproto::oauth::revoke_all_for_user(&state.pool, user_id).await {
        tracing::error!(error = %e, "revoking ATProto OAuth tokens failed");
    }
    if let Err(e) = brolly_atproto::legacy::revoke_all_for_user(&state.pool, user_id).await {
        tracing::error!(error = %e, "revoking ATProto legacy sessions failed");
    }
    if let Err(e) = oidc_store::revoke_all_for_user(&state.pool, user_id).await {
        tracing::error!(error = %e, "revoking Solid app grants failed");
    }
    if let Err(e) = brolly_mastodon::oauth::revoke_all_for_user(&state.pool, user_id).await {
        tracing::error!(error = %e, "revoking Mastodon client tokens failed");
    }
}

/// `POST /account/security` — change password.
///
/// Succeeding also ends every *other* session: someone changing their password
/// is often doing it because they think another session is not theirs.
pub async fn change_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<PasswordForm>,
) -> Response {
    let session = match require_session(&state, &headers, "/account/security").await {
        Ok(s) => s,
        Err(response) => return response,
    };
    // Per member, not per address: the one way to guess a current password
    // is from inside a session, and the session is the member's wherever
    // the thief is sitting. Spent before anything is checked, so a refused
    // attempt changes nothing whether or not it was right.
    if let Err(wait) = state
        .limiter
        .check(Gate::PasswordChange, &session.user.id.to_string())
    {
        return too_many(wait);
    }
    let sessions = db::count_sessions(&state.pool, session.user.id)
        .await
        .unwrap_or(0);

    if form.new_password.chars().count() < 12 {
        return (
            StatusCode::BAD_REQUEST,
            render(&security_page(
                &state,
                Some("Use at least 12 characters. Length beats punctuation."),
                sessions,
                false,
            )),
        )
            .into_response();
    }

    match db::change_password(
        &state.pool,
        session.user.id,
        &form.current_password,
        &form.new_password,
    )
    .await
    {
        Ok(()) => {
            // The member asked to end their other sessions: every protocol's,
            // not only the browser's (2, G).
            end_sessions(&state, session.user.id, Some(&session.token)).await;
            Redirect::to("/account/security?saved=true").into_response()
        }
        Err(DbError::BadCredentials) => (
            StatusCode::UNAUTHORIZED,
            render(&security_page(
                &state,
                Some("That is not your current password."),
                sessions,
                false,
            )),
        )
            .into_response(),
        Err(e) => {
            tracing::error!(error = %e, "password change failed");
            server_error()
        }
    }
}

// --- apps -------------------------------------------------------------------

#[derive(Template)]
#[template(path = "account/apps.html")]
struct Apps<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    apps: Vec<oidc_store::AuthorisedApp>,
    saved: bool,
}

/// `GET /account/apps`
pub async fn apps(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<Saved>,
) -> Response {
    let session = match require_session(&state, &headers, "/account/apps").await {
        Ok(s) => s,
        Err(response) => return response,
    };

    let apps = match oidc_store::apps_for_user(&state.pool, session.user.id).await {
        Ok(apps) => apps,
        Err(e) => {
            tracing::error!(error = %e, "listing authorised apps failed");
            return server_error();
        }
    };

    render(&Apps {
        chrome: state.chrome(),
        saved: query.saved,
        tabs: tabs("/account/apps"),
        apps,
    })
}

#[derive(Deserialize)]
pub struct RevokeForm {
    /// What `apps_for_user` listed: the application's name or, when it has
    /// none, its client_id.
    app: String,
}

/// `POST /account/apps` — withdraw an application's access: every token it
/// holds, across every registration it has made.
///
/// This is the promise the consent screen makes: "you can revoke this at any
/// time from your account settings."
pub async fn revoke_app(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<RevokeForm>,
) -> Response {
    let session = match require_session(&state, &headers, "/account/apps").await {
        Ok(s) => s,
        Err(response) => return response,
    };

    // Scoped by user *and* application, so a member cannot revoke anyone
    // else's grant to an app they happen to share.
    match oidc_store::revoke_app_for_user(&state.pool, session.user.id, &form.app).await {
        Ok(revoked) => {
            tracing::info!(user = %session.user.id, app = %form.app, revoked, "app access withdrawn");
            // Withdrawing an application's access to your pod is a security
            // action, and without the parameter the page comes back looking
            // almost the same — the row is simply gone.
            Redirect::to("/account/apps?saved=true").into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "revoking an app failed");
            server_error()
        }
    }
}

// --- export -----------------------------------------------------------------

/// `GET /account/export`
///
/// The whole pod as N-Quads. Complete, because D7's promise is that export is
/// complete — and N-Quads because it is the syntax that carries named graphs,
/// and the graphs are what make the dump re-importable rather than a pile of
/// triples with their resource identity lost.
pub async fn export(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let session = match require_session(&state, &headers, "/account/export").await {
        Ok(s) => s,
        Err(response) => return response,
    };

    let Ok(pod) = state.stores.pod(session.user.id) else {
        return server_error();
    };
    // Every graph in the pod, through a read of the committed store.
    let quads: Vec<_> = pod
        .read_store()
        .quads_for_pattern(None, None, None, None)
        .filter_map(Result::ok)
        .collect();

    let body = match brolly_domain::syntax::serialize(
        &quads,
        brolly_domain::syntax::WriteFormat::NQuads,
    ) {
        Ok(body) => body,
        Err(e) => {
            tracing::error!(error = %e, "export serialization failed");
            return server_error();
        }
    };

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/n-quads".to_string()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}-pod.nq\"", session.user.username),
            ),
        ],
        body,
    )
        .into_response()
}

// --- delete -----------------------------------------------------------------

#[derive(Template)]
#[template(path = "account/delete.html")]
struct Delete<'a> {
    chrome: Chrome<'a>,
    tabs: Vec<Tab>,
    username: &'a str,
    error: Option<&'a str>,
}

#[derive(Deserialize)]
pub struct DeleteForm {
    confirm: String,
}

/// `GET /account/delete`
pub async fn delete_form(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(response) = handed_off(&state) {
        return response;
    }
    let session = match require_session(&state, &headers, "/account/delete").await {
        Ok(s) => s,
        Err(response) => return response,
    };
    render(&Delete {
        chrome: state.chrome(),
        tabs: tabs("/account/delete"),
        username: &session.user.username,
        error: None,
    })
}

/// `POST /account/delete`
///
/// The deletion itself is `provision::delete_account`, shared with the
/// service API.
pub async fn delete_account(
    State(state): State<AppState>,
    headers: HeaderMap,
    jar: CookieJar,
    Form(form): Form<DeleteForm>,
) -> Response {
    if let Some(response) = handed_off(&state) {
        return response;
    }
    let session = match require_session(&state, &headers, "/account/delete").await {
        Ok(s) => s,
        Err(response) => return response,
    };

    // Typing the username is not ceremony: this is the one irreversible action
    // in the product, and it is reached from a nav tab.
    if form.confirm.trim() != session.user.username {
        return (
            StatusCode::BAD_REQUEST,
            render(&Delete {
                chrome: state.chrome(),
                tabs: tabs("/account/delete"),
                username: &session.user.username,
                error: Some("That did not match your username. Nothing has been deleted."),
            }),
        )
            .into_response();
    }

    if crate::provision::delete_account(&state.pool, &state.stores, &state.commits, &session.user)
        .await
        .is_err()
    {
        return server_error();
    }

    // Sessions cascade with the user row; clearing the cookie stops the browser
    // presenting a token that no longer resolves.
    (jar.add(crate::auth::session_removal()), Redirect::to("/")).into_response()
}
