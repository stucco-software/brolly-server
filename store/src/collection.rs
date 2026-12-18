//! Reading a collection in a pod: membership, receipt order, stored records.
//!
//! An inbox is a collection, and **more than one protocol projects from it**.
//! That is D6 — "your inbox *is* your home timeline" — so the Mastodon home
//! timeline and the ActivityPub inbox are two readings of the same quads.
//!
//! The readers live here rather than beside the writer for one reason: the
//! Mastodon adapter may not depend on the ActivityPub adapter
//! (`server/tests/architecture.rs`), and the alternative — a second copy of the
//! query — is precisely the reader/writer drift that shipped a production bug
//! last time, when the writer stored one AS2 namespace and readers scanned the
//! other. One query, one place.
//!
//! Writing into a collection stays with the protocol that owns delivery.

use brolly_domain::faithful;
use oxigraph::model::{GraphNameRef, NamedNode, NamedOrBlankNode, Quad, Term};
use serde_json::Value;

use crate::resources::PodRead;

/// The lexicon marker naming AS2's term space in the faithful layer.
///
/// Faithful quads land on `at://as2#<field>`, **not** on the canonical AS2
/// namespace — D7's two layers are not interchangeable. Anything reading stored
/// activities back has to use this space or it matches nothing.
const AS2: &str = "as2";

/// LDP containment, reused rather than invented: an inbox is a collection, and
/// `ldp:contains` is what the Solid side already walks.
pub const LDP_CONTAINS: &str = "http://www.w3.org/ns/ldp#contains";

/// When *this recipient* received the activity.
///
/// Ours, and deliberately not `as:published`: publication is a claim the sender
/// makes, receipt is a fact we observed.
pub const RECEIVED_AT: &str = "https://brolly.id/ns#receivedAt";

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

/// One row of a timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub activity: String,
    pub activity_type: String,
    /// The cursor. Receipt time, not claimed publication.
    pub received_at: String,
}

/// Everything in this collection.
pub fn members(store: &impl PodRead, collection: &str) -> Vec<String> {
    let node = iri(collection);
    store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(node.clone())).into()),
            Some(iri(LDP_CONTAINS).as_ref()),
            None,
            Some(GraphNameRef::NamedNode(node.as_ref())),
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.object {
            Term::NamedNode(n) => Some(n.as_str().to_string()),
            _ => None,
        })
        .collect()
}

/// When this collection received an activity.
pub fn received_at(store: &impl PodRead, collection: &str, activity: &str) -> Option<String> {
    store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(iri(activity))).into()),
            Some(iri(RECEIVED_AT).as_ref()),
            None,
            Some(GraphNameRef::NamedNode(iri(collection).as_ref())),
        )
        .filter_map(Result::ok)
        .find_map(|q| match q.object {
            Term::Literal(l) => Some(l.value().to_string()),
            _ => None,
        })
}

/// One literal object, for a subject and predicate in a named graph.
///
/// The explicit-graph form. A profile triple lives in the *profile document's*
/// graph while its subject is the WebID, so the two differ and the caller has
/// to say which it means.
pub fn literal_in(
    store: &impl PodRead,
    subject: &str,
    predicate: &str,
    graph: &str,
) -> Option<String> {
    store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(iri(subject))).into()),
            Some(iri(predicate).as_ref()),
            None,
            Some(GraphNameRef::NamedNode(iri(graph).as_ref())),
        )
        .filter_map(Result::ok)
        .find_map(|q| match q.object {
            Term::Literal(l) => Some(l.value().to_string()),
            _ => None,
        })
}

/// One literal object, for a subject and predicate in the subject's own graph.
///
/// The small read that sits under "what media type is this blob" and "what is
/// this attachment's alt text" — both of which are single triples on a resource
/// rather than records to decode.
pub fn literal(store: &impl PodRead, subject: &str, predicate: &str) -> Option<String> {
    let node = iri(subject);
    store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(node.clone())).into()),
            Some(iri(predicate).as_ref()),
            None,
            Some(GraphNameRef::NamedNode(node.as_ref())),
        )
        .filter_map(Result::ok)
        .find_map(|q| match q.object {
            Term::Literal(l) => Some(l.value().to_string()),
            _ => None,
        })
}

/// Read a stored record back as the wire format it arrived in.
pub fn read_record(store: &impl PodRead, id: &str) -> Option<Value> {
    let node = iri(id);
    let quads: Vec<Quad> = store
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(node.as_ref())),
        )
        .filter_map(Result::ok)
        .collect();
    if quads.is_empty() {
        return None;
    }
    faithful::decode(&quads, &node).ok()
}

