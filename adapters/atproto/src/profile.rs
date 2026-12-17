//! The Bluesky profile record as a projection of the WebID (one-profile
//! spec, P1; ADR 0022: the pod is truth).
//!
//! The WebID's `foaf:name` and `vcard:note` are the profile. The record's
//! `displayName` and `description` are what [`project`] makes of them: the
//! trimmed value when it fits the lexicon's limits, otherwise a copy cut at a
//! grapheme boundary with `…` appended. Brolly never cuts down what a member
//! wrote; only the copy on Bluesky is shortened.
//!
//! Grapheme counts follow `unicode-segmentation`'s Unicode version, which may
//! differ slightly from Bluesky's; the one grapheme of slack the cut leaves
//! covers small disagreements. A record the PDS still rejects shows up as a
//! refusal at sync time.

use brolly_authz::wac::{self, AccessMode, Agent};
use brolly_domain::syntax::media_type_of;
use brolly_domain::vocab;
use brolly_store::StoreError;
use brolly_store::resources::{Kind, PodRead, PodWrite};
use oxigraph::model::{
    GraphName, GraphNameRef, Literal, NamedNode, NamedNodeRef, NamedOrBlankNodeRef, Quad, Term,
};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use crate::blob::BlobRef;
use crate::ingest::{PROFILE_FIELDS, lexical, profile_literals};

/// The profile record's collection.
pub const COLLECTION: &str = "app.bsky.actor.profile";
/// Its one record key.
pub const RKEY: &str = "self";
/// Its repo path: the one record whose owner-authored writes reach the
/// WebID (stage 4c, H7, Decision K).
pub const SELF_PATH: &str = "app.bsky.actor.profile/self";

const ELLIPSIS: char = '…';

/// A profile field the projection maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    DisplayName,
    Description,
}

/// A field's lexicon limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// `maxGraphemes`.
    pub graphemes: usize,
    /// `maxLength`, in UTF-8 bytes.
    pub bytes: usize,
}

impl Field {
    /// The limits from `vendor/lexicons/app/bsky/actor/profile.json`.
    pub const fn limits(self) -> Limits {
        match self {
            Field::DisplayName => Limits {
                graphemes: 64,
                bytes: 640,
            },
            Field::Description => Limits {
                graphemes: 256,
                bytes: 2560,
            },
        }
    }

    /// The record's key for the field.
    pub const fn key(self) -> &'static str {
        match self {
            Field::DisplayName => "displayName",
            Field::Description => "description",
        }
    }
}

/// What the record says for a WebID's name and bio. `None` is a field left
/// out of the record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Projected {
    pub display_name: Option<String>,
    pub description: Option<String>,
}

/// The record's fields for a WebID's name and bio. Pure and total.
pub fn project(name: &str, bio: &str) -> Projected {
    Projected {
        display_name: project_field(name, Field::DisplayName),
        description: project_field(bio, Field::Description),
    }
}

/// One field's projection: `None` when blank, the trimmed value when it fits
/// both limits, otherwise whole graphemes up to one short of the grapheme
/// limit and three bytes short of the byte limit, trimmed at the end, with
/// `…` appended. A grapheme (an emoji, a ZWJ sequence, a letter and its
/// combining marks) is never split.
pub fn project_field(value: &str, field: Field) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let limits = field.limits();
    if value.len() <= limits.bytes && value.graphemes(true).count() <= limits.graphemes {
        return Some(value.to_string());
    }
    let room_graphemes = limits.graphemes - 1;
    let room_bytes = limits.bytes - ELLIPSIS.len_utf8();
    let mut kept = String::new();
    for (taken, grapheme) in value.graphemes(true).enumerate() {
        if taken == room_graphemes || kept.len() + grapheme.len() > room_bytes {
            break;
        }
        kept.push_str(grapheme);
    }
    let mut cut = kept.trim_end().to_string();
    cut.push(ELLIPSIS);
    Some(cut)
}

