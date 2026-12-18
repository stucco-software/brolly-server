//! What a recipient does with a delivered activity.
//!
//! One delivery mechanism, two subscribers. From the learnings: the server
//! agent is "a delivery recipient like any other: local activities are
//! delivered to it, and its processor writes the pointer row. The same delivery
//! path that fills a user's inbox fills the index — one mechanism, two
//! subscribers, no crawler to schedule or debug."
//!
//! The difference between the two subscribers is the design:
//!
//! | | Member | Instance |
//! |---|---|---|
//! | Stores | the activity, as content | a pointer and filter keys |
//! | Answers | their home timeline, notifications | the public timeline, search |
//! | On delete | removes their copy | drops the row |
//!
//! The instance **never stores content** (D5). The index is a denormalization,
//! and the moment it holds content it stops being one and becomes a second
//! source of truth nobody remembers is derived.

use brolly_store::index::{self, NotePointer};
use brolly_store::resources::{PodRead, PodWrite};
use brolly_store::{InstanceStore, StoreError};
use oxigraph::model::NamedNode;
use serde_json::Value;

use crate::inbox::{self, InboxError};

/// The public audience. A post addressed here is on the public timeline; one
/// addressed anywhere else is not, and indexing it would publish it.
pub const PUBLIC: &str = "https://www.w3.org/ns/activitystreams#Public";

#[derive(Debug)]
pub enum ProcessError {
    Inbox(InboxError),
    Store(String),
    /// The activity's own id, or the id of an object embedded in it, isn't on
    /// its actor's origin. Delivering it would let one actor write a graph
    /// another actor owns.
    ForeignObject,
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcessError::Inbox(e) => write!(f, "{e}"),
            ProcessError::Store(e) => write!(f, "storage: {e}"),
            ProcessError::ForeignObject => {
                write!(f, "activity names a graph its actor does not own")
            }
        }
    }
}

impl std::error::Error for ProcessError {}

impl From<InboxError> for ProcessError {
    fn from(e: InboxError) -> Self {
        ProcessError::Inbox(e)
    }
}

impl From<StoreError> for ProcessError {
    fn from(e: StoreError) -> Self {
        ProcessError::Store(e.to_string())
    }
}

/// Handle one activity delivered to a member, inside the caller's write.
///
/// Before anything is written, the activity is refused with
/// [`ProcessError::ForeignObject`] if its own id, or the id of an object
/// embedded in it, isn't on its actor's origin. A string `object` is a
/// reference and may name anyone's IRI: that is what a `Like` or a `Follow` is.
///
/// The member's inbox is their home timeline (D6), so it holds the activity
/// itself. Their outbox holds their own published activities, and a `Delete`
/// has to be able to clear a copy in either.
///
/// This is where every recipient's copy arrives, whether from local delivery
/// or, once federation is on, from another server (ADR 0016).
pub fn process_member(
    w: &mut PodWrite<'_>,
    inbox: &str,
    outbox: &str,
    activity: &Value,
    received_at: &str,
) -> Result<(), ProcessError> {
    process_member_with(w, inbox, outbox, activity, received_at, false)
}

/// [`process_member`], with Mastodon Tier 1's recipient-side `Undo` (spec
/// T4) when `undo` is set: an `Undo` whose actor owns the undone activity
/// (same origin, as for `Delete`) and whose undone `Like` or `Announce` is
/// carried in this inbox removes that copy, and is not stored itself. An
/// `Undo` naming nothing carried is a no-op. An `Undo` of anything else (a
/// `Follow`, which the follow lifecycle reads) is stored as before.
pub fn process_member_with(
    w: &mut PodWrite<'_>,
    inbox: &str,
    outbox: &str,
    activity: &Value,
    received_at: &str,
    undo: bool,
) -> Result<(), ProcessError> {
    process_member_flags(
        w,
        inbox,
        outbox,
        activity,
        received_at,
        Flags {
            undo,
            update: false,
        },
    )
}