/// The AS2 `type` of a stored activity.
///
/// Read from the **faithful** layer's term space (`at://as2#type`), not the
/// canonical AS2 namespace. Filtering on the canonical predicate would silently
/// match nothing for every activity type outside the mapping table (D7).
pub fn record_type(store: &impl PodRead, activity: &str) -> Option<String> {
    let node = iri(activity);
    let predicate = iri(&brolly_domain::nsid::predicate(AS2, "type"));
    store
        .quads_for_pattern(
            Some((&NamedOrBlankNode::NamedNode(node.clone())).into()),
            Some(predicate.as_ref()),
            None,
            Some(GraphNameRef::NamedNode(node.as_ref())),
        )
        .filter_map(Result::ok)
        .find_map(|q| match q.object {
            Term::Literal(l) => Some(l.value().to_string()),
            Term::NamedNode(n) => Some(n.as_str().to_string()),
            _ => None,
        })
}

/// A collection's contents, filtered by type, newest first.
///
/// One store, no fan-out, and correct for remote authors — which outbox-walking
/// never was, since it could only resolve local actors and dropped the rest.
///
/// Sorted by **receipt** rather than the `published` the sender claimed:
/// `published` is attacker-controlled, and sorting on it lets one instance pin
/// itself to the top of every timeline forever.
///
/// `before` is an exclusive cursor: passing the last row of a page returns the
/// next page without repeating the boundary.
pub fn timeline(
    store: &impl PodRead,
    collection: &str,
    types: &[&str],
    limit: usize,
    before: Option<&str>,
) -> Vec<Entry> {
    let mut entries: Vec<Entry> = members(store, collection)
        .into_iter()
        .filter_map(|activity| {
            let received_at = received_at(store, collection, &activity)?;
            if before.is_some_and(|cursor| received_at.as_str() >= cursor) {
                return None;
            }
            let activity_type = record_type(store, &activity)?;
            types.contains(&activity_type.as_str()).then_some(Entry {
                activity,
                activity_type,
                received_at,
            })
        })
        .collect();

    entries.sort_by(|a, b| b.received_at.cmp(&a.received_at));
    entries.truncate(limit);
    entries
}

/// The members of `collection` whose faithful `object` is the string
/// `object` and whose type is one of `types`, newest first by receipt (spec
/// T1): who favourited or boosted a note, from its owner's inbox; whether
/// the viewer did, from their outbox.
///
/// The faithful layer stores a JSON string as a simple literal, so one
/// pattern finds every activity naming `object`; membership, type and
/// receipt time are then read per hit, never per collection member.
/// The members of `collection` that carry `note` as their *embedded*
/// object (Mastodon Tier 2, spec T3), whatever their type: the graphs in
/// which a nested object's faithful `id` is `note`, other than the note's
/// own graph, that are listed in the collection. One pattern, then
/// membership per hit.
pub fn embedding(store: &impl PodRead, collection: &str, note: &str) -> Vec<String> {
    let predicate = iri(&brolly_domain::nsid::predicate(AS2, "id"));
    let literal = oxigraph::model::Literal::new_simple_literal(note);
    let collection_node = iri(collection);
    let mut seen = std::collections::HashSet::new();
    store
        .quads_for_pattern(
            None,
            Some(predicate.as_ref()),
            Some(oxigraph::model::TermRef::Literal(literal.as_ref())),
            None,
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.graph_name {
            oxigraph::model::GraphName::NamedNode(g) if g.as_str() != note => {
                Some(g.as_str().to_string())
            }
            _ => None,
        })
        .filter(|activity| seen.insert(activity.clone()))
        .filter(|activity| {
            store
                .quads_for_pattern(
                    Some((&NamedOrBlankNode::NamedNode(collection_node.clone())).into()),
                    Some(iri(LDP_CONTAINS).as_ref()),
                    Some(oxigraph::model::TermRef::NamedNode(iri(activity).as_ref())),
                    Some(GraphNameRef::NamedNode(collection_node.as_ref())),
                )
                .next()
                .is_some()
        })
        .collect()
}

