//! One profile (stage 4c, part e): the WebID's name and bio are the
//! profile, and Bluesky's `app.bsky.actor.profile/self` is their projection
//! (`docs/specs/2026-12-15-one-profile.md`).
//!
//! Dormant behind [`PROFILE_SYNC`]: with it off the server behaves exactly
//! as before, and the pending table the migration fills is never read.

/// The one switch production flips (P7). As with
/// [`crate::record_write::ONE_WRITE_PATH`], only `main.rs` reads it, into
/// [`crate::AppState::profile_sync`]; everything else reads the field, so
/// the test harnesses can run either way (`BROLLY_TEST_PROFILE_SYNC=1`).
pub const PROFILE_SYNC: bool = true;

use brolly_atproto::blocks::PodBlocks;
use brolly_atproto::head;
use brolly_atproto::profile::{self as bsky, Field, Projected};
use brolly_atproto::profile_pending;
use brolly_atproto::record::Validate;
use brolly_atproto::repo::{PlannedWrite, RecordSwap, RepoError};
use brolly_atproto::state as repo_state;
use brolly_identity::db::{DbError, User};
use brolly_identity::webid;
use brolly_solid::profile::{Media, Profile};
use brolly_store::resources::Pod;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use crate::AppState;
use crate::xrpc::{self, Built, BuiltError, Current, ProjectedMedia, Seen};

/// How a publish ended, when nothing refused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Published {
    /// The record already said what the WebID says.
    Unchanged,
    Written,
    /// No repo row, or no signing key. The pending row is deleted.
    NoRepo,
    /// The member is dirty; the repair goes first. Marked again.
    Deferred,
}

/// Why a publish did not land. Marked again either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// The record no longer validates (`InvalidRecord`): no retry fixes it.
    Invalid(String),
    /// Anything else.
    Failed(String),
}

/// Who is publishing: a caller after an edit, or the recovery pass after it
/// has healed (SPEC CONFLICT 3). Only the pass clears a heal row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum By {
    Caller,
    Pass,
}

/// Publish after a caller's edit: never clears a heal row ([`publish_by`]).
pub async fn publish(state: &AppState, user: &User) -> Result<Published, SyncError> {
    publish_by(state, user, By::Caller).await
}

/// Publish `user`'s WebID name and bio to `profile/self` (P2), and keep
/// the pending books: an unchanged or written record clears the row if it
/// is still the mark this publish saw (and, for a caller, not a heal row:
/// only the pass, which has healed, clears one); no repo deletes
/// it; anything else marks the member again, so a failure never leaves an
/// edit unrecorded.
pub(crate) async fn publish_by(
    state: &AppState,
    user: &User,
    by: By,
) -> Result<Published, SyncError> {
    match xrpc::commit_built(state, user, build).await {
        Ok(Built::Unchanged(seen)) => {
            clear(state, user, seen, by).await;
            Ok(Published::Unchanged)
        }
        Ok(Built::Written(seen)) => {
            clear(state, user, seen, by).await;
            Ok(Published::Written)
        }
        Ok(Built::Deferred) => {
            mark_again(state, user).await;
            Ok(Published::Deferred)
        }
        Err(BuiltError::NoRepo) => {
            if let Err(e) = profile_pending::delete(&state.pool, user.id).await {
                tracing::warn!(error = %e, user = %user.id, username = %user.username, "a member with no repo kept their pending profile row");
            }
            Ok(Published::NoRepo)
        }
        Err(BuiltError::Invalid(why)) => {
            mark_again(state, user).await;
            Err(SyncError::Invalid(why))
        }
        Err(BuiltError::Failed(why)) => {
            mark_again(state, user).await;
            Err(SyncError::Failed(why))
        }
    }
}

/// What a caller found before its pod write (P2's callers, step 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ensured {
    /// One profile is off: nothing was touched, and nothing will be.
    Off,
    /// The member has no repo, so there is no Bluesky profile to publish
    /// to: nothing was touched, and nothing will be. (`publish`'s own
    /// `NoRepo` stays the fallback for a repo that goes in between.)
    NoRepo,
    /// This caller's insert made the row, at this `marked_at`.
    Created(OffsetDateTime),
    /// A row was there already: a heal row, an earlier failed publish, or
    /// another edit in flight. It is left for its owner or the pass.
    Existing,
}

