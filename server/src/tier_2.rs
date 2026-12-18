//! Mastodon Tier 2 (spec 2026-12-18, "Mastodon Tiers 2–3"): bookmarks,
//! edits, polls, lists, filters, followed and featured tags, endorsements,
//! account notes, thread mutes, follow options and scheduled statuses.
//!
//! The switch, and the viewer's Tier 2 state ([`ViewerState`]): what every
//! render, list and stream reads once per request from the member's pod.

/// Mastodon Tier 2 (spec 2026-12-18): bookmarks, edits, polls, lists,
/// filters, followed and featured tags, endorsements, notes, thread mutes,
/// follow options, scheduled statuses. Only main.rs reads it, into
/// AppState::mastodon_tier_2, and only together with MASTODON_TIER_1.
pub const MASTODON_TIER_2: bool = false;

use axum::http::StatusCode;
use axum::response::Response;
use brolly_activitypub::follows::{self, FollowOptions, Role};
use brolly_identity::db::User;
use brolly_identity::webid;
use brolly_mastodon::settings::{self, Featured, Filters, Lists, MastodonSettings};
use brolly_store::StoreError;
use brolly_store::resources::{Content, PodRead, PodWrite};
use std::collections::HashMap;

use crate::AppState;
use crate::mastodon_api::error;
use crate::social;

