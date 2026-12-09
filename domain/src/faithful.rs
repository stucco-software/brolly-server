//! The faithful layer: lossless JSON ⇄ quads.
//!
//! Every protocol write lands here first, always, with no mapping table and no
//! knowledge of the schema. That is what makes "export" complete — a user's
//! dump contains everything any protocol ever wrote, including lexicons nobody
//! has seen.
//!
//! The predecessor stashed the original JSON in a `mycorriza:rawJson` literal
//! beside the triples, because nothing guaranteed the triples could reconstruct
//! the wire format. The property test in `tests/roundtrip.rs` is that
//! guarantee, and it is why this codebase has no `rawJson`.
//!
//! Encoding rules, all reversible:
//!
//! | JSON | RDF |
//! |---|---|
//! | object | subject node, `rdf:type brolly:JsonObject`, one predicate per key |
//! | object key | predicate `at://{lexicon}#{key}`, the key percent-escaped outside the ASCII `ipchar` set (H0) |
//! | array | `rdf:List` (`rdf:first`/`rdf:rest`/`rdf:nil`) — preserves order |
//! | string | plain literal (`xsd:string`) |
//! | integer | `xsd:integer` |
//! | float | `xsd:double`, shortest round-trip form |
//! | bool | `xsd:boolean` |
//! | null | the IRI `brolly:null` |

use std::collections::{HashMap, HashSet};

use oxrdf::{BlankNode, GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, Term};
use serde_json::{Map, Value};

use crate::{nsid, vocab};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaithfulError {
    /// The record has no `$type`, so there is no namespace to key fields under.
    MissingType,
    NotAnObject,
    Malformed(String),
}

impl std::fmt::Display for FaithfulError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FaithfulError::MissingType => write!(f, "record has no $type"),
            FaithfulError::NotAnObject => write!(f, "record is not a JSON object"),
            FaithfulError::Malformed(m) => write!(f, "malformed graph: {m}"),
        }
    }
}

impl std::error::Error for FaithfulError {}

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn typed(value: impl Into<String>, datatype: &str) -> Term {
    Term::Literal(Literal::new_typed_literal(value, iri(datatype)))
}

/// Encode a record into quads rooted at `subject`, in graph `graph`.
///
/// `lexicon` names the term space for field predicates. For ATProtocol that is
/// the record's `$type`; for AS2 the caller passes the AS2 namespace marker so
/// fields land on the standard vocabulary instead.
pub fn encode(
    record: &Value,
    subject: &NamedNode,
    graph: &NamedNode,
    lexicon: &str,
) -> Result<Vec<Quad>, FaithfulError> {
    let obj = record.as_object().ok_or(FaithfulError::NotAnObject)?;
    let mut quads = Vec::new();
    let graph_name = GraphName::NamedNode(graph.clone());

    quads.push(Quad::new(
        NamedOrBlankNode::NamedNode(subject.clone()),
        iri(vocab::LEXICON),
        Term::Literal(Literal::new_simple_literal(lexicon)),
        graph_name.clone(),
    ));

    encode_object(
        obj,
        &NamedOrBlankNode::NamedNode(subject.clone()),
        lexicon,
        &graph_name,
        &mut quads,
    );
    Ok(quads)
}

fn encode_object(
    obj: &Map<String, Value>,
    subject: &NamedOrBlankNode,
    lexicon: &str,
    graph: &GraphName,
    out: &mut Vec<Quad>,
) {
    out.push(Quad::new(
        subject.clone(),
        iri(vocab::RDF_TYPE),
        Term::NamedNode(iri(vocab::JSON_OBJECT)),
        graph.clone(),
    ));

    for (key, value) in obj {
        let predicate = iri(&nsid::predicate(lexicon, key));
        let term = encode_value(value, lexicon, graph, out);
        out.push(Quad::new(subject.clone(), predicate, term, graph.clone()));
    }
}

