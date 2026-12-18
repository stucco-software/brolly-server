//! Mentions, hashtags and links in composed text (spec T6), pure.
//!
//! [`scan`] finds the candidates; the server resolves which mentions name
//! active local members (one query); [`render`] turns the text into the
//! note's HTML and `tag` entries. Everything outside a match is escaped
//! exactly as [`crate::compose::to_html`] escapes it, and a mention that
//! doesn't resolve stays escaped text: no link, no tag, no address.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;

static MENTION: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"@([A-Za-z0-9](?:[A-Za-z0-9-]{0,30}[A-Za-z0-9])?)(?:@([A-Za-z0-9.-]*[A-Za-z0-9]))?")
        .ok()
});
static HASHTAG: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"#([\p{L}\p{N}_]*[\p{L}_][\p{L}\p{N}_]*)").ok());
static URL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"https?://\S+").ok());

/// The longest hashtag, in characters.
const MAX_TAG: usize = 100;

/// A mention as written: `@name` or `@name@domain`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Lowercased.
    pub username: String,
    /// Lowercased, when written.
    pub domain: Option<String>,
    pub range: Range<usize>,
}

impl Candidate {
    /// Does it name a member of this instance (no domain, or ours)? Whether
    /// that member exists is the caller's question.
    pub fn is_local_form(&self, base_domain: &str) -> bool {
        self.domain
            .as_deref()
            .is_none_or(|d| d.eq_ignore_ascii_case(base_domain))
    }
}

/// A hashtag as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    /// As the author cased it, without `#`.
    pub text: String,
    /// NFKC, lowercased: what the tag is matched by.
    pub name: String,
    pub range: Range<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    pub mentions: Vec<Candidate>,
    pub hashtags: Vec<Tag>,
    pub urls: Vec<Range<usize>>,
}

/// A mention the server resolved to an active local member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalMention {
    pub username: String,
    /// Their actor IRI.
    pub actor: String,
}

/// A hashtag's matching name: NFKC, lowercased.
pub fn tag_name(text: &str) -> String {
    text.trim_start_matches('#')
        .nfkc()
        .collect::<String>()
        .to_lowercase()
}

/// Is `name` a hashtag by the composer's rule (Tier 2, spec T6): word
/// characters only, at least one of them not a digit, at most 100?
pub fn valid_tag(name: &str) -> bool {
    let name = name.trim_start_matches('#');
    !name.is_empty()
        && name.chars().count() <= MAX_TAG
        && name.chars().all(is_word)
        && name.chars().any(|c| c.is_alphabetic() || c == '_')
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn before(text: &str, at: usize) -> Option<char> {
    text[..at].chars().next_back()
}

fn after(text: &str, at: usize) -> Option<char> {
    text[at..].chars().next()
}

/// Trim the punctuation that ends a sentence, not a URL.
fn trim_url(text: &str, range: Range<usize>) -> Range<usize> {
    let trimmed = text[range.clone()].trim_end_matches(['.', ',', ';', ':', '!', '?', ')']);
    range.start..range.start + trimmed.len()
}

/// Find the mentions, hashtags and URLs in `text`. Overlaps resolve left to
/// right, a URL first: a URL containing `@` or `#` is one link.
pub fn scan(text: &str) -> Scan {
    let urls: Vec<Range<usize>> = URL
        .iter()
        .flat_map(|re| re.find_iter(text))
        .filter(|m| before(text, m.start()).is_none_or(|c| !is_word(c)))
        .map(|m| trim_url(text, m.range()))
        .filter(|r| !r.is_empty())
        .collect();
    let in_url = |at: usize| urls.iter().any(|r| r.contains(&at));

    let mentions = MENTION
        .iter()
        .flat_map(|re| re.captures_iter(text))
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            if in_url(whole.start()) {
                return None;
            }
            if before(text, whole.start())
                .is_some_and(|c| is_word(c) || matches!(c, '/' | '@' | '.'))
            {
                return None;
            }
            if after(text, whole.end()).is_some_and(|c| is_word(c) || c == '@') {
                return None;
            }
            Some(Candidate {
                username: caps.get(1)?.as_str().to_lowercase(),
                domain: caps.get(2).map(|d| d.as_str().to_lowercase()),
                range: whole.range(),
            })
        })
        .collect();

    let hashtags = HASHTAG
        .iter()
        .flat_map(|re| re.captures_iter(text))
        .filter_map(|caps| {
            let whole = caps.get(0)?;
            if in_url(whole.start()) {
                return None;
            }
            if before(text, whole.start()).is_some_and(is_word) {
                return None;
            }
            let body = caps.get(1)?.as_str();
            if body.chars().count() > MAX_TAG {
                return None;
            }
            Some(Tag {
                text: body.to_string(),
                name: tag_name(body),
                range: whole.range(),
            })
        })
        .collect();

    Scan {
        mentions,
        hashtags,
        urls,
    }
}

