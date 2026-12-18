//! A member's Mastodon choices as RDF documents in their pod (spec T11,
//! T13): `/~/settings/moderation.ttl` (blocks, mutes, domain blocks) and
//! `/~/settings/mastodon.ttl` (posting defaults, markers, pins, what they
//! did with conversations and notifications).
//!
//! Pure: quads in, structs out, and back. Nothing here opens or writes a
//! store (the architecture test keeps this crate write-free); the server
//! does the `Pod::write`.
//!
//! **Mapped, one node per entry**, so a hand edit can never make the whole
//! document undecodable: a read is lenient (an entry missing what it needs
//! is skipped, an expired mute reads as absent), and a write re-encodes the
//! whole document from the struct.

use std::collections::BTreeMap;

use brolly_domain::vocab;
use oxigraph::model::{GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, Term};

/// Blocks, mutes and domain blocks (spec T11).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Moderation {
    pub blocks: Vec<Block>,
    pub mutes: Vec<Mute>,
    pub domains: Vec<DomainBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    /// The entry's fragment after `block-`.
    pub key: String,
    /// The blocked actor's IRI.
    pub agent: String,
    pub created: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mute {
    pub key: String,
    pub agent: String,
    pub created: String,
    /// When the mute ends; `None` is indefinite.
    pub expires: Option<String>,
    pub hide_notifications: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainBlock {
    pub key: String,
    pub domain: String,
    pub created: String,
}

impl Moderation {
    pub fn blocks(&self, agent: &str) -> bool {
        self.blocks.iter().any(|b| b.agent == agent)
    }

    pub fn mute_of(&self, agent: &str) -> Option<&Mute> {
        self.mutes.iter().find(|m| m.agent == agent)
    }
}

/// Posting defaults (spec T13).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preferences {
    pub visibility: Option<String>,
    pub sensitive: Option<bool>,
    pub language: Option<String>,
}

/// A reading position (spec T13).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub timeline: String,
    pub last_read_id: String,
    pub version: u64,
    pub updated_at: String,
}

/// A pinned status (spec T13).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// The pinned note's ULID.
    pub key: String,
    /// The pinned note's IRI.
    pub status: String,
    pub created: String,
}

/// What the member did with a conversation (spec T8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationMark {
    /// The conversation's id: its root's status id.
    pub root: String,
    pub read_through: Option<String>,
    pub hidden_through: Option<String>,
}

/// Everything in `/~/settings/mastodon.ttl`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MastodonSettings {
    pub preferences: Preferences,
    pub markers: Vec<Marker>,
    pub pins: Vec<Pin>,
    pub conversations: Vec<ConversationMark>,
    /// Notifications at or before this are cleared (spec T9).
    pub cleared_before: Option<String>,
    /// Notification ids dismissed one by one since the last clear.
    pub dismissed: Vec<String>,
    /// Followed hashtags (Tier 2, spec T6).
    pub followed_tags: Vec<FollowedTag>,
    /// Private notes on accounts (Tier 2, spec T2).
    pub notes: Vec<AccountNote>,
    /// Muted threads (Tier 2, spec T2).
    pub thread_mutes: Vec<ThreadMute>,
    /// The member's own poll votes (Tier 2, spec T4).
    pub votes: Vec<PollVote>,
    /// Entries this version doesn't know, kept on rewrite.
    pub unknown: Vec<Unknown>,
}

/// One triple of an entry this version doesn't read: its fragment,
/// predicate and object, written back as it was.
pub type Unknown = (String, String, Term);

/// A followed hashtag (spec T6): `#followed-tag-{tag}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedTag {
    /// The tag key: lower-cased, NFC, without `#`.
    pub tag: String,
    pub created: String,
}

/// A private note on an account (spec T2): `#note-{h}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountNote {
    /// The first 16 hex of the SHA-256 of the agent IRI.
    pub key: String,
    pub agent: String,
    pub comment: String,
}

/// A muted thread (spec T2): `#thread-{root status id}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMute {
    /// The root's status id.
    pub root: String,
    /// The root note's IRI.
    pub status: String,
}

/// The member's own vote in a poll (spec T4): `#vote-{h}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PollVote {
    pub key: String,
    /// The `Question`'s IRI.
    pub question: String,
    /// The chosen option indexes.
    pub choices: Vec<usize>,
    /// The poll's `pollStartedAt` when voted, if it had one (an edit that
    /// changes the options resets the poll).
    pub started_at: Option<String>,
    pub created: String,
}

impl MastodonSettings {
    pub fn conversation(&self, root: &str) -> Option<&ConversationMark> {
        self.conversations.iter().find(|c| c.root == root)
    }
}

/// The moderation document under a storage root (`https://alice.{base}/~/`).
pub fn moderation_document(root: &str) -> String {
    format!("{root}settings/moderation.ttl")
}

/// The Mastodon settings document under a storage root.
pub fn mastodon_document(root: &str) -> String {
    format!("{root}settings/mastodon.ttl")
}

