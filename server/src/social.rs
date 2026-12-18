//! Mastodon Tier 1 and moderation basics (spec 2026-12-17): the switch, and
//! who may read a note for the Mastodon surface (U1).
//!
//! The Mastodon routes read a member's notes with the server's own handle, so
//! nothing on the way checks what the pod's own GET would. This module is
//! that check: one function, [`can_read`], that answers what WAC answers for
//! the same note through Solid, plus the two places where the pod's ACLs are
//! known not to say what the author meant (spec U1, steps 3 and 5).

use brolly_authz::{AccessMode, Agent};
use brolly_identity::db::User;
use brolly_identity::webid;
use brolly_mastodon::translate;
use brolly_store::resources::Pod;
use serde_json::Value;

use crate::AppState;

/// Mastodon Tier 1 and moderation basics (spec 2026-12-17). As with
/// `ONE_WRITE_PATH`, `PROFILE_SYNC` and `MEDIA_SYNC`, only `main.rs` reads
/// it, into `AppState::mastodon_tier_1`. Flip once verified on
/// test.brolly.cc with Phanpy, Elk and Ivory.
pub const MASTODON_TIER_1: bool = false;

// --- the event bus (spec 2026-12-18, S2) -----------------------------------------

/// One social event, a pointer and never content (spec 2026-12-18, S2):
/// every consumer re-renders through the REST path, as its viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// An activity landed in a member's inbox (after the pod write).
    Delivered {
        recipient: uuid::Uuid,
        activity: String,
        kind: Kind,
        received: String,
    },
    /// A public note was indexed: the public and tag streams.
    Public {
        note: String,
        author: String,
        tags: Vec<String>,
        has_media: bool,
    },
    /// A status was deleted: `id` is the status id; `recipients` the
    /// members whose inboxes held it (`None`: public, every stream).
    Deleted {
        id: String,
        recipients: Option<Vec<uuid::Uuid>>,
    },
    /// A status was edited (T3).
    Edited {
        note: String,
        recipients: Option<Vec<uuid::Uuid>>,
    },
    /// A member's filters, mutes, blocks, lists or follow options changed
    /// (R9's `SettingsChanged`); `filters` when the filters did.
    SettingsChanged { member: uuid::Uuid, filters: bool },
    /// A follow or request arrived (the follows graph, not the inbox).
    Followed {
        recipient: uuid::Uuid,
        follower: String,
        pending: bool,
    },
    /// A moderation warning or an admin report notification.
    Notice {
        recipient: uuid::Uuid,
        notification_id: String,
    },
}

/// What kind of activity a [`Event::Delivered`] names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Create,
    Like,
    Announce,
    Update,
    Vote,
    Other,
}

/// How many events the bus holds for a slow receiver (spec S2).
pub const EVENTS_CAPACITY: usize = 4096;

/// A new bus (spec S2): `main.rs` makes one, and so does every test state.
pub fn events() -> tokio::sync::broadcast::Sender<Event> {
    tokio::sync::broadcast::channel(EVENTS_CAPACITY).0
}

/// Announce `event` on the bus, only with streaming or push on (spec S2):
/// off, nothing is sent. A send with no receiver is a no-op.
pub fn emit(state: &AppState, event: Event) {
    emit_to(
        &state.events,
        state.mastodon_streaming || state.mastodon_push,
        event,
    );
}

/// [`emit`]'s body: send when `on`, ignoring "no receiver".
fn emit_to(events: &tokio::sync::broadcast::Sender<Event>, on: bool, event: Event) {
    if on {
        let _ = events.send(event);
    }
}

#[cfg(test)]
mod bus_tests {
    use super::*;

    fn notice() -> Event {
        Event::Notice {
            recipient: uuid::Uuid::nil(),
            notification_id: "n".into(),
        }
    }

    #[test]
    fn emit_with_both_switches_off_sends_nothing() {
        let bus = events();
        let mut rx = bus.subscribe();
        emit_to(&bus, false, notice());
        assert!(rx.try_recv().is_err());
        emit_to(&bus, true, notice());
        assert_eq!(rx.try_recv().unwrap(), notice());
    }

    #[test]
    fn emit_with_no_receiver_is_fine() {
        let bus = events();
        emit_to(&bus, true, notice());
        assert_eq!(bus.receiver_count(), 0);
    }
}

