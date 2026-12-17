//! Status HTML, sanitized on render (Tier 1, U3).
//!
//! Mastodon's `content` is HTML and clients trust it, so whatever a note
//! holds — composed here before U3 escaped it, or POSTed by any Solid client
//! to `/outbox` — passes through one allowlist on its way out: Mastodon
//! 4.2's. Pure: a string in, a string out.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

/// The policy, built once.
///
/// `rel` and `target` are set by the builder and are *not* allowed
/// attributes, and `class` is reachable only through `allowed_classes`:
/// ammonia panics at clean time when an attribute is both allowed and forced,
/// or when `class` is both a tag attribute and an allowed class. The unit
/// tests clean with this policy, so a panic fails `cargo test`, not a request.
static POLICY: LazyLock<ammonia::Builder<'static>> = LazyLock::new(|| {
    const TAGS: [&str; 16] = [
        "p",
        "br",
        "span",
        "a",
        "del",
        "pre",
        "code",
        "em",
        "strong",
        "b",
        "i",
        "u",
        "ul",
        "ol",
        "li",
        "blockquote",
    ];
    const CLASSES: [&str; 6] = [
        "h-card",
        "u-url",
        "mention",
        "hashtag",
        "ellipsis",
        "invisible",
    ];

    let mut builder = ammonia::Builder::empty();
    builder
        .tags(TAGS.into_iter().collect())
        .generic_attributes(HashSet::new())
        .tag_attributes(HashMap::from([("a", HashSet::from(["href"]))]))
        .allowed_classes(HashMap::from([
            ("a", CLASSES.into_iter().collect()),
            ("span", CLASSES.into_iter().collect()),
        ]))
        .url_schemes(HashSet::from(["http", "https", "mailto"]))
        .clean_content_tags(HashSet::from(["script", "style"]))
        .strip_comments(true)
        .link_rel(Some("nofollow noopener noreferrer"))
        .set_tag_attribute_value("a", "target", "_blank");
    builder
});

/// Sanitize status HTML with Mastodon's allowlist.
pub fn html(input: &str) -> String {
    POLICY.clean(input).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_builds_and_cleans() {
        // A misconfigured builder panics on first clean, not at build.
        assert_eq!(html("<p>hello</p>"), "<p>hello</p>");
    }

    #[test]
    fn script_is_removed() {
        let out = html("<p>hi</p><script>alert(1)</script>");
        assert!(!out.contains("script"), "{out}");
        assert!(!out.contains("alert"), "{out}");
    }

    #[test]
    fn onerror_is_removed() {
        let out = html("<p><img src=x onerror=alert(1)>hi</p>");
        assert!(!out.contains("onerror"), "{out}");
        assert!(!out.contains("<img"), "{out}");
    }

    #[test]
    fn javascript_href_is_removed() {
        let out = html("<a href=\"javascript:alert(1)\">x</a>");
        assert!(!out.contains("javascript"), "{out}");
    }

    #[test]
    fn mention_markup_survives() {
        let out = html(
            "<span class=\"h-card\"><a href=\"https://bob.brolly.test/\" \
             class=\"u-url mention\">@<span>bob</span></a></span>",
        );
        assert!(out.contains("class=\"h-card\""), "{out}");
        assert!(out.contains("u-url mention"), "{out}");
        assert!(out.contains("href=\"https://bob.brolly.test/\""), "{out}");
    }

    #[test]
    fn a_class_outside_the_set_is_dropped() {
        let out = html("<span class=\"evil h-card\">x</span>");
        assert!(!out.contains("evil"), "{out}");
    }

    #[test]
    fn links_get_rel_and_target() {
        let out = html("<a href=\"https://example.com/\" rel=\"me\" target=\"_self\">x</a>");
        assert!(
            out.contains("rel=\"nofollow noopener noreferrer\""),
            "{out}"
        );
        assert!(out.contains("target=\"_blank\""), "{out}");
        assert!(!out.contains("_self"), "{out}");
    }

    #[test]
    fn plain_text_comes_out_escaped() {
        // A note composed before U3 holds plain text; `<` and `&` arrive
        // escaped, and a raw newline stays a raw newline.
        assert_eq!(html("a < b & c\nd"), "a &lt; b &amp; c\nd");
    }
}
