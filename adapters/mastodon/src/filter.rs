//! Content filters (Mastodon Tier 2, spec 2026-12-18, T7). Pure: the text a
//! status is matched on, keyword matching, and which filters match.

use serde_json::Value;

use crate::settings::{Filter, Filters};

/// The text a status is matched on: its `content` with tags stripped and
/// entities decoded, its content warning, its media descriptions and its
/// poll option titles, joined by newlines.
pub fn status_text(note: &Value) -> String {
    let mut parts = vec![plain(note["content"].as_str().unwrap_or_default())];
    if let Some(summary) = note["summary"].as_str() {
        parts.push(summary.to_string());
    }
    for attachment in note["attachment"].as_array().into_iter().flatten() {
        if let Some(name) = attachment["name"].as_str() {
            parts.push(name.to_string());
        }
    }
    parts.extend(crate::edits::poll_options(note));
    parts.join("\n")
}

/// HTML as text: tags dropped (a line break or paragraph end is a newline),
/// the common entities decoded.
pub fn plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let Some(close) = rest[open..].find('>') else {
            rest = "";
            break;
        };
        let tag = rest[open + 1..open + close].to_ascii_lowercase();
        if tag.starts_with("br") || tag.starts_with("/p") {
            out.push('\n');
        }
        rest = &rest[open + close + 1..];
    }
    out.push_str(rest);
    out.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Does `keyword` occur in `text`, case-insensitively? With `whole_word`,
/// only between non-word characters or the text's ends; a keyword that
/// starts or ends with a non-word character skips that side's check
/// (Mastodon's `\b` behaviour).
pub fn keyword_matches(text: &str, keyword: &str, whole_word: bool) -> bool {
    let keyword = keyword.trim().to_lowercase();
    if keyword.is_empty() {
        return false;
    }
    let text = text.to_lowercase();
    if !whole_word {
        return text.contains(&keyword);
    }
    let check_start = keyword.chars().next().is_some_and(is_word);
    let check_end = keyword.chars().last().is_some_and(is_word);
    let mut from = 0;
    while let Some(found) = text[from..].find(&keyword) {
        let start = from + found;
        let end = start + keyword.len();
        let before_ok = !check_start
            || text[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !is_word(c));
        let after_ok = !check_end || text[end..].chars().next().is_none_or(|c| !is_word(c));
        if before_ok && after_ok {
            return true;
        }
        from = start + keyword.chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Has the filter expired at `now` (RFC 3339)?
pub fn expired(filter: &Filter, now: &str) -> bool {
    filter
        .expires_at
        .as_deref()
        .is_some_and(|at| crate::settings::fixed_width(at) <= crate::settings::fixed_width(now))
}

/// One filter's match on a status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matched<'a> {
    pub filter: &'a Filter,
    /// The keywords that matched, as written.
    pub keywords: Vec<String>,
    /// The `FilterStatus` ids that matched.
    pub statuses: Vec<String>,
}

/// The filters in `context` that match `note` (its IRI `iri`), at `now`.
pub fn matching<'a>(
    filters: &'a Filters,
    context: &str,
    note: &Value,
    iri: &str,
    now: &str,
) -> Vec<Matched<'a>> {
    let text = status_text(note);
    filters
        .filters
        .iter()
        .filter(|f| f.context.iter().any(|c| c == context))
        .filter(|f| !expired(f, now))
        .filter_map(|filter| {
            let keywords: Vec<String> = filter
                .keywords
                .iter()
                .filter(|k| keyword_matches(&text, &k.keyword, k.whole_word))
                .map(|k| k.keyword.clone())
                .collect();
            let statuses: Vec<String> = filter
                .statuses
                .iter()
                .filter(|s| s.status == iri)
                .map(|s| s.id.clone())
                .collect();
            (!keywords.is_empty() || !statuses.is_empty()).then_some(Matched {
                filter,
                keywords,
                statuses,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{FilterKeyword, FilterStatus};
    use serde_json::json;

    fn filter(keyword: &str, whole_word: bool) -> Filter {
        Filter {
            id: "f".into(),
            title: "t".into(),
            context: vec!["home".into()],
            action: "warn".into(),
            expires_at: None,
            keywords: vec![FilterKeyword {
                id: "k".into(),
                keyword: keyword.into(),
                whole_word,
            }],
            statuses: vec![FilterStatus {
                id: "s".into(),
                status: "https://a/~/notes/1".into(),
            }],
            created: String::new(),
        }
    }

    #[test]
    fn case_insensitive() {
        assert!(keyword_matches("I like RUST", "rust", false));
        assert!(keyword_matches("Ärger", "ärger", true));
    }

    #[test]
    fn whole_word_boundaries() {
        assert!(keyword_matches("a cat sat", "cat", true));
        assert!(!keyword_matches("concatenate", "cat", true));
        assert!(keyword_matches("concatenate", "cat", false));
        assert!(keyword_matches("cat", "cat", true));
        assert!(!keyword_matches("cat_food", "cat", true));
        assert!(keyword_matches("cat, then", "cat", true));
    }

    #[test]
    fn a_keyword_ending_in_punctuation_skips_that_boundary() {
        assert!(keyword_matches("wow!!!", "wow!", true));
        assert!(keyword_matches("#rustlang", "#rust", false));
        assert!(!keyword_matches("#rustlang", "#rust", true));
        assert!(keyword_matches("x#rust y", "#rust", true));
    }

    #[test]
    fn matches_spoiler_media_descriptions_and_poll_options() {
        let note = json!({
            "content": "<p>hello &amp; welcome</p>",
            "summary": "spoiler words",
            "attachment": [{"name": "a red kite"}],
            "oneOf": [{"name": "porridge"}],
        });
        let text = status_text(&note);
        for word in ["hello & welcome", "spoiler", "kite", "porridge"] {
            assert!(keyword_matches(&text, word, false), "{word}");
        }
        assert!(!keyword_matches(&text, "<p>", false));
    }

    #[test]
    fn an_expired_filter_matches_nothing() {
        let mut f = filter("cat", false);
        f.expires_at = Some("2026-01-01T00:00:00Z".into());
        let filters = Filters {
            filters: vec![f],
            unknown: Vec::new(),
        };
        let note = json!({"content": "cat"});
        assert!(matching(&filters, "home", &note, "x", "2026-12-18T00:00:00Z").is_empty());
        let open = Filters {
            filters: vec![filter("cat", false)],
            unknown: Vec::new(),
        };
        assert_eq!(
            matching(&open, "home", &note, "x", "2026-12-18T00:00:00Z").len(),
            1
        );
        assert!(matching(&open, "public", &note, "x", "2026-12-18T00:00:00Z").is_empty());
        let by_status = matching(
            &open,
            "home",
            &json!({}),
            "https://a/~/notes/1",
            "2026-12-18T00:00:00Z",
        );
        assert_eq!(by_status[0].statuses, vec!["s"]);
    }
}
