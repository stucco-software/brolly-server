//! Publication and delivery.
//!
//! `POST /outbox` is the publication surface (ADR 0012). A write here is a
//! post; the same data written anywhere in the pod is private CRUD (D9). That
//! boundary is the whole of the decision, and it is why this handler exists
//! separately from the LDP ones rather than being a flag on them.
//!
//! **Delivery is in-process for local recipients.** `activitypub_federation`
//! drops local inboxes before signing — `build_tasks` filters on
//! `is_local_url` — so same-instance activities were never going to travel over
//! HTTP anyway; the framework assumes the application handles them. See ADR
//! 0014 for what that costs against D12 and why it was accepted.

use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use brolly_activitypub::follows::{self, Role};
use brolly_activitypub::processor::{self, ProcessError};
use brolly_domain::vocab;
use brolly_identity::db::{self, User};
use brolly_identity::{extract, webid};
use brolly_store::StoreError;
use brolly_store::resources::{Content, PodRead, PodWrite};
use oxigraph_model::{GraphName, NamedNode, NamedOrBlankNode, Quad, Term};
use serde_json::{Value, json};

use crate::AppState;
use crate::auth::session_user;

/// Wrap a bare object in the `Create` that publishes it.
///
/// A client may POST either an activity or a plain object; ActivityPub says the
/// server wraps the latter. Doing it here means every downstream stage sees an
/// activity and none of them has to ask.
///
/// **The server chooses embedded object ids.** A client-supplied id could name
/// one of the author's own LDP resources, such as `/~/.acl`. Delivery would then
/// clear and replace it, and a later `Delete` could remove it, all without WAC.
/// So a `Create`'s object gets a freshly minted note id. Any other activity's
/// embedded object becomes its `id` string, because there `object` names
/// something that already exists.
fn as_activity(body: &Value, actor: &str, base: &str, now: &str) -> Value {
    const ACTIVITY_TYPES: [&str; 8] = [
        "Create", "Follow", "Like", "Announce", "Delete", "Undo", "Accept", "Reject",
    ];

    let kind = body["type"].as_str().unwrap_or("Note");
    let id = format!("{base}/~/activities/{}", uuid::Uuid::new_v4());

    if ACTIVITY_TYPES.contains(&kind) {
        let mut activity = body.clone();
        activity["id"] = json!(id);
        activity["actor"] = json!(actor);
        if activity.get("published").is_none() {
            activity["published"] = json!(now);
        }
        if let Some(object) = activity.get_mut("object").filter(|o| o.is_object()) {
            if kind == "Create" {
                object["id"] = json!(mint_note(base));
                // The author is the outbox's owner, whoever the client named.
                // `attributedTo` is what the Mastodon timelines render a post
                // under, so leaving it to the client lets anyone publish under
                // somebody else's name.
                object["attributedTo"] = json!(actor);
            } else if let Some(named) = object["id"].as_str().map(str::to_string) {
                *object = json!(named);
            }
            // An embedded object with no id is left as it is, and `deliver`
            // refuses it.
        }
        return activity;
    }

    // A bare object: give it its own IRI in the author's pod, then wrap it.
    let mut object = body.clone();
    object["id"] = json!(mint_note(base));
    object["attributedTo"] = json!(actor);
    if object.get("published").is_none() {
        object["published"] = json!(now);
    }

    json!({
        "type": "Create",
        "id": id,
        "actor": actor,
        "published": now,
        "to": body.get("to").cloned().unwrap_or_else(|| json!([])),
        "cc": body.get("cc").cloned().unwrap_or_else(|| json!([])),
        "object": object,
    })
}

/// [`as_activity`], stamped now, for the server's own activities: the answer
/// to a follow request that `mastodon_api` publishes on approval (BR2).
pub(crate) fn as_activity_pub(body: &Value, actor: &str, base: &str) -> Value {
    as_activity(body, actor, base, &now())
}

/// A fresh note IRI in the author's pod.
///
/// A ULID, not a UUIDv4, and the reason lives one protocol over: ADR 0015
/// builds Mastodon's status ID out of this identifier, and Mastodon clients
/// are permitted to sort IDs lexically. A v4 local part would claim an
/// ordering it does not have.
fn mint_note(base: &str) -> String {
    format!(
        "{base}/~/notes/{}",
        brolly_mastodon::status_id::mint_note_id()
    )
}

fn now() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

/// When a follow edge begins (BR5): UTC, nine fraction digits, fixed width,
/// so edges sort newest-first as plain text. `now()` trims trailing zeros,
/// which is right for what it stamps and wrong for sorting.
pub(crate) fn edge_now() -> String {
    const EDGE_FORMAT: &[time::format_description::BorrowedFormatItem<'static>] = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:9]Z"
    );
    time::OffsetDateTime::now_utc()
        .format(EDGE_FORMAT)
        .unwrap_or_else(|_| now())
}