/// Whether `incoming` is what [`project_field`] makes of `full`. Within the
/// limits the projection is `full` trimmed, so this is exact equality with
/// the trimmed `full`; `incoming` is deliberately not trimmed, so a padded
/// `incoming` is not a projection. A blank `full` projects to the absent
/// field, which reads as `""`.
pub fn is_projection_of(incoming: &str, full: &str, field: Field) -> bool {
    project_field(full, field).as_deref().unwrap_or("") == incoming
}

/// Which of P6's rows a field's heal took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Several values, the record's (or what projects to it) among them:
    /// only that one is kept.
    KeptMatching,
    /// Several values, none the record's: the first, as `profile::read`
    /// shows today, so the member sees no change.
    KeptFirst,
    /// One value: kept.
    KeptOnly,
    /// No value, and the record has one: it is asserted.
    AssertedIncoming,
    /// No value either side.
    Nothing,
}

/// One field's heal, and whether its rule was certain or a guess (P6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Healed {
    pub field: Field,
    pub rule: Rule,
    pub certain: bool,
    /// The lexical value the WebID holds for the field afterwards, if any.
    pub kept: Option<String>,
    /// The lexical values the heal deleted ([`Rule::KeptMatching`],
    /// [`Rule::KeptFirst`]): public profile text, logged so a wrong guess
    /// can be put back by hand.
    pub dropped: Vec<String>,
}

/// The one-time heal (one-profile spec, P6), for a member whose WebID may
/// have drifted under the old insert-only canonical step. `record` is the
/// member's current `profile/self`, if any. Keeps data, and says where it
/// guessed: see [`Rule`]. Inside the caller's write.
pub fn heal(
    w: &mut PodWrite<'_>,
    record: Option<&Value>,
    webid: &str,
    document: &str,
) -> Result<Vec<Healed>, StoreError> {
    let mut healed = Vec::with_capacity(PROFILE_FIELDS.len());
    for (field, predicate) in PROFILE_FIELDS {
        let incoming = record
            .and_then(|record| record.get(field.key()))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let agrees = |quad: &Quad| {
            !incoming.is_empty()
                && (lexical(quad).trim() == incoming
                    || is_projection_of(incoming, lexical(quad), field))
        };
        let values = profile_literals(&*w, webid, predicate, document)?;
        let (rule, certain, kept, dropped) = match values.len() {
            0 if incoming.is_empty() => (Rule::Nothing, true, None, Vec::new()),
            0 => {
                w.insert(&[Quad::new(
                    NamedNode::new_unchecked(webid),
                    NamedNode::new_unchecked(predicate),
                    Literal::new_simple_literal(incoming),
                    GraphName::NamedNode(NamedNode::new_unchecked(document)),
                )])?;
                (
                    Rule::AssertedIncoming,
                    false,
                    Some(incoming.to_string()),
                    Vec::new(),
                )
            }
            1 => (
                Rule::KeptOnly,
                values.first().is_some_and(agrees),
                values.first().map(|quad| lexical(quad).to_string()),
                Vec::new(),
            ),
            _ => {
                let (keep, rule) = match values.iter().position(agrees) {
                    Some(at) => (at, Rule::KeptMatching),
                    None => (0, Rule::KeptFirst),
                };
                let dropped: Vec<Quad> = values
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| *at != keep)
                    .map(|(_, quad)| quad.clone())
                    .collect();
                w.remove_quads(&dropped)?;
                (
                    rule,
                    false,
                    Some(lexical(&values[keep]).to_string()),
                    dropped
                        .iter()
                        .map(|quad| lexical(quad).to_string())
                        .collect(),
                )
            }
        };
        healed.push(Healed {
            field,
            rule,
            certain,
            kept,
            dropped,
        });
    }
    Ok(healed)
}

// --- avatar and banner (stage 4d, P8) -------------------------------------------