/// The first 16 hex digits of the SHA-256 of `iri`: the key of an entry
/// about one account or one poll (`#note-{h}`, `#endorse-{h}`, `#vote-{h}`).
pub fn short_hash(iri: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(iri.as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Every quad in one document's graph.
fn quads_of(store: &impl PodRead, doc: &str) -> Vec<oxigraph_model::Quad> {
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

/// A member's lists. A missing document is none.
pub fn lists(store: &impl PodRead, root: &str) -> Lists {
    let doc = settings::lists_document(root);
    settings::read_lists(quads_of(store, &doc).into_iter(), &doc)
}

/// A member's filters. A missing document is none.
pub fn filters(store: &impl PodRead, root: &str) -> Filters {
    let doc = settings::filters_document(root);
    settings::read_filters(quads_of(store, &doc).into_iter(), &doc)
}

/// A member's featured tags and endorsements. A missing document is none.
pub fn featured(store: &impl PodRead, root: &str) -> Featured {
    let doc = settings::featured_document(root);
    settings::read_featured(quads_of(store, &doc).into_iter(), &doc)
}

/// Replace the lists document, registering it the first time.
pub fn write_lists(w: &mut PodWrite<'_>, root: &str, lists: &Lists) -> Result<(), StoreError> {
    let doc = settings::lists_document(root);
    w.put(&doc, Content::Rdf(&settings::encode_lists(lists, &doc)))?;
    brolly_store::type_index::register(
        w,
        root,
        brolly_domain::vocab::BROLLY_MASTODON_LISTS,
        &doc,
        "mastodon-lists",
    )
}

/// Drop `actor` from every one of the member's lists (spec T5: an unfollow
/// or a block leaves no list holding them), inside the caller's write.
/// Whether any list changed.
pub fn drop_from_lists(w: &mut PodWrite<'_>, root: &str, actor: &str) -> Result<bool, StoreError> {
    let mut held = lists(&*w, root);
    let mut changed = false;
    for list in &mut held.lists {
        let before = list.members.len();
        list.members.retain(|m| m != actor);
        changed |= list.members.len() != before;
    }
    if changed {
        write_lists(w, root, &held)?;
    }
    Ok(changed)
}

/// Replace the filters document, registering it the first time.
pub fn write_filters(
    w: &mut PodWrite<'_>,
    root: &str,
    filters: &Filters,
) -> Result<(), StoreError> {
    let doc = settings::filters_document(root);
    w.put(&doc, Content::Rdf(&settings::encode_filters(filters, &doc)))?;
    brolly_store::type_index::register(
        w,
        root,
        brolly_domain::vocab::BROLLY_MASTODON_FILTERS,
        &doc,
        "mastodon-filters",
    )
}

/// Replace the public featured document (spec D8): owner full, anyone read,
/// so a private settings document never needs a public ACL.
pub fn write_featured(
    w: &mut PodWrite<'_>,
    root: &str,
    owner_webid: &str,
    featured: &Featured,
) -> Result<(), StoreError> {
    let doc = settings::featured_document(root);
    w.put(
        &doc,
        Content::Rdf(&settings::encode_featured(featured, &doc)),
    )?;
    crate::outbox::write_acl(
        w,
        &doc,
        owner_webid,
        &[brolly_mastodon::compose::ReadGrant::Public],
    )?;
    brolly_store::type_index::register(
        w,
        root,
        brolly_domain::vocab::BROLLY_FEATURED_ON_PROFILE,
        &doc,
        "mastodon-featured",
    )
}

/// The refusal for a pod write that failed (spec T16).
pub fn failed() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Try again.",
    )
}

/// What a change closure may answer: the value, or a refusal that aborts
/// the write.
pub type Change<T> = Result<T, Response>;

/// Run `change` on one document under the member's pod lock, writing it
/// back only when it changed. A refusal from `change` writes nothing.
#[allow(clippy::result_large_err)]
fn update_doc<D: Clone + PartialEq, T>(
    state: &AppState,
    user: &User,
    read: impl Fn(&PodWrite<'_>, &str) -> D,
    write: impl Fn(&mut PodWrite<'_>, &str, &D) -> Result<(), StoreError>,
    change: impl FnOnce(&mut D) -> Change<T>,
) -> Result<T, Response> {
    let pod = state.stores.pod(user.id).map_err(|_| failed())?;
    let root = social::root_of(state, user);
    let mut refused = None;
    let out = pod.write(|w| {
        let mut doc = read(w, &root);
        let before = doc.clone();
        match change(&mut doc) {
            Ok(out) => {
                if doc != before {
                    write(w, &root, &doc)?;
                }
                Ok(Some(out))
            }
            Err(refusal) => {
                refused = Some(refusal);
                Ok(None)
            }
        }
    });
    match out {
        Ok(Some(out)) => Ok(out),
        Ok(None) => Err(refused.unwrap_or_else(failed)),
        Err(e) => {
            tracing::error!(error = %e, "a Tier 2 settings write failed");
            Err(failed())
        }
    }
}

/// Change the member's Mastodon settings document (Tier 1's, with Tier 2's
/// entry kinds).
#[allow(clippy::result_large_err)]
pub fn update_settings<T>(
    state: &AppState,
    user: &User,
    change: impl FnOnce(&mut MastodonSettings) -> Change<T>,
) -> Result<T, Response> {
    update_doc(
        state,
        user,
        |w, root| social::mastodon_settings(w, root),
        social::write_mastodon_settings,
        change,
    )
}

/// Change the member's lists.
#[allow(clippy::result_large_err)]
pub fn update_lists<T>(
    state: &AppState,
    user: &User,
    change: impl FnOnce(&mut Lists) -> Change<T>,
) -> Result<T, Response> {
    update_doc(state, user, |w, root| lists(w, root), write_lists, change)
}

/// Change the member's filters.
#[allow(clippy::result_large_err)]
pub fn update_filters<T>(
    state: &AppState,
    user: &User,
    change: impl FnOnce(&mut Filters) -> Change<T>,
) -> Result<T, Response> {
    update_doc(
        state,
        user,
        |w, root| filters(w, root),
        write_filters,
        change,
    )
}

/// Change the member's public featured document.
#[allow(clippy::result_large_err)]
pub fn update_featured<T>(
    state: &AppState,
    user: &User,
    change: impl FnOnce(&mut Featured) -> Change<T>,
) -> Result<T, Response> {
    let owner = webid::webid(&user.username, &state.base_domain);
    update_doc(
        state,
        user,
        |w, root| featured(w, root),
        |w, root, d| write_featured(w, root, &owner, d),
        change,
    )
}

/// The viewer's Tier 2 state (spec T12), read in one pod read per request:
/// their filters, thread mutes, followed tags, notes and votes, lists, and
/// the options on each follow.
#[derive(Debug, Clone, Default)]
pub struct ViewerState {
    pub settings: MastodonSettings,
    pub lists: Lists,
    pub filters: Filters,
    /// Options by followed actor IRI; absent means the defaults.
    pub follow_options: HashMap<String, FollowOptions>,
    /// Everyone the viewer follows.
    pub following: Vec<String>,
}

impl ViewerState {
    /// Read the viewer's state from their pod. A pod that can't be opened
    /// reads as none.
    pub fn load(state: &AppState, viewer: &User) -> ViewerState {
        let Ok(pod) = state.stores.pod(viewer.id) else {
            return ViewerState::default();
        };
        let read = pod.read_store();
        let root = social::root_of(state, viewer);
        let me = webid::actor(&viewer.username, &state.base_domain);
        let following: Vec<String> = follows::edges(&read, &me, Role::Following)
            .into_iter()
            .map(|e| e.actor)
            .collect();
        let follow_options = following
            .iter()
            .map(|actor| (actor.clone(), follows::options(&read, &me, actor)))
            .filter(|(_, o)| *o != FollowOptions::default())
            .collect();
        ViewerState {
            settings: social::mastodon_settings(&read, &root),
            lists: lists(&read, &root),
            filters: filters(&read, &root),
            follow_options,
            following,
        }
    }

    /// The options on the viewer's follow of `actor`.
    pub fn options_for(&self, actor: &str) -> FollowOptions {
        self.follow_options.get(actor).cloned().unwrap_or_default()
    }

    /// Does the viewer follow `actor`?
    pub fn follows(&self, actor: &str) -> bool {
        self.following.iter().any(|a| a == actor)
    }

    /// Is the thread rooted at `root_iri` muted?
    pub fn thread_muted(&self, root_iri: &str) -> bool {
        self.settings
            .thread_mutes
            .iter()
            .any(|m| m.status == root_iri)
    }

    /// Is `actor` a member of any exclusive list (spec T5)?
    pub fn in_exclusive_list(&self, actor: &str) -> bool {
        self.lists
            .lists
            .iter()
            .any(|l| l.exclusive && l.members.iter().any(|m| m == actor))
    }
}

/// How many `inReplyTo` hops a thread root is looked for through (spec T2).
pub const MAX_THREAD_HOPS: usize = 64;

/// The root of the thread `iri` (a local note) is in, following
/// `inReplyTo` up through local notes, at most [`MAX_THREAD_HOPS`]: the IRI
/// of the highest note found.
pub async fn thread_root(state: &AppState, iri: &str, note: &serde_json::Value) -> String {
    let mut root = iri.to_string();
    let mut parent = note["inReplyTo"].as_str().map(str::to_string);
    for _ in 0..MAX_THREAD_HOPS {
        let Some(up) = parent.take() else { break };
        root = up.clone();
        match crate::mastodon_api::fetch_note(state, &up).await {
            Some(next) => parent = next["inReplyTo"].as_str().map(str::to_string),
            None => break,
        }
    }
    root
}

// --- bookmarks (spec T1) ------------------------------------------------------------

/// Where a member's bookmarks live.
pub fn bookmarks_container(state: &AppState, user: &User) -> String {
    format!("{}bookmarks/", social::root_of(state, user))
}

/// The viewer's bookmark resources of `note`, by a pattern lookup on
/// `brolly:status` (no listing).
pub fn bookmarks_of(store: &impl PodRead, container: &str, note: &str) -> Vec<String> {
    use oxigraph_model::{NamedNodeRef, TermRef};
    store
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked(
                brolly_domain::vocab::BROLLY_STATUS,
            )),
            Some(TermRef::NamedNode(NamedNodeRef::new_unchecked(note))),
            None,
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.graph_name {
            oxigraph_model::GraphName::NamedNode(g) => Some(g.as_str().to_string()),
            _ => None,
        })
        .filter(|g| g.starts_with(container))
        .collect()
}

/// Has the viewer bookmarked `note`?
pub fn bookmarked(state: &AppState, viewer: &User, note: &str) -> bool {
    match state.stores.pod(viewer.id) {
        Ok(pod) => {
            !bookmarks_of(&pod.read_store(), &bookmarks_container(state, viewer), note).is_empty()
        }
        Err(_) => false,
    }
}

/// Tier 2's Relationship fields (spec T10): `note`, `showing_reblogs`,
/// `notifying`, `languages` and `endorsed`, from the viewer's pod.
pub fn relationship_fields(
    state: &AppState,
    viewer: &User,
    pod: &brolly_store::resources::Pod,
    other: &User,
    following: bool,
    answer: &mut serde_json::Value,
) {
    let read = pod.read_store();
    let root = social::root_of(state, viewer);
    let me = webid::actor(&viewer.username, &state.base_domain);
    let them = webid::actor(&other.username, &state.base_domain);
    let settings = social::mastodon_settings(&read, &root);
    if let Some(note) = settings.notes.iter().find(|n| n.agent == them) {
        answer["note"] = serde_json::json!(note.comment);
    }
    if following {
        let options = follows::options(&read, &me, &them);
        answer["showing_reblogs"] = serde_json::json!(options.show_reblogs);
        answer["notifying"] = serde_json::json!(options.notify);
        answer["languages"] = if options.languages.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::json!(options.languages)
        };
    }
    let endorsed = featured(&read, &root)
        .endorsements
        .iter()
        .any(|e| e.agent == them);
    answer["endorsed"] = serde_json::json!(endorsed);
}