/// Why [`deliver`] refused an activity. Each is the caller's fault, so each is
/// a `400`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The activity's id isn't one the server minted under the author's
    /// `/~/activities/`.
    ActivityId,
    /// A `Create`'s embedded object id isn't one the server minted under the
    /// author's `/~/notes/`.
    ObjectId,
    /// An activity other than `Create` still embeds its object.
    EmbeddedObject,
    /// The activity's `actor` isn't the author publishing it.
    Actor,
}

impl Refusal {
    pub fn describe(self) -> &'static str {
        match self {
            Refusal::ActivityId => "The activity id must be one this server minted.",
            Refusal::ObjectId => "A Create's object id must be one this server minted.",
            Refusal::EmbeddedObject => {
                "Only a Create may embed its object. Name it by its id instead."
            }
            Refusal::Actor => "The activity's actor must be the account publishing it.",
        }
    }
}

/// What went wrong publishing.
#[derive(Debug)]
pub enum DeliverError {
    /// Nothing was stored or sent.
    Refused(Refusal),
    /// Storing the author's copy failed.
    Failed,
}

/// Is `iri` exactly one minted segment directly under `prefix`?
///
/// One segment of letters, digits and hyphens. A UUID and a ULID are both that,
/// and `..`, `/` and an empty remainder are not.
fn minted_under(iri: &str, prefix: &str) -> bool {
    iri.strip_prefix(prefix).is_some_and(|rest| {
        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    })
}

/// Does this activity name only graphs the server minted for its author?
///
/// `base` is the author's origin, `https://<username>.<base_domain>`. The
/// author's own copy, which `deliver` writes without going through the
/// processor, lands only where this allows: an activity under `/~/activities/`
/// and a note under `/~/notes/`. Both are resources in the author's pod, and
/// none of the author's other resources can be reached this way.
fn authored(activity: &Value, base: &str) -> Result<(), Refusal> {
    let id = activity["id"].as_str().unwrap_or_default();
    if !minted_under(id, &format!("{base}/~/activities/")) {
        return Err(Refusal::ActivityId);
    }
    let embedded = activity.get("object").filter(|o| o.is_object());
    match (activity["type"].as_str(), embedded) {
        (Some("Create"), Some(object)) => {
            let note = object["id"].as_str().unwrap_or_default();
            let minted = note
                .strip_prefix(&format!("{base}/~/notes/"))
                .is_some_and(brolly_mastodon::status_id::is_note_id);
            if minted {
                Ok(())
            } else {
                Err(Refusal::ObjectId)
            }
        }
        (_, None) => Ok(()),
        (_, Some(_)) => Err(Refusal::EmbeddedObject),
    }
}

/// `POST /outbox` — publish on the member's behalf.
pub async fn publish(
    State(state): State<AppState>,
    headers: HeaderMap,
    method: Method,
    body: axum::body::Bytes,
) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let Some(username) = extract::subdomain_user(host, &state.base_domain) else {
        return (StatusCode::NOT_FOUND, "no such outbox").into_response();
    };

    let caller = match publisher(&state, &headers, &method, &username).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return (StatusCode::UNAUTHORIZED, "log in to publish").into_response(),
        Err(refused) => return refused,
    };
    // The outbox publishes *as* its owner, so the caller has to be them.
    if caller.username != username {
        return (
            StatusCode::FORBIDDEN,
            "you can only publish to your own outbox",
        )
            .into_response();
    }

    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, "body is not JSON").into_response();
    };

    // Answers to a Follow come from the server: at once for an unlocked
    // account, or on approval through /api/v1/follow_requests. A member
    // posting their own Accept would make the follower "following" while the
    // followee still held them pending.
    if matches!(payload["type"].as_str(), Some("Accept" | "Reject")) {
        return (
            StatusCode::BAD_REQUEST,
            "Answer follow requests through /api/v1/follow_requests.",
        )
            .into_response();
    }

    let base = format!("https://{username}.{}", state.base_domain);
    let actor = webid::actor(&username, &state.base_domain);
    let activity = as_activity(&payload, &actor, &base, &now());

    match deliver(&state, &caller, &actor, &activity).await {
        Ok(()) => (
            StatusCode::CREATED,
            [
                (
                    header::CONTENT_TYPE,
                    "application/activity+json".to_string(),
                ),
                (
                    header::LOCATION,
                    activity["id"].as_str().unwrap_or_default().to_string(),
                ),
            ],
            activity.to_string(),
        )
            .into_response(),
        Err(DeliverError::Refused(refusal)) => {
            (StatusCode::BAD_REQUEST, refusal.describe()).into_response()
        }
        Err(DeliverError::Failed) => server_error(),
    }
}