/// What the member processor does beyond storing (Mastodon Tiers 1 and 2),
/// each off by default.
#[derive(Debug, Clone, Copy, Default)]
pub struct Flags {
    /// Tier 1 (spec T4): an `Undo` of a carried `Like` or `Announce`
    /// removes it.
    pub undo: bool,
    /// Tier 2 (spec T3): an `Update` replaces the note this inbox holds.
    pub update: bool,
}

/// The fields an edit changes (spec 2026-12-18, R2). Everything else on a
/// stored copy, its `to` and `cc` first, is kept.
pub const CONTENT_FIELDS: [&str; 16] = [
    "type",
    "brolly:hideTotals",
    "brolly:pollStartedAt",
    "content",
    "contentMap",
    "summary",
    "sensitive",
    "attachment",
    "tag",
    "updated",
    "source",
    "oneOf",
    "anyOf",
    "endTime",
    "closed",
    "votersCount",
];

/// `stored` with `edited`'s content fields (R2): a field the edit dropped
/// is dropped.
pub fn with_content_of(stored: &Value, edited: &Value) -> Value {
    let mut merged = stored.clone();
    if let Some(map) = merged.as_object_mut() {
        for field in CONTENT_FIELDS {
            match edited.get(field) {
                Some(value) => {
                    map.insert(field.to_string(), value.clone());
                }
                None => {
                    map.remove(field);
                }
            }
        }
    }
    merged
}

/// [`process_member`], with the [`Flags`] set.
pub fn process_member_flags(
    w: &mut PodWrite<'_>,
    inbox: &str,
    outbox: &str,
    activity: &Value,
    received_at: &str,
    flags: Flags,
) -> Result<(), ProcessError> {
    let undo = flags.undo;
    let actor = owning_actor(activity)?;
    if flags.update && activity["type"] == "Update" {
        return process_update(w, inbox, actor, activity, received_at);
    }
    if undo && activity["type"] == "Undo" {
        let Some(target) = activity["object"].as_str() else {
            return Ok(());
        };
        let carried = inbox::received_at(&*w, inbox, target).is_some();
        let stored = carried.then(|| inbox::read_activity(&*w, target)).flatten();
        match stored {
            // Someone else's Like or Announce is not the undoer's to take
            // back: nothing is removed, and nothing is stored.
            Some(stored) if matches!(stored["type"].as_str(), Some("Like" | "Announce")) => {
                if same_origin(target, actor) && stored["actor"].as_str() == Some(actor) {
                    inbox::remove(w, inbox, target)?;
                }
                return Ok(());
            }
            Some(_) => {}
            None => return Ok(()),
        }
    }
    if activity["type"] == "Delete" {
        // Remove only what delivery put there: a graph on the actor's origin
        // that arrived as the embedded object of one of the actor's activities,
        // in this pod's inbox (a recipient's copy) or outbox (the author's own).
        //
        // Origin alone isn't enough. The owner's pod receives the owner's own
        // activities, so a Delete naming their `/~/.acl` would pass it and
        // remove the ACL without WAC ever seeing the request. Posts are LDP
        // resources in their author's pod, so what keeps a Delete to posts is
        // three facts together:
        // - It removes only what a same-origin activity listed in this pod's
        //   inbox or outbox carried in as its embedded object.
        // - The server mints every such id, under `/~/notes/`
        //   (`outbox::as_activity`, checked again by `outbox::authored`).
        // - LDP writes can't create inbox or outbox entries. Those collections
        //   live outside `/~/`, where `ldp::put` refuses to write.
        if let Some(target) = object_id(activity)
            && same_origin(target, actor)
        {
            let mut carried = false;
            for collection in [inbox, outbox] {
                for carrier in carriers(&*w, collection, actor, target) {
                    inbox::remove(w, collection, &carrier)?;
                    carried = true;
                }
            }
            if carried {
                inbox::remove(w, inbox, target)?;
            }
        }
        return Ok(());
    }

    inbox::deliver(w, inbox, activity, received_at)?;
    Ok(())
}