/// One active member as the directory sees them (spec T10): what the
/// listing, its two orders and display-name search read, from their pod.
#[derive(Debug, Clone)]
pub struct DirectoryEntry {
    pub user_id: uuid::Uuid,
    pub username: String,
    pub display_name: String,
    /// `brolly:listedInDirectory true` on their WebID: the explicit opt-in.
    pub listed: bool,
    /// The newest outbox `Create`'s receipt time, direct posts excluded.
    pub last_status_at: Option<String>,
    /// The account's creation, RFC 3339.
    pub created_at: String,
}

/// The directory cache (spec T10, D17): a cache of pod reads, in-process
/// only, rebuilt when older than [`DIRECTORY_TTL`], one rebuild at a time.
#[derive(Clone, Default)]
pub struct Directory {
    cached: std::sync::Arc<tokio::sync::RwLock<Option<Snapshot>>>,
    rebuilding: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl Directory {
    /// Drop the snapshot, so the next read rebuilds (a member's opt-in
    /// shows at once).
    pub async fn invalidate(&self) {
        *self.cached.write().await = None;
    }

    /// Every active member as the directory sees them, from a snapshot no
    /// older than [`DIRECTORY_TTL`]. One rebuild at a time: the member list
    /// from Postgres, then the pod reads off the runtime, and the finished
    /// list swapped in under a brief write lock.
    pub async fn entries(&self, state: &AppState) -> std::sync::Arc<Vec<DirectoryEntry>> {
        let fresh = |cached: &Option<Snapshot>| {
            cached
                .as_ref()
                .filter(|(at, _)| at.elapsed() < DIRECTORY_TTL)
                .map(|(_, entries)| std::sync::Arc::clone(entries))
        };
        if let Some(entries) = fresh(&*self.cached.read().await) {
            return entries;
        }
        let _rebuilding = self.rebuilding.lock().await;
        if let Some(entries) = fresh(&*self.cached.read().await) {
            return entries;
        }
        let members: Vec<(uuid::Uuid, String, time::OffsetDateTime)> = sqlx::query_as(
            "SELECT id, username, created_at FROM users WHERE status = 'active' ORDER BY username",
        )
        .fetch_all(&state.pool)
        .await
        .unwrap_or_default();
        let stores = std::sync::Arc::clone(&state.stores);
        let base_domain = state.base_domain.clone();
        let built = tokio::task::spawn_blocking(move || {
            members
                .into_iter()
                .map(|(user_id, username, created)| {
                    let webid = webid::webid(&username, &base_domain);
                    let document = webid::profile_document(&username, &base_domain);
                    let outbox = webid::outbox(&username, &base_domain);
                    let (listed, display_name, last_status_at) = match stores.pod(user_id) {
                        Ok(pod) => {
                            let read = pod.read_store();
                            (
                                brolly_solid::profile::listed_in_directory(
                                    &read, &webid, &document,
                                ),
                                brolly_solid::profile::read(&read, &webid, &document).display_name,
                                brolly_store::collection::count_in(
                                    &read,
                                    &outbox,
                                    &["Create"],
                                    true,
                                )
                                .1,
                            )
                        }
                        Err(_) => (false, String::new(), None),
                    };
                    DirectoryEntry {
                        user_id,
                        username,
                        display_name,
                        listed,
                        last_status_at,
                        created_at: created
                            .format(&time::format_description::well_known::Rfc3339)
                            .unwrap_or_default(),
                    }
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        let built = std::sync::Arc::new(built);
        *self.cached.write().await =
            Some((std::time::Instant::now(), std::sync::Arc::clone(&built)));
        built
    }
}

/// One directory build and when it was made.
type Snapshot = (std::time::Instant, std::sync::Arc<Vec<DirectoryEntry>>);

/// How long a directory snapshot answers before it is rebuilt.
pub const DIRECTORY_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Where every note the server mints lives, under the owner's storage.
const NOTES: &str = "/~/notes/";

/// May `viewer` (`None` for anonymous) read the note at `iri`, which lives in
/// `owner`'s `pod`? `note` is the record the caller already read from there
/// (it decides the two addressing cases), so it is not read twice.
///
/// 1. The owner always may (ADR 0019), as on the pod.
/// 2. A note with no ACL of its own predates ADR 0017 (2026-10-05), which
///    migrated nothing: it inherits the owner-only `/~/` default, so WAC
///    alone would hide every public post made before October. Its
///    addressing decides instead: public or unlisted (any spelling of
///    `as:Public` in `to` or `cc`) is readable by anyone; otherwise only a
///    viewer addressed by actor or WebID. A follower of a pre-October
///    followers-only post was never granted and stays refused, the safe side.
/// 3. Otherwise WAC decides, as `ldp::check` would for the pod's GET.
/// 4. A note addressed publicly whose ACL grants nothing public is read as
///    public: a Solid client wrote `as:Public` or `Public`, which the grant
///    writer once matched only in its full form. The addressing is the
///    author's stated intent; the missing grant was our bug.
pub fn can_read(
    state: &AppState,
    owner: &User,
    pod: &Pod,
    viewer: Option<&User>,
    iri: &str,
    note: &Value,
) -> bool {
    if viewer.is_some_and(|v| v.id == owner.id) {
        return true;
    }
    let base = format!("https://{}.{}", owner.username, state.base_domain);
    let Some(path) = iri.strip_prefix(&base) else {
        return false;
    };
    if !path.starts_with('/') {
        return false;
    }
    let read = pod.read_store();
    // Instance moderation (spec 2026-12-18, M3): a held resource is the
    // owner's alone. No status id points there; this guards a future one.
    if state.instance_moderation && brolly_solid::hold::is_held(&read, &base, path) {
        return false;
    }
    let Ok(acl) = brolly_authz::effective_acl(&read, &base, path) else {
        return false;
    };
    let is_note = path.starts_with(NOTES);
    let addressed_publicly = translate::addressed_publicly_any(note);

    let direct = acl.as_ref().is_some_and(|a| a.direct);
    if is_note && !direct {
        return addressed_publicly || viewer.is_some_and(|v| addresses(state, note, v));
    }

    let agent = match viewer {
        Some(v) => Agent::Authenticated(webid::webid(&v.username, &state.base_domain)),
        None => Agent::Anonymous,
    };
    let granted = acl.is_some_and(|acl| {
        brolly_authz::authorize(&read, &acl, &agent, AccessMode::Read).unwrap_or(false)
    });
    granted || (is_note && addressed_publicly)
}

/// Does `note` address `viewer` by name: their actor IRI or their WebID in
/// `to` or `cc`?
fn addresses(state: &AppState, note: &Value, viewer: &User) -> bool {
    let actor = webid::actor(&viewer.username, &state.base_domain);
    let webid = webid::webid(&viewer.username, &state.base_domain);
    ["to", "cc"].iter().any(|field| match note.get(*field) {
        Some(Value::String(s)) => *s == actor || *s == webid,
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s == actor || s == webid),
        _ => false,
    })
}

// --- the member's settings documents (spec T11, T13) ----------------------------

use brolly_mastodon::settings::{self, MastodonSettings, Moderation};
use brolly_store::resources::{Content, PodRead, PodWrite};

/// Now, as an RFC 3339 stamp at the fixed width settings compare by.
pub fn now_stamp() -> String {
    crate::outbox::edge_now()
}

/// Every quad in one document's graph.
fn document_quads(store: &impl PodRead, doc: &str) -> Vec<oxigraph_model::Quad> {
    use oxigraph_model::{GraphNameRef, NamedNodeRef};
    store
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(doc))),
        )
        .filter_map(Result::ok)
        .collect()
}

/// A member's blocks, mutes and domain blocks, as of `now` (a mute that has
/// expired reads as absent). A missing document is none.
pub fn moderation(store: &impl PodRead, root: &str, now: &str) -> Moderation {
    let doc = settings::moderation_document(root);
    settings::read_moderation(document_quads(store, &doc).into_iter(), &doc, now)
}

/// Replace the moderation document whole, inside the caller's write, and
/// register it in the private type index the first time.
pub fn write_moderation(
    w: &mut PodWrite<'_>,
    root: &str,
    moderation: &Moderation,
) -> Result<(), brolly_store::StoreError> {
    let doc = settings::moderation_document(root);
    let quads = settings::encode_moderation(moderation, &doc);
    w.put(&doc, Content::Rdf(&quads))?;
    brolly_store::type_index::register(
        w,
        root,
        brolly_domain::vocab::BROLLY_MODERATION_SETTINGS,
        &doc,
        "mastodon-moderation",
    )
}

/// A member's Mastodon settings. A missing document is the defaults.
pub fn mastodon_settings(store: &impl PodRead, root: &str) -> MastodonSettings {
    let doc = settings::mastodon_document(root);
    settings::read_mastodon(document_quads(store, &doc).into_iter(), &doc)
}

/// Replace the Mastodon settings document whole, inside the caller's write,
/// and register it the first time.
pub fn write_mastodon_settings(
    w: &mut PodWrite<'_>,
    root: &str,
    settings_doc: &MastodonSettings,
) -> Result<(), brolly_store::StoreError> {
    let doc = settings::mastodon_document(root);
    let quads = settings::encode_mastodon(settings_doc, &doc);
    w.put(&doc, Content::Rdf(&quads))?;
    brolly_store::type_index::register(
        w,
        root,
        brolly_domain::vocab::BROLLY_MASTODON_SETTINGS,
        &doc,
        "mastodon-settings",
    )
}

/// A member's storage root, `https://{u}.{base}/~/`.
pub fn root_of(state: &AppState, user: &User) -> String {
    brolly_identity::routing::storage_root(&user.username, &state.base_domain)
}

// --- rendering with Tier 1 (spec T1, T2, T6) ------------------------------------

use brolly_identity::{db, extract};
use std::collections::{HashMap, HashSet};

/// A status's counts (spec T1), read back by query: favourites and boosts
/// from the owner's inbox, where every `Like` and `Announce` of it lands,
/// and public replies from the replies graph.
pub fn counts_for(state: &AppState, owner: &User, iri: &str) -> translate::Counts {
    let replies = brolly_store::index::reply_count(state.stores.instance(), iri) as u64;
    let Ok(pod) = state.stores.pod(owner.id) else {
        return translate::Counts {
            replies,
            ..Default::default()
        };
    };
    let inbox = webid::inbox(&owner.username, &state.base_domain);
    let read = pod.read_store();
    let count = |kind: &str| brolly_store::collection::by_object(&read, &inbox, &[kind], iri).len();
    translate::Counts {
        replies,
        reblogs: count("Announce") as u64,
        favourites: count("Like") as u64,
    }
}

/// The viewer's own `Like` or `Announce` of `iri`, newest first, from their
/// outbox.
pub fn own_of(state: &AppState, viewer: &User, kind: &str, iri: &str) -> Vec<String> {
    let Ok(pod) = state.stores.pod(viewer.id) else {
        return Vec::new();
    };
    let outbox = webid::outbox(&viewer.username, &state.base_domain);
    brolly_store::collection::by_object(&pod.read_store(), &outbox, &[kind], iri)
        .into_iter()
        .map(|entry| entry.activity)
        .collect()
}

/// The owner of a note or activity IRI under our base domain: an active
/// member, or `None`.
pub async fn owner_of_iri(state: &AppState, iri: &str) -> Option<User> {
    let host = iri.strip_prefix("https://")?.split('/').next()?;
    let username = extract::subdomain_user(host, &state.base_domain)?;
    db::find_by_username(&state.pool, &username)
        .await
        .ok()
        .flatten()
        .filter(User::is_active)
}

/// Renders statuses for one request, with what Tier 1 adds (spec T1, T2,
/// T6), resolving each distinct member once: a timeline page reads each
/// author's profile once, not once per row.
///
/// With the switch off, [`Renderer::status`] is
/// [`crate::mastodon_api::render`] exactly.
pub struct Renderer<'a> {
    state: &'a AppState,
    viewer: Option<User>,
    users: HashMap<String, Option<User>>,
    authors: HashMap<String, Option<translate::Author>>,
    pins: Option<HashSet<String>>,
    /// The viewer's blocks and mutes (spec T11), read once; none without a
    /// viewer or with the switch off.
    moderation: Moderation,
    /// Whether each author blocks the viewer, read lazily, once per author.
    blocked_by: HashMap<String, bool>,
    /// The viewer's Tier 2 state (spec 2026-12-18, T12), read once, lazily.
    tier_2: Option<crate::tier_2::ViewerState>,
    /// The filter context this request renders in (spec T7): `home`,
    /// `public`, `thread`, `account` or `notifications`.
    filter_context: Option<&'static str>,
    /// Whether a `hide` match is still rendered, annotated (a status asked
    /// for by id, spec T7).
    keep_hidden: bool,
    /// Thread roots found this request, by note IRI.
    roots: HashMap<String, String>,
}