/// HTML-escape text, as compose does.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

enum Piece<'a> {
    Mention(&'a LocalMention),
    Hashtag(&'a Tag),
    Url,
}

/// One line's HTML, and the tags its matches produce.
fn render_line(
    line: &str,
    mentions: &[LocalMention],
    base_domain: &str,
    tags: &mut Vec<Value>,
) -> String {
    let scan = scan(line);
    let mut pieces: Vec<(Range<usize>, Piece<'_>)> = Vec::new();
    for range in &scan.urls {
        pieces.push((range.clone(), Piece::Url));
    }
    for candidate in &scan.mentions {
        if !candidate.is_local_form(base_domain) {
            continue;
        }
        if let Some(local) = mentions.iter().find(|m| m.username == candidate.username) {
            pieces.push((candidate.range.clone(), Piece::Mention(local)));
        }
    }
    for tag in &scan.hashtags {
        pieces.push((tag.range.clone(), Piece::Hashtag(tag)));
    }
    pieces.sort_by_key(|(range, _)| range.start);

    let mut out = String::new();
    let mut at = 0;
    for (range, piece) in pieces {
        if range.start < at {
            continue;
        }
        out.push_str(&escape(&line[at..range.start]));
        let text = &line[range.clone()];
        match piece {
            Piece::Url => {
                let url = escape(text);
                out.push_str(
                    &[
                        "<a href=\"",
                        &url,
                        "\" rel=\"nofollow noopener noreferrer\" target=\"_blank\">",
                        &url,
                        "</a>",
                    ]
                    .concat(),
                );
            }
            Piece::Mention(local) => {
                let home = ["https://", &local.username, ".", base_domain, "/"].concat();
                out.push_str(
                    &[
                        "<span class=\"h-card\"><a href=\"",
                        &escape(&home),
                        "\" class=\"u-url mention\">@<span>",
                        &escape(&local.username),
                        "</span></a></span>",
                    ]
                    .concat(),
                );
                if !tags.iter().any(|t| t["href"] == local.actor.as_str()) {
                    let name = ["@", &local.username, "@", base_domain].concat();
                    tags.push(json!({
                        "type": "Mention",
                        "href": local.actor,
                        "name": name,
                    }));
                }
            }
            Piece::Hashtag(tag) => {
                let href = ["https://", base_domain, "/tags/", &tag.name].concat();
                out.push_str(
                    &[
                        "<a href=\"",
                        &escape(&href),
                        "\" class=\"mention hashtag\" rel=\"tag\">#<span>",
                        &escape(&tag.text),
                        "</span></a>",
                    ]
                    .concat(),
                );
                let name = ["#", &tag.name].concat();
                if !tags
                    .iter()
                    .any(|t| t["type"] == "Hashtag" && t["name"] == name.as_str())
                {
                    tags.push(json!({"type": "Hashtag", "href": href, "name": name}));
                }
            }
        }
        at = range.end;
    }
    out.push_str(&escape(&line[at..]));
    out
}

/// The note's HTML and `tag` entries for `text`, linking the `mentions` the
/// server resolved, every hashtag and every URL. Paragraphs and breaks as
/// [`crate::compose::to_html`] makes them.
pub fn render(text: &str, mentions: &[LocalMention], base_domain: &str) -> (String, Vec<Value>) {
    let normalized = text.replace("\r\n", "\n");
    let mut paragraphs: Vec<Vec<&str>> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in normalized.split('\n') {
        if line.trim().is_empty() {
            if !current.is_empty() {
                paragraphs.push(std::mem::take(&mut current));
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current);
    }
    let mut tags = Vec::new();
    let html = paragraphs
        .into_iter()
        .map(|lines| {
            let body = lines
                .into_iter()
                .map(|line| render_line(line, mentions, base_domain, &mut tags))
                .collect::<Vec<_>>()
                .join("<br>");
            ["<p>", &body, "</p>"].concat()
        })
        .collect();
    (html, tags)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "brolly.test";

    fn bob() -> LocalMention {
        LocalMention {
            username: "bob".into(),
            actor: "https://bob.brolly.test/actor".into(),
        }
    }

    #[test]
    fn a_bare_mention_is_local() {
        let s = scan("hi @Bob!");
        assert_eq!(s.mentions.len(), 1);
        assert_eq!(s.mentions[0].username, "bob");
        assert!(s.mentions[0].is_local_form(BASE));
        let (html, tags) = render("hi @Bob!", &[bob()], BASE);
        assert!(
            html.contains("class=\"u-url mention\">@<span>bob</span>"),
            "{html}"
        );
        assert_eq!(tags[0]["href"], "https://bob.brolly.test/actor");
        assert_eq!(tags[0]["name"], "@bob@brolly.test");
    }

    #[test]
    fn a_mention_at_the_base_domain_is_local() {
        let s = scan("@bob@Brolly.test");
        assert!(s.mentions[0].is_local_form(BASE));
        let (_, tags) = render("@bob@brolly.test", &[bob()], BASE);
        assert_eq!(tags.len(), 1);
    }

    #[test]
    fn a_remote_mention_stays_text() {
        let (html, tags) = render("@bob@elsewhere.example", &[bob()], BASE);
        assert!(tags.is_empty());
        assert_eq!(html, "<p>@bob@elsewhere.example</p>");
    }

    #[test]
    fn an_unknown_name_stays_text() {
        let (html, tags) = render("@carol hi", &[bob()], BASE);
        assert!(tags.is_empty());
        assert_eq!(html, "<p>@carol hi</p>");
    }

    #[test]
    fn a_hyphenated_username_is_one_mention() {
        let s = scan("@bob-smith hi");
        assert_eq!(s.mentions.len(), 1);
        assert_eq!(s.mentions[0].username, "bob-smith");
    }

    #[test]
    fn an_email_is_not_a_mention() {
        assert!(scan("write to me@bob.example").mentions.is_empty());
    }

    #[test]
    fn a_trailing_dot_ends_a_url() {
        let text = "see https://example.com/a. ok";
        let s = scan(text);
        assert_eq!(&text[s.urls[0].clone()], "https://example.com/a");
        let (html, _) = render(text, &[], BASE);
        assert!(html.contains(">https://example.com/a</a>. ok"), "{html}");
    }

    #[test]
    fn a_url_with_a_fragment_is_not_a_hashtag() {
        let s = scan("https://example.com/#top and @bob");
        assert!(s.hashtags.is_empty());
        assert_eq!(s.mentions.len(), 1);
    }

    #[test]
    fn a_digit_only_hashtag_is_not_a_tag() {
        assert!(scan("#2026").hashtags.is_empty());
        assert_eq!(scan("#2026a").hashtags.len(), 1);
    }

    #[test]
    fn hashtag_names_are_nfkc_lowercase() {
        let s = scan("#Ｒust");
        assert_eq!(s.hashtags[0].name, "rust");
        assert_eq!(s.hashtags[0].text, "Ｒust");
        let (html, tags) = render("#RustLang", &[], BASE);
        assert!(html.contains("#<span>RustLang</span>"));
        assert_eq!(tags[0]["name"], "#rustlang");
        assert_eq!(tags[0]["href"], "https://brolly.test/tags/rustlang");
    }

    #[test]
    fn markup_is_escaped_around_mentions() {
        let (html, _) = render("<b>@bob</b> & \"q\"", &[bob()], BASE);
        assert!(
            html.starts_with("<p>&lt;b&gt;<span class=\"h-card\">"),
            "{html}"
        );
        assert!(html.contains("&lt;/b&gt; &amp; &quot;q&quot;"), "{html}");
    }

    #[test]
    fn paragraphs_and_breaks_as_compose() {
        let (html, _) = render("a\nb\n\nc", &[], BASE);
        assert_eq!(html, crate::compose::to_html("a\nb\n\nc"));
    }
}
