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

use unicode_segmentation::UnicodeSegmentation;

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
}