/// Before a pod write that may change the WebID's name or bio: make sure a
/// pending row exists, unless the member has no repo. An error refuses the
/// edit with a 500 before anything is written, as a failed dirty mark does.
pub async fn before_edit(state: &AppState, user: &User) -> Result<Ensured, DbError> {
    if !state.profile_sync {
        return Ok(Ensured::Off);
    }
    if repo_state::load(&state.pool, user.id).await?.is_none() {
        return Ok(Ensured::NoRepo);
    }
    Ok(match profile_pending::ensure(&state.pool, user.id).await? {
        Some(at) => Ensured::Created(at),
        None => Ensured::Existing,
    })
}

/// How a caller wrote the WebID, which decides what its mark does to a
/// heal row (P6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wrote {
    /// Through `profile::write`, which replaces every field it manages (the
    /// dashboard, `update_credentials`): one value per field after, so the
    /// mark drops `heal` ([`profile_pending::mark_healed`]).
    Replaced,
    /// A Solid PUT or PATCH of the profile graph, which can leave several
    /// values for a field: the mark keeps `heal`.
    Graph,
}

/// Whether an edit changed what Bluesky shows of the WebID: the name, the
/// bio, or (stage 4d, P8) a profile picture's target.
pub fn changed(before: (&Profile, &Media), after: (&Profile, &Media)) -> bool {
    before.0.display_name != after.0.display_name
        || before.0.bio != after.0.bio
        || before.1 != after.1
}

/// After the pod write stands (P2's callers, step 3). A change marks the
/// member again (dropping `heal` for a [`Wrote::Replaced`] write) and
/// starts `publish` in a detached task, so a client disconnecting can't
/// cancel it; `true` then. No change gives up the row only if this caller
/// made it. A failed mark is logged: the edit then reaches Bluesky only if
/// its own publish succeeds.
pub async fn after_edit(
    state: &AppState,
    user: &User,
    ensured: Ensured,
    wrote: Wrote,
    before: (&Profile, &Media),
    after: (&Profile, &Media),
) -> bool {
    if matches!(ensured, Ensured::Off | Ensured::NoRepo) {
        return false;
    }
    // With media off a picture change is no change: today's comparison.
    let none = Media::default();
    let (before, after) = if state.media_sync {
        (before, after)
    } else {
        ((before.0, &none), (after.0, &none))
    };
    if !changed(before, after) {
        abandon(state, user, ensured).await;
        return false;
    }
    let marked = match wrote {
        Wrote::Replaced => profile_pending::mark_healed(&state.pool, user.id).await,
        Wrote::Graph => profile_pending::mark(&state.pool, user.id).await,
    };
    if let Err(e) = marked {
        tracing::error!(error = %e, user = %user.id, username = %user.username, "marking a profile edit pending failed; it reaches Bluesky only if its own publish succeeds");
    }
    let (state, user) = (state.clone(), user.clone());
    tokio::spawn(async move {
        if let Err(e) = publish(&state, &user).await {
            tracing::warn!(error = ?e, user = %user.id, username = %user.username, "publishing a profile edit to Bluesky failed; the recovery pass retries it");
        }
    });
    true
}

/// Publish again without an edit of the WebID itself (stage 4d, P8): a
/// Solid write changed a current profile picture's bytes or ACL. Marks the
/// member pending and starts `publish` detached, as [`after_edit`] does
/// after a change. With one profile off, or no repo, nothing.
pub async fn republish(state: &AppState, user: &User) {
    match before_edit(state, user).await {
        Ok(Ensured::Off | Ensured::NoRepo) => return,
        Ok(_) => {}
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "a profile picture's change could not be marked pending; it reaches Bluesky with the member's next edit");
            return;
        }
    }
    if let Err(e) = profile_pending::mark(&state.pool, user.id).await {
        tracing::error!(error = %e, user = %user.id, username = %user.username, "marking a profile picture's change pending failed; it reaches Bluesky only if its own publish succeeds");
    }
    let (state, user) = (state.clone(), user.clone());
    tokio::spawn(async move {
        if let Err(e) = publish(&state, &user).await {
            tracing::warn!(error = ?e, user = %user.id, username = %user.username, "publishing a profile picture's change to Bluesky failed; the recovery pass retries it");
        }
    });
}

