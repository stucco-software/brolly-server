//! A status's edit history (Mastodon Tier 2, spec 2026-12-18, T3): the
//! document `/~/edits/{status-id}` beside the note, one `brolly:EditVersion`
//! per earlier version, `#v{n}`, oldest first. Pure: the server reads and
//! writes it in the edit's one pod write.

use brolly_domain::vocab;
use oxigraph::model::Quad;
use serde_json::Value;

use crate::settings::{Encoder, all, flag, nodes, one};

/// How many versions a status may have, the current one included (spec T3):
/// the edit that would make the 51st is refused.
pub const MAX_VERSIONS: usize = 50;

const AS_CONTENT: &str = "https://www.w3.org/ns/activitystreams#content";
const AS_SUMMARY: &str = "https://www.w3.org/ns/activitystreams#summary";
const AS_SENSITIVE: &str = "https://www.w3.org/ns/activitystreams#sensitive";

/// One earlier version of a note.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditVersion {
    pub n: usize,
    pub content: String,
    pub summary: Option<String>,
    pub sensitive: bool,
    /// The text as written.
    pub source: Option<String>,
    /// The media the version carried, as pointers (they keep the media
    /// linked, so the cleanup keeps them while the history names them).
    pub attachments: Vec<String>,
    /// The poll's option titles, if it had one.
    pub poll_options: Vec<String>,
    /// The version's own time: `published` for the first, the previous
    /// `updated` after.
    pub created: String,
}

/// The version a note is now, numbered `n`.
pub fn version_of(note: &Value, n: usize) -> EditVersion {
    let text = |field: &str| note[field].as_str().map(str::to_string);
    EditVersion {
        n,
        content: text("content").unwrap_or_default(),
        summary: text("summary").filter(|s| !s.is_empty()),
        sensitive: note["sensitive"].as_bool().unwrap_or(false),
        source: note["source"]["content"].as_str().map(str::to_string),
        attachments: note["attachment"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["url"].as_str())
            .map(str::to_string)
            .collect(),
        poll_options: poll_options(note),
        created: text("updated")
            .or_else(|| text("published"))
            .unwrap_or_default(),
    }
}

/// A note's poll option titles (spec T4): `oneOf` or `anyOf`.
pub fn poll_options(note: &Value) -> Vec<String> {
    ["oneOf", "anyOf"]
        .iter()
        .filter_map(|field| note[*field].as_array())
        .flatten()
        .filter_map(|option| option["name"].as_str())
        .map(str::to_string)
        .collect()
}

/// Read the history document, oldest first. Lenient: an entry that isn't a
/// version is ignored.
pub fn read_history(quads: impl Iterator<Item = Quad>, doc: &str) -> Vec<EditVersion> {
    let mut versions: Vec<EditVersion> = nodes(quads, doc)
        .into_iter()
        .filter_map(|(fragment, entry)| {
            let n = fragment.strip_prefix('v')?.parse().ok()?;
            let options = one(&entry, vocab::BROLLY_POLL_OPTIONS)
                .and_then(|json| serde_json::from_str::<Vec<String>>(&json).ok())
                .unwrap_or_default();
            let mut attachments = all(&entry, vocab::BROLLY_ATTACHMENT);
            attachments.sort();
            Some(EditVersion {
                n,
                content: one(&entry, AS_CONTENT).unwrap_or_default(),
                summary: one(&entry, AS_SUMMARY),
                sensitive: flag(&entry, AS_SENSITIVE).unwrap_or(false),
                source: one(&entry, vocab::BROLLY_SOURCE_TEXT),
                attachments,
                poll_options: options,
                created: one(&entry, vocab::DCTERMS_CREATED).unwrap_or_default(),
            })
        })
        .collect();
    versions.sort_by_key(|v| v.n);
    versions
}

/// The history document as quads.
pub fn encode_history(versions: &[EditVersion], doc: &str) -> Vec<Quad> {
    let mut e = Encoder {
        doc,
        quads: Vec::new(),
    };
    e.link("it", vocab::RDF_TYPE, vocab::BROLLY_EDIT_HISTORY);
    for version in versions {
        let f = format!("v{}", version.n);
        e.link(&f, vocab::RDF_TYPE, vocab::BROLLY_EDIT_VERSION);
        e.text(&f, AS_CONTENT, &version.content);
        if let Some(summary) = &version.summary {
            e.text(&f, AS_SUMMARY, summary);
        }
        e.boolean(&f, AS_SENSITIVE, version.sensitive);
        if let Some(source) = &version.source {
            e.text(&f, vocab::BROLLY_SOURCE_TEXT, source);
        }
        for attachment in &version.attachments {
            e.link(&f, vocab::BROLLY_ATTACHMENT, attachment);
        }
        if !version.poll_options.is_empty() {
            e.text(
                &f,
                vocab::BROLLY_POLL_OPTIONS,
                &serde_json::to_string(&version.poll_options).unwrap_or_default(),
            );
        }
        e.text(&f, vocab::DCTERMS_CREATED, &version.created);
    }
    e.quads
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DOC: &str = "https://alice.brolly.test/~/edits/01ABC";

    #[test]
    fn a_version_is_read_from_the_note() {
        let note = json!({
            "content": "<p>hi</p>",
            "summary": "cw",
            "sensitive": true,
            "source": {"content": "hi"},
            "attachment": [{"url": "https://alice.brolly.test/~/media/1"}],
            "published": "2026-12-18T00:00:00Z",
            "oneOf": [{"name": "a"}, {"name": "b"}],
        });
        let v = version_of(&note, 1);
        assert_eq!(v.content, "<p>hi</p>");
        assert_eq!(v.summary.as_deref(), Some("cw"));
        assert!(v.sensitive);
        assert_eq!(v.source.as_deref(), Some("hi"));
        assert_eq!(v.attachments.len(), 1);
        assert_eq!(v.poll_options, vec!["a", "b"]);
        assert_eq!(v.created, "2026-12-18T00:00:00Z");
    }

    #[test]
    fn history_round_trips() {
        let versions = vec![
            EditVersion {
                n: 1,
                content: "one".into(),
                created: "2026-12-18T00:00:00Z".into(),
                ..Default::default()
            },
            EditVersion {
                n: 2,
                content: "two".into(),
                summary: Some("cw".into()),
                sensitive: true,
                source: Some("two".into()),
                attachments: vec!["https://alice.brolly.test/~/media/1".into()],
                poll_options: vec!["yes".into(), "no".into()],
                created: "2026-12-18T00:01:00Z".into(),
            },
        ];
        let quads = encode_history(&versions, DOC);
        assert_eq!(read_history(quads.into_iter(), DOC), versions);
    }
}
