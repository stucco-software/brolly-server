//! Decoding a stored graph is bounded (stage 4c review, N2).
//!
//! `decode` reads graphs anyone with Write on a resource can author — a JSON
//! GET of a marker-carrying document decodes it — so a blank-node cycle, a
//! list whose `rdf:rest` loops, or nesting past any JSON parser's limit must
//! be an error, never a stack overflow (which aborts the process) or an
//! endless loop — and a long list must not cost time quadratic in its length.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_domain::faithful::{FaithfulError, decode, encode};
use brolly_domain::vocab;
use oxrdf::{BlankNode, GraphName, Literal, NamedNode, Quad, Term};
use serde_json::json;

const SUBJECT: &str = "https://alice.brolly.id/~/at/com.example.thing/1";
const LEXICON: &str = "com.example.thing";

fn node(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn field(key: &str) -> NamedNode {
    node(&format!("at://{LEXICON}#{key}"))
}

fn graph() -> GraphName {
    GraphName::NamedNode(node(SUBJECT))
}

fn quad(s: impl Into<oxrdf::NamedOrBlankNode>, p: NamedNode, o: impl Into<Term>) -> Quad {
    Quad::new(s, p, o, graph())
}

fn marker() -> Quad {
    quad(
        node(SUBJECT),
        node(vocab::LEXICON),
        Literal::new_simple_literal(LEXICON),
    )
}

fn malformed(quads: &[Quad]) {
    match decode(quads, &node(SUBJECT)) {
        Err(FaithfulError::Malformed(_)) => {}
        other => panic!("expected a malformed-graph error, got {other:?}"),
    }
}

#[test]
fn an_object_cycle_is_an_error_not_a_crash() {
    let a = BlankNode::new_unchecked("a");
    let b = BlankNode::new_unchecked("b");
    malformed(&[
        marker(),
        quad(node(SUBJECT), field("x"), a.clone()),
        quad(a.clone(), field("y"), b.clone()),
        quad(b, field("z"), a),
    ]);
}

#[test]
fn a_list_whose_rest_loops_is_an_error_not_a_hang() {
    let l = BlankNode::new_unchecked("l");
    malformed(&[
        marker(),
        quad(node(SUBJECT), field("xs"), l.clone()),
        quad(
            l.clone(),
            node(vocab::RDF_FIRST),
            Literal::new_simple_literal("a"),
        ),
        quad(l.clone(), node(vocab::RDF_REST), l),
    ]);
}

#[test]
fn a_blank_node_named_twice_is_an_error() {
    // The encoding never shares a node; two fields naming one would decode
    // to two copies of what is one thing in the graph.
    let shared = BlankNode::new_unchecked("s");
    malformed(&[
        marker(),
        quad(node(SUBJECT), field("x"), shared.clone()),
        quad(node(SUBJECT), field("y"), shared.clone()),
        quad(shared, field("v"), Literal::new_simple_literal("v")),
    ]);
}

#[test]
fn the_record_itself_named_as_a_value_is_a_string_not_a_loop() {
    // Not a blank node, so it decodes as an IRI string, as it always has —
    // but it must not be followed.
    let quads = [marker(), quad(node(SUBJECT), field("self"), node(SUBJECT))];
    let value = decode(&quads, &node(SUBJECT)).unwrap();
    assert_eq!(value["self"], SUBJECT);
}

fn nested(depth: usize) -> serde_json::Value {
    let mut value = json!("leaf");
    for _ in 0..depth {
        value = json!({ "n": value });
    }
    value
}

#[test]
fn nesting_is_bounded_where_json_parsers_bound_it() {
    // serde_json refuses past 128 levels, so no record that arrived as JSON
    // is deeper; a graph that is can only have been authored as RDF.
    let ok = nested(100);
    let mut record = ok.as_object().unwrap().clone();
    record.insert("$type".into(), json!(LEXICON));
    let quads = encode(&json!(record), &node(SUBJECT), &node(SUBJECT), LEXICON).unwrap();
    assert!(decode(&quads, &node(SUBJECT)).is_ok());

    // Built directly: 10,000 nested blank nodes.
    let mut quads = vec![marker()];
    let mut parent: oxrdf::NamedOrBlankNode = node(SUBJECT).into();
    for i in 0..10_000 {
        let child = BlankNode::new_unchecked(format!("n{i}"));
        quads.push(quad(parent, field("n"), child.clone()));
        parent = child.into();
    }
    malformed(&quads);
}

#[test]
fn a_long_list_encodes_and_decodes_in_linear_time() {
    // 50,000 items. Encoding used to recurse once per item, which overflowed
    // a 2 MiB stack near 1,500; decoding used to scan every quad per cell,
    // which made a long list quadratic.
    let items: Vec<_> = (0..50_000).map(|i| json!(i)).collect();
    let record = json!({"$type": LEXICON, "xs": items});
    let started = std::time::Instant::now();
    let quads = encode(&record, &node(SUBJECT), &node(SUBJECT), LEXICON).unwrap();
    let value = decode(&quads, &node(SUBJECT)).unwrap();
    assert_eq!(value["xs"].as_array().unwrap().len(), 50_000);
    // Both directions, generous for a debug build on a loaded machine:
    // quadratic would be minutes, and the recursion was a crash.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
}