/// A receipt or edge stamp at one fixed width, nine fraction digits, so
/// stamps compare as text (spec T9, "Where this has to guess" 9):
/// `…:00Z` and `…:00.5Z` become `…:00.000000000Z` and `…:00.500000000Z`.
/// Anything not ending in `Z` is returned as it is.
pub fn fixed_width(stamp: &str) -> String {
    let Some(body) = stamp.strip_suffix('Z') else {
        return stamp.to_string();
    };
    let (seconds, fraction) = body.split_once('.').unwrap_or((body, ""));
    let mut digits: String = fraction.chars().take(9).collect();
    while digits.len() < 9 {
        digits.push('0');
    }
    format!("{seconds}.{digits}Z")
}

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

/// Each entry node's predicates and values, grouped by its fragment.
pub(crate) type Nodes = BTreeMap<String, Vec<(String, Term)>>;

pub(crate) fn nodes(quads: impl Iterator<Item = Quad>, doc: &str) -> Nodes {
    let prefix = format!("{doc}#");
    let mut nodes = Nodes::new();
    for quad in quads {
        let NamedOrBlankNode::NamedNode(subject) = &quad.subject else {
            continue;
        };
        let Some(fragment) = subject.as_str().strip_prefix(&prefix) else {
            continue;
        };
        nodes
            .entry(fragment.to_string())
            .or_default()
            .push((quad.predicate.as_str().to_string(), quad.object));
    }
    nodes
}

fn value(term: &Term) -> Option<String> {
    match term {
        Term::Literal(l) => Some(l.value().to_string()),
        Term::NamedNode(n) => Some(n.as_str().to_string()),
        _ => None,
    }
}

pub(crate) fn one(entry: &[(String, Term)], predicate: &str) -> Option<String> {
    entry
        .iter()
        .find(|(p, _)| p == predicate)
        .and_then(|(_, o)| value(o))
}

pub(crate) fn all(entry: &[(String, Term)], predicate: &str) -> Vec<String> {
    entry
        .iter()
        .filter(|(p, _)| p == predicate)
        .filter_map(|(_, o)| value(o))
        .collect()
}

fn has_type(entry: &[(String, Term)], class: &str) -> bool {
    entry
        .iter()
        .any(|(p, o)| p == vocab::RDF_TYPE && value(o).as_deref() == Some(class))
}

pub(crate) fn flag(entry: &[(String, Term)], predicate: &str) -> Option<bool> {
    one(entry, predicate).and_then(|v| match v.as_str() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    })
}

/// Read the moderation document's quads. Lenient: an entry without its
/// agent or domain is ignored, and a mute whose `expiresAt` is at or before
/// `now` reads as absent.
pub fn read_moderation(quads: impl Iterator<Item = Quad>, doc: &str, now: &str) -> Moderation {
    let now = fixed_width(now);
    let mut moderation = Moderation::default();
    for (fragment, entry) in nodes(quads, doc) {
        let created = one(&entry, vocab::DCTERMS_CREATED).unwrap_or_default();
        if let Some(key) = fragment.strip_prefix("block-") {
            if has_type(&entry, vocab::BROLLY_BLOCK)
                && let Some(agent) = one(&entry, vocab::BROLLY_AGENT)
            {
                moderation.blocks.push(Block {
                    key: key.to_string(),
                    agent,
                    created,
                });
            }
        } else if let Some(key) = fragment.strip_prefix("mute-") {
            if has_type(&entry, vocab::BROLLY_MUTE)
                && let Some(agent) = one(&entry, vocab::BROLLY_AGENT)
            {
                let expires = one(&entry, vocab::BROLLY_EXPIRES_AT);
                if expires.as_deref().is_some_and(|e| fixed_width(e) <= now) {
                    continue;
                }
                moderation.mutes.push(Mute {
                    key: key.to_string(),
                    agent,
                    created,
                    expires,
                    hide_notifications: flag(&entry, vocab::BROLLY_HIDE_NOTIFICATIONS)
                        .unwrap_or(true),
                });
            }
        } else if let Some(key) = fragment.strip_prefix("domain-")
            && has_type(&entry, vocab::BROLLY_DOMAIN_BLOCK)
            && let Some(domain) = one(&entry, vocab::BROLLY_DOMAIN)
        {
            moderation.domains.push(DomainBlock {
                key: key.to_string(),
                domain,
                created,
            });
        }
    }
    // Newest first, as every list answers them.
    moderation.blocks.sort_by(|a, b| b.created.cmp(&a.created));
    moderation.mutes.sort_by(|a, b| b.created.cmp(&a.created));
    moderation.domains.sort_by(|a, b| b.created.cmp(&a.created));
    moderation
}

pub(crate) struct Encoder<'a> {
    pub(crate) doc: &'a str,
    pub(crate) quads: Vec<Quad>,
}

