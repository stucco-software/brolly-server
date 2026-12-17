//! Who may read a note, for the Mastodon surface (Tier 1, U1).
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