/// An `Update` of a note (spec T3, R1, R2). Where this inbox holds the
/// note, carried in by a `Create` (or an earlier `Update`) of the same
/// actor, the carried copy's content fields are replaced and its `to`/`cc`
/// kept. Where it doesn't, the `Update` is stored only for a recipient the
/// edit names individually (a new mention); for anyone else it is dropped:
/// a follower who followed after the post was written never had it.
fn process_update(
    w: &mut PodWrite<'_>,
    inbox: &str,
    actor: &str,
    activity: &Value,
    received_at: &str,
) -> Result<(), ProcessError> {
    let Some(note) = activity.get("object").filter(|o| o.is_object()) else {
        return Ok(());
    };
    let Some(note_id) = note["id"].as_str() else {
        return Ok(());
    };
    // `owning_actor` checked the note is on the actor's origin; a note it
    // attributes to someone else is refused too.
    if note["attributedTo"]
        .as_str()
        .is_some_and(|author| author != actor)
    {
        return Err(ProcessError::ForeignObject);
    }
    let carriers: Vec<(String, Value)> = inbox::embedding(&*w, inbox, note_id)
        .into_iter()
        .filter(|carrier| same_origin(carrier, actor))
        .filter_map(|carrier| {
            let stored = inbox::read_activity(&*w, &carrier)?;
            (matches!(stored["type"].as_str(), Some("Create" | "Update"))
                && stored["actor"].as_str() == Some(actor))
            .then_some((carrier, stored))
        })
        .collect();
    if !carriers.is_empty() {
        for (carrier, stored) in carriers {
            let merged = with_content_of(&stored["object"], note);
            inbox::replace_embedded(w, &carrier, &merged)?;
        }
        return Ok(());
    }
    let me = format!("{}/actor", inbox.trim_end_matches("/inbox"));
    let named = ["to", "cc"].iter().any(|field| match note.get(*field) {
        Some(Value::String(s)) => *s == me,
        Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(me.as_str())),
        _ => false,
    });
    if named {
        inbox::deliver(w, inbox, activity, received_at)?;
    }
    Ok(())
}

/// Handle one activity delivered to the instance actor (D4). It records a
/// pointer, never content, and applies the same origin rule as
/// [`process_member`] first.
pub fn process_instance(instance: &InstanceStore, activity: &Value) -> Result<(), ProcessError> {
    process_instance_with(instance, activity, Social::default())
}

/// What Mastodon Tier 1 adds to the instance's pointers (spec T5, T6), each
/// off by default.
#[derive(Debug, Clone, Copy, Default)]
pub struct Social {
    /// Record a reply pointer for every `Create` whose note has an
    /// `inReplyTo`, whatever its audience, in the replies graph.
    pub replies: bool,
    /// Record a public note's hashtags as filter keys on its pointer.
    pub tags: bool,
    /// Mastodon Tier 2 (spec T4, R5): a poll vote is never indexed, as a
    /// reply or anything else.
    pub votes: bool,
}

/// A poll vote's shape (spec T4): a `Note` with a `name`, no `content`,
/// `inReplyTo` set. The same rule as the Mastodon adapter's `is_vote`.
fn vote_shaped(object: &Value) -> bool {
    object["type"] == "Note"
        && object["name"].is_string()
        && object.get("content").is_none_or(Value::is_null)
        && object["inReplyTo"].is_string()
}