impl Encoder<'_> {
    pub(crate) fn node(&self, fragment: &str) -> NamedOrBlankNode {
        NamedOrBlankNode::NamedNode(iri(&format!("{}#{fragment}", self.doc)))
    }

    pub(crate) fn push(&mut self, fragment: &str, predicate: &str, object: Term) {
        let quad = Quad::new(
            self.node(fragment),
            iri(predicate),
            object,
            GraphName::NamedNode(iri(self.doc)),
        );
        self.quads.push(quad);
    }

    pub(crate) fn text(&mut self, fragment: &str, predicate: &str, value: &str) {
        self.push(
            fragment,
            predicate,
            Term::Literal(Literal::new_simple_literal(value)),
        );
    }

    pub(crate) fn typed(&mut self, fragment: &str, predicate: &str, value: &str, datatype: &str) {
        self.push(
            fragment,
            predicate,
            Term::Literal(Literal::new_typed_literal(value, iri(datatype))),
        );
    }

    pub(crate) fn link(&mut self, fragment: &str, predicate: &str, target: &str) {
        match NamedNode::new(target) {
            Ok(node) => self.push(fragment, predicate, Term::NamedNode(node)),
            Err(_) => self.text(fragment, predicate, target),
        }
    }

    pub(crate) fn unknown(&mut self, entries: &[Unknown]) {
        for (fragment, predicate, object) in entries {
            self.push(fragment, predicate, object.clone());
        }
    }

    pub(crate) fn boolean(&mut self, fragment: &str, predicate: &str, value: bool) {
        self.typed(
            fragment,
            predicate,
            if value { "true" } else { "false" },
            vocab::XSD_BOOLEAN,
        );
    }
}

/// The moderation document as quads, in the document's graph.
pub fn encode_moderation(moderation: &Moderation, doc: &str) -> Vec<Quad> {
    let mut e = Encoder {
        doc,
        quads: Vec::new(),
    };
    for block in &moderation.blocks {
        let f = format!("block-{}", block.key);
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_BLOCK);
        e.link(&f, vocab::BROLLY_AGENT, &block.agent);
        e.text(&f, vocab::DCTERMS_CREATED, &block.created);
    }
    for mute in &moderation.mutes {
        let f = format!("mute-{}", mute.key);
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_MUTE);
        e.link(&f, vocab::BROLLY_AGENT, &mute.agent);
        e.text(&f, vocab::DCTERMS_CREATED, &mute.created);
        if let Some(expires) = &mute.expires {
            e.text(&f, vocab::BROLLY_EXPIRES_AT, expires);
        }
        e.boolean(
            &f,
            vocab::BROLLY_HIDE_NOTIFICATIONS,
            mute.hide_notifications,
        );
    }
    for domain in &moderation.domains {
        let f = format!("domain-{}", domain.key);
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_DOMAIN_BLOCK);
        e.text(&f, vocab::BROLLY_DOMAIN, &domain.domain);
        e.text(&f, vocab::DCTERMS_CREATED, &domain.created);
    }
    e.quads
}

/// Read the Mastodon settings document's quads, leniently.
pub fn read_mastodon(quads: impl Iterator<Item = Quad>, doc: &str) -> MastodonSettings {
    let mut settings = MastodonSettings::default();
    for (fragment, entry) in nodes(quads, doc) {
        if fragment == "preferences" {
            settings.preferences = Preferences {
                visibility: one(&entry, vocab::BROLLY_DEFAULT_VISIBILITY),
                sensitive: flag(&entry, vocab::BROLLY_DEFAULT_SENSITIVE),
                language: one(&entry, vocab::BROLLY_DEFAULT_LANGUAGE),
            };
        } else if fragment == "notifications" {
            settings.cleared_before = one(&entry, vocab::BROLLY_CLEARED_BEFORE);
            let mut dismissed = all(&entry, vocab::BROLLY_DISMISSED);
            dismissed.sort();
            dismissed.dedup();
            settings.dismissed = dismissed;
        } else if fragment.starts_with("marker-") {
            if let (Some(timeline), Some(last_read_id)) = (
                one(&entry, vocab::BROLLY_TIMELINE),
                one(&entry, vocab::BROLLY_LAST_READ_ID),
            ) {
                settings.markers.push(Marker {
                    timeline,
                    last_read_id,
                    version: one(&entry, vocab::BROLLY_VERSION)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0),
                    updated_at: one(&entry, vocab::DCTERMS_MODIFIED).unwrap_or_default(),
                });
            }
        } else if let Some(key) = fragment.strip_prefix("pin-") {
            if let Some(status) = one(&entry, vocab::BROLLY_STATUS) {
                settings.pins.push(Pin {
                    key: key.to_string(),
                    status,
                    created: one(&entry, vocab::DCTERMS_CREATED).unwrap_or_default(),
                });
            }
        } else if let Some(root) = fragment.strip_prefix("conversation-") {
            settings.conversations.push(ConversationMark {
                root: root.to_string(),
                read_through: one(&entry, vocab::BROLLY_READ_THROUGH),
                hidden_through: one(&entry, vocab::BROLLY_HIDDEN_THROUGH),
            });
        } else if fragment.starts_with("followed-tag-") {
            if let Some(tag) = one(&entry, vocab::BROLLY_TAG) {
                settings.followed_tags.push(FollowedTag {
                    tag,
                    created: one(&entry, vocab::DCTERMS_CREATED).unwrap_or_default(),
                });
            }
        } else if let Some(key) = fragment.strip_prefix("note-") {
            if let (Some(agent), Some(comment)) = (
                one(&entry, vocab::BROLLY_AGENT),
                one(&entry, vocab::BROLLY_COMMENT),
            ) {
                settings.notes.push(AccountNote {
                    key: key.to_string(),
                    agent,
                    comment,
                });
            }
        } else if let Some(root) = fragment.strip_prefix("thread-") {
            if let Some(status) = one(&entry, vocab::BROLLY_STATUS) {
                settings.thread_mutes.push(ThreadMute {
                    root: root.to_string(),
                    status,
                });
            }
        } else if let Some(key) = fragment.strip_prefix("vote-") {
            if let Some(question) = one(&entry, vocab::BROLLY_QUESTION) {
                let mut choices: Vec<usize> = all(&entry, vocab::BROLLY_CHOICE)
                    .iter()
                    .filter_map(|c| c.parse().ok())
                    .collect();
                choices.sort_unstable();
                choices.dedup();
                settings.votes.push(PollVote {
                    key: key.to_string(),
                    question,
                    choices,
                    started_at: one(&entry, vocab::BROLLY_POLL_STARTED_AT),
                    created: one(&entry, vocab::DCTERMS_CREATED).unwrap_or_default(),
                });
            }
        } else {
            settings.unknown.extend(keep(&fragment, entry));
        }
    }
    settings
        .followed_tags
        .sort_by(|a, b| b.created.cmp(&a.created));
    // Newest pin first: Mastodon's order for `pinned=true`.
    settings.pins.sort_by(|a, b| b.created.cmp(&a.created));
    settings
}