/// An edit that changed nothing, or whose pod write failed: delete the row
/// only if this caller made it, and only as it made it.
pub async fn abandon(state: &AppState, user: &User, ensured: Ensured) {
    if let Ensured::Created(at) = ensured
        && let Err(e) = profile_pending::clear_seen(&state.pool, user.id, at).await
    {
        tracing::warn!(error = %e, user = %user.id, "an unchanged profile edit's pending row was not deleted; the pass publishes nothing and clears it");
    }
}

/// A publish's clear: only the mark it saw, and a heal row only by the
/// pass. No row when the WebID was read: nothing to clear, and a row made
/// since must survive.
async fn clear(state: &AppState, user: &User, seen: Seen, by: By) {
    let Some(seen) = seen else {
        return;
    };
    let cleared = match by {
        By::Caller => profile_pending::clear_seen(&state.pool, user.id, seen).await,
        By::Pass => profile_pending::clear_healed(&state.pool, user.id, seen).await,
    };
    if let Err(e) = cleared {
        tracing::warn!(error = %e, user = %user.id, username = %user.username, "a published profile's pending row was not cleared; the pass will");
    }
}

async fn mark_again(state: &AppState, user: &User) {
    if let Err(e) = profile_pending::mark(&state.pool, user.id).await {
        tracing::error!(error = %e, user = %user.id, username = %user.username, "a profile that was not published could not be marked pending; it reaches Bluesky with the member's next edit");
    }
}

/// The one-time heal for a migrated member (P6), under their lock, as its
/// own pod write. The record it heals against is read as `publish` reads
/// it: from the repo at its current head (the higher of the pod head and
/// the mirror), not from the pod's `/~/at/` copy, which an unrelocated or
/// lagging pod lacks; healing against a missing copy would take `Nothing`
/// for a field the record has, and the publish would then strip it. The
/// lock is held from that read to the pod write, so no repo write lands in
/// between. A member with no repo is not healed: the old canonical step
/// that drifted WebIDs ran only from a repo, and `publish` then deletes the
/// row (`NoRepo`). Every guess is logged, naming the member, the field, the
/// rule, the value kept and any values dropped. The lock is released before
/// `publish` takes it again.
pub async fn heal(state: &AppState, user: &User) -> Result<Vec<bsky::Healed>, String> {
    let _held = state.member_locks.lock(user.id).await;
    let pod = state.stores.pod(user.id).map_err(|e| e.to_string())?;
    let Some(record) = repo_record(state, user, &pod).await? else {
        return Ok(Vec::new());
    };
    let id = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);
    let healed = pod
        .write(|w| bsky::heal(w, record.as_ref(), &id, &document))
        .map_err(|e| e.to_string())?;
    for guess in healed.iter().filter(|healed| !healed.certain) {
        tracing::info!(
            user = %user.id,
            username = %user.username,
            field = guess.field.key(),
            rule = ?guess.rule,
            kept = ?guess.kept,
            dropped = ?guess.dropped,
            "the one-time profile heal had to guess"
        );
    }
    Ok(healed)
}

