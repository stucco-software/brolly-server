//! A Solid body for a record (stage 4c, H5): admitted as the record it
//! says, or refused with a reason. Never dropped or retyped silently
//! (Decision C).
//!
//! | Body | Result |
//! |---|---|
//! | `application/json` | The record JSON, through the data model. A key given twice is refused. |
//! | Turtle, N-Triples, N-Quads, TriG | Parsed with the record's IRI as base, then the strict decode. A missing marker is filled from the collection; a foreign one is refused. |
//! | `application/ld+json` | 415: JSON-LD loses unmapped keys before any triple exists. |
//! | Anything else | 415. |
//!
//! What comes out still goes through the gate (`PlannedWrite`'s
//! constructors) in the write path; this is the body's own admission.

use std::collections::HashSet;

use brolly_domain::faithful::{self, Leftover};
use brolly_domain::syntax::{self, ReadFormat, SyntaxError};
use brolly_domain::vocab;
use oxigraph::model::{GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, Term};
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// Why a body is not a record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyRefusal {
    /// A media type that isn't a record's: 415.
    Unsupported(String),
    /// JSON-LD: 415, pointing at `application/json`.
    JsonLd,
    /// A triple the record has no place for: 422 naming it.
    Leftover(Leftover),
    /// A `brolly:lexicon` marker naming another lexicon: 422.
    ForeignMarker(String),
    /// A quad in a named graph: 422 naming it.
    NamedGraph(String),
    /// Not parseable, or not in the data model: 422.
    Malformed(String),
}

impl BodyRefusal {
    /// 415 for a media type, 422 for a body.
    pub fn is_unsupported_type(&self) -> bool {
        matches!(self, BodyRefusal::Unsupported(_) | BodyRefusal::JsonLd)
    }
}

impl std::fmt::Display for BodyRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BodyRefusal::Unsupported(t) => write!(
                f,
                "a record's body is application/json, text/turtle, application/n-triples, application/n-quads or application/trig, not {t}"
            ),
            BodyRefusal::JsonLd => f.write_str(
                "application/ld+json is not accepted for a record: JSON-LD drops keys its context doesn't map before any triple exists; send the record as application/json",
            ),
            BodyRefusal::Leftover(l) => write!(f, "the body is not exactly a record: {l}"),
            BodyRefusal::ForeignMarker(m) => {
                write!(f, "the body's lexicon marker names another lexicon: {m}")
            }
            BodyRefusal::NamedGraph(q) => {
                write!(f, "a record's triples are in the default graph, not a named one: {q}")
            }
            BodyRefusal::Malformed(why) => write!(f, "the body is not a record: {why}"),
        }
    }
}

impl std::error::Error for BodyRefusal {}

/// Whether a body of this `Content-Type` can be a record at all: the 415s
/// of [`admit_bytes`], answered before the body is read as one (a POST's
/// name, and so its base IRI, is chosen later, under the lock).
pub fn accepts(content_type: &str) -> Result<(), BodyRefusal> {
    match syntax::media_type_of(content_type) {
        "application/json" => Ok(()),
        "application/ld+json" => Err(BodyRefusal::JsonLd),
        _ => match syntax::read_format(content_type) {
            Ok(ReadFormat::JsonLd) => Err(BodyRefusal::JsonLd),
            Ok(_) => Ok(()),
            Err(SyntaxError::RdfXmlNotAccepted) => {
                Err(BodyRefusal::Unsupported("application/rdf+xml".into()))
            }
            Err(SyntaxError::Unsupported(t)) => Err(BodyRefusal::Unsupported(t)),
            Err(e) => Err(BodyRefusal::Malformed(e.to_string())),
        },
    }
}

/// Admit a body by its `Content-Type`, for the record at `resource` in
/// `collection`.
pub fn admit_bytes(
    content_type: &str,
    body: &[u8],
    resource: &str,
    collection: &str,
) -> Result<Value, BodyRefusal> {
    match syntax::media_type_of(content_type) {
        "application/json" => {
            let value = parse_json(body).map_err(BodyRefusal::Malformed)?;
            admitted(value, collection)
        }
        "application/ld+json" => Err(BodyRefusal::JsonLd),
        _ => {
            let format = match syntax::read_format(content_type) {
                Ok(ReadFormat::JsonLd) => return Err(BodyRefusal::JsonLd),
                Ok(format) => format,
                Err(SyntaxError::Unsupported(t)) => return Err(BodyRefusal::Unsupported(t)),
                Err(SyntaxError::RdfXmlNotAccepted) => {
                    return Err(BodyRefusal::Unsupported("application/rdf+xml".into()));
                }
                Err(e) => return Err(BodyRefusal::Malformed(e.to_string())),
            };
            let quads = syntax::parse(body, format, resource)
                .map_err(|e| BodyRefusal::Malformed(e.to_string()))?;
            if let Some(named) = quads.iter().find(|q| q.graph_name != GraphName::DefaultGraph) {
                return Err(BodyRefusal::NamedGraph(named.to_string()));
            }
            admit_graph(quads, resource, collection)
        }
    }
}

