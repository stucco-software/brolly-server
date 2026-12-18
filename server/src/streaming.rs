//! Mastodon streaming over WebSocket (spec 2026-12-18, T13): live timeline
//! and notification updates, rendered per viewer from the event bus.
//!
//! The bus carries pointers (S2). Each connection resolves every event as
//! its viewer through the REST path's own functions: the home row through
//! `home_keeps` and `timeline_row`, a notification through
//! `notification_from_entry` (R9), a list's row through `list_keeps`. So
//! access checks, blocks, mutes, limits and filters apply exactly as on a
//! pull. A public note is rendered once, anonymously, then checked per
//! viewer (R9).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use brolly_identity::db::{self, User};
use brolly_identity::webid;
use brolly_mastodon::oauth;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::AppState;
use crate::mastodon_api::{authenticated, error, not_found, unauthorized, wrong_host};
use crate::social::{Event, Kind, Renderer};
use brolly_identity::Via;

/// Mastodon streaming (spec 2026-12-18, T13). Only main.rs reads it, into
/// AppState::mastodon_streaming, and only together with MASTODON_TIER_1.
pub const MASTODON_STREAMING: bool = false;

/// Connections one member may hold (spec T13).
pub const MAX_PER_MEMBER: usize = 16;
/// Connections in all.
pub const MAX_TOTAL: usize = 2000;
/// How large a client's message may be.
pub const MAX_CLIENT_MESSAGE: usize = 4096;
/// How often the token is re-checked, in milliseconds: 60 s. Tests shorten
/// it.
pub static RECHECK_MILLIS: AtomicU64 = AtomicU64::new(60_000);
const PING_EVERY: Duration = Duration::from_secs(30);
const PONG_WITHIN: Duration = Duration::from_secs(60);
/// How long a public note's anonymous rendering is reused.
const PUBLIC_RENDER_TTL: Duration = Duration::from_secs(60);
/// The close code for a revoked or expired token.
pub const CLOSE_REVOKED: u16 = 4001;

/// The live connections (spec T13's limits): a total and a count per
/// member, shared by every clone of the state, and the public notes'
/// shared renderings (R9).
#[derive(Clone, Default)]
pub struct Connections {
    inner: std::sync::Arc<ConnectionsInner>,
}

#[derive(Default)]
struct ConnectionsInner {
    total: AtomicUsize,
    per_member: std::sync::Mutex<HashMap<uuid::Uuid, usize>>,
    public: std::sync::Mutex<HashMap<String, (Instant, Rendered)>>,
}

/// A public note's anonymous rendering and the note, or none.
type Rendered = Option<(String, Value)>;

/// One held connection; dropping it gives the slot back.
pub struct Slot {
    connections: Connections,
    member: uuid::Uuid,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let inner = &self.connections.inner;
        inner.total.fetch_sub(1, Ordering::SeqCst);
        if let Ok(mut per) = inner.per_member.lock()
            && let Some(n) = per.get_mut(&self.member)
        {
            *n = n.saturating_sub(1);
            if *n == 0 {
                per.remove(&self.member);
            }
        }
    }
}

impl Connections {
    /// How many connections are open, in all.
    pub fn total(&self) -> usize {
        self.inner.total.load(Ordering::SeqCst)
    }

    /// How many connections `member` holds.
    pub fn of(&self, member: uuid::Uuid) -> usize {
        self.inner
            .per_member
            .lock()
            .map(|m| m.get(&member).copied().unwrap_or(0))
            .unwrap_or(0)
    }

    /// Take a slot for `member`, within both limits.
    fn acquire(&self, member: uuid::Uuid) -> Option<Slot> {
        let mut per = self.inner.per_member.lock().ok()?;
        let held = per.get(&member).copied().unwrap_or(0);
        if held >= MAX_PER_MEMBER || self.total() >= MAX_TOTAL {
            return None;
        }
        per.insert(member, held + 1);
        self.inner.total.fetch_add(1, Ordering::SeqCst);
        Some(Slot {
            connections: self.clone(),
            member,
        })
    }

    fn cached_public(&self, note: &str) -> Option<Option<(String, Value)>> {
        let cache = self.inner.public.lock().ok()?;
        let (at, rendered) = cache.get(note)?;
        (at.elapsed() < PUBLIC_RENDER_TTL).then(|| rendered.clone())
    }