/// The profile lexicon's avatar/banner `accept` and `maxSize`.
pub const AVATAR_TYPES: [&str; 2] = ["image/png", "image/jpeg"];
pub const AVATAR_MAX_BYTES: u64 = 1_000_000;

/// The WebID's current profile pictures: `foaf:depiction` (avatar) and
/// `as:image` (banner).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MediaTargets {
    pub avatar: Option<String>,
    pub banner: Option<String>,
}

/// The first IRI object of `<webid> predicate ?o` in the profile document, in
/// index order.
fn first_iri(
    r: &impl PodRead,
    webid: &str,
    predicate: &str,
    document: &str,
) -> Result<Option<String>, StoreError> {
    for found in r.quads_for_pattern(
        Some(NamedOrBlankNodeRef::NamedNode(NamedNodeRef::new_unchecked(
            webid,
        ))),
        Some(NamedNodeRef::new_unchecked(predicate)),
        None,
        Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
            document,
        ))),
    ) {
        let quad = found.map_err(|e| StoreError::Backend(e.to_string()))?;
        if let Term::NamedNode(node) = quad.object {
            return Ok(Some(node.into_string()));
        }
    }
    Ok(None)
}

/// `<webid> foaf:depiction ?o` and `as:image ?o` in the profile document,
/// IRI objects only, the first in index order: the reader `brolly_solid`'s
/// `profile::media` must agree with.
pub fn media_targets(
    r: &impl PodRead,
    webid: &str,
    document: &str,
) -> Result<MediaTargets, StoreError> {
    Ok(MediaTargets {
        avatar: first_iri(r, webid, vocab::FOAF_DEPICTION, document)?,
        banner: first_iri(r, webid, vocab::AS2_IMAGE, document)?,
    })
}

/// Why a profile picture projects to nothing (P8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ineligible {
    OtherPod,
    NotABinary,
    NotAnAvatarType(String),
    TooLarge(u64),
    NotPublic,
    /// Held by a moderator (spec 2026-12-18, M3): never an avatar.
    Held,
    Store(String),
}

/// The blob ref a target projects to (P8), or why it projects to nothing:
/// a binary in the member's own pod (`root` is their storage root), a PNG or
/// JPEG of at most [`AVATAR_MAX_BYTES`], that an anonymous agent may read.
pub fn media_ref(r: &impl PodRead, target: &str, root: &str) -> Result<BlobRef, Ineligible> {
    media_ref_unless(r, target, root, &|_| false)
}