pub fn by_object(
    store: &impl PodRead,
    collection: &str,
    types: &[&str],
    object: &str,
) -> Vec<Entry> {
    let predicate = iri(&brolly_domain::nsid::predicate(AS2, "object"));
    let literal = oxigraph::model::Literal::new_simple_literal(object);
    let collection_node = iri(collection);
    let mut seen = std::collections::HashSet::new();
    let mut entries: Vec<Entry> = store
        .quads_for_pattern(
            None,
            Some(predicate.as_ref()),
            Some(oxigraph::model::TermRef::Literal(literal.as_ref())),
            None,
        )
        .filter_map(Result::ok)
        .filter_map(|q| match q.subject {
            NamedOrBlankNode::NamedNode(n) => Some(n.as_str().to_string()),
            NamedOrBlankNode::BlankNode(_) => None,
        })
        .filter(|activity| seen.insert(activity.clone()))
        .filter(|activity| {
            store
                .quads_for_pattern(
                    Some((&NamedOrBlankNode::NamedNode(collection_node.clone())).into()),
                    Some(iri(LDP_CONTAINS).as_ref()),
                    Some(oxigraph::model::TermRef::NamedNode(iri(activity).as_ref())),
                    Some(GraphNameRef::NamedNode(collection_node.as_ref())),
                )
                .next()
                .is_some()
        })
        .filter_map(|activity| {
            let activity_type = record_type(store, &activity)?;
            if !types.contains(&activity_type.as_str()) {
                return None;
            }
            let received_at = received_at(store, collection, &activity)?;
            Some(Entry {
                activity,
                activity_type,
                received_at,
            })
        })
        .collect();
    entries.sort_by(|a, b| b.received_at.cmp(&a.received_at));
    entries
}

/// Every spelling of the public collection AS2 permits.
const PUBLIC_SPELLINGS: [&str; 4] = [
    "https://www.w3.org/ns/activitystreams#Public",
    "http://www.w3.org/ns/activitystreams#Public",
    "as:Public",
    "Public",
];

/// How many members of `collection` have a type in `types`, and the newest
/// one's receipt time, in one SPARQL query (spec T7: no entry scan).
///
/// With `exclude_direct`, an activity counts only when it, or the object it
/// embeds, addresses some spelling of `as:Public` or a followers collection
/// in `to` or `cc`: what a profile shows, so a direct message is neither
/// counted nor dated.
pub fn count_in(
    store: &impl PodRead,
    collection: &str,
    types: &[&str],
    exclude_direct: bool,
) -> (u64, Option<String>) {
    let pred = |field: &str| brolly_domain::nsid::predicate(AS2, field);
    let rdf = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
    // Only trusted values reach the text: the collection IRI is the
    // server's own, and the types are constants.
    if collection.contains(['<', '>', '"', ' ']) || types.iter().any(|t| t.contains('"')) {
        return (0, None);
    }
    let type_list = types
        .iter()
        .map(|t| format!("\"{t}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let audience = if exclude_direct {
        let spellings = PUBLIC_SPELLINGS
            .iter()
            .map(|s| format!("\"{s}\""))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"FILTER EXISTS {{ GRAPH ?a {{
                ?a (<{object}>)?/(<{to}>|<{cc}>)/(<{rdf}rest>*/<{rdf}first>)? ?r .
                FILTER(isLiteral(?r) && (STR(?r) IN ({spellings}) || STRENDS(STR(?r), "/followers")))
            }} }}"#,
            object = pred("object"),
            to = pred("to"),
            cc = pred("cc"),
        )
    } else {
        String::new()
    };
    let query = format!(
        r#"SELECT (COUNT(DISTINCT ?a) AS ?n) (MAX(STR(?t)) AS ?newest) WHERE {{
            GRAPH <{collection}> {{ <{collection}> <{LDP_CONTAINS}> ?a . ?a <{RECEIVED_AT}> ?t }}
            GRAPH ?a {{ ?a <{kind}> ?type }}
            FILTER(STR(?type) IN ({type_list}))
            {audience}
        }}"#,
        kind = pred("type"),
    );
    let Ok(oxigraph::sparql::QueryResults::Solutions(mut solutions)) = store.query(&query) else {
        return (0, None);
    };
    let Some(Ok(solution)) = solutions.next() else {
        return (0, None);
    };
    let count = match solution.get("n") {
        Some(Term::Literal(l)) => l.value().parse().unwrap_or(0),
        _ => 0,
    };
    let newest = match solution.get("newest") {
        Some(Term::Literal(l)) if !l.value().is_empty() => Some(l.value().to_string()),
        _ => None,
    };
    (count, newest)
}