fn encode_value(value: &Value, lexicon: &str, graph: &GraphName, out: &mut Vec<Quad>) -> Term {
    match value {
        Value::Null => Term::NamedNode(iri(vocab::JSON_NULL)),
        Value::Bool(b) => typed(b.to_string(), vocab::XSD_BOOLEAN),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                typed(i.to_string(), vocab::XSD_INTEGER)
            } else if let Some(u) = n.as_u64() {
                typed(u.to_string(), vocab::XSD_INTEGER)
            } else if let Some(f) = n.as_f64() {
                // `{:?}` is Rust's shortest round-trip form and keeps the `.0`
                // that distinguishes 1.0 from 1.
                typed(format!("{f:?}"), vocab::XSD_DOUBLE)
            } else {
                typed(n.to_string(), vocab::XSD_DOUBLE)
            }
        }
        Value::String(s) => Term::Literal(Literal::new_simple_literal(s)),
        Value::Array(items) => encode_list(items, lexicon, graph, out),
        Value::Object(map) => {
            let node = BlankNode::default();
            encode_object(
                map,
                &NamedOrBlankNode::BlankNode(node.clone()),
                lexicon,
                graph,
                out,
            );
            Term::BlankNode(node)
        }
    }
}

/// An array's cells are built in a loop, not by recursing on the tail: a
/// list recurses once per item otherwise, and a record holding a few
/// thousand-item array would overflow a worker's stack.
fn encode_list(items: &[Value], lexicon: &str, graph: &GraphName, out: &mut Vec<Quad>) -> Term {
    if items.is_empty() {
        return Term::NamedNode(iri(vocab::RDF_NIL));
    }
    let cells: Vec<BlankNode> = items.iter().map(|_| BlankNode::default()).collect();
    for (i, item) in items.iter().enumerate() {
        let cell = NamedOrBlankNode::BlankNode(cells[i].clone());
        let head = encode_value(item, lexicon, graph, out);
        out.push(Quad::new(
            cell.clone(),
            iri(vocab::RDF_FIRST),
            head,
            graph.clone(),
        ));
        let rest = match cells.get(i + 1) {
            Some(next) => Term::BlankNode(next.clone()),
            None => Term::NamedNode(iri(vocab::RDF_NIL)),
        };
        out.push(Quad::new(cell, iri(vocab::RDF_REST), rest, graph.clone()));
    }
    Term::BlankNode(cells[0].clone())
}

/// Decode quads back into the original record.
pub fn decode(quads: &[Quad], subject: &NamedNode) -> Result<Value, FaithfulError> {
    // A record carries its lexicon marker; fields are read by their own
    // predicates, so the marker is required but not otherwise consulted.
    let record = NamedOrBlankNode::NamedNode(subject.clone());
    let marked = quads.iter().any(|q| {
        q.subject == record
            && q.predicate.as_str() == vocab::LEXICON
            && matches!(q.object, Term::Literal(_))
    });
    if !marked {
        return Err(FaithfulError::MissingType);
    }

    let mut by_subject: HashMap<&NamedOrBlankNode, Vec<&Quad>> = HashMap::new();
    for quad in quads {
        by_subject.entry(&quad.subject).or_default().push(quad);
    }
    Walk {
        by_subject,
        seen: HashSet::new(),
    }
    .object(&record, 0)
}

/// How deep a decoded value may nest. serde_json refuses JSON nested past
/// 128 levels, so no record that arrived as JSON is deeper; a graph that is
/// was authored as RDF, and recursing into it unbounded would overflow the
/// stack — which aborts the process, not just the request.
const MAX_DEPTH: usize = 128;

/// One decode: the graph, and every blank node already entered. The
/// encoding never names a blank node twice, so a second visit is a cycle or
/// a shared node — a graph that is not a tree has no one JSON value to give
/// back, and following it would loop. The quads are indexed by subject once,
/// so the walk is linear in the graph, not quadratic: a long list in a
/// stored document is read on every JSON GET of it.
struct Walk<'a> {
    by_subject: HashMap<&'a NamedOrBlankNode, Vec<&'a Quad>>,
    seen: HashSet<BlankNode>,
}

impl<'a> Walk<'a> {
    fn enter(&mut self, node: &BlankNode, depth: usize) -> Result<(), FaithfulError> {
        if depth > MAX_DEPTH {
            return Err(FaithfulError::Malformed(format!(
                "nested more than {MAX_DEPTH} levels deep"
            )));
        }
        if !self.seen.insert(node.clone()) {
            return Err(FaithfulError::Malformed(format!(
                "the blank node _:{} is reached twice",
                node.as_str()
            )));
        }
        Ok(())
    }

