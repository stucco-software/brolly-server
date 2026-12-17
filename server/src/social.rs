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
    cached: std::sync::Arc<
        tokio::sync::RwLock<Option<(std::time::Instant, std::sync::Arc<Vec<DirectoryEntry>>)>>,
    >,
    rebuilding: std::sync::Arc<tokio::sync::Mutex<()>>,
}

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