/// The Mastodon settings document as quads, in the document's graph.
pub fn encode_mastodon(settings: &MastodonSettings, doc: &str) -> Vec<Quad> {
    let mut e = Encoder {
        doc,
        quads: Vec::new(),
    };
    let p = &settings.preferences;
    if let Some(visibility) = &p.visibility {
        e.text("preferences", vocab::BROLLY_DEFAULT_VISIBILITY, visibility);
    }
    if let Some(sensitive) = p.sensitive {
        e.boolean("preferences", vocab::BROLLY_DEFAULT_SENSITIVE, sensitive);
    }
    if let Some(language) = &p.language {
        e.text("preferences", vocab::BROLLY_DEFAULT_LANGUAGE, language);
    }
    for marker in &settings.markers {
        let f = format!("marker-{}", fragment_safe(&marker.timeline));
        e.text(&f, vocab::BROLLY_TIMELINE, &marker.timeline);
        e.text(&f, vocab::BROLLY_LAST_READ_ID, &marker.last_read_id);
        e.typed(
            &f,
            vocab::BROLLY_VERSION,
            &marker.version.to_string(),
            vocab::XSD_INTEGER,
        );
        e.text(&f, vocab::DCTERMS_MODIFIED, &marker.updated_at);
    }
    for pin in &settings.pins {
        let f = format!("pin-{}", fragment_safe(&pin.key));
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_PIN);
        e.link(&f, vocab::BROLLY_STATUS, &pin.status);
        e.text(&f, vocab::DCTERMS_CREATED, &pin.created);
    }
    for mark in &settings.conversations {
        let f = format!("conversation-{}", fragment_safe(&mark.root));
        if let Some(read) = &mark.read_through {
            e.text(&f, vocab::BROLLY_READ_THROUGH, read);
        }
        if let Some(hidden) = &mark.hidden_through {
            e.text(&f, vocab::BROLLY_HIDDEN_THROUGH, hidden);
        }
    }
    if let Some(cleared) = &settings.cleared_before {
        e.text("notifications", vocab::BROLLY_CLEARED_BEFORE, cleared);
    }
    for id in &settings.dismissed {
        e.text("notifications", vocab::BROLLY_DISMISSED, id);
    }
    for followed in &settings.followed_tags {
        let f = format!("followed-tag-{}", tag_fragment(&followed.tag));
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_FOLLOWED_TAG);
        e.text(&f, vocab::BROLLY_TAG, &followed.tag);
        e.text(&f, vocab::DCTERMS_CREATED, &followed.created);
    }
    for note in &settings.notes {
        let f = format!("note-{}", fragment_safe(&note.key));
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_ACCOUNT_NOTE);
        e.link(&f, vocab::BROLLY_AGENT, &note.agent);
        e.text(&f, vocab::BROLLY_COMMENT, &note.comment);
    }
    for mute in &settings.thread_mutes {
        let f = format!("thread-{}", fragment_safe(&mute.root));
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_THREAD_MUTE);
        e.link(&f, vocab::BROLLY_STATUS, &mute.status);
    }
    for vote in &settings.votes {
        let f = format!("vote-{}", fragment_safe(&vote.key));
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_POLL_VOTE);
        e.link(&f, vocab::BROLLY_QUESTION, &vote.question);
        for choice in &vote.choices {
            e.typed(
                &f,
                vocab::BROLLY_CHOICE,
                &choice.to_string(),
                vocab::XSD_INTEGER,
            );
        }
        if let Some(started) = &vote.started_at {
            e.text(&f, vocab::BROLLY_POLL_STARTED_AT, started);
        }
        e.text(&f, vocab::DCTERMS_CREATED, &vote.created);
    }
    e.unknown(&settings.unknown);
    e.quads
}