impl<'a> Renderer<'a> {
    pub fn new(state: &'a AppState, viewer: Option<&User>) -> Self {
        let moderation = match viewer {
            Some(viewer) if state.mastodon_tier_1 => match state.stores.pod(viewer.id) {
                Ok(pod) => moderation(&pod.read_store(), &root_of(state, viewer), &now_stamp()),
                Err(_) => Moderation::default(),
            },
            _ => Moderation::default(),
        };
        Self {
            state,
            viewer: viewer.cloned(),
            users: HashMap::new(),
            authors: HashMap::new(),
            pins: None,
            moderation,
            blocked_by: HashMap::new(),
            tier_2: None,
            filter_context: None,
            keep_hidden: false,
            roots: HashMap::new(),
        }
    }

    /// Render in a filter context (spec T7).
    pub fn in_context(mut self, context: &'static str) -> Self {
        self.filter_context = Some(context);
        self
    }

    /// Render a `hide` match annotated rather than dropping it (spec T7:
    /// a status asked for by id).
    pub fn keeping_hidden(mut self) -> Self {
        self.keep_hidden = true;
        self
    }

    /// The viewer's filters on a note in this renderer's context (spec
    /// T7): whether one hides it, and the `FilterResult`s. The viewer's own
    /// notes are never filtered.
    async fn filter_outcome(&mut self, note: &Value, iri: &str) -> (bool, Vec<Value>) {
        let Some(context) = self.filter_context else {
            return (false, Vec::new());
        };
        let Some(viewer) = self.viewer.as_ref() else {
            return (false, Vec::new());
        };
        let me = webid::actor(&viewer.username, &self.state.base_domain);
        if note["attributedTo"].as_str() == Some(me.as_str()) {
            return (false, Vec::new());
        }
        let state = self.state;
        let filters = match self.viewer_state() {
            Some(v) if !v.filters.filters.is_empty() => v.filters.clone(),
            _ => return (false, Vec::new()),
        };
        let matched = brolly_mastodon::filter::matching(&filters, context, note, iri, &now_stamp());
        let hide = matched.iter().any(|m| m.filter.action == "hide");
        let mut results = Vec::with_capacity(matched.len());
        for m in &matched {
            results.push(crate::mastodon_filters::result_json(state, m).await);
        }
        (hide, results)
    }