    fn cache_public(&self, note: &str, rendered: Option<(String, Value)>) {
        if let Ok(mut cache) = self.inner.public.lock() {
            cache.retain(|_, (at, _)| at.elapsed() < PUBLIC_RENDER_TTL);
            cache.insert(note.to_string(), (Instant::now(), rendered));
        }
    }
}

// --- connecting ---------------------------------------------------------------------

#[derive(Deserialize, Default, Clone)]
pub struct StreamQuery {
    stream: Option<String>,
    tag: Option<String>,
    list: Option<String>,
    access_token: Option<String>,
}

/// How the connection's token is re-checked.
#[derive(Clone)]
enum Credential {
    Bearer(String),
    /// A Solid DPoP token, good until its `exp` (seconds).
    Dpop {
        expires: Option<i64>,
    },
}

/// One stream the connection is subscribed to.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Sub {
    name: String,
    param: Option<String>,
}

impl Sub {
    fn label(&self) -> Value {
        match &self.param {
            Some(param) => json!([self.name, param]),
            None => json!([self.name]),
        }
    }

    fn is_public(&self) -> bool {
        self.name.starts_with("public")
    }

    fn wants_media_only(&self) -> bool {
        self.name.ends_with(":media")
    }

    fn is_remote(&self) -> bool {
        self.name.starts_with("public:remote")
    }
}

const STREAMS: &[&str] = &[
    "user",
    "user:notification",
    "public",
    "public:local",
    "public:remote",
    "public:media",
    "public:local:media",
    "public:remote:media",
    "hashtag",
    "hashtag:local",
    "list",
    "direct",
];

/// `GET /api/v1/streaming/health` (spec T13).
pub async fn health(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !state.mastodon_streaming || wrong_host(&state, &headers) {
        return not_found();
    }
    ([(header::CONTENT_TYPE, "text/plain")], "OK").into_response()
}

/// The viewer, their scopes and how to re-check them: from the
/// `Authorization` header, the `Sec-WebSocket-Protocol` header or the
/// `access_token` query (spec T13). 401 for none or a bad one.
async fn credential(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    uri: &Uri,
    query: &StreamQuery,
) -> Result<(User, String, Credential, Option<String>), Response> {
    if headers.contains_key(header::AUTHORIZATION) {
        let (user, grant, via) = authenticated(state, headers, method, uri).await?;
        let credential = match via {
            Via::MastodonBearer => {
                let raw = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|h| h.to_str().ok());
                match brolly_identity::extract::credential(raw, None) {
                    Some(brolly_identity::Credential::Bearer(token)) => Credential::Bearer(token),
                    _ => return Err(unauthorized()),
                }
            }
            _ => Credential::Dpop {
                expires: dpop_expiry(headers),
            },
        };
        return Ok((user, grant.scopes, credential, None));
    }
    let protocol = headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|h| h.to_str().ok())
        .and_then(|p| p.split(',').map(str::trim).find(|p| !p.is_empty()))
        .map(str::to_string);
    let token = protocol
        .clone()
        .or_else(|| query.access_token.clone())
        .ok_or_else(unauthorized)?;
    let grant = oauth::verify_token(&state.pool, &token)
        .await
        .ok()
        .flatten()
        .ok_or_else(unauthorized)?;
    match db::find_by_id(&state.pool, grant.user_id).await {
        Ok(Some(user)) if user.is_active() => {
            Ok((user, grant.scopes, Credential::Bearer(token), protocol))
        }
        _ => Err(unauthorized()),
    }
}

/// The `exp` of a DPoP-bound access token, already verified at connect.
fn dpop_expiry(headers: &HeaderMap) -> Option<i64> {
    use base64::Engine as _;
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let token = raw.split_once(' ')?.1.trim();
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    claims["exp"].as_i64()
}

fn can_read_statuses(scopes: &str) -> bool {
    oauth::has_scope(scopes, "read:statuses")
}

fn can_read_notifications(scopes: &str) -> bool {
    oauth::has_scope(scopes, "read:notifications")
}

