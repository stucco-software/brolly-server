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
type Nodes = BTreeMap<String, Vec<(String, Term)>>;

fn nodes(quads: impl Iterator<Item = Quad>, doc: &str) -> Nodes {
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

fn one(entry: &[(String, Term)], predicate: &str) -> Option<String> {
    entry
        .iter()
        .find(|(p, _)| p == predicate)
        .and_then(|(_, o)| value(o))
}

fn all(entry: &[(String, Term)], predicate: &str) -> Vec<String> {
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

fn flag(entry: &[(String, Term)], predicate: &str) -> Option<bool> {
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

struct Encoder<'a> {
    doc: &'a str,
    quads: Vec<Quad>,
}

impl Encoder<'_> {
    fn node(&self, fragment: &str) -> NamedOrBlankNode {
        NamedOrBlankNode::NamedNode(iri(&format!("{}#{fragment}", self.doc)))
    }

    fn push(&mut self, fragment: &str, predicate: &str, object: Term) {
        let quad = Quad::new(
            self.node(fragment),
            iri(predicate),
            object,
            GraphName::NamedNode(iri(self.doc)),
        );
        self.quads.push(quad);
    }

    fn text(&mut self, fragment: &str, predicate: &str, value: &str) {
        self.push(
            fragment,
            predicate,
            Term::Literal(Literal::new_simple_literal(value)),
        );
    }

    fn typed(&mut self, fragment: &str, predicate: &str, value: &str, datatype: &str) {
        self.push(
            fragment,
            predicate,
            Term::Literal(Literal::new_typed_literal(value, iri(datatype))),
        );
    }

    fn link(&mut self, fragment: &str, predicate: &str, target: &str) {
        match NamedNode::new(target) {
            Ok(node) => self.push(fragment, predicate, Term::NamedNode(node)),
            Err(_) => self.text(fragment, predicate, target),
        }
    }

    fn boolean(&mut self, fragment: &str, predicate: &str, value: bool) {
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
        }
    }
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