    fn about(&self, subject: &NamedOrBlankNode) -> Vec<&'a Quad> {
        self.by_subject.get(subject).cloned().unwrap_or_default()
    }

    fn object(&mut self, subject: &NamedOrBlankNode, depth: usize) -> Result<Value, FaithfulError> {
        let mut map = Map::new();
        for quad in self.about(subject) {
            if quad.predicate.as_str() == vocab::RDF_TYPE
                || quad.predicate.as_str() == vocab::LEXICON
            {
                continue;
            }
            let Some((_, field)) = nsid::split(quad.predicate.as_str()) else {
                // A field predicate whose escape is broken (stage 4b, H0) is
                // not a record we can give back, so the decode fails — and the
                // JSON form falls back to RDF. Any other predicate (a triple a
                // Solid edit added) is not a field, and is skipped as always.
                if nsid::is_field_predicate(quad.predicate.as_str()) {
                    return Err(FaithfulError::Malformed(format!(
                        "{} does not name a field",
                        quad.predicate.as_str()
                    )));
                }
                continue;
            };
            let value = self.term(&quad.object, depth)?;
            // Two predicates naming one key — a raw character beside its
            // escape, one key under two lexicons, a second value a Solid edit
            // added — have no single record to give back: which won would be
            // an accident of order.
            if map.contains_key(&field) {
                return Err(FaithfulError::Malformed(format!(
                    "more than one value for the field {field:?}"
                )));
            }
            map.insert(field, value);
        }
        Ok(Value::Object(map))
    }

    fn term(&mut self, term: &Term, depth: usize) -> Result<Value, FaithfulError> {
        match term {
            Term::NamedNode(n) if n.as_str() == vocab::JSON_NULL => Ok(Value::Null),
            Term::NamedNode(n) if n.as_str() == vocab::RDF_NIL => Ok(Value::Array(Vec::new())),
            Term::NamedNode(n) => Ok(Value::String(n.as_str().to_string())),
            Term::Literal(l) => decode_literal(l),
            Term::BlankNode(b) => {
                self.enter(b, depth + 1)?;
                let subject = NamedOrBlankNode::BlankNode(b.clone());
                let is_list = self
                    .about(&subject)
                    .iter()
                    .any(|q| q.predicate.as_str() == vocab::RDF_FIRST);
                if is_list {
                    self.list(b, depth + 1)
                } else {
                    self.object(&subject, depth + 1)
                }
            }
        }
    }

    /// A list's spine is walked, not recursed: its cells are one level, and
    /// each is entered once, so a `rdf:rest` that loops is caught.
    fn list(&mut self, head: &BlankNode, depth: usize) -> Result<Value, FaithfulError> {
        let mut items = Vec::new();
        let mut cursor = NamedOrBlankNode::BlankNode(head.clone());
        loop {
            let cell = self.about(&cursor);
            let Some(first) = cell
                .iter()
                .find(|q| q.predicate.as_str() == vocab::RDF_FIRST)
            else {
                break;
            };
            items.push(self.term(&first.object, depth)?);

            let Some(rest) = cell
                .iter()
                .find(|q| q.predicate.as_str() == vocab::RDF_REST)
            else {
                break;
            };
            match &rest.object {
                Term::BlankNode(b) => {
                    if !self.seen.insert(b.clone()) {
                        return Err(FaithfulError::Malformed(format!(
                            "the list cell _:{} is reached twice",
                            b.as_str()
                        )));
                    }
                    cursor = NamedOrBlankNode::BlankNode(b.clone());
                }
                _ => break,
            }
        }
        Ok(Value::Array(items))
    }
}

fn decode_literal(literal: &Literal) -> Result<Value, FaithfulError> {
    let value = literal.value();
    match literal.datatype().as_str() {
        vocab::XSD_BOOLEAN => Ok(Value::Bool(value == "true")),
        vocab::XSD_INTEGER => value
            .parse::<i64>()
            .map(Value::from)
            .or_else(|_| value.parse::<u64>().map(Value::from))
            .map_err(|e| FaithfulError::Malformed(format!("integer {value}: {e}"))),
        vocab::XSD_DOUBLE => value
            .parse::<f64>()
            .map(Value::from)
            .map_err(|e| FaithfulError::Malformed(format!("double {value}: {e}"))),
        _ => Ok(Value::String(value.to_string())),
    }
}

/// Convenience: the subject and graph a record occupies, given its resource IRI.
pub fn resource_nodes(resource_iri: &str) -> (NamedNode, NamedNode) {
    (iri(resource_iri), iri(resource_iri))
}