    /// The filter context this renderer was given.
    pub fn filter_context(&self) -> Option<&'static str> {
        self.filter_context
    }

    /// The viewer's Tier 2 state, read once (spec T12); `None` without a
    /// viewer or with Tier 2 off.
    pub fn viewer_state(&mut self) -> Option<&crate::tier_2::ViewerState> {
        if !self.state.mastodon_tier_2 {
            return None;
        }
        let viewer = self.viewer.as_ref()?;
        if self.tier_2.is_none() {
            self.tier_2 = Some(crate::tier_2::ViewerState::load(self.state, viewer));
        }
        self.tier_2.as_ref()
    }

    /// The root of the thread a note is in, once per note per request.
    pub async fn thread_root(&mut self, iri: &str, note: &Value) -> String {
        if let Some(root) = self.roots.get(iri) {
            return root.clone();
        }
        let root = crate::tier_2::thread_root(self.state, iri, note).await;
        self.roots.insert(iri.to_string(), root.clone());
        root
    }

    /// Is the note in a thread the viewer muted (spec T2)? Only looked up
    /// when they muted any.
    pub async fn in_muted_thread(&mut self, iri: &str, note: &Value) -> bool {
        let any = self
            .viewer_state()
            .is_some_and(|v| !v.settings.thread_mutes.is_empty());
        if !any {
            return false;
        }
        let root = self.thread_root(iri, note).await;
        self.viewer_state().is_some_and(|v| v.thread_muted(&root))
    }

    /// The Tier 2 half of a status's context (spec T10, T12), for the viewer.
    async fn tier_2_context(&mut self, note: &Value, context: &mut translate::Context) {
        if !self.state.mastodon_tier_2 {
            return;
        }
        context.tier_2 = true;
        let Some(iri) = note["id"].as_str().map(str::to_string) else {
            return;
        };
        if let Some(viewer) = self.viewer.clone() {
            context.bookmarked = crate::tier_2::bookmarked(self.state, &viewer, &iri);
            context.muted = self.in_muted_thread(&iri, note).await;
        }
        // Polls (spec T4): counted from the author's pod at read.
        if brolly_mastodon::poll::is_question(note)
            && let Some(owner) = self.owner_of(&iri).await
        {
            let viewer = self.viewer.clone();
            context.poll =
                crate::mastodon_polls::poll_for(self.state, viewer.as_ref(), &owner, note);
        }
    }

    /// Does the viewer mute `actor` (spec T11)?
    pub fn muted(&self, actor: &str) -> bool {
        self.moderation.mute_of(actor).is_some()
    }

    /// Does the viewer mute `actor` with their notifications hidden?
    pub fn hides_notifications(&self, actor: &str) -> bool {
        self.moderation
            .mute_of(actor)
            .is_some_and(|mute| mute.hide_notifications)
    }

    /// Is there a block between the viewer and `actor`, either way (spec
    /// T11)? The author's side is read from their pod once per request.
    pub async fn blocked(&mut self, actor: &str) -> bool {
        let Some(viewer) = self.viewer.clone() else {
            return false;
        };
        if !self.state.mastodon_tier_1 {
            return false;
        }
        if self.moderation.blocks(actor) {
            return true;
        }
        if let Some(hit) = self.blocked_by.get(actor) {
            return *hit;
        }
        let me = webid::actor(&viewer.username, &self.state.base_domain);
        let theirs = match crate::mastodon_api::local_username(self.state, actor) {
            Some(username) => match self.user(&username).await {
                Some(author) => author_blocks(self.state, &author, &me),
                None => false,
            },
            None => false,
        };
        self.blocked_by.insert(actor.to_string(), theirs);
        theirs
    }

    /// Hidden from the viewer's timelines: blocked either way, or muted.
    pub async fn hidden_in_timeline(&mut self, actor: &str) -> bool {
        self.muted(actor) || self.blocked(actor).await
    }

    pub fn viewer(&self) -> Option<&User> {
        self.viewer.as_ref()
    }

    pub fn base_domain(&self) -> &str {
        &self.state.base_domain
    }

    /// An active member by username, once per request.
    pub async fn user(&mut self, username: &str) -> Option<User> {
        if let Some(hit) = self.users.get(username) {
            return hit.clone();
        }
        let user = db::find_by_username(&self.state.pool, username)
            .await
            .ok()
            .flatten()
            .filter(User::is_active);
        self.users.insert(username.to_string(), user.clone());
        user
    }

    /// The active member who owns `iri`, by its host.
    pub async fn owner_of(&mut self, iri: &str) -> Option<User> {
        let host = iri.strip_prefix("https://")?.split('/').next()?;
        let username = extract::subdomain_user(host, &self.state.base_domain)?;
        self.user(&username).await
    }

    /// The local, active author behind an actor IRI, once per request.
    pub async fn author(&mut self, actor: &str) -> Option<translate::Author> {
        if let Some(hit) = self.authors.get(actor) {
            return hit.clone();
        }
        let author = match crate::mastodon_api::local_username(self.state, actor) {
            Some(username) => match self.user(&username).await {
                Some(user) => Some(
                    self.seen_by_viewer(crate::mastodon_api::author_for(self.state, &user).await),
                ),
                None => None,
            },
            None => None,
        };
        self.authors.insert(actor.to_string(), author.clone());
        author
    }

    /// The author of a member's own note.
    pub async fn author_of_user(&mut self, user: &User) -> translate::Author {
        let actor = webid::actor(&user.username, &self.state.base_domain);
        if let Some(Some(hit)) = self.authors.get(&actor) {
            return hit.clone();
        }
        let author = self.seen_by_viewer(crate::mastodon_api::author_for(self.state, user).await);
        self.authors.insert(actor, Some(author.clone()));
        author
    }

    /// An account as the viewer sees it: the account itself never reads as
    /// limited (spec 2026-12-18, M6).
    fn seen_by_viewer(&self, mut author: translate::Author) -> translate::Author {
        if self.viewer.as_ref().is_some_and(|v| v.id == author.user_id) {
            author.limited = false;
        }
        author
    }

    fn pinned(&mut self, iri: &str) -> bool {
        let Some(viewer) = self.viewer.as_ref() else {
            return false;
        };
        if self.pins.is_none() {
            let root = root_of(self.state, viewer);
            let pins = match self.state.stores.pod(viewer.id) {
                Ok(pod) => mastodon_settings(&pod.read_store(), &root)
                    .pins
                    .into_iter()
                    .map(|pin| pin.status)
                    .collect(),
                Err(_) => HashSet::new(),
            };
            self.pins = Some(pins);
        }
        self.pins.as_ref().is_some_and(|pins| pins.contains(iri))
    }

    fn flags_for(&mut self, iri: &str, owner: Option<&User>) -> translate::Flags {
        let Some(viewer) = self.viewer.clone() else {
            return translate::Flags::default();
        };
        let pinned = owner.is_some_and(|o| o.id == viewer.id) && self.pinned(iri);
        translate::Flags {
            favourited: !own_of(self.state, &viewer, "Like", iri).is_empty(),
            reblogged: !own_of(self.state, &viewer, "Announce", iri).is_empty(),
            pinned,
        }
    }

    /// The local members a note's `Mention` tags name.
    async fn mentions(&mut self, note: &Value) -> Vec<translate::MentionRef> {
        let hrefs: Vec<String> = note["tag"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|tag| tag["type"] == "Mention")
            .filter_map(|tag| tag["href"].as_str().map(str::to_string))
            .collect();
        let mut mentions = Vec::new();
        for href in hrefs {
            if let Some(username) = crate::mastodon_api::local_username(self.state, &href)
                && let Some(user) = self.user(&username).await
                && !mentions
                    .iter()
                    .any(|m: &translate::MentionRef| m.user_id == user.id)
            {
                mentions.push(translate::MentionRef {
                    user_id: user.id,
                    username: user.username,
                });
            }
        }
        mentions
    }

    /// A note as a Status, as the viewer sees it.
    pub async fn status(&mut self, note: &Value, author: &translate::Author) -> Option<Value> {
        if !self.state.mastodon_tier_1 {
            return crate::mastodon_api::render(self.state, note, author).await;
        }
        let iri = note["id"].as_str()?.to_string();
        let parent_owner = match note["inReplyTo"].as_str() {
            Some(parent) => self.owner_of(parent).await.map(|u| u.id),
            None => None,
        };
        let owner = self.owner_of(&iri).await;
        let counts = owner
            .as_ref()
            .map(|o| counts_for(self.state, o, &iri))
            .unwrap_or_default();
        let flags = self.flags_for(&iri, owner.as_ref());
        let mentions = self.mentions(note).await;
        let mut context = translate::Context {
            parent_owner,
            tier_1: true,
            counts,
            flags,
            mentions,
            ..Default::default()
        };
        self.tier_2_context(note, &mut context).await;
        if self.state.mastodon_tier_2 {
            let (hide, filtered) = self.filter_outcome(note, &iri).await;
            if hide && !self.keep_hidden {
                return None;
            }
            context.filtered = filtered;
        }
        translate::try_status_with(note, author, &self.state.base_domain, &context)
    }

    /// A local note by IRI, if it exists and the viewer may read it (spec
    /// U1), and, with Tier 1, no block stands between them (spec T11's
    /// `visible`).
    pub async fn readable(&mut self, iri: &str) -> Option<(User, Value)> {
        let owner = self.owner_of(iri).await?;
        let pod = self.state.stores.pod(owner.id).ok()?;
        let note = brolly_store::collection::read_record(&pod.read_store(), iri)?;
        if !can_read(self.state, &owner, &pod, self.viewer.as_ref(), iri, &note) {
            return None;
        }
        let actor = webid::actor(&owner.username, &self.state.base_domain);
        if self.blocked(&actor).await {
            return None;
        }
        Some((owner, note))
    }

    /// A boost as a Status (spec T2): its target must exist and be readable
    /// by the viewer, or the boost is skipped.
    pub async fn boost(&mut self, activity: &Value, booster: &translate::Author) -> Option<Value> {
        let target = activity["object"].as_str()?.to_string();
        let (owner, note) = self.readable(&target).await?;
        let author = self.author_of_user(&owner).await;
        let status = self.status(&note, &author).await?;
        translate::boost(activity, booster, status, &self.state.base_domain)
    }

    /// One row of a timeline the viewer's blocks and mutes apply to (spec
    /// T11): hidden when its author, or a boost's original author, is
    /// blocked either way or muted.
    pub async fn timeline_row(&mut self, row: &brolly_mastodon::timeline::Row) -> Option<Value> {
        if self.state.mastodon_tier_1 && self.viewer.is_some() {
            if self.hidden_in_timeline(&row.author_actor).await {
                return None;
            }
            let original = match &row.boost_of {
                Some(target) => self.owner_of(target).await,
                None => None,
            };
            if let Some(owner) = original {
                let actor = webid::actor(&owner.username, &self.state.base_domain);
                if self.muted(&actor) {
                    return None;
                }
            }
        }
        self.row(row).await
    }

    /// One timeline row as a Status: a note or, with Tier 1, a boost.
    pub async fn row(&mut self, row: &brolly_mastodon::timeline::Row) -> Option<Value> {
        let author = self.author(&row.author_actor).await?;
        if row.boost_of.is_some() {
            return self.boost(&row.activity, &author).await;
        }
        self.status(&row.note, &author).await
    }
}