/// [`process_instance`], with Tier 1's pointers as `social` says.
pub fn process_instance_with(
    instance: &InstanceStore,
    activity: &Value,
    social: Social,
) -> Result<(), ProcessError> {
    let actor = owning_actor(activity)?;
    if social.votes && activity["type"] == "Create" && vote_shaped(&activity["object"]) {
        return Ok(());
    }
    match activity["type"].as_str() {
        Some("Create") if social.replies => {
            if let Some(note) = activity.get("object").filter(|o| o.is_object())
                && let (Some(id), Some(parent)) = (note["id"].as_str(), note["inReplyTo"].as_str())
                && same_origin(id, actor)
            {
                let audience: Vec<String> = ["to", "cc"]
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
                    .collect();
                index::record_reply(instance, id, parent, &audience)?;
            }
        }
        // Harmless when absent: a reply pointer recorded while the switch
        // was on still leaves with its note.
        Some("Delete") => {
            if let Some(target) = object_id(activity)
                && same_origin(target, actor)
            {
                index::forget_reply(instance, target)?;
            }
        }
        _ => {}
    }
    process_for_instance(instance, actor, activity, social.tags)
}

/// A note's hashtag names, as its `tag` entries carry them (`#name`, already
/// normalised by the composer), lowercased again for safety.
fn hashtags(activity: &Value) -> Vec<String> {
    let mut names: Vec<String> = activity["object"]["tag"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|tag| tag["type"] == "Hashtag")
        .filter_map(|tag| tag["name"].as_str())
        .map(|name| name.trim_start_matches('#').to_lowercase())
        .filter(|name| !name.is_empty())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The actor's activities in `collection` that carried `target` in as their
/// embedded object.
///
/// Embedded, not merely named. A `Create` whose `object` is a plain string IRI
/// names a graph delivery never wrote, so it's no evidence the graph is
/// delivery's to remove. That's why this doesn't use [`object_id`], which
/// treats the two alike.
fn carriers(store: &impl PodRead, collection: &str, actor: &str, target: &str) -> Vec<String> {
    inbox::members(store, collection)
        .into_iter()
        .filter(|member| same_origin(member, actor))
        .filter(|member| {
            inbox::read_activity(store, member).is_some_and(|stored| {
                stored["object"].is_object() && stored["object"]["id"].as_str() == Some(target)
            })
        })
        .collect()
}

fn process_for_instance(
    instance: &InstanceStore,
    actor: &str,
    activity: &Value,
    tags: bool,
) -> Result<(), ProcessError> {
    match activity["type"].as_str() {
        // A Create publishes the actor's own note. Indexing one that names
        // somebody else's would put it on the public timeline under the wrong
        // name.
        //
        // Only a post with `as:Public` in `to` (or `audience`) is listed
        // (spec U4). Unlisted is Public in `cc`: readable by anyone, listed
        // nowhere, which is exactly what indexing it would undo.
        Some("Create") => match object_id(activity) {
            Some(note) if same_origin(note, actor) && listed_publicly(activity) => {
                let tags = if tags { hashtags(activity) } else { Vec::new() };
                index_note(instance, activity, tags)
            }
            _ => Ok(()),
        },
        // An Announce names someone else's note by definition, so it can keep a
        // post on the public timeline but never put one there. A note nobody
        // indexed may be followers-only or direct, and the Mastodon public
        // timeline reads whatever a pointer names out of the owner's pod
        // without checking its audience. Indexing the boost would publish that
        // post under the booster's name.
        //
        // For a note that is indexed, `index::record_note` keeps the pointer as
        // its Create wrote it: same author, same `published`, same place. So
        // today this writes nothing new. The guard is what matters.
        Some("Announce") => {
            if let Some(note) = object_id(activity)
                && addressed_publicly(activity)
                && index::is_indexed(instance, &NamedNode::new_unchecked(note))?
            {
                index_note(instance, activity, Vec::new())?;
            }
            Ok(())
        }
        // An edit (Mastodon Tier 2, spec T3) changes a listed note's tags;
        // the pointer is otherwise the Create's. `tags` is only on with
        // Tier 1, and an Update only reaches here with Tier 2.
        Some("Update") => match object_id(activity) {
            Some(note) if same_origin(note, actor) && tags => {
                index::retag_note(
                    instance,
                    &NamedNode::new_unchecked(note),
                    &hashtags(activity),
                )?;
                Ok(())
            }
            _ => Ok(()),
        },
        Some("Delete") => {
            // A delete for something we never saw is normal, not an error: the
            // sender fans out to every follower's instance regardless of what
            // each one happened to store.
            //
            // Only the note's own origin can take it off the public timeline.
            if let Some(target) = object_id(activity)
                && same_origin(target, actor)
            {
                index::forget_note(instance, &NamedNode::new_unchecked(target))?;
            }
            Ok(())
        }
        // A Like or a Follow is a notification, not a post. Neither belongs on
        // a public timeline.
        _ => Ok(()),
    }
}

/// Record the pointer. The callers decide whether the activity is public
/// enough to list: the index backs the public timeline, so indexing a
/// followers-only post would publish it.
fn index_note(
    instance: &InstanceStore,
    activity: &Value,
    tags: Vec<String>,
) -> Result<(), ProcessError> {
    let (Some(note), Some(author)) = (object_id(activity), activity["actor"].as_str()) else {
        return Ok(());
    };

    // An `Announce` points at someone else's note; the pointer names what was
    // announced, because that is what a reader will dereference.
    let object = activity.get("object");
    let published = activity["published"]
        .as_str()
        .or_else(|| object?.get("published")?.as_str())
        .unwrap_or_default()
        .to_string();

    let in_reply_to = object
        .and_then(|o| o.get("inReplyTo"))
        .and_then(Value::as_str)
        .map(NamedNode::new_unchecked);

    index::record_note(
        instance,
        &NotePointer {
            note: NamedNode::new_unchecked(note),
            author: NamedNode::new_unchecked(author),
            published,
            audience: NamedNode::new_unchecked(PUBLIC),
            in_reply_to,
            tags,
        },
    )?;
    Ok(())
}

/// The IRI of an activity's object, whether it is embedded or referenced.
fn object_id(activity: &Value) -> Option<&str> {
    match activity.get("object")? {
        Value::String(iri) => Some(iri),
        object @ Value::Object(_) => object["id"].as_str(),
        _ => None,
    }
}

/// The activity's actor, provided every graph the activity would write is on
/// that actor's origin.
///
/// Strict on shape: no string `actor`, no string `id`, or an embedded object
/// whose `id` isn't a string, all refuse. Each of them leaves nothing to check
/// ownership against.
fn owning_actor(activity: &Value) -> Result<&str, ProcessError> {
    let actor = activity["actor"]
        .as_str()
        .ok_or(ProcessError::ForeignObject)?;
    let own_id = activity["id"]
        .as_str()
        .is_some_and(|id| same_origin(id, actor));
    let own_object = match activity.get("object") {
        Some(object @ Value::Object(_)) => object
            .get("id")
            .is_none_or(|id| id.as_str().is_some_and(|id| same_origin(id, actor))),
        _ => true,
    };
    if own_id && own_object {
        Ok(actor)
    } else {
        Err(ProcessError::ForeignObject)
    }
}

/// Do two IRIs share an origin: scheme, host and port?
///
/// False if either doesn't parse, or has an opaque origin (`urn:` and the
/// like). Nobody owns an origin that can't be compared.
fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            let origin = a.origin();
            origin.is_tuple() && origin == b.origin()
        }
        _ => false,
    }
}