/// A hashtag key as a fragment: letters, digits (any script) and `_`.
fn tag_fragment(tag: &str) -> String {
    tag.chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}

/// An unread entry's triples, for writing back.
fn keep(fragment: &str, entry: Vec<(String, Term)>) -> Vec<Unknown> {
    entry
        .into_iter()
        .map(|(p, o)| (fragment.to_string(), p, o))
        .collect()
}

// --- Tier 2's documents (spec 2026-12-18, S3) ---------------------------------

/// The lists document under a storage root.
pub fn lists_document(root: &str) -> String {
    format!("{root}settings/lists.ttl")
}

/// The filters document under a storage root.
pub fn filters_document(root: &str) -> String {
    format!("{root}settings/filters.ttl")
}

/// The public featured document (featured tags, endorsements) under a
/// storage root.
pub fn featured_document(root: &str) -> String {
    format!("{root}settings/featured.ttl")
}

/// One list (spec T5): `#list-{uuid}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MastodonList {
    pub id: String,
    pub title: String,
    /// `followed`, `list` or `none`.
    pub replies_policy: String,
    pub exclusive: bool,
    /// The members' actor IRIs.
    pub members: Vec<String>,
    pub created: String,
}

/// Everything in `/~/settings/lists.ttl`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lists {
    pub lists: Vec<MastodonList>,
    pub unknown: Vec<Unknown>,
}

impl Lists {
    pub fn get(&self, id: &str) -> Option<&MastodonList> {
        self.lists.iter().find(|l| l.id == id)
    }
}

/// Read the lists document, leniently. Oldest first, as Mastodon lists
/// them.
pub fn read_lists(quads: impl Iterator<Item = Quad>, doc: &str) -> Lists {
    let mut lists = Lists::default();
    for (fragment, entry) in nodes(quads, doc) {
        if let Some(id) = fragment.strip_prefix("list-")
            && has_type(&entry, vocab::BROLLY_MASTODON_LIST)
        {
            let mut members = all(&entry, vocab::BROLLY_MEMBER);
            members.sort();
            members.dedup();
            lists.lists.push(MastodonList {
                id: id.to_string(),
                title: one(&entry, vocab::DCTERMS_TITLE).unwrap_or_default(),
                replies_policy: one(&entry, vocab::BROLLY_REPLIES_POLICY)
                    .unwrap_or_else(|| "list".into()),
                exclusive: flag(&entry, vocab::BROLLY_EXCLUSIVE).unwrap_or(false),
                members,
                created: one(&entry, vocab::DCTERMS_CREATED).unwrap_or_default(),
            });
        } else {
            lists.unknown.extend(keep(&fragment, entry));
        }
    }
    lists
        .lists
        .sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    lists
}

/// The lists document as quads.
pub fn encode_lists(lists: &Lists, doc: &str) -> Vec<Quad> {
    let mut e = Encoder {
        doc,
        quads: Vec::new(),
    };
    for list in &lists.lists {
        let f = format!("list-{}", fragment_safe(&list.id));
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_MASTODON_LIST);
        e.text(&f, vocab::DCTERMS_TITLE, &list.title);
        e.text(&f, vocab::BROLLY_REPLIES_POLICY, &list.replies_policy);
        e.boolean(&f, vocab::BROLLY_EXCLUSIVE, list.exclusive);
        for member in &list.members {
            e.link(&f, vocab::BROLLY_MEMBER, member);
        }
        e.text(&f, vocab::DCTERMS_CREATED, &list.created);
    }
    e.unknown(&lists.unknown);
    e.quads
}

/// A keyword of a filter (spec T7): `#keyword-{uuid}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterKeyword {
    pub id: String,
    pub keyword: String,
    pub whole_word: bool,
}

/// A status a filter names (spec T7): `#status-{uuid}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterStatus {
    pub id: String,
    /// The note's IRI.
    pub status: String,
}

/// One filter (spec T7): `#filter-{uuid}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub id: String,
    pub title: String,
    /// `home`, `notifications`, `public`, `thread`, `account`.
    pub context: Vec<String>,
    /// `warn`, `hide` or `blur`.
    pub action: String,
    pub expires_at: Option<String>,
    pub keywords: Vec<FilterKeyword>,
    pub statuses: Vec<FilterStatus>,
    pub created: String,
}

/// Everything in `/~/settings/filters.ttl`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters {
    pub filters: Vec<Filter>,
    pub unknown: Vec<Unknown>,
}

impl Filters {
    pub fn get(&self, id: &str) -> Option<&Filter> {
        self.filters.iter().find(|f| f.id == id)
    }
}