/// `profile/self` at the repo's current head, as `publish` reads it
/// (`xrpc::read_current`): `None` when there is no repo, `Some(None)` when
/// the repo has no such record. An unreadable pod head, mirror or block is
/// an error, so the pass requeues the member rather than heal blind.
async fn repo_record(
    state: &AppState,
    user: &User,
    pod: &Pod,
) -> Result<Option<Option<Value>>, String> {
    let Some(mirror) = repo_state::load(&state.pool, user.id)
        .await
        .map_err(|e| format!("the repo mirror did not load: {e}"))?
    else {
        return Ok(None);
    };
    let pod_head = pod
        .read(|r| head::read(r))
        .map_err(|e| format!("the pod head did not read: {e}"))?;
    let at = head::current(pod_head.as_ref(), &mirror);
    let root = at
        .root
        .parse()
        .map_err(|e| format!("the current root {} is not a CID: {e}", at.root))?;
    let blocks = state
        .stores
        .repo_blocks(user.id)
        .map(PodBlocks::new)
        .map_err(|e| format!("the repo blocks did not open: {e}"))?;
    let record = brolly_atproto::repo::get_record_entry(blocks, root, bsky::COLLECTION, bsky::RKEY)
        .await
        .map_err(|e| format!("the profile record did not read: {e}"))?;
    Ok(Some(record.map(|(_, value)| value)))
}

/// P2's builder: the current record (or a new one) with `displayName` and
/// `description` from the projection and every other field as it was,
/// written with the current CID as `swapRecord`; `None` when that is the
/// record already.
fn build(current: Current<'_>) -> Result<Option<PlannedWrite>, RepoError> {
    let Some(record) = projected_record(current.profile, current.record, current.media) else {
        return Ok(None);
    };
    let swap = match current.cid {
        Some(cid) => RecordSwap::MustBe(cid),
        None => RecordSwap::MustNotExist,
    };
    PlannedWrite::put(
        bsky::COLLECTION,
        bsky::RKEY,
        &record,
        swap,
        Validate::Optimistic,
    )
    .map(Some)
}