/// Admit a graph (a parsed body, or a PATCH's result re-homed to the
/// default graph): fill a missing marker, refuse a foreign one, then the
/// strict decode and the data model.
pub fn admit_graph(
    mut quads: Vec<Quad>,
    resource: &str,
    collection: &str,
) -> Result<Value, BodyRefusal> {
    let record = NamedOrBlankNode::NamedNode(NamedNode::new_unchecked(resource));
    let markers: Vec<&Quad> = quads
        .iter()
        .filter(|q| q.subject == record && q.predicate.as_str() == vocab::LEXICON)
        .collect();
    let unique: HashSet<String> = markers.iter().map(|q| q.object.to_string()).collect();
    for quad in &markers {
        let ours = matches!(&quad.object, Term::Literal(l)
            if l.value() == collection && l.language().is_none()
                && l.datatype().as_str() == vocab::XSD_STRING);
        if !ours {
            return Err(BodyRefusal::ForeignMarker(quad.object.to_string()));
        }
    }
    if unique.is_empty() {
        quads.push(Quad::new(
            record,
            NamedNode::new_unchecked(vocab::LEXICON),
            Literal::new_simple_literal(collection),
            GraphName::DefaultGraph,
        ));
    }
    let value =
        faithful::decode_strict(&quads, resource, collection).map_err(BodyRefusal::Leftover)?;
    admitted(value, collection)
}

/// The data model's check, with a missing `$type` filled as the gate fills
/// it.
fn admitted(value: Value, collection: &str) -> Result<Value, BodyRefusal> {
    let Value::Object(mut fields) = value else {
        return Err(BodyRefusal::Malformed("a record is a JSON object".into()));
    };
    if !fields.contains_key("$type") {
        fields.insert("$type".into(), Value::String(collection.to_string()));
    }
    let value = Value::Object(fields);
    crate::data_model::record_from_json(&value)
        .map_err(|e| BodyRefusal::Malformed(e.to_string()))?;
    Ok(value)
}

/// JSON with every object's keys distinct: `serde_json` keeps the last of
/// two, which would drop the first silently.
fn parse_json(body: &[u8]) -> Result<Value, String> {
    let mut de = serde_json::Deserializer::from_slice(body);
    let value = Distinct.deserialize(&mut de).map_err(|e| e.to_string())?;
    de.end().map_err(|e| e.to_string())?;
    Ok(value)
}

struct Distinct;

impl<'de> DeserializeSeed<'de> for Distinct {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(DistinctVisitor)
    }
}

struct DistinctVisitor;

impl<'de> Visitor<'de> for DistinctVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }

    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number))
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_string()))
    }

    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(Distinct)? {
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if fields.contains_key(&key) {
                return Err(serde::de::Error::custom(format!(
                    "the key {key:?} is given twice"
                )));
            }
            let value = map.next_value_seed(Distinct)?;
            fields.insert(key, value);
        }
        Ok(Value::Object(fields))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RESOURCE: &str = "https://alice.brolly.test/~/at/com.example.thing/1";
    const COLLECTION: &str = "com.example.thing";

    #[test]
    fn json_is_the_record_with_its_type_filled() {
        let value =
            admit_bytes("application/json", br#"{"x": 1}"#, RESOURCE, COLLECTION).unwrap();
        assert_eq!(value, json!({"$type": COLLECTION, "x": 1}));
    }

    #[test]
    fn a_json_key_given_twice_is_refused() {
        let refused = admit_bytes(
            "application/json; charset=utf-8",
            br#"{"x": 1, "x": 2}"#,
            RESOURCE,
            COLLECTION,
        )
        .unwrap_err();
        assert!(matches!(refused, BodyRefusal::Malformed(ref m) if m.contains("twice")), "{refused:?}");
    }

    #[test]
    fn a_float_in_json_is_the_data_models_refusal() {
        let refused =
            admit_bytes("application/json", br#"{"x": 1.5}"#, RESOURCE, COLLECTION).unwrap_err();
        assert!(matches!(refused, BodyRefusal::Malformed(_)), "{refused:?}");
    }

    #[test]
    fn turtle_with_no_marker_is_filled_and_relative_to_the_record() {
        let body = br#"<> <at://com.example.thing#x> 1 ; <at://com.example.thing#s> "hi" ."#;
        let value = admit_bytes("text/turtle", body, RESOURCE, COLLECTION).unwrap();
        assert_eq!(value, json!({"$type": COLLECTION, "x": 1, "s": "hi"}));
    }

    #[test]
    fn a_foreign_marker_is_refused() {
        let body = br#"<> <https://brolly.id/ns#lexicon> "com.example.other" ; <at://com.example.thing#x> 1 ."#;
        let refused = admit_bytes("text/turtle", body, RESOURCE, COLLECTION).unwrap_err();
        assert!(matches!(refused, BodyRefusal::ForeignMarker(_)), "{refused:?}");
    }

    #[test]
    fn a_leftover_triple_is_named() {
        let body = br#"<> <at://com.example.thing#x> 1 ; <https://schema.org/name> "n" ."#;
        let refused = admit_bytes("text/turtle", body, RESOURCE, COLLECTION).unwrap_err();
        let BodyRefusal::Leftover(leftover) = refused else {
            panic!("{refused:?}")
        };
        assert!(leftover.triple.contains("schema.org/name"), "{leftover:?}");
    }

    #[test]
    fn a_quad_in_a_named_graph_is_refused() {
        let body = br#"<https://alice.brolly.test/g> { <> <at://com.example.thing#x> 1 . }"#;
        let refused = admit_bytes("application/trig", body, RESOURCE, COLLECTION).unwrap_err();
        assert!(matches!(refused, BodyRefusal::NamedGraph(_)), "{refused:?}");
    }

    #[test]
    fn json_ld_and_other_types_are_415s() {
        for (t, json_ld) in [
            ("application/ld+json", true),
            ("text/plain", false),
            ("application/rdf+xml", false),
        ] {
            let refused = admit_bytes(t, b"{}", RESOURCE, COLLECTION).unwrap_err();
            assert!(refused.is_unsupported_type(), "{t}: {refused:?}");
            assert_eq!(matches!(refused, BodyRefusal::JsonLd), json_ld, "{t}");
        }
    }
}