/// Read the filters document, leniently: a keyword or status pointing at no
/// filter is dropped. Oldest filter first.
pub fn read_filters(quads: impl Iterator<Item = Quad>, doc: &str) -> Filters {
    let mut filters = Filters::default();
    let mut keywords: Vec<(String, FilterKeyword)> = Vec::new();
    let mut statuses: Vec<(String, FilterStatus)> = Vec::new();
    let filter_prefix = format!("{doc}#filter-");
    for (fragment, entry) in nodes(quads, doc) {
        if let Some(id) = fragment.strip_prefix("filter-")
            && has_type(&entry, vocab::BROLLY_MASTODON_FILTER)
        {
            let mut context = all(&entry, vocab::BROLLY_CONTEXT);
            context.sort();
            context.dedup();
            filters.filters.push(Filter {
                id: id.to_string(),
                title: one(&entry, vocab::DCTERMS_TITLE).unwrap_or_default(),
                context,
                action: one(&entry, vocab::BROLLY_ACTION).unwrap_or_else(|| "warn".into()),
                expires_at: one(&entry, vocab::BROLLY_EXPIRES_AT),
                keywords: Vec::new(),
                statuses: Vec::new(),
                created: one(&entry, vocab::DCTERMS_CREATED).unwrap_or_default(),
            });
        } else if let Some(id) = fragment.strip_prefix("keyword-") {
            if let (Some(owner), Some(keyword)) = (
                one(&entry, vocab::BROLLY_FILTER)
                    .and_then(|f| f.strip_prefix(&filter_prefix).map(str::to_string)),
                one(&entry, vocab::BROLLY_KEYWORD),
            ) {
                keywords.push((
                    owner,
                    FilterKeyword {
                        id: id.to_string(),
                        keyword,
                        whole_word: flag(&entry, vocab::BROLLY_WHOLE_WORD).unwrap_or(true),
                    },
                ));
            }
        } else if let Some(id) = fragment.strip_prefix("status-") {
            if let (Some(owner), Some(status)) = (
                one(&entry, vocab::BROLLY_FILTER)
                    .and_then(|f| f.strip_prefix(&filter_prefix).map(str::to_string)),
                one(&entry, vocab::BROLLY_STATUS),
            ) {
                statuses.push((
                    owner,
                    FilterStatus {
                        id: id.to_string(),
                        status,
                    },
                ));
            }
        } else {
            filters.unknown.extend(keep(&fragment, entry));
        }
    }
    keywords.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    statuses.sort_by(|a, b| a.1.id.cmp(&b.1.id));
    for (owner, keyword) in keywords {
        if let Some(filter) = filters.filters.iter_mut().find(|f| f.id == owner) {
            filter.keywords.push(keyword);
        }
    }
    for (owner, status) in statuses {
        if let Some(filter) = filters.filters.iter_mut().find(|f| f.id == owner) {
            filter.statuses.push(status);
        }
    }
    filters
        .filters
        .sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
    filters
}

/// The filters document as quads.
pub fn encode_filters(filters: &Filters, doc: &str) -> Vec<Quad> {
    let mut e = Encoder {
        doc,
        quads: Vec::new(),
    };
    for filter in &filters.filters {
        let f = format!("filter-{}", fragment_safe(&filter.id));
        let node = format!("{doc}#{f}");
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_MASTODON_FILTER);
        e.text(&f, vocab::DCTERMS_TITLE, &filter.title);
        for context in &filter.context {
            e.text(&f, vocab::BROLLY_CONTEXT, context);
        }
        e.text(&f, vocab::BROLLY_ACTION, &filter.action);
        if let Some(expires) = &filter.expires_at {
            e.text(&f, vocab::BROLLY_EXPIRES_AT, expires);
        }
        e.text(&f, vocab::DCTERMS_CREATED, &filter.created);
        for keyword in &filter.keywords {
            let k = format!("keyword-{}", fragment_safe(&keyword.id));
            e.link(&k, vocab::RDF_TYPE, vocab::BROLLY_FILTER_KEYWORD);
            e.link(&k, vocab::BROLLY_FILTER, &node);
            e.text(&k, vocab::BROLLY_KEYWORD, &keyword.keyword);
            e.boolean(&k, vocab::BROLLY_WHOLE_WORD, keyword.whole_word);
        }
        for status in &filter.statuses {
            let k = format!("status-{}", fragment_safe(&status.id));
            e.link(&k, vocab::RDF_TYPE, vocab::BROLLY_FILTER_STATUS);
            e.link(&k, vocab::BROLLY_FILTER, &node);
            e.link(&k, vocab::BROLLY_STATUS, &status.status);
        }
    }
    e.unknown(&filters.unknown);
    e.quads
}

/// A featured hashtag (spec T6): `#featured-tag-{tag}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeaturedTag {
    pub tag: String,
    pub created: String,
}

/// An endorsed account (spec T6): `#endorse-{h}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endorsement {
    pub key: String,
    pub agent: String,
    pub created: String,
}

/// Everything in the public `/~/settings/featured.ttl`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Featured {
    pub tags: Vec<FeaturedTag>,
    pub endorsements: Vec<Endorsement>,
    pub unknown: Vec<Unknown>,
}