/// The notification kinds a thread mute silences (spec T2).
const THREAD_KINDS: [&str; 6] = ["mention", "favourite", "reblog", "poll", "update", "status"];

/// `entries` without the ones about a status in a thread the member muted
/// (spec T2). The root is looked up per status, cached per call.
pub(crate) async fn drop_muted_threads(
    state: &AppState,
    user: &User,
    entries: Vec<crate::mastodon_api::Notification>,
) -> Vec<crate::mastodon_api::Notification> {
    let mutes: Vec<String> = match state.stores.pod(user.id) {
        Ok(pod) => social::mastodon_settings(&pod.read_store(), &social::root_of(state, user))
            .thread_mutes
            .into_iter()
            .map(|m| m.status)
            .collect(),
        Err(_) => return entries,
    };
    if mutes.is_empty() {
        return entries;
    }
    let mut roots: HashMap<String, String> = HashMap::new();
    let mut kept = Vec::with_capacity(entries.len());
    for notification in entries {
        if let Some(status) = notification.status.as_deref()
            && THREAD_KINDS.contains(&notification.kind)
        {
            let root = match roots.get(status) {
                Some(root) => root.clone(),
                None => {
                    let root = match crate::mastodon_api::fetch_note(state, status).await {
                        Some(note) => thread_root(state, status, &note).await,
                        None => status.to_string(),
                    };
                    roots.insert(status.to_string(), root.clone());
                    root
                }
            };
            if mutes.contains(&root) {
                continue;
            }
        }
        kept.push(notification);
    }
    kept
}