/// A subscription, if the stream exists, the scope covers it and its
/// parameter is good: a list must be the viewer's.
fn subscription(
    state: &AppState,
    user: &User,
    scopes: &str,
    stream: &str,
    tag: Option<&str>,
    list: Option<&str>,
) -> Option<Sub> {
    if !STREAMS.contains(&stream) {
        return None;
    }
    let allowed = if stream == "user:notification" {
        can_read_notifications(scopes)
    } else {
        can_read_statuses(scopes)
    };
    if !allowed {
        return None;
    }
    let param = match stream {
        "hashtag" | "hashtag:local" => Some(tag?.trim_start_matches('#').to_lowercase()),
        "list" => {
            let list = list?;
            let pod = state.stores.pod(user.id).ok()?;
            crate::tier_2::lists(&pod.read_store(), &crate::social::root_of(state, user))
                .get(list)?;
            Some(list.to_string())
        }
        _ => None,
    };
    Some(Sub {
        name: stream.to_string(),
        param,
    })
}

/// `GET /api/v1/streaming` (spec T13): the WebSocket. Apex only; the
/// token is checked and the limits applied before the upgrade.
pub async fn connect(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    uri: Uri,
    Query(query): Query<StreamQuery>,
    ws: Result<WebSocketUpgrade, axum::extract::ws::rejection::WebSocketUpgradeRejection>,
) -> Response {
    if !state.mastodon_streaming || wrong_host(&state, &headers) {
        return not_found();
    }
    let (user, scopes, credential, protocol) =
        match credential(&state, &headers, &method, &uri, &query).await {
            Ok(found) => found,
            Err(refused) => return refused,
        };
    if !(can_read_statuses(&scopes) || can_read_notifications(&scopes)) {
        return error(
            StatusCode::FORBIDDEN,
            "This action is outside the authorized scopes",
        );
    }
    let mut subs = Vec::new();
    if let Some(stream) = query.stream.as_deref() {
        match subscription(
            &state,
            &user,
            &scopes,
            stream,
            query.tag.as_deref(),
            query.list.as_deref(),
        ) {
            Some(sub) => subs.push(sub),
            None => return error(StatusCode::BAD_REQUEST, "Unknown stream type"),
        }
    }
    let ws = match ws {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };
    let Some(slot) = state.streaming.acquire(user.id) else {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many connections");
    };
    let ws = match protocol {
        Some(protocol) => ws.protocols([protocol]),
        None => ws,
    };
    // Subscribed before the upgrade, so nothing published after the
    // handshake is missed.
    let events = state.events.subscribe();
    let connection = Connection {
        state,
        user,
        scopes,
        credential,
        subs,
    };
    ws.max_message_size(MAX_CLIENT_MESSAGE)
        .max_frame_size(MAX_CLIENT_MESSAGE)
        .on_upgrade(move |socket| connection.run(socket, slot, events))
}

// --- one connection -----------------------------------------------------------------

struct Connection {
    state: AppState,
    user: User,
    scopes: String,
    credential: Credential,
    subs: Vec<Sub>,
}

#[derive(Deserialize)]
struct ClientMessage {
    #[serde(rename = "type")]
    kind: String,
    stream: String,
    tag: Option<String>,
    list: Option<String>,
}