/// Read the featured document, leniently. Oldest first.
pub fn read_featured(quads: impl Iterator<Item = Quad>, doc: &str) -> Featured {
    let mut featured = Featured::default();
    for (fragment, entry) in nodes(quads, doc) {
        let created = one(&entry, vocab::DCTERMS_CREATED).unwrap_or_default();
        if fragment.starts_with("featured-tag-")
            && let Some(tag) = one(&entry, vocab::BROLLY_TAG)
        {
            featured.tags.push(FeaturedTag { tag, created });
        } else if let Some(key) = fragment.strip_prefix("endorse-")
            && let Some(agent) = one(&entry, vocab::BROLLY_AGENT)
        {
            featured.endorsements.push(Endorsement {
                key: key.to_string(),
                agent,
                created,
            });
        } else {
            featured.unknown.extend(keep(&fragment, entry));
        }
    }
    featured.tags.sort_by(|a, b| a.created.cmp(&b.created));
    featured
        .endorsements
        .sort_by(|a, b| a.created.cmp(&b.created));
    featured
}

/// The featured document as quads.
pub fn encode_featured(featured: &Featured, doc: &str) -> Vec<Quad> {
    let mut e = Encoder {
        doc,
        quads: Vec::new(),
    };
    for tag in &featured.tags {
        let f = format!("featured-tag-{}", tag_fragment(&tag.tag));
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_FEATURED_TAG);
        e.text(&f, vocab::BROLLY_TAG, &tag.tag);
        e.text(&f, vocab::DCTERMS_CREATED, &tag.created);
    }
    for endorsement in &featured.endorsements {
        let f = format!("endorse-{}", fragment_safe(&endorsement.key));
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_ENDORSEMENT);
        e.link(&f, vocab::BROLLY_AGENT, &endorsement.agent);
        e.text(&f, vocab::DCTERMS_CREATED, &endorsement.created);
    }
    e.unknown(&featured.unknown);
    e.quads
}