/// Who is publishing: a Solid session's local member (BR1), or the browser
/// session as before. `None` is no credential at all.
///
/// A presented `Authorization` header is never downgraded to the cookie: if
/// it does not verify as a local member's Solid session, the answer is the
/// pod's own — a DPoP challenge naming what failed, or a 500 when the
/// failure was ours (H2).
async fn publisher(
    state: &AppState,
    headers: &HeaderMap,
    method: &Method,
    username: &str,
) -> Result<Option<User>, Response> {
    if !headers.contains_key(header::AUTHORIZATION) {
        return Ok(session_user(state, headers).await);
    }
    // The proof's `htu` is the outbox as the instance names it, as
    // `pod.rs` builds its URLs, not the raw Host (which may carry a port).
    let url = format!("https://{username}.{}/outbox", state.base_domain);
    crate::pod::solid_member(state, headers, method, &url)
        .await
        .map(Some)
        .map_err(|refused| {
            crate::pod::unauthorized(refused, &format!("https://{}", state.base_domain))
        })
}

/// Publish an activity: store the author's copy, then fan out.
///
/// Exposed to the Mastodon composer so that `POST /api/v1/statuses` goes
/// through the *same* delivery path as `POST /outbox`. The predecessor had a
/// second fan-out for the Mastodon side that queried a table a migration had
/// dropped, and the error was swallowed — so statuses were delivered to nobody,
/// silently. One path, or the second one rots.
///
/// Refuses, before anything is stored, an activity naming a graph the server
/// didn't mint for its author (see [`authored`]). The author's copy is written
/// here directly and not through the processor, so this is the only check it
/// gets.
pub async fn deliver(
    state: &AppState,
    author: &User,
    actor: &str,
    activity: &Value,
) -> Result<(), DeliverError> {
    let base = format!("https://{}.{}", author.username, state.base_domain);
    authored(activity, &base).map_err(DeliverError::Refused)?;
    // Delivery trusts `actor`: the follow bookkeeping records it, and every
    // recipient's processor checks ids against it. Both callers set it, but
    // `deliver` is public, so it is checked rather than assumed.
    if activity["actor"].as_str() != Some(actor) {
        return Err(DeliverError::Refused(Refusal::Actor));
    }

    let received = now();
    let Ok(author_pod) = state.stores.pod(author.id) else {
        return Err(DeliverError::Failed);
    };
    let author_inbox = webid::inbox(&author.username, &state.base_domain);
    let author_outbox = webid::outbox(&author.username, &state.base_domain);

    // The author holds their own post — content lives in exactly one place (D2)
    // and this is it. The note and its activity are resources under the
    // author's `/~/`, listed in `/~/notes/` and `/~/activities/`, and the outbox
    // entry naming the activity lives outside it. One write covers all three,
    // so a failure can't leave a post the outbox doesn't list. A Delete removes
    // rather than stores, in the same single write.
    //
    // That one write is also where read access follows the publication
    // (spec 4, H5, ADR 0017): a Create writes the audience + author ACLs for
    // the note, the activity, and the composer's media, and a Delete takes
    // the media with the post. Access that lagged the publication by a
    // transaction would be a privacy bug — a public post with owner-only
    // media is the quiet version, and so is a deleted post whose public
    // media outlive it.
    //
    // `Pod::write` is synchronous, so this write is closed before the recipient
    // loop's first `.await`, and no member's delivery waits on the author's
    // lock.
    let deleting = activity["type"] == "Delete";
    let stored = author_pod.write(|w| {
        if deleting {
            // The note goes first, read from this transaction before the
            // removal takes it: its attachments name the media the composer
            // minted, which go with the post.
            let media = media_of(&*w, activity, &base);
            processor::process_member(w, &author_inbox, &author_outbox, activity, &received)
                .map_err(rollback)?;
            for medium in media {
                // `remove` takes the medium's `.acl` and `.meta` with it (spec
                // 5d, H5) and releases its blob. A no-op on one already gone,
                // so a Delete that reaches the same medium twice doesn't fail.
                w.remove(&medium)?;
            }
            Ok(())
        } else {
            brolly_activitypub::inbox::deliver(w, &author_outbox, activity, &received)
                .map(|_| ())
                .map_err(rollback)?;
            grant_access(w, activity, &author.username, &state.base_domain)
        }
    });
    if let Err(e) = stored {
        let what = if deleting { "removing" } else { "storing" };
        tracing::error!(error = %e, "{what} the author's copy failed");
        return Err(DeliverError::Failed);
    }

    // A Follow is also a relationship, not only a notification. Its own write:
    // best effort, and folding it in would let its failure roll back the post.
    // It is a request until the followee's Accept arrives (BR2), at once from
    // an unlocked account or on approval from a locked one; only then does the
    // author's side become a follow (`deliver_locally`).
    if activity["type"] == "Follow"
        && let Some(target) = activity["object"].as_str()
    {
        let _ = author_pod.write(|w| {
            follows::put(
                w,
                actor,
                Role::Requested,
                target,
                &edge_now(),
                activity["id"].as_str(),
            )
        });
    }

    // An Undo of the author's own Follow ends their side of it, whether it
    // was still a request or already a follow (BR2 (4)). The Follow is read
    // from the author's own copy, so only the follower who sent it can undo
    // it.
    if activity["type"] == "Undo"
        && let Some(follow) = activity["object"].as_str()
    {
        let _ = author_pod.write(|w| {
            let Some(sent) = brolly_store::collection::read_record(&*w, follow) else {
                return Ok(());
            };
            if sent["type"] != "Follow" || sent["actor"] != actor {
                return Ok(());
            }
            let Some(followee) = sent["object"].as_str() else {
                return Ok(());
            };
            follows::drop(w, actor, Role::Following, followee)?;
            follows::drop(w, actor, Role::Requested, followee)
        });
    }

    // Bound before the loop, so no read of the pod is held across its awaits.
    let inboxes = recipients(state, &author_pod.read_store(), actor, activity);
    for inbox in inboxes {
        let Ok(url) = url::Url::parse(&inbox) else {
            continue;
        };
        // D12: the switch runs on every delivery, local or not.
        if !brolly_activitypub::should_deliver(&url, &state.base_domain) {
            tracing::debug!(%inbox, "remote delivery suppressed; federation is off");
            continue;
        }
        deliver_locally(state, &inbox, actor, activity, &received).await;
    }

    // The instance is a recipient like any other (D4), and its processor writes
    // the pointer row. This is the only way anything reaches the public index.
    match processor::process_instance(state.stores.instance(), activity) {
        Ok(()) => {}
        Err(e @ ProcessError::ForeignObject) => tracing::warn!(error = %e, "indexing refused"),
        Err(e) => tracing::error!(error = %e, "indexing failed"),
    }

    Ok(())
}