/// Is `as:Public` among the recipients?
///
/// Checked across `to`, `cc`, `audience` and their `bto`/`bcc` counterparts,
/// each of which may be a string or an array — the shape varies by
/// implementation and missing one silently drops posts from the timeline.
fn addressed_publicly(activity: &Value) -> bool {
    ["to", "cc", "audience", "bto", "bcc"]
        .iter()
        .any(|field| mentions_public(activity.get(*field)))
}

/// Is the post listed: `as:Public` in `to` or `audience`, on the activity or
/// on its embedded object (a Solid client may address only the object)?
/// Public in `cc` alone is unlisted (spec U4).
fn listed_publicly(activity: &Value) -> bool {
    let object = activity.get("object").filter(|o| o.is_object());
    [Some(activity), object].into_iter().flatten().any(|v| {
        ["to", "audience"]
            .iter()
            .any(|field| mentions_public(v.get(*field)))
    })
}

fn mentions_public(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(s)) => s == PUBLIC,
        Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(PUBLIC)),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_object_id_is_found_whether_embedded_or_referenced() {
        assert_eq!(
            object_id(&json!({"object": "https://example/1"})),
            Some("https://example/1")
        );
        assert_eq!(
            object_id(&json!({"object": {"id": "https://example/1"}})),
            Some("https://example/1")
        );
        assert_eq!(object_id(&json!({"object": {}})), None);
        assert_eq!(object_id(&json!({})), None);
    }

    #[test]
    fn public_addressing_is_recognised_in_every_shape_it_arrives_in() {
        // Implementations differ, and missing one drops posts silently.
        assert!(addressed_publicly(&json!({"to": PUBLIC})));
        assert!(addressed_publicly(&json!({"to": [PUBLIC]})));
        assert!(addressed_publicly(
            &json!({"to": ["https://x/followers"], "cc": [PUBLIC]})
        ));
        assert!(addressed_publicly(&json!({"audience": [PUBLIC]})));
    }

    #[test]
    fn a_post_addressed_only_to_followers_is_not_public() {
        assert!(!addressed_publicly(
            &json!({"to": ["https://bob.example/followers"]})
        ));
        assert!(!addressed_publicly(&json!({})));
        // A near-miss must not count.
        assert!(!addressed_publicly(
            &json!({"to": ["https://www.w3.org/ns/activitystreams#PublicIsh"]})
        ));
    }

    #[test]
    fn an_unlisted_create_is_not_listed() {
        // Spec U4: Public in `cc` is unlisted.
        assert!(!listed_publicly(&json!({
            "to": ["https://x/followers"],
            "cc": [PUBLIC],
            "object": {"to": ["https://x/followers"], "cc": [PUBLIC]},
        })));
    }

    #[test]
    fn a_public_create_is_listed_from_the_activity_or_its_object() {
        assert!(listed_publicly(&json!({"to": [PUBLIC]})));
        assert!(listed_publicly(&json!({"audience": PUBLIC})));
        assert!(listed_publicly(&json!({"object": {"to": [PUBLIC]}})));
    }

    #[test]
    fn origin_is_scheme_host_and_port() {
        let actor = "https://alice.brolly.test/actor";
        assert!(same_origin("https://alice.brolly.test/~/notes/1", actor));
        assert!(
            same_origin("https://alice.brolly.test:443/~/notes/1", actor),
            "the default port is the port"
        );
        assert!(
            same_origin("https://ALICE.brolly.test/~/notes/1", actor),
            "hosts compare case-insensitively"
        );

        assert!(
            !same_origin("https://alice.brolly.test:8443/x", actor),
            "port"
        );
        assert!(!same_origin("http://alice.brolly.test/x", actor), "scheme");
        assert!(!same_origin("https://bob.brolly.test/x", actor), "host");
        assert!(
            !same_origin("https://alice.brolly.test.evil/x", actor),
            "host suffix"
        );
    }

    #[test]
    fn an_unparseable_or_opaque_iri_has_no_origin_in_common() {
        let actor = "https://alice.brolly.test/actor";
        assert!(!same_origin("not a url", actor));
        assert!(!same_origin(actor, ""));
        assert!(!same_origin("", ""));
        // An opaque origin equals nothing, not even itself.
        assert!(!same_origin("urn:example:a", "urn:example:a"));
    }
}