/// The active local members `text` mentions (spec T6): one query for every
/// candidate written in the local form.
pub async fn resolve_mentions(
    state: &AppState,
    text: &str,
) -> Vec<brolly_mastodon::mention::LocalMention> {
    let mut names: Vec<String> = brolly_mastodon::mention::scan(text)
        .mentions
        .into_iter()
        .filter(|c| c.is_local_form(&state.base_domain))
        .map(|c| c.username)
        .collect();
    names.sort();
    names.dedup();
    if names.is_empty() {
        return Vec::new();
    }
    sqlx::query_as::<_, (String,)>(
        "SELECT username FROM users WHERE username = ANY($1) AND status = 'active'",
    )
    .bind(&names)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(username,)| brolly_mastodon::mention::LocalMention {
        actor: webid::actor(&username, &state.base_domain),
        username,
    })
    .collect()
}

// --- the reply index cutover (spec T5, T15) -------------------------------------

/// The `to`/`cc` entries of a note, as the reply index records them.
fn audience_of(note: &Value) -> Vec<String> {
    ["to", "cc"]
        .iter()
        .flat_map(|field| match note.get(*field) {
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// Record a reply pointer for every reply in every active member's outbox,
/// once (spec T5): a no-op returning 0 when the marker says it was built.
/// Idempotent, so a crash part way reruns cleanly.
pub async fn backfill_replies(state: &AppState) -> Result<usize, String> {
    let instance = state.stores.instance();
    if brolly_store::index::backfill_marker(instance).is_some() {
        return Ok(0);
    }
    let members: Vec<(uuid::Uuid, String)> =
        sqlx::query_as("SELECT id, username FROM users WHERE status = 'active'")
            .fetch_all(&state.pool)
            .await
            .map_err(|e| e.to_string())?;
    let stores = std::sync::Arc::clone(&state.stores);
    let base_domain = state.base_domain.clone();
    let recorded = tokio::task::spawn_blocking(move || -> Result<usize, String> {
        let instance = stores.instance();
        let mut recorded = 0;
        for (id, username) in members {
            let Ok(pod) = stores.pod(id) else { continue };
            let outbox = webid::outbox(&username, &base_domain);
            let replies: Vec<(String, String, Vec<String>)> = {
                let read = pod.read_store();
                brolly_store::collection::timeline(&read, &outbox, &["Create"], usize::MAX, None)
                    .into_iter()
                    .filter_map(|entry| {
                        let activity =
                            brolly_store::collection::read_record(&read, &entry.activity)?;
                        let note = activity.get("object").filter(|o| o.is_object())?;
                        let id = note["id"].as_str()?.to_string();
                        let parent = note["inReplyTo"].as_str()?.to_string();
                        Some((id, parent, audience_of(note)))
                    })
                    .collect()
            };
            for (reply, parent, audience) in replies {
                brolly_store::index::record_reply(instance, &reply, &parent, &audience)
                    .map_err(|e| e.to_string())?;
                recorded += 1;
            }
        }
        brolly_store::index::set_backfill_marker(instance, &now_stamp())
            .map_err(|e| e.to_string())?;
        Ok(recorded)
    })
    .await
    .map_err(|e| e.to_string())??;
    tracing::info!(recorded, "the reply index was built");
    Ok(recorded)
}

/// Forget the backfill marker (spec T15): replies composed while the switch
/// is off are not indexed, so the next start with it on rebuilds.
pub fn forget_backfill_marker(state: &AppState) {
    if let Err(error) = brolly_store::index::clear_backfill_marker(state.stores.instance()) {
        tracing::error!(%error, "could not clear the reply index marker");
    }
}

// --- blocks (spec T11) ------------------------------------------------------------

/// Does `author`'s moderation document block `actor`?
pub fn author_blocks(state: &AppState, author: &User, actor: &str) -> bool {
    match state.stores.pod(author.id) {
        Ok(pod) => {
            moderation(&pod.read_store(), &root_of(state, author), &now_stamp()).blocks(actor)
        }
        Err(_) => false,
    }
}

/// Is there a block between a local `member` and `actor`, either way? The
/// member's document, then, when `actor` is a local member, theirs.
pub async fn blocks_between(state: &AppState, member: &User, actor: &str) -> bool {
    if author_blocks(state, member, actor) {
        return true;
    }
    let Some(username) = crate::mastodon_api::local_username(state, actor) else {
        return false;
    };
    let Ok(Some(other)) = db::find_by_username(&state.pool, &username).await else {
        return false;
    };
    author_blocks(
        state,
        &other,
        &webid::actor(&member.username, &state.base_domain),
    )
}