/// The `StoreError` that makes `Pod::write` roll back, keeping the failure's
/// message for the log. A delivery failure isn't a storage error, but the
/// closure has to return one to abort.
fn rollback(e: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(e.to_string())
}

// --- read access follows the publication (spec 4, H5, ADR 0017) -------------

/// The WAC namespace.
const ACL: &str = "http://www.w3.org/ns/auth/acl#";

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn triple(graph: &str, subject: &str, predicate: &str, object: &str) -> Quad {
    Quad::new(
        NamedOrBlankNode::NamedNode(iri(subject)),
        iri(predicate),
        Term::NamedNode(iri(object)),
        GraphName::NamedNode(iri(graph)),
    )
}

/// Write the audience + author ACLs for everything a publication mints (spec
/// 4, H5), inside the same write that stored it.
///
/// Only a `Create` publishes: its embedded object is the note, and the minted
/// resources are the note, the activity, and each medium the composer minted
/// for it. A `Follow` or a `Like` is stored here too, but it is not a
/// publication — it has no audience to map, and its access stays today's
/// owner-only.
///
/// A medium the member linked from their own Solid data is deliberately not
/// granted: the composer minted the post's media, not the member's, and the
/// server deciding to publish a member's private resource because it was
/// named in a note is a privacy decision the server must not make (H6's
/// avatar reasoning, one surface over). The member shares it with an `.acl`
/// if they want it read.
fn grant_access(
    w: &mut PodWrite<'_>,
    activity: &Value,
    username: &str,
    base_domain: &str,
) -> Result<(), StoreError> {
    if activity["type"] != "Create"
        || !activity
            .get("object")
            .is_some_and(|object| object.is_object())
    {
        return Ok(());
    }
    let note = &activity["object"];

    let base = format!("https://{username}.{base_domain}");
    let actor = webid::actor(username, base_domain);
    let author = webid::webid(username, base_domain);
    let followers = webid::followers(username, base_domain);
    // The snapshot is taken in the same write that stores the post, so the
    // grants and the note can never disagree about who followed whom at
    // compose time — the snapshot is the model (spec 4, H5).
    let snapshot = local_follower_webids(w, &actor, base_domain);
    let grants =
        brolly_mastodon::compose::read_grants(note, &followers, &snapshot, |addressed: &str| {
            webid_of(addressed, base_domain)
        });

    let mut minted = vec![
        activity["id"].as_str().unwrap_or_default().to_string(),
        note["id"].as_str().unwrap_or_default().to_string(),
    ];
    minted.extend(brolly_mastodon::compose::minted_media(note, &base));
    for resource in minted {
        write_acl(w, &resource, &author, &grants)?;
    }
    Ok(())
}