/// [`media_ref`], refusing a target `held` says is held by a moderator
/// (spec 2026-12-18, M3). The predicate comes from the server, which knows
/// whether instance moderation is on; this crate never reads a switch.
pub fn media_ref_unless(
    r: &impl PodRead,
    target: &str,
    root: &str,
    held: &dyn Fn(&str) -> bool,
) -> Result<BlobRef, Ineligible> {
    if held(target) {
        return Err(Ineligible::Held);
    }
    let path = target
        .strip_prefix(root)
        .map(|rest| format!("/~/{rest}"))
        .ok_or(Ineligible::OtherPod)?;
    let base = root.strip_suffix("/~/").ok_or(Ineligible::OtherPod)?;
    let blob = r
        .meta(target)
        .map_err(|e| Ineligible::Store(e.to_string()))?
        .filter(|m| m.kind == Kind::NonRdfSource)
        .and_then(|m| m.blob)
        .ok_or(Ineligible::NotABinary)?;
    let bare = media_type_of(&blob.media_type).to_string();
    if !AVATAR_TYPES.contains(&bare.as_str()) {
        return Err(Ineligible::NotAnAvatarType(bare));
    }
    if blob.byte_size > AVATAR_MAX_BYTES {
        return Err(Ineligible::TooLarge(blob.byte_size));
    }
    let acl = wac::effective_acl(r, base, &path)
        .map_err(|e| Ineligible::Store(e.to_string()))?
        .ok_or(Ineligible::NotPublic)?;
    if !wac::authorize(r, &acl, &Agent::Anonymous, AccessMode::Read)
        .map_err(|e| Ineligible::Store(e.to_string()))?
    {
        return Err(Ineligible::NotPublic);
    }
    let cid = crate::blob::cid_of(&blob.digest).ok_or(Ineligible::NotABinary)?;
    Ok(BlobRef {
        cid,
        digest: blob.digest,
        mime_type: bare,
        size: blob.byte_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One grapheme of 25 bytes: four people joined by three ZWJs.
    const FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";

    fn graphemes(s: &str) -> usize {
        s.graphemes(true).count()
    }

    #[test]
    fn a_value_within_the_limits_passes_through_trimmed() {
        assert_eq!(
            project("  Alice  ", "\nA short bio.\t"),
            Projected {
                display_name: Some("Alice".into()),
                description: Some("A short bio.".into()),
            }
        );
        let exactly = "b".repeat(256);
        assert_eq!(
            project_field(&exactly, Field::Description),
            Some(exactly.clone())
        );
    }

    #[test]
    fn an_empty_or_blank_value_is_none() {
        assert_eq!(project("", "   \n\t"), Projected::default());
    }

    #[test]
    fn a_long_bio_is_cut_at_256_graphemes_with_an_ellipsis() {
        let cut = project_field(&"a".repeat(300), Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", "a".repeat(255)));
        assert_eq!(graphemes(&cut), 256);
    }

    #[test]
    fn trailing_whitespace_is_trimmed_before_the_ellipsis() {
        // The first 255 graphemes end in a space.
        let cut = project_field(&"abcd ".repeat(60), Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", "abcd ".repeat(51).trim_end()));
    }

    #[test]
    fn the_byte_limit_holds_for_multi_byte_text() {
        // 200 graphemes, 5000 bytes: under the grapheme limit, over the
        // byte limit. 102 families (2550 bytes) and the ellipsis (3) fit.
        let cut = project_field(&FAMILY.repeat(200), Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", FAMILY.repeat(102)));
        assert!(cut.len() <= 2560);
    }

    #[test]
    fn a_zwj_sequence_an_emoji_or_a_combining_mark_is_never_split() {
        let accented = "e\u{0301}".repeat(300);
        let cut = project_field(&accented, Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", "e\u{0301}".repeat(255)));

        let emoji = "\u{1F600}".repeat(300);
        let cut = project_field(&emoji, Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", "\u{1F600}".repeat(255)));

        let cut = project_field(&FAMILY.repeat(30), Field::DisplayName).unwrap();
        assert_eq!(
            cut,
            format!("{}…", FAMILY.repeat(25)),
            "628 bytes, ellipsis included"
        );
    }

    #[test]
    fn a_display_name_is_cut_at_64_graphemes() {
        let cut = project_field(&"n".repeat(65), Field::DisplayName).unwrap();
        assert_eq!(cut, format!("{}…", "n".repeat(63)));
        let exactly = "\u{65E5}".repeat(64);
        assert_eq!(
            project_field(&exactly, Field::DisplayName),
            Some(exactly.clone())
        );
    }

    #[test]
    fn a_single_grapheme_too_big_for_the_budget_projects_to_the_ellipsis() {
        let huge = format!("a{}", "\u{0301}".repeat(400));
        assert_eq!(
            project_field(&huge, Field::DisplayName).as_deref(),
            Some("…")
        );
    }

    #[test]
    fn is_projection_of_holds_for_its_own_output_and_fails_for_an_edited_one() {
        let full = "word ".repeat(80);
        let shortened = project_field(&full, Field::Description).unwrap();
        assert!(is_projection_of(&shortened, &full, Field::Description));
        assert!(is_projection_of("Alice", "Alice", Field::DisplayName));
        assert!(!is_projection_of(
            &format!("{shortened}!"),
            &full,
            Field::Description
        ));
        assert!(!is_projection_of("Alicia", "Alice", Field::DisplayName));
    }

    #[test]
    fn the_ellipsis_reserve_keeps_the_cut_within_the_byte_limit() {
        // 10-byte graphemes: an emoji and three combining marks.
        let ten = format!("\u{1F600}{}", "\u{0301}".repeat(3));
        assert_eq!(ten.len(), 10);
        // 18 bytes: an emoji and seven combining marks.
        let eighteen = format!("\u{1F600}{}", "\u{0301}".repeat(7));
        assert_eq!(eighteen.len(), 18);
        // 254 + 1 graphemes is 2558 bytes; "aa" makes 257 graphemes, over
        // the grapheme limit. The 255th grapheme ends at 2558, past the
        // 2557 left once the ellipsis is reserved.
        let value = format!("{}{eighteen}aa", ten.repeat(254));
        assert_eq!(value.len(), 2560);
        let cut = project_field(&value, Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", ten.repeat(254)));
        assert_eq!(graphemes(&cut), 255);
        assert!(cut.len() <= 2560);
    }

    #[test]
    fn a_value_exactly_at_the_byte_limit_passes_and_one_more_byte_is_cut() {
        let ten = format!("\u{1F600}{}", "\u{0301}".repeat(3));
        // An emoji, two 2-byte marks and a 3-byte one: 11 bytes.
        let eleven = "\u{1F600}\u{0301}\u{0301}\u{20D2}";
        for field in [Field::Description, Field::DisplayName] {
            let limits = field.limits();
            // Every grapheme is 10 bytes, so the byte limit and the
            // grapheme limit meet exactly.
            let at = ten.repeat(limits.graphemes);
            assert_eq!(at.len(), limits.bytes);
            assert_eq!(graphemes(&at), limits.graphemes);
            assert_eq!(project_field(&at, field), Some(at.clone()));
            // One byte more, with the grapheme count still at the limit,
            // so only the byte limit is over.
            let over = format!("{}{eleven}", ten.repeat(limits.graphemes - 1));
            assert_eq!(over.len(), limits.bytes + 1);
            assert_eq!(graphemes(&over), limits.graphemes);
            let cut = project_field(&over, field).unwrap();
            assert!(cut.ends_with('…'));
            assert!(cut.len() <= limits.bytes);
            assert_ne!(cut, over);
        }
    }

    #[test]
    fn is_projection_of_edge_cases() {
        assert!(is_projection_of("", "  \n ", Field::DisplayName));
        assert!(is_projection_of("", "", Field::Description));
        assert!(!is_projection_of(" Alice", "Alice", Field::DisplayName));
        assert!(!is_projection_of("Alice ", "Alice", Field::DisplayName));
    }

    #[test]
    fn the_self_path_is_the_collection_and_the_key() {
        assert_eq!(SELF_PATH, format!("{COLLECTION}/{RKEY}"));
    }

    // --- the heal (P6) ---------------------------------------------------

    use brolly_domain::vocab;
    use brolly_store::resources::Pod;
    use serde_json::json;

    const WEBID: &str = "https://alice.brolly.test/profile#me";
    const PROFILE: &str = "https://alice.brolly.test/profile";

    fn pod() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root("https://alice.brolly.test/~/"))
            .unwrap();
        (dir, pod)
    }

    fn with_notes(pod: &Pod, notes: &[&str]) {
        let quads: Vec<Quad> = notes
            .iter()
            .map(|note| {
                Quad::new(
                    NamedNode::new_unchecked(WEBID),
                    NamedNode::new_unchecked(vocab::VCARD_NOTE),
                    Literal::new_simple_literal(*note),
                    GraphName::NamedNode(NamedNode::new_unchecked(PROFILE)),
                )
            })
            .collect();
        pod.write(|w| w.insert(&quads)).unwrap();
    }

    /// The notes in index order: the first is what `profile::read` shows.
    fn notes(pod: &Pod) -> Vec<String> {
        crate::ingest::profile_literals(&pod.read_store(), WEBID, vocab::VCARD_NOTE, PROFILE)
            .unwrap()
            .iter()
            .map(|q| crate::ingest::lexical(q).to_string())
            .collect()
    }

    /// Heal, and answer what it did to the bio.
    fn heal_bio(pod: &Pod, record: Option<&serde_json::Value>) -> Healed {
        let healed = pod.write(|w| heal(w, record, WEBID, PROFILE)).unwrap();
        assert_eq!(healed.len(), 2, "one per mapped field");
        healed
            .into_iter()
            .find(|h| h.field == Field::Description)
            .unwrap()
    }

    fn record(bio: &str) -> serde_json::Value {
        json!({"$type": "app.bsky.actor.profile", "description": bio})
    }

    #[test]
    fn several_values_with_the_records_among_them_keep_only_that_one() {
        // yves, 2026-12-15.
        let (_dir, pod) = pod();
        with_notes(&pod, &["Test test test", "Just a test clown"]);
        let healed = heal_bio(&pod, Some(&record("Just a test clown")));
        assert_eq!(notes(&pod), ["Just a test clown"]);
        assert_eq!((healed.rule, healed.certain), (Rule::KeptMatching, false));
        assert_eq!(healed.kept.as_deref(), Some("Just a test clown"));
        assert_eq!(healed.dropped, ["Test test test"], "named for the log");
    }

    #[test]
    fn several_values_with_the_records_projection_among_them_keep_the_full_one() {
        let (_dir, pod) = pod();
        let full = "x".repeat(400);
        with_notes(&pod, &[&full, "Something else"]);
        let shortened = project_field(&full, Field::Description).unwrap();
        heal_bio(&pod, Some(&record(&shortened)));
        assert_eq!(notes(&pod), [full]);
    }

    #[test]
    fn several_values_none_the_records_keep_the_first_as_read_shows_today() {
        for bio in [Some(record("Neither")), None] {
            let (_dir, pod) = pod();
            with_notes(&pod, &["One", "Two"]);
            let mut before = notes(&pod);
            let first = before.remove(0);
            let healed = heal_bio(&pod, bio.as_ref());
            assert_eq!(healed.kept.as_ref(), Some(&first));
            assert_eq!(notes(&pod), [first]);
            assert_eq!((healed.rule, healed.certain), (Rule::KeptFirst, false));
            assert_eq!(healed.dropped, before, "named for the log");
        }
    }

    #[test]
    fn one_value_is_kept_and_certain_only_when_the_record_agrees() {
        let (_dir, pod) = pod();
        with_notes(&pod, &["Only"]);
        let healed = heal_bio(&pod, Some(&record("Only")));
        assert_eq!((healed.rule, healed.certain), (Rule::KeptOnly, true));
        let healed = heal_bio(&pod, Some(&record("Other")));
        assert_eq!((healed.rule, healed.certain), (Rule::KeptOnly, false));
        let healed = heal_bio(&pod, None);
        assert_eq!((healed.rule, healed.certain), (Rule::KeptOnly, false));
        assert_eq!(notes(&pod), ["Only"]);
    }

    #[test]
    fn no_value_and_a_record_value_asserts_it() {
        let (_dir, pod) = pod();
        let healed = heal_bio(&pod, Some(&record("  From the record  ")));
        assert_eq!(notes(&pod), ["From the record"]);
        assert_eq!(healed.kept.as_deref(), Some("From the record"));
        assert!(healed.dropped.is_empty());
        assert_eq!(
            (healed.rule, healed.certain),
            (Rule::AssertedIncoming, false)
        );
    }

    #[test]
    fn no_value_and_no_record_value_is_nothing_and_certain() {
        let (_dir, pod) = pod();
        let healed = heal_bio(&pod, Some(&json!({"$type": "app.bsky.actor.profile"})));
        assert!(notes(&pod).is_empty());
        assert_eq!((healed.rule, healed.certain), (Rule::Nothing, true));
        assert_eq!((healed.kept, healed.dropped), (None, Vec::<String>::new()));
    }
}

#[cfg(test)]
mod media_tests {
    use super::*;
    use brolly_store::resources::{BlobMeta, Content, Pod};

    const ROOT: &str = "https://alice.brolly.test/~/";
    const WEBID: &str = "https://alice.brolly.test/profile#me";

    fn a_pod() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        (dir, pod)
    }

    /// A binary of `size` bytes typed `media_type` at `{ROOT}{path}`,
    /// public if asked; its IRI and digest.
    fn binary(
        pod: &Pod,
        path: &str,
        media_type: &str,
        size: usize,
        public: bool,
    ) -> (String, String) {
        let digest = pod.blobs().put(&vec![7u8; size]).unwrap();
        let iri = format!("{ROOT}{path}");
        pod.write(|w| {
            w.put(
                &iri,
                Content::Binary(BlobMeta {
                    digest: digest.clone(),
                    media_type: media_type.into(),
                    byte_size: size as u64,
                }),
            )?;
            if public {
                w.put(
                    &format!("{iri}.acl"),
                    Content::Auxiliary(&brolly_store::media::public_acl(&iri, WEBID)),
                )?;
            }
            Ok(())
        })
        .unwrap();
        (iri, digest)
    }

    fn project(pod: &Pod, target: &str) -> Result<BlobRef, Ineligible> {
        pod.read(|r| Ok(media_ref(r, target, ROOT))).unwrap()
    }

    #[test]
    fn a_public_png_target_projects_its_ref() {
        let (_dir, pod) = a_pod();
        let (iri, digest) = binary(&pod, "me.png", "image/png", 100, true);
        assert_eq!(
            project(&pod, &iri),
            Ok(BlobRef {
                cid: crate::blob::cid_of(&digest).unwrap(),
                digest,
                mime_type: "image/png".into(),
                size: 100,
            })
        );
    }

    #[test]
    fn a_private_target_is_not_public() {
        let (_dir, pod) = a_pod();
        let (iri, _) = binary(&pod, "me.png", "image/png", 100, false);
        assert_eq!(project(&pod, &iri), Err(Ineligible::NotPublic));
    }

    #[test]
    fn a_webp_target_is_not_an_avatar_type() {
        let (_dir, pod) = a_pod();
        let (iri, _) = binary(&pod, "me.webp", "image/webp", 100, true);
        assert_eq!(
            project(&pod, &iri),
            Err(Ineligible::NotAnAvatarType("image/webp".into()))
        );
    }

    #[test]
    fn a_target_of_1_000_001_bytes_is_too_large() {
        let (_dir, pod) = a_pod();
        let (iri, _) = binary(&pod, "me.png", "image/png", 1_000_001, true);
        assert_eq!(project(&pod, &iri), Err(Ineligible::TooLarge(1_000_001)));
        let (at_limit, _) = binary(&pod, "ok.png", "image/png", 1_000_000, true);
        assert!(project(&pod, &at_limit).is_ok());
    }

    #[test]
    fn a_target_in_another_pod_is_other_pod() {
        let (_dir, pod) = a_pod();
        assert_eq!(
            project(&pod, "https://bob.brolly.test/~/me.png"),
            Err(Ineligible::OtherPod)
        );
    }

    #[test]
    fn the_avatar_limits_equal_the_vendored_profile_lexicon() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/lexicons/app/bsky/actor/profile.json"
        ))
        .unwrap();
        let lexicon: Value = serde_json::from_str(&text).unwrap();
        let properties = &lexicon["defs"]["main"]["record"]["properties"];
        for field in ["avatar", "banner"] {
            assert_eq!(
                properties[field]["accept"],
                serde_json::json!(AVATAR_TYPES),
                "{field}"
            );
            assert_eq!(
                properties[field]["maxSize"].as_u64(),
                Some(AVATAR_MAX_BYTES),
                "{field}"
            );
        }
    }
}