/// Drop the notifications whose status a `hide` filter in the
/// `notifications` context matches (spec T7), so the list, by id, the
/// unread count, streaming and push agree. The viewer's own statuses are
/// never filtered.
pub(crate) async fn drop_filtered(
    state: &AppState,
    user: &User,
    entries: Vec<crate::mastodon_api::Notification>,
) -> Vec<crate::mastodon_api::Notification> {
    let filters = match state.stores.pod(user.id) {
        Ok(pod) => filters(&pod.read_store(), &social::root_of(state, user)),
        Err(_) => return entries,
    };
    let hiding = filters
        .filters
        .iter()
        .any(|f| f.action == "hide" && f.context.iter().any(|c| c == "notifications"));
    if !hiding {
        return entries;
    }
    let me = webid::actor(&user.username, &state.base_domain);
    let now = social::now_stamp();
    let mut hidden: HashMap<String, bool> = HashMap::new();
    let mut kept = Vec::with_capacity(entries.len());
    for notification in entries {
        if let Some(status) = notification.status.as_deref() {
            let hide = match hidden.get(status) {
                Some(hide) => *hide,
                None => {
                    let hide = match crate::mastodon_api::fetch_note(state, status).await {
                        Some(note) if note["attributedTo"].as_str() != Some(me.as_str()) => {
                            brolly_mastodon::filter::matching(
                                &filters,
                                "notifications",
                                &note,
                                status,
                                &now,
                            )
                            .iter()
                            .any(|m| m.filter.action == "hide")
                        }
                        _ => false,
                    };
                    hidden.insert(status.to_string(), hide);
                    hide
                }
            };
            if hide {
                continue;
            }
        }
        kept.push(notification);
    }
    kept
}

/// A follow's options from the request body (spec T2): `reblogs` (default
/// true), `notify` (default false), `languages[]`. Form or JSON.
pub fn follow_options_from(headers: &axum::http::HeaderMap, body: &[u8]) -> FollowOptions {
    let json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|c| c.contains("json"));
    let truthy = |v: &str| matches!(v, "true" | "1" | "on");
    if json {
        let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let flag = |name: &str, default: bool| match &value[name] {
            serde_json::Value::Bool(b) => *b,
            serde_json::Value::String(s) => truthy(s),
            _ => default,
        };
        let mut languages: Vec<String> = value["languages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l.as_str().map(str::to_string))
            .collect();
        languages.sort();
        languages.dedup();
        return FollowOptions {
            show_reblogs: flag("reblogs", true),
            notify: flag("notify", false),
            languages,
        };
    }
    let text = std::str::from_utf8(body).ok();
    let one = |name: &str| crate::mastodon_api::repeated(text, name).into_iter().next();
    let mut languages = crate::mastodon_api::repeated(text, "languages");
    languages.retain(|l| !l.is_empty());
    languages.sort();
    languages.dedup();
    FollowOptions {
        show_reblogs: one("reblogs").is_none_or(|v| truthy(&v)),
        notify: one("notify").is_some_and(|v| truthy(&v)),
        languages,
    }
}

/// Does home keep this row, under the viewer's follow options and
/// exclusive lists (spec T2, T5)?
pub fn home_keeps(viewer: &ViewerState, row: &brolly_mastodon::timeline::Row) -> bool {
    if viewer.in_exclusive_list(&row.author_actor) {
        return false;
    }
    let options = viewer.options_for(&row.author_actor);
    if row.boost_of.is_some() {
        return options.show_reblogs;
    }
    language_kept(&options, &row.note)
}

/// Is `note` in one of the follow's languages (or the list empty, or the
/// note without a language)?
pub fn language_kept(options: &FollowOptions, note: &serde_json::Value) -> bool {
    if options.languages.is_empty() {
        return true;
    }
    match brolly_mastodon::translate::note_language(note) {
        Some(language) => options.languages.contains(&language),
        None => true,
    }
}