/// Write the ACL for one minted resource (spec 4, H5).
///
/// The author's own grant is on every one of these, and it has to be: the
/// closest ACL governs to the exclusion of every ancestor's (`authz::wac`
/// resolves the most specific existing ACL and reads only it), so an
/// audience-only ACL would leave the author — not being among their own
/// followers — holding nothing at all on their own followers-only note, with
/// no `Control` to fix it with. The same shape the root ACL provisions
/// (`provision.rs`), minus `acl:default`: attachments are *beside* their
/// note, not inside it, and default-inheritance is for subtrees, not
/// siblings.
///
/// An ordinary auxiliary beside the resource, so the member can tighten or
/// loosen it afterwards under stage 0's `Control` rule: the composer's grant
/// is a default, not a leash.
fn write_acl(
    w: &mut PodWrite<'_>,
    resource: &str,
    author: &str,
    grants: &[brolly_mastodon::compose::ReadGrant],
) -> Result<(), StoreError> {
    let acl = format!("{resource}.acl");
    let owner = format!("{acl}#owner");
    let mut quads = vec![
        triple(&acl, &owner, &format!("{ACL}accessTo"), resource),
        triple(&acl, &owner, &format!("{ACL}mode"), &format!("{ACL}Read")),
        triple(&acl, &owner, &format!("{ACL}mode"), &format!("{ACL}Write")),
        triple(
            &acl,
            &owner,
            &format!("{ACL}mode"),
            &format!("{ACL}Control"),
        ),
        triple(&acl, &owner, &format!("{ACL}agent"), author),
    ];
    for (i, grant) in grants.iter().enumerate() {
        let auth = format!("{acl}#read-{i}");
        quads.push(triple(&acl, &auth, &format!("{ACL}accessTo"), resource));
        quads.push(triple(
            &acl,
            &auth,
            &format!("{ACL}mode"),
            &format!("{ACL}Read"),
        ));
        match grant {
            brolly_mastodon::compose::ReadGrant::Public => quads.push(triple(
                &acl,
                &auth,
                &format!("{ACL}agentClass"),
                vocab::FOAF_AGENT,
            )),
            brolly_mastodon::compose::ReadGrant::Agent(webid) => {
                quads.push(triple(&acl, &auth, &format!("{ACL}agent"), webid))
            }
        }
    }
    w.put(&acl, Content::Auxiliary(&quads)).map(|_| ())
}

/// The author's local followers' WebIDs, snapshotted against the store in the
/// compose write (spec 4, H5).
///
/// Local only: a remote follower cannot authenticate here while federation is
/// off, and when ADR 0016's switch flips, the named grants it would need are a
/// deliberate reopening — not a grant to invent now for agents that cannot
/// present them.
fn local_follower_webids(store: &impl PodRead, actor: &str, base_domain: &str) -> Vec<String> {
    follows::followers(store, actor)
        .iter()
        .filter_map(|follower| webid_of(follower, base_domain))
        .collect()
}

/// A local actor IRI's WebID — the identity its holder actually authenticates
/// as on the pod surface. `None` for anything else: a remote IRI is named as
/// it was addressed, and a resource IRI is not a person.
fn webid_of(actor: &str, base_domain: &str) -> Option<String> {
    let url = url::Url::parse(actor).ok()?;
    let username = extract::subdomain_user(url.host_str()?, base_domain)?;
    (url.path() == "/actor").then(|| webid::webid(&username, base_domain))
}

/// The composer's media for the note a `Delete` names, read from the store in
/// the same write that removes the note (spec 4, H5): deleting a status
/// deletes its media — Mastodon's own semantics, and the only thing that
/// keeps public media from quietly outliving their post. A medium the member
/// linked from their own Solid data is not the post's and survives (recorded,
/// accepted, in ADR 0017).
fn media_of(store: &impl PodRead, activity: &Value, base: &str) -> Vec<String> {
    activity["object"]
        .as_str()
        .and_then(|target| brolly_store::collection::read_record(store, target))
        .map(|note| brolly_mastodon::compose::minted_media(&note, base))
        .unwrap_or_default()
}

/// Which inboxes this activity is for.
fn recipients(
    state: &AppState,
    author_pod: &impl PodRead,
    actor: &str,
    activity: &Value,
) -> Vec<String> {
    // An answer to a Follow is between the two of them; it is not a post for
    // the author's followers. Its object is the Follow's id, which is on the
    // follower's host.
    if matches!(activity["type"].as_str(), Some("Accept" | "Reject")) {
        return activity["object"]
            .as_str()
            .and_then(|follow| inbox_of_actor_or_note(state, follow))
            .into_iter()
            .collect();
    }

    // An Undo of the author's own Follow goes to whoever it followed. Its
    // object is the Follow's id, on the author's own host, so routing by the
    // object would send it back to the author.
    if activity["type"] == "Undo"
        && let Some(follow) = activity["object"].as_str()
        && let Some(sent) = brolly_store::collection::read_record(author_pod, follow)
        && sent["type"] == "Follow"
        && sent["actor"] == actor
        && let Some(followee) = sent["object"].as_str()
    {
        return inbox_of_actor_or_note(state, followee)
            .into_iter()
            .collect();
    }

    let mut inboxes: Vec<String> = follows::followers(author_pod, actor)
        .into_iter()
        .map(|follower| inbox_for(&follower))
        .collect();

    // A Follow, Like or Delete also goes to whoever it is *about*, who is
    // usually not a follower — that is the whole point of the notification.
    if let Some(target) = activity["object"].as_str()
        && let Some(inbox) = inbox_of_actor_or_note(state, target)
    {
        inboxes.push(inbox);
    }

    inboxes.sort();
    inboxes.dedup();
    inboxes
}

