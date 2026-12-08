//! ATProtocol NSID → predicate namespace.
//!
//! The predecessor flattened every lexicon into one namespace:
//! `urn:atproto:field:text`. That collides — `app.bsky.feed.post#text` and
//! `site.standard.doc#text` became the same predicate, so two unrelated
//! lexicons' fields silently merged in the pod.
//!
//! Deriving the namespace from the record's `$type` keeps every lexicon in its
//! own term space, which is what lets **any** lexicon ingest faithfully with no
//! mapping table (decision D7's faithful layer).

/// Namespace for a lexicon: `app.bsky.feed.post` → `at://app.bsky.feed.post#`.
pub fn namespace(nsid: &str) -> String {
    format!("at://{nsid}#")
}

/// Bytes a field name keeps as itself in a predicate: the ASCII `ipchar` set
/// (RFC 3987) without `%` — letters, digits, `-._~`, the sub-delims
/// `!$&'()*+,;=`, `:` and `@` (stage 4b, H0). Everything else is escaped,
/// non-ASCII included, so no `ucschar` range has to be got exactly right.
fn unescaped(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~!$&'()*+,;=:@".contains(&byte)
}

/// A field name as a predicate's fragment: every byte outside [`unescaped`]
/// percent-encoded, as its UTF-8, `%` included. A key made only of the
/// unescaped set — `text`, `$type`, `createdAt`, `@context` — is unchanged,
/// so graphs written before H0 keep reading.
pub fn escape_field(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    for &byte in field.as_bytes() {
        if unescaped(byte) {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(hex_digit(byte >> 4));
            out.push(hex_digit(byte & 0x0f));
        }
    }
    out
}

/// The value of one hex digit as [`escape_field`] writes it: `0-9`, `A-F`.
fn upper_hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn hex_digit(nibble: u8) -> char {
    char::from_digit(u32::from(nibble), 16).map_or('0', |c| c.to_ascii_uppercase())
}

/// Inverse of [`escape_field`]. `None` for a `%` not followed by two hex
/// digits, or for bytes that are not UTF-8 — neither of which a writer of
/// ours produces; only a Solid edit can. `None` too for a non-canonical
/// escape — lowercase hex, or an escaped byte [`escape_field`] keeps as
/// itself — so `%41` cannot decode to the same field as `A`, nor `%c3%a9` as
/// `%C3%A9`. A raw character from a graph written before H0 passes through
/// as itself.
pub fn unescape_field(escaped: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(escaped.len());
    let mut rest = escaped.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let high = upper_hex(rest.next()?)?;
            let low = upper_hex(rest.next()?)?;
            let decoded = high * 16 + low;
            if unescaped(decoded) {
                return None;
            }
            bytes.push(decoded);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

/// Predicate for one field of one lexicon: `at://{nsid}#{escaped field}`.
///
/// The NSID needs no escaping — its grammar is ASCII letters, digits, `-`
/// and `.` — but the field does: the data model puts no limit on key text,
/// and a key written verbatim could end the IRI and, with a crafted key,
/// write triples the member never wrote (H0).
pub fn predicate(nsid: &str, field: &str) -> String {
    format!("at://{nsid}#{}", escape_field(field))
}

/// Inverse of [`predicate`]: recover `(nsid, field)`, the field unescaped.
pub fn split(iri: &str) -> Option<(&str, String)> {
    let (nsid, field) = iri.strip_prefix("at://")?.split_once('#')?;
    Some((nsid, unescape_field(field)?))
}

/// Is `iri` shaped like a field predicate — `at://…#…` — whether or not its
/// escape is sound? [`crate::faithful::decode`] skips a predicate that is not
/// and refuses one that is but does not [`split`].
pub fn is_field_predicate(iri: &str) -> bool {
    iri.strip_prefix("at://")
        .is_some_and(|rest| rest.contains('#'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn different_lexicons_do_not_collide() {
        let bsky = predicate("app.bsky.feed.post", "text");
        let other = predicate("site.standard.doc", "text");
        assert_ne!(
            bsky, other,
            "the predecessor's flat urn:atproto:field: namespace merged these"
        );
    }

    #[test]
    fn predicate_round_trips() {
        let p = predicate("app.bsky.feed.post", "createdAt");
        assert_eq!(
            split(&p),
            Some(("app.bsky.feed.post", "createdAt".to_string()))
        );
    }

    #[test]
    fn namespace_is_the_predicate_prefix() {
        assert!(predicate("a.b.c", "d").starts_with(&namespace("a.b.c")));
    }

    #[test]
    fn keys_in_the_unescaped_set_are_unchanged() {
        // So every graph written before H0 keeps reading.
        for key in [
            "text",
            "$type",
            "createdAt",
            "@context",
            "a-b.c_d~e",
            "!$&'()*+,;=:@",
        ] {
            assert_eq!(
                predicate("app.bsky.feed.post", key),
                format!("at://app.bsky.feed.post#{key}")
            );
        }
    }

    #[test]
    fn everything_else_is_percent_encoded_as_utf8() {
        for (key, escaped) in [
            ("a b", "a%20b"),
            ("%", "%25"),
            ("#", "%23"),
            (">", "%3E"),
            ("\n", "%0A"),
            ("é", "%C3%A9"),
            ("\u{85}", "%C2%85"),
            ("\u{E000}", "%EE%80%80"),
            ("\u{FDD0}", "%EF%B7%90"),
            ("\u{FFFE}", "%EF%BF%BE"),
        ] {
            assert_eq!(
                predicate("a.b.c", key),
                format!("at://a.b.c#{escaped}"),
                "{key:?}"
            );
        }
    }

    #[test]
    fn every_predicate_is_an_iri_and_splits_back() {
        for key in [
            "a b", "<", ">", "\"", "{", "}", "|", "\\", "^", "`", "\n", "#", "a#b", "%", "%41",
            "\u{85}", "\u{E000}", "\u{FDD0}", "\u{FFFE}", "é", "日本", "",
        ] {
            let p = predicate("com.example.thing", key);
            assert!(
                oxrdf::NamedNode::new(p.clone()).is_ok(),
                "{key:?} gave {p}, not an IRI"
            );
            assert_eq!(
                split(&p),
                Some(("com.example.thing", key.to_string())),
                "{key:?}"
            );
        }
    }

    #[test]
    fn a_malformed_escape_does_not_split() {
        // Only a Solid edit can write one; H4 then falls back to RDF.
        for field in ["%", "%4", "%zz", "%FF", "%C3"] {
            assert_eq!(split(&format!("at://a.b.c#{field}")), None, "{field}");
        }
    }

    #[test]
    fn a_non_canonical_escape_does_not_split() {
        // An escaped byte that escape_field keeps as itself, or lowercase hex:
        // either would decode to the same field as the canonical spelling.
        for field in [
            "%41", "%7E", "%2D", "%40", "%c3%a9", "%C3%a9", "%0a", "a%3ab",
        ] {
            assert_eq!(split(&format!("at://a.b.c#{field}")), None, "{field}");
        }
        assert_eq!(split("at://a.b.c#%C3%A9"), Some(("a.b.c", "é".to_string())));
        assert_eq!(split("at://a.b.c#%25"), Some(("a.b.c", "%".to_string())));
    }

    #[test]
    fn a_raw_field_written_before_the_escaping_still_splits() {
        assert_eq!(split("at://a.b.c#é"), Some(("a.b.c", "é".to_string())));
    }
}