impl Connection {
    async fn run(
        mut self,
        mut socket: WebSocket,
        slot: Slot,
        mut events: tokio::sync::broadcast::Receiver<Event>,
    ) {
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        let every = Duration::from_millis(RECHECK_MILLIS.load(Ordering::Relaxed).max(10));
        let mut recheck = tokio::time::interval(every);
        recheck.tick().await;
        let mut last_pong = Instant::now();
        loop {
            tokio::select! {
                message = socket.recv() => match message {
                    Some(Ok(Message::Text(text))) => {
                        if text.len() > MAX_CLIENT_MESSAGE {
                            break;
                        }
                        self.on_message(text.as_str());
                    }
                    Some(Ok(Message::Binary(bytes))) if bytes.len() > MAX_CLIENT_MESSAGE => break,
                    Some(Ok(Message::Pong(_))) => last_pong = Instant::now(),
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => {}
                },
                event = events.recv() => match event {
                    Ok(event) => {
                        for frame in self.frames(&event).await {
                            if socket.send(Message::Text(frame.into())).await.is_err() {
                                return;
                            }
                        }
                    }
                    Err(RecvError::Lagged(missed)) => {
                        tracing::warn!(missed, member = %self.user.id, "a streaming connection fell behind");
                    }
                    Err(RecvError::Closed) => break,
                },
                _ = ping.tick() => {
                    if last_pong.elapsed() > PONG_WITHIN {
                        break;
                    }
                    if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                _ = recheck.tick() => {
                    if !self.still_valid().await {
                        let _ = socket
                            .send(Message::Close(Some(CloseFrame {
                                code: CLOSE_REVOKED,
                                reason: "token revoked".into(),
                            })))
                            .await;
                        break;
                    }
                }
            }
        }
        drop(slot);
    }

    /// Is the token still good, and the member still active?
    async fn still_valid(&self) -> bool {
        let active = matches!(
            db::find_by_id(&self.state.pool, self.user.id).await,
            Ok(Some(user)) if user.is_active()
        );
        if !active {
            return false;
        }
        match &self.credential {
            Credential::Bearer(token) => matches!(
                oauth::verify_token(&self.state.pool, token).await,
                Ok(Some(grant)) if grant.user_id == self.user.id
            ),
            Credential::Dpop { expires } => {
                expires.is_none_or(|exp| exp > time::OffsetDateTime::now_utc().unix_timestamp())
            }
        }
    }

    fn on_message(&mut self, text: &str) {
        let Ok(message) = serde_json::from_str::<ClientMessage>(text) else {
            return;
        };
        let Some(sub) = subscription(
            &self.state,
            &self.user,
            &self.scopes,
            &message.stream,
            message.tag.as_deref(),
            message.list.as_deref(),
        ) else {
            return;
        };
        match message.kind.as_str() {
            "subscribe" => {
                if !self.subs.contains(&sub) {
                    self.subs.push(sub);
                }
            }
            "unsubscribe" => self.subs.retain(|s| *s != sub),
            _ => {}
        }
    }

    fn subscribed(&self, name: &str) -> bool {
        self.subs.iter().any(|s| s.name == name)
    }

    fn me(&self) -> String {
        webid::actor(&self.user.username, &self.state.base_domain)
    }

    /// The frames one event makes for this viewer.
    async fn frames(&self, event: &Event) -> Vec<String> {
        if self.subs.is_empty() {
            return Vec::new();
        }
        match event {
            Event::Delivered {
                recipient,
                activity,
                kind,
                received,
            } if *recipient == self.user.id => self.delivered(activity, *kind, received).await,
            Event::Followed {
                recipient,
                follower,
                pending,
            } if *recipient == self.user.id => {
                match crate::mastodon_api::notification_for_follow(
                    &self.state,
                    &self.user,
                    follower,
                    *pending,
                )
                .await
                {
                    Some(n) => self.notification_frames(&n).await,
                    None => Vec::new(),
                }
            }
            Event::Notice {
                recipient,
                notification_id,
            } if *recipient == self.user.id => {
                let found =
                    crate::mastodon_api::notifications_for(&self.state, &self.user, &|_| true)
                        .await
                        .ok()
                        .and_then(|all| all.into_iter().find(|n| n.id == *notification_id));
                match found {
                    Some(n) => self.notification_frames(&n).await,
                    None => Vec::new(),
                }
            }
            Event::Public {
                note,
                author,
                tags,
                has_media,
            } => self.public(note, author, tags, *has_media).await,
            Event::Deleted { id, recipients } => {
                let streams: Vec<&Sub> = match recipients {
                    None => self
                        .subs
                        .iter()
                        .filter(|s| !matches!(s.name.as_str(), "user:notification" | "direct"))
                        .filter(|s| !s.is_remote())
                        .collect(),
                    Some(members) if members.contains(&self.user.id) => self
                        .subs
                        .iter()
                        .filter(|s| matches!(s.name.as_str(), "user" | "list"))
                        .collect(),
                    Some(_) => Vec::new(),
                };
                if !can_read_statuses(&self.scopes) {
                    return Vec::new();
                }
                streams
                    .into_iter()
                    .map(|s| frame(s.label(), "delete", Some(id.clone())))
                    .collect()
            }
            Event::Edited { note, recipients } => self.edited(note, recipients.as_deref()).await,
            Event::SettingsChanged { member, filters } if *member == self.user.id => {
                if *filters && self.subscribed("user") && can_read_statuses(&self.scopes) {
                    vec![frame(json!(["user"]), "filters_changed", None)]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    async fn notification_frames(&self, n: &crate::mastodon_api::Notification) -> Vec<String> {
        if !can_read_notifications(&self.scopes) {
            return Vec::new();
        }
        let streams: Vec<&Sub> = self
            .subs
            .iter()
            .filter(|s| matches!(s.name.as_str(), "user" | "user:notification"))
            .collect();
        if streams.is_empty() {
            return Vec::new();
        }
        let mut renderer = Renderer::new(&self.state, Some(&self.user)).in_context("notifications");
        let Some(rendered) = crate::mastodon_api::render_notification(&mut renderer, n).await
        else {
            return Vec::new();
        };
        let payload = rendered.to_string();
        streams
            .into_iter()
            .map(|s| frame(s.label(), "notification", Some(payload.clone())))
            .collect()
    }

    /// An inbox entry: a home `update` and the lists' (a row the pull would
    /// show), a `notification`, a `conversation`.
    async fn delivered(&self, activity: &str, kind: Kind, received: &str) -> Vec<String> {
        let state = &self.state;
        let mut out = Vec::new();
        let activity_type = match kind {
            Kind::Create => "Create",
            Kind::Like => "Like",
            Kind::Announce => "Announce",
            Kind::Update => "Update",
            Kind::Vote | Kind::Other => return out,
        };
        let statuses = can_read_statuses(&self.scopes);
        // The row, read once, the pod read closed before any await.
        let lists_wanted: Vec<&Sub> = self.subs.iter().filter(|s| s.name == "list").collect();
        let (row, direct_note) = match state.stores.pod(self.user.id) {
            Ok(pod) => {
                let read = pod.read_store();
                let row = matches!(kind, Kind::Create | Kind::Announce)
                    .then(|| {
                        brolly_mastodon::timeline::row_of(
                            &read,
                            activity,
                            received,
                            state.mastodon_tier_1,
                        )
                    })
                    .flatten();
                let direct = row
                    .as_ref()
                    .filter(|r| r.boost_of.is_none())
                    .filter(|r| brolly_mastodon::translate::visibility_of(&r.note) == "direct")
                    .and_then(|r| r.note["id"].as_str().map(str::to_string));
                (row, direct)
            }
            Err(_) => (None, None),
        };
        if let Some(row) = &row
            && statuses
        {
            let mut renderer = Renderer::new(state, Some(&self.user)).in_context("home");
            if self.subscribed("user") {
                let keeps = renderer
                    .viewer_state()
                    .is_none_or(|v| crate::tier_2::home_keeps(v, row));
                if keeps && let Some(status) = renderer.timeline_row(row).await {
                    out.push(frame(json!(["user"]), "update", Some(status.to_string())));
                }
            }
            if !lists_wanted.is_empty() {
                let me = self.me();
                let kept: Vec<Sub> = match state.stores.pod(self.user.id) {
                    Ok(pod) => {
                        let read = pod.read_store();
                        let root = crate::social::root_of(state, &self.user);
                        let lists = crate::tier_2::lists(&read, &root);
                        let following = brolly_activitypub::follows::edges(
                            &read,
                            &me,
                            brolly_activitypub::follows::Role::Following,
                        )
                        .into_iter()
                        .map(|e| e.actor)
                        .collect();
                        lists_wanted
                            .iter()
                            .filter(|s| {
                                s.param.as_deref().and_then(|id| lists.get(id)).is_some_and(
                                    |list| {
                                        crate::mastodon_lists::list_keeps(
                                            state, &read, &me, &following, list, row,
                                        )
                                    },
                                )
                            })
                            .map(|s| (*s).clone())
                            .collect()
                    }
                    Err(_) => Vec::new(),
                };
                if !kept.is_empty()
                    && let Some(status) = renderer.timeline_row(row).await
                {
                    let payload = status.to_string();
                    for sub in kept {
                        out.push(frame(sub.label(), "update", Some(payload.clone())));
                    }
                }
            }
        }
        // A notification, through the list's own checks (R9).
        if can_read_notifications(&self.scopes)
            && (self.subscribed("user") || self.subscribed("user:notification"))
        {
            let mut found = crate::mastodon_api::notification_from_entry(
                state,
                &self.user,
                activity,
                activity_type,
                received,
            )
            .await;
            // An edit of a note the viewer boosted (T3, R4): its `update`
            // notification, which no inbox entry of theirs carries.
            if found.is_none() && kind == Kind::Update {
                found = self.boosted_update(activity).await;
            }
            if let Some(n) = found {
                out.extend(self.notification_frames(&n).await);
            }
        }
        // A direct note: its conversation.
        if let Some(note) = direct_note
            && statuses
            && (self.subscribed("user") || self.subscribed("direct"))
            && let Some(conversation) =
                crate::mastodon_state::conversation_with(state, &self.user, &note).await
        {
            let payload = conversation.to_string();
            for name in ["user", "direct"] {
                if self.subscribed(name) {
                    out.push(frame(json!([name]), "conversation", Some(payload.clone())));
                }
            }
        }
        out
    }

    /// The `update` notification for an edit of a note the viewer boosted.
    async fn boosted_update(&self, update: &str) -> Option<crate::mastodon_api::Notification> {
        let owner = crate::social::owner_of_iri(&self.state, update).await?;
        let note = {
            let pod = self.state.stores.pod(owner.id).ok()?;
            let record = brolly_store::collection::read_record(&pod.read_store(), update)?;
            record["object"]["id"]
                .as_str()
                .or(record["object"].as_str())?
                .to_string()
        };
        crate::mastodon_api::notifications_for(&self.state, &self.user, &|k| k == "update")
            .await
            .ok()?
            .into_iter()
            .find(|n| n.status.as_deref() == Some(note.as_str()))
    }

    /// A public note: rendered once, anonymously (R9), then checked for this
    /// viewer: blocks and mutes, limits, `public` filters. The `user`
    /// stream gets it for a followed tag, rendered as the viewer.
    async fn public(
        &self,
        note: &str,
        author: &str,
        tags: &[String],
        has_media: bool,
    ) -> Vec<String> {
        if !can_read_statuses(&self.scopes) {
            return Vec::new();
        }
        let state = &self.state;
        let me = self.me();
        let public_streams: Vec<&Sub> = self
            .subs
            .iter()
            .filter(|s| {
                (s.is_public() && !s.is_remote() && (!s.wants_media_only() || has_media))
                    || (s.name.starts_with("hashtag")
                        && s.param.as_ref().is_some_and(|t| tags.contains(t)))
            })
            .collect();
        let mut renderer = Renderer::new(state, Some(&self.user)).in_context("public");
        let mut out = Vec::new();
        if !public_streams.is_empty() && author != me {
            if renderer.hidden_in_timeline(author).await {
                return out;
            }
            let limits = crate::moderation::limit_filter(state, Some(&self.user)).await;
            if limits.hides(author) {
                return out;
            }
        }
        if !public_streams.is_empty()
            && let Some((payload, note_json)) = self.anonymous(note).await
        {
            let payload = self
                .filtered_payload(&payload, &note_json, note, author)
                .await;
            if let Some(payload) = payload {
                for sub in public_streams {
                    out.push(frame(sub.label(), "update", Some(payload.clone())));
                }
            }
        }
        // The user stream: a followed tag's post by someone not followed
        // (a followed author's arrives as `Delivered`).
        if self.subscribed("user") && author != me && !tags.is_empty() {
            let wants = renderer.viewer_state().is_some_and(|v| {
                v.settings
                    .followed_tags
                    .iter()
                    .any(|t| tags.contains(&t.tag))
                    && !v.following.iter().any(|f| f == author)
            });
            if wants {
                let mut home = Renderer::new(state, Some(&self.user)).in_context("home");
                if !home.hidden_in_timeline(author).await
                    && let Some((owner, note_json)) = home.readable(note).await
                {
                    let who = home.author_of_user(&owner).await;
                    if let Some(status) = home.status(&note_json, &who).await {
                        out.push(frame(json!(["user"]), "update", Some(status.to_string())));
                    }
                }
            }
        }
        out
    }

    /// The anonymous rendering of a public note, shared by every connection
    /// for a minute (R9).
    async fn anonymous(&self, note: &str) -> Option<(String, Value)> {
        if let Some(cached) = self.state.streaming.cached_public(note) {
            return cached;
        }
        let mut renderer = Renderer::new(&self.state, None);
        let rendered = match renderer.readable(note).await {
            Some((owner, note_json)) => {
                let author = renderer.author_of_user(&owner).await;
                renderer
                    .status(&note_json, &author)
                    .await
                    .map(|status| (status.to_string(), note_json))
            }
            None => None,
        };
        self.state.streaming.cache_public(note, rendered.clone());
        rendered
    }

    /// The viewer's `public` filters on an anonymous payload: `None` for a
    /// hide, the payload with `filtered` for a warn. Own posts never.
    async fn filtered_payload(
        &self,
        payload: &str,
        note_json: &Value,
        note: &str,
        author: &str,
    ) -> Option<String> {
        if !self.state.mastodon_tier_2 || author == self.me() {
            return Some(payload.to_string());
        }
        let filters = match self.state.stores.pod(self.user.id) {
            Ok(pod) => crate::tier_2::filters(
                &pod.read_store(),
                &crate::social::root_of(&self.state, &self.user),
            ),
            Err(_) => return Some(payload.to_string()),
        };
        if filters.filters.is_empty() {
            return Some(payload.to_string());
        }
        let matched = brolly_mastodon::filter::matching(
            &filters,
            "public",
            note_json,
            note,
            &crate::social::now_stamp(),
        );
        if matched.iter().any(|m| m.filter.action == "hide") {
            return None;
        }
        if matched.is_empty() {
            return Some(payload.to_string());
        }
        let mut status: Value = serde_json::from_str(payload).ok()?;
        let mut results = Vec::new();
        for m in &matched {
            results.push(crate::mastodon_filters::result_json(&self.state, m).await);
        }
        status["filtered"] = Value::Array(results);
        Some(status.to_string())
    }

    /// An edit: `status.update`, re-rendered as the viewer, to whoever may
    /// have seen it. A private edit reaches only its recipients.
    async fn edited(&self, note: &str, recipients: Option<&[uuid::Uuid]>) -> Vec<String> {
        if !can_read_statuses(&self.scopes) {
            return Vec::new();
        }
        let owner = crate::social::owner_of_iri(&self.state, note).await;
        let own = owner.as_ref().is_some_and(|o| o.id == self.user.id);
        let streams: Vec<&Sub> = match recipients {
            None => self
                .subs
                .iter()
                .filter(|s| !matches!(s.name.as_str(), "user:notification" | "direct"))
                .filter(|s| !s.is_remote())
                .collect(),
            Some(members) if own || members.contains(&self.user.id) => self
                .subs
                .iter()
                .filter(|s| matches!(s.name.as_str(), "user" | "list"))
                .collect(),
            Some(_) => Vec::new(),
        };
        if streams.is_empty() {
            return Vec::new();
        }
        let context = if recipients.is_none() {
            "public"
        } else {
            "home"
        };
        let mut renderer = Renderer::new(&self.state, Some(&self.user)).in_context(context);
        let Some((owner, note_json)) = renderer.readable(note).await else {
            return Vec::new();
        };
        let actor = webid::actor(&owner.username, &self.state.base_domain);
        if owner.id != self.user.id && renderer.hidden_in_timeline(&actor).await {
            return Vec::new();
        }
        let author = renderer.author_of_user(&owner).await;
        let Some(status) = renderer.status(&note_json, &author).await else {
            return Vec::new();
        };
        let payload = status.to_string();
        streams
            .into_iter()
            .map(|s| frame(s.label(), "status.update", Some(payload.clone())))
            .collect()
    }
}

/// A Mastodon streaming frame: the payload is a JSON string (or the bare
/// status id for `delete`); `filters_changed` has none.
fn frame(stream: Value, event: &str, payload: Option<String>) -> String {
    match payload {
        Some(payload) => json!({"stream": stream, "event": event, "payload": payload}),
        None => json!({"stream": stream, "event": event}),
    }
    .to_string()
}