/// The inbox of an actor IRI.
fn inbox_for(actor: &str) -> String {
    format!("{}/inbox", actor.trim_end_matches("/actor"))
}

/// The inbox to notify about `target`, which may be an actor or a note.
///
/// A note IRI names its owner — that is why status lookup needs no routing
/// table — so a Like on `https://alice.host/~/notes/1` reaches alice.
fn inbox_of_actor_or_note(state: &AppState, target: &str) -> Option<String> {
    let url = url::Url::parse(target).ok()?;
    let host = url.host_str()?;
    let username = extract::subdomain_user(host, &state.base_domain)?;
    Some(webid::inbox(&username, &state.base_domain))
}

/// Hand an activity to a local recipient, in process.
async fn deliver_locally(
    state: &AppState,
    inbox: &str,
    _actor: &str,
    activity: &Value,
    received: &str,
) {
    let Ok(url) = url::Url::parse(inbox) else {
        return;
    };
    let Some(host) = url.host_str() else { return };
    let Some(username) = extract::subdomain_user(host, &state.base_domain) else {
        // The instance's own inbox is handled by the Instance recipient below.
        return;
    };

    let Ok(Some(user)) = db::find_by_username(&state.pool, &username).await else {
        return;
    };
    if !user.is_active() {
        return;
    }
    let Ok(pod) = state.stores.pod(user.id) else {
        return;
    };

    // A Follow arriving establishes the relationship in the recipient's pod,
    // which is what delivery reads to resolve recipients next time — *unless*
    // the account is locked, in which case it waits for approval instead.
    //
    // This is the whole of what "locked" means, and the predecessor recorded
    // the follow unconditionally, so the flag did nothing. It did nothing
    // invisibly, too: the profile still rendered the lock.
    //
    // FEDERATION: this writes before `processor::process_member` applies its
    // origin check (stage 0, A1). That is only safe while every activity here
    // came through `outbox::deliver` with an actor the server set. Revisit when
    // federation is enabled (ADR 0016): an inbound Follow's `actor` must be
    // verified before it is recorded as a follower.
    //
    // Only the member the Follow names records it. A Follow also reaches the
    // author's followers (`recipients`), and each of them used to record it in
    // their own pod, under the followee's graph.
    let me = webid::actor(&user.username, &state.base_domain);
    let mut accepted_at_once = false;
    if activity["type"] == "Follow"
        && let Some(target) = activity["object"].as_str()
        && let Some(follower) = activity["actor"].as_str()
        && target == me
    {
        let webid = webid::webid(&user.username, &state.base_domain);
        let document = webid::profile_document(&user.username, &state.base_domain);
        // The lock is read in the same write that records the follow, so the
        // two can't disagree.
        let _ = pod.write(|w| {
            let role = if brolly_solid::profile::read(&*w, &webid, &document).locked {
                Role::Pending
            } else {
                accepted_at_once = true;
                Role::Follower
            };
            follows::put(
                w,
                target,
                role,
                follower,
                &edge_now(),
                activity["id"].as_str(),
            )
        });
    }

    // A refusal isn't a failure: the activity named a graph its actor doesn't
    // own. Delivery to every other recipient carries on either way.
    let outbox = webid::outbox(&user.username, &state.base_domain);
    match pod
        .write(|w| {
            Ok(processor::process_member(
                w, inbox, &outbox, activity, received,
            ))
        })
        .map_err(ProcessError::from)
        .flatten()
    {
        Ok(()) => {}
        Err(e @ ProcessError::ForeignObject) => {
            tracing::warn!(error = %e, %inbox, "local delivery refused");
        }
        Err(e) => tracing::error!(error = %e, %inbox, "local delivery failed"),
    }

    // An unlocked account answers a Follow at once (BR2 (2)). The answer is a
    // real Accept, published from the followee's outbox, so it reaches the
    // follower the way every other activity does, and the follower's side
    // (below) only ever changes on an Accept. It goes out after the Follow is
    // in the followee's inbox. Delivery is recursive here, so it is boxed.
    if accepted_at_once && let Some(follow) = activity["id"].as_str() {
        let base = format!("https://{}.{}", user.username, state.base_domain);
        let accept = as_activity(
            &json!({"type": "Accept", "object": follow}),
            &me,
            &base,
            &now(),
        );
        if let Err(e) = Box::pin(deliver(state, &user, &me, &accept)).await {
            tracing::error!(error = ?e, "the automatic Accept failed");
        }
    }

    // An answer arriving at the follower names the Follow by id. Only a Follow
    // this member sent, to the answer's actor, counts: anything else would let
    // anyone make this member follow them.
    if let Some(kind @ ("Accept" | "Reject")) = activity["type"].as_str()
        && let Some(follow) = activity["object"].as_str()
        && let Some(answerer) = activity["actor"].as_str()
    {
        let _ = pod.write(|w| {
            let ours = brolly_store::collection::read_record(&*w, follow).is_some_and(|sent| {
                sent["type"] == "Follow"
                    && sent["actor"] == me.as_str()
                    && sent["object"] == answerer
            });
            if !ours {
                return Ok(());
            }
            let requested = follows::edge(&*w, &me, Role::Requested, answerer);
            follows::drop(w, &me, Role::Requested, answerer)?;
            if kind == "Accept" {
                let via = requested.and_then(|e| e.via);
                follows::put(
                    w,
                    &me,
                    Role::Following,
                    answerer,
                    &edge_now(),
                    via.as_deref().or(Some(follow)),
                )?;
            }
            Ok(())
        });
    }

    // An Undo arriving at the followee ends their side (BR2 (5)): the follower
    // edge, or the request still waiting. The Follow is read from this
    // member's own inbox, and counts only if the undoer sent it, to them.
    if activity["type"] == "Undo"
        && let Some(follow) = activity["object"].as_str()
        && let Some(undoer) = activity["actor"].as_str()
    {
        let _ = pod.write(|w| {
            let received = brolly_store::collection::read_record(&*w, follow);
            let theirs = received.is_some_and(|f| {
                f["type"] == "Follow" && f["actor"] == undoer && f["object"] == me.as_str()
            });
            if !theirs {
                return Ok(());
            }
            follows::drop(w, &me, Role::Follower, undoer)?;
            follows::drop(w, &me, Role::Pending, undoer)
        });
    }
}