/// The record `profile` projects onto `record`, or `None` when they are
/// equal. A missing record (or one that isn't an object) starts from
/// `{"$type": "app.bsky.actor.profile"}`, except that a blank profile with
/// no record is unchanged: there is nothing to publish, and an empty
/// record would be noise on the firehose (the spec's P2 step 4, amended;
/// SPEC CONFLICT 12).
///
/// With `media` (stage 4d, P8), `avatar` and `banner` are set to its refs,
/// or removed; with `None` they stay as the record has them.
pub(crate) fn projected_record(
    profile: &Profile,
    record: Option<&Value>,
    media: Option<&ProjectedMedia>,
) -> Option<Value> {
    let projected = bsky::project(&profile.display_name, &profile.bio);
    if record.is_none()
        && projected == Projected::default()
        && media.is_none_or(|m| m.avatar.is_none() && m.banner.is_none())
    {
        return None;
    }
    let mut fields = match record {
        Some(Value::Object(fields)) => fields.clone(),
        _ => {
            let mut fresh = Map::new();
            fresh.insert("$type".into(), Value::String(bsky::COLLECTION.into()));
            fresh
        }
    };
    for (field, value) in [
        (Field::DisplayName, projected.display_name),
        (Field::Description, projected.description),
    ] {
        match value {
            Some(text) => {
                fields.insert(field.key().into(), Value::String(text));
            }
            None => {
                fields.remove(field.key());
            }
        }
    }
    if let Some(media) = media {
        for (key, value) in [("avatar", &media.avatar), ("banner", &media.banner)] {
            match value {
                Some(blob) => {
                    fields.insert(key.into(), blob.clone());
                }
                None => {
                    fields.remove(key);
                }
            }
        }
    }
    let result = Value::Object(fields);
    (record != Some(&result)).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn alice(name: &str, bio: &str) -> Profile {
        Profile {
            display_name: name.into(),
            bio: bio.into(),
            ..Profile::default()
        }
    }

    #[test]
    fn the_projection_replaces_name_and_bio_and_keeps_every_other_field() {
        let current = json!({
            "$type": "app.bsky.actor.profile",
            "displayName": "Old",
            "description": "Old bio",
            "pronouns": "she/her",
            "avatar": {"$type": "blob", "ref": {"$link": "bafkreiccldh766hwcnuxnf2wh6jgzepf2nlu2lvcllt63eww5p6chi4ity"}, "mimeType": "image/jpeg", "size": 10},
            "createdAt": "2026-01-01T00:00:00.000Z",
            "somethingNew": [1, 2, 3],
        });
        let mut expected = current.clone();
        expected["displayName"] = json!("Alice");
        expected["description"] = json!("New bio");
        assert_eq!(
            projected_record(&alice("Alice", "New bio"), Some(&current), None),
            Some(expected)
        );
    }

    #[test]
    fn a_blank_field_is_removed_from_the_record() {
        let current = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "description": "Bio"});
        assert_eq!(
            projected_record(&alice("Alice", " "), Some(&current), None),
            Some(json!({"$type": "app.bsky.actor.profile", "displayName": "Alice"}))
        );
    }

    #[test]
    fn an_equal_record_is_unchanged() {
        let current = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "pronouns": "she/her"});
        assert_eq!(
            projected_record(&alice("Alice", ""), Some(&current), None),
            None
        );
    }

    #[test]
    fn with_no_record_one_is_started_from_the_type() {
        assert_eq!(
            projected_record(&alice("Alice", &"x".repeat(300)), None, None),
            Some(json!({
                "$type": "app.bsky.actor.profile",
                "displayName": "Alice",
                "description": format!("{}…", "x".repeat(255)),
            }))
        );
    }

    fn blob(cid: &str) -> Value {
        json!({"$type": "blob", "ref": {"$link": cid}, "mimeType": "image/png", "size": 10})
    }

    const A: &str = "bafkreiccldh766hwcnuxnf2wh6jgzepf2nlu2lvcllt63eww5p6chi4ity";
    const B: &str = "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku";

    #[test]
    fn the_projection_sets_avatar_and_banner_from_media() {
        let current = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice"});
        let media = ProjectedMedia {
            avatar: Some(blob(A)),
            banner: Some(blob(B)),
        };
        assert_eq!(
            projected_record(&alice("Alice", ""), Some(&current), Some(&media)),
            Some(json!({
                "$type": "app.bsky.actor.profile",
                "displayName": "Alice",
                "avatar": blob(A),
                "banner": blob(B),
            }))
        );
        // A blank profile with no record still publishes its pictures.
        assert!(projected_record(&alice("", ""), None, Some(&media)).is_some());
    }

    #[test]
    fn an_absent_or_ineligible_target_removes_the_field() {
        let current = json!({
            "$type": "app.bsky.actor.profile",
            "displayName": "Alice",
            "avatar": blob(A),
            "banner": blob(B),
        });
        let media = ProjectedMedia {
            avatar: Some(blob(A)),
            banner: None,
        };
        assert_eq!(
            projected_record(&alice("Alice", ""), Some(&current), Some(&media)),
            Some(
                json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "avatar": blob(A)})
            )
        );
        assert_eq!(
            projected_record(&alice("", ""), None, Some(&ProjectedMedia::default())),
            None
        );
    }

    #[test]
    fn no_media_keeps_avatar_and_banner_as_they_were() {
        let current = json!({
            "$type": "app.bsky.actor.profile",
            "displayName": "Old",
            "avatar": blob(A),
            "banner": blob(B),
        });
        let mut expected = current.clone();
        expected["displayName"] = json!("Alice");
        assert_eq!(
            projected_record(&alice("Alice", ""), Some(&current), None),
            Some(expected)
        );
    }

    #[test]
    fn changed_sees_a_media_change() {
        let profile = alice("Alice", "");
        let none = Media::default();
        let pictured = Media {
            depiction: Some("https://alice.brolly.test/~/me.png".into()),
            image: None,
        };
        assert!(!changed((&profile, &none), (&profile, &none)));
        assert!(changed((&profile, &none), (&profile, &pictured)));
        assert!(changed((&profile, &none), (&alice("Alicia", ""), &none)));
    }

    #[test]
    fn a_blank_profile_with_no_record_publishes_nothing() {
        // P2 step 4, amended (SPEC CONFLICT 12).
        assert_eq!(projected_record(&alice("", "  "), None, None), None);
        // With a record, a blank profile still clears its two fields.
        let current = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "pronouns": "she/her"});
        assert_eq!(
            projected_record(&alice("", ""), Some(&current), None),
            Some(json!({"$type": "app.bsky.actor.profile", "pronouns": "she/her"}))
        );
    }
}