/// A key as an IRI fragment: what a status id, ULID or timeline name holds
/// (letters, digits, `_`, `-`) passes through; anything else is dropped.
fn fragment_safe(key: &str) -> String {
    key.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

#[cfg(test)]
mod tier_2_tests {
    use super::*;

    const SETTINGS: &str = "https://alice.brolly.test/~/settings/mastodon.ttl";
    const LISTS: &str = "https://alice.brolly.test/~/settings/lists.ttl";
    const FILTERS: &str = "https://alice.brolly.test/~/settings/filters.ttl";
    const FEATURED: &str = "https://alice.brolly.test/~/settings/featured.ttl";
    const T: &str = "2026-12-18T10:00:00.000000000Z";

    #[test]
    fn followed_tags_notes_thread_mutes_and_votes_round_trip() {
        let s = MastodonSettings {
            followed_tags: vec![FollowedTag {
                tag: "rust".into(),
                created: T.into(),
            }],
            notes: vec![AccountNote {
                key: "0123456789abcdef".into(),
                agent: "https://bob.brolly.test/actor".into(),
                comment: "met at the fair".into(),
            }],
            thread_mutes: vec![ThreadMute {
                root: "01ABC".into(),
                status: "https://bob.brolly.test/~/notes/01ABC".into(),
            }],
            votes: vec![PollVote {
                key: "fedcba9876543210".into(),
                question: "https://bob.brolly.test/~/notes/01Q".into(),
                choices: vec![0, 2],
                started_at: Some(T.into()),
                created: T.into(),
            }],
            ..Default::default()
        };
        let quads = encode_mastodon(&s, SETTINGS);
        assert_eq!(read_mastodon(quads.into_iter(), SETTINGS), s);
    }

    #[test]
    fn lists_round_trip() {
        let lists = Lists {
            lists: vec![MastodonList {
                id: "6f1c".into(),
                title: "Friends".into(),
                replies_policy: "followed".into(),
                exclusive: true,
                members: vec!["https://bob.brolly.test/actor".into()],
                created: T.into(),
            }],
            unknown: Vec::new(),
        };
        let quads = encode_lists(&lists, LISTS);
        assert_eq!(read_lists(quads.into_iter(), LISTS), lists);
    }

    #[test]
    fn filters_round_trip() {
        let filters = Filters {
            filters: vec![Filter {
                id: "f1".into(),
                title: "Spoilers".into(),
                context: vec!["home".into(), "public".into()],
                action: "hide".into(),
                expires_at: Some(T.into()),
                keywords: vec![FilterKeyword {
                    id: "k1".into(),
                    keyword: "finale".into(),
                    whole_word: false,
                }],
                statuses: vec![FilterStatus {
                    id: "s1".into(),
                    status: "https://bob.brolly.test/~/notes/01S".into(),
                }],
                created: T.into(),
            }],
            unknown: Vec::new(),
        };
        let quads = encode_filters(&filters, FILTERS);
        assert_eq!(read_filters(quads.into_iter(), FILTERS), filters);
    }

    #[test]
    fn featured_round_trips() {
        let featured = Featured {
            tags: vec![FeaturedTag {
                tag: "rust".into(),
                created: T.into(),
            }],
            endorsements: vec![Endorsement {
                key: "0123456789abcdef".into(),
                agent: "https://bob.brolly.test/actor".into(),
                created: T.into(),
            }],
            unknown: Vec::new(),
        };
        let quads = encode_featured(&featured, FEATURED);
        assert_eq!(read_featured(quads.into_iter(), FEATURED), featured);
    }

    #[test]
    fn an_unknown_entry_is_kept_on_rewrite() {
        let mut quads = encode_mastodon(&MastodonSettings::default(), SETTINGS);
        quads.push(Quad::new(
            NamedOrBlankNode::NamedNode(iri(&format!("{SETTINGS}#future-thing"))),
            iri("https://example.org/ns#shiny"),
            Term::Literal(Literal::new_simple_literal("yes")),
            GraphName::NamedNode(iri(SETTINGS)),
        ));
        let mut read = read_mastodon(quads.into_iter(), SETTINGS);
        read.followed_tags.push(FollowedTag {
            tag: "rust".into(),
            created: T.into(),
        });
        let rewritten = encode_mastodon(&read, SETTINGS);
        assert!(
            rewritten
                .iter()
                .any(|q| q.predicate.as_str() == "https://example.org/ns#shiny")
        );
        let again = read_mastodon(rewritten.into_iter(), SETTINGS);
        assert_eq!(again.unknown.len(), 1);
        assert_eq!(again.followed_tags.len(), 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOC: &str = "https://alice.brolly.test/~/settings/moderation.ttl";
    const SETTINGS: &str = "https://alice.brolly.test/~/settings/mastodon.ttl";
    const NOW: &str = "2026-12-17T10:00:00Z";

    fn a_moderation() -> Moderation {
        Moderation {
            blocks: vec![Block {
                key: "b1".into(),
                agent: "https://bob.brolly.test/actor".into(),
                created: "2026-12-17T09:00:00.000000000Z".into(),
            }],
            mutes: vec![Mute {
                key: "m1".into(),
                agent: "https://carol.brolly.test/actor".into(),
                created: "2026-12-17T09:00:00.000000000Z".into(),
                expires: Some("2026-12-18T00:00:00.000000000Z".into()),
                hide_notifications: false,
            }],
            domains: vec![DomainBlock {
                key: "d1".into(),
                domain: "spam.example".into(),
                created: "2026-12-17T09:00:00.000000000Z".into(),
            }],
        }
    }

    #[test]
    fn moderation_round_trips() {
        let m = a_moderation();
        let quads = encode_moderation(&m, DOC);
        assert_eq!(read_moderation(quads.into_iter(), DOC, NOW), m);
    }

    #[test]
    fn an_entry_without_an_agent_is_ignored() {
        let quads: Vec<Quad> = encode_moderation(&a_moderation(), DOC)
            .into_iter()
            .filter(|q| q.predicate.as_str() != vocab::BROLLY_AGENT)
            .collect();
        let read = read_moderation(quads.into_iter(), DOC, NOW);
        assert!(read.blocks.is_empty());
        assert!(read.mutes.is_empty());
        assert_eq!(read.domains.len(), 1);
    }

    #[test]
    fn an_expired_mute_reads_as_absent() {
        let quads = encode_moderation(&a_moderation(), DOC);
        let read = read_moderation(quads.into_iter(), DOC, "2026-12-18T00:00:00Z");
        assert!(read.mutes.is_empty());
        assert_eq!(read.blocks.len(), 1);
    }

    #[test]
    fn mastodon_settings_round_trip() {
        let s = MastodonSettings {
            preferences: Preferences {
                visibility: Some("private".into()),
                sensitive: Some(true),
                language: Some("en".into()),
            },
            markers: vec![Marker {
                timeline: "home".into(),
                last_read_id: "01ABC".into(),
                version: 3,
                updated_at: "2026-12-17T09:00:00.000000000Z".into(),
            }],
            pins: vec![Pin {
                key: "01HZ".into(),
                status: "https://alice.brolly.test/~/notes/01HZ".into(),
                created: "2026-12-17T09:00:00.000000000Z".into(),
            }],
            conversations: vec![ConversationMark {
                root: "01ROOT".into(),
                read_through: Some("2026-12-17T09:00:00Z".into()),
                hidden_through: None,
            }],
            cleared_before: Some("2026-12-17T08:00:00.000000000Z".into()),
            dismissed: vec![],
            ..Default::default()
        };
        let quads = encode_mastodon(&s, SETTINGS);
        assert_eq!(read_mastodon(quads.into_iter(), SETTINGS), s);
    }

    #[test]
    fn dismissed_ids_round_trip() {
        let s = MastodonSettings {
            dismissed: vec![
                "2026-12-17T09:00:00.000000000Z|favourite|0001|abc".into(),
                "2026-12-17T09:00:01.000000000Z|follow|0002".into(),
            ],
            ..Default::default()
        };
        let quads = encode_mastodon(&s, SETTINGS);
        assert_eq!(
            read_mastodon(quads.into_iter(), SETTINGS).dismissed,
            s.dismissed
        );
    }

    #[test]
    fn fixed_width_pads_a_stamp_with_no_fraction() {
        assert_eq!(
            fixed_width("2026-12-17T10:00:00Z"),
            "2026-12-17T10:00:00.000000000Z"
        );
        assert_eq!(
            fixed_width("2026-12-17T10:00:00.5Z"),
            "2026-12-17T10:00:00.500000000Z"
        );
        assert_eq!(
            fixed_width("2026-12-17T10:00:00.123456789Z"),
            "2026-12-17T10:00:00.123456789Z"
        );
    }
}