fn server_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Something went wrong. Try again.",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTOR: &str = "https://alice.brolly.test/actor";
    const BASE: &str = "https://alice.brolly.test";

    #[test]
    fn a_bare_object_is_wrapped_in_a_create() {
        let activity = as_activity(
            &json!({"type": "Note", "content": "hello", "to": ["public"]}),
            ACTOR,
            BASE,
            "2026-08-26T12:00:00Z",
        );

        assert_eq!(activity["type"], "Create");
        assert_eq!(activity["actor"], ACTOR);
        assert_eq!(activity["object"]["content"], "hello");
        assert_eq!(activity["object"]["attributedTo"], ACTOR);
        assert_eq!(
            activity["to"],
            json!(["public"]),
            "addressing must survive the wrap, or a public post becomes private"
        );
    }

    #[test]
    fn a_wrapped_object_gets_an_iri_in_its_authors_pod() {
        let activity = as_activity(
            &json!({"type": "Note", "content": "hello"}),
            ACTOR,
            BASE,
            "2026-08-26T12:00:00Z",
        );
        let object = activity["object"]["id"].as_str().expect("an object IRI");
        assert!(
            object.starts_with("https://alice.brolly.test/~/"),
            "content lives in the author's pod (D2): {object}"
        );
    }

    #[test]
    fn an_activity_is_left_as_one() {
        for kind in ["Follow", "Like", "Announce", "Delete", "Undo"] {
            let activity = as_activity(
                &json!({"type": kind, "object": "https://bob.brolly.test/actor"}),
                ACTOR,
                BASE,
                "2026-08-26T12:00:00Z",
            );
            assert_eq!(activity["type"], kind, "{kind} was rewrapped");
            assert_eq!(activity["object"], "https://bob.brolly.test/actor");
            assert_eq!(activity["actor"], ACTOR);
        }
    }

    #[test]
    fn the_actor_is_always_the_outbox_owner() {
        // A client must not be able to publish as somebody else by saying so.
        let activity = as_activity(
            &json!({"type": "Create", "actor": "https://mallory.example/actor"}),
            ACTOR,
            BASE,
            "2026-08-26T12:00:00Z",
        );
        assert_eq!(activity["actor"], ACTOR);
    }

    #[test]
    fn a_create_gets_a_minted_object_id_whatever_the_client_claimed() {
        let activity = as_activity(
            &json!({
                "type": "Create",
                "object": {"type": "Note", "id": "https://alice.brolly.test/~/.acl", "content": "hello"},
            }),
            ACTOR,
            BASE,
            "2026-08-26T12:00:00Z",
        );
        let id = activity["object"]["id"].as_str().expect("an object IRI");
        assert!(
            id.starts_with("https://alice.brolly.test/~/notes/"),
            "the client chose where content lives: {id}"
        );
        assert_eq!(
            activity["object"]["content"], "hello",
            "minting the id must keep the object"
        );
    }

    #[test]
    fn a_create_is_attributed_to_the_outbox_owner() {
        // Mastodon's timelines render a post under its `attributedTo`, so a
        // client-chosen one publishes under somebody else's name.
        let activity = as_activity(
            &json!({
                "type": "Create",
                "object": {
                    "type": "Note",
                    "content": "bob said this",
                    "attributedTo": "https://bob.brolly.test/actor",
                },
            }),
            ACTOR,
            BASE,
            "2026-08-26T12:00:00Z",
        );
        assert_eq!(activity["object"]["attributedTo"], ACTOR);
    }

    #[test]
    fn a_bare_object_claiming_an_id_gets_a_minted_one() {
        let activity = as_activity(
            &json!({"type": "Note", "id": "https://alice.brolly.test/~/.acl"}),
            ACTOR,
            BASE,
            "2026-08-26T12:00:00Z",
        );
        let id = activity["object"]["id"].as_str().expect("an object IRI");
        assert!(id.starts_with("https://alice.brolly.test/~/notes/"), "{id}");
    }

    #[test]
    fn any_other_activity_names_an_embedded_object_by_its_id() {
        for kind in ["Delete", "Undo", "Like", "Follow", "Announce"] {
            let activity = as_activity(
                &json!({
                    "type": kind,
                    "object": {"type": "Tombstone", "id": "https://bob.brolly.test/~/notes/1"},
                }),
                ACTOR,
                BASE,
                "2026-08-26T12:00:00Z",
            );
            assert_eq!(
                activity["object"], "https://bob.brolly.test/~/notes/1",
                "{kind} kept its embedded object"
            );
        }
    }

    #[test]
    fn an_embedded_object_with_no_id_is_left_for_deliver_to_refuse() {
        // There's nothing to name it by, so as_activity can't flatten it.
        let activity = as_activity(
            &json!({"type": "Like", "object": {"type": "Note"}}),
            ACTOR,
            BASE,
            "2026-08-26T12:00:00Z",
        );
        assert!(activity["object"].is_object());
    }

    fn activity_id(base: &str) -> String {
        format!("{base}/~/activities/{}", uuid::Uuid::new_v4())
    }

    fn note_id(base: &str) -> String {
        format!(
            "{base}/~/notes/{}",
            brolly_mastodon::status_id::mint_note_id()
        )
    }

    #[test]
    fn what_as_activity_produces_deliver_accepts() {
        for body in [
            json!({"type": "Note", "content": "hello"}),
            json!({"type": "Create", "object": {"type": "Note", "id": "https://alice.brolly.test/~/.acl"}}),
            json!({"type": "Create", "object": "https://alice.brolly.test/~/.acl"}),
            json!({"type": "Delete", "object": {"type": "Tombstone", "id": "https://alice.brolly.test/~/notes/1"}}),
            json!({"type": "Like", "object": "https://bob.brolly.test/~/notes/1"}),
        ] {
            let activity = as_activity(&body, ACTOR, BASE, "2026-08-26T12:00:00Z");
            assert_eq!(authored(&activity, BASE), Ok(()), "{activity}");
        }
    }

    #[test]
    fn deliver_refuses_an_activity_id_it_did_not_mint() {
        for id in [
            "https://alice.brolly.test/~/.acl".to_string(),
            activity_id("https://bob.brolly.test"),
            format!("{BASE}/~/activities/"),
            format!("{BASE}/~/activities/../.acl"),
            format!("{BASE}/~/activities/a/b"),
        ] {
            let activity =
                json!({"type": "Like", "id": id, "object": "https://bob.brolly.test/~/notes/1"});
            assert_eq!(authored(&activity, BASE), Err(Refusal::ActivityId), "{id}");
        }
        assert_eq!(
            authored(&json!({"type": "Like"}), BASE),
            Err(Refusal::ActivityId)
        );
    }

    #[test]
    fn deliver_refuses_a_create_whose_object_id_it_did_not_mint() {
        for object in [
            json!({"type": "Note", "id": "https://alice.brolly.test/~/.acl"}),
            json!({"type": "Note", "id": note_id("https://bob.brolly.test")}),
            json!({"type": "Note", "id": format!("{BASE}/~/notes/not-a-ulid")}),
            json!({"type": "Note"}),
        ] {
            let activity = json!({"type": "Create", "id": activity_id(BASE), "object": object});
            assert_eq!(
                authored(&activity, BASE),
                Err(Refusal::ObjectId),
                "{object}"
            );
        }
    }

    #[test]
    fn deliver_refuses_any_other_activity_that_embeds_its_object() {
        for kind in ["Delete", "Undo", "Like", "Follow", "Announce"] {
            let activity =
                json!({"type": kind, "id": activity_id(BASE), "object": {"id": note_id(BASE)}});
            assert_eq!(
                authored(&activity, BASE),
                Err(Refusal::EmbeddedObject),
                "{kind}"
            );
        }
    }

    #[test]
    fn an_inbox_is_derived_from_an_actor_iri() {
        assert_eq!(
            inbox_for("https://bob.brolly.test/actor"),
            "https://bob.brolly.test/inbox"
        );
    }
}
