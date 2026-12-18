//! The strict decode (stage 4c, H5): a Solid body for a record is exactly a
//! faithful encoding's tree, or a 422 naming the first triple outside it.
//! Every refused case is tried on the record and as a list item.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_domain::faithful::{Leftover, decode_strict, encode};
use brolly_domain::vocab;
use oxrdf::{BlankNode, GraphName, Literal, NamedNode, NamedOrBlankNode, Quad, Term};
use serde_json::{Value, json};

const SUBJECT: &str = "https://alice.brolly.id/~/at/com.example.thing/1";
const LEXICON: &str = "com.example.thing";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

fn node(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn field(key: &str) -> NamedNode {
    node(&format!("at://{LEXICON}#{key}"))
}

fn quad(s: impl Into<NamedOrBlankNode>, p: NamedNode, o: impl Into<Term>) -> Quad {
    Quad::new(s, p, o, GraphName::DefaultGraph)
}

fn record() -> NamedNode {
    node(SUBJECT)
}

fn marker() -> Quad {
    quad(
        record(),
        node(vocab::LEXICON),
        Literal::new_simple_literal(LEXICON),
    )
}

fn typed(v: &str, datatype: &str) -> Term {
    Literal::new_typed_literal(v, node(&format!("{XSD}{datatype}"))).into()
}

fn strict(quads: &[Quad]) -> Result<Value, Leftover> {
    decode_strict(quads, SUBJECT, LEXICON)
}

/// Where a case's triples hang: the record itself, or an object node that
/// is the one item of a list in the field `xs`.
#[derive(Clone, Copy, Debug)]
enum At {
    Record,
    ListItem,
}

/// The base graph for `at`, and the node the case's triples are about.
fn base(at: At) -> (Vec<Quad>, NamedOrBlankNode) {
    match at {
        At::Record => (vec![marker()], record().into()),
        At::ListItem => {
            let cell = BlankNode::new_unchecked("cell");
            let item = BlankNode::new_unchecked("item");
            (
                vec![
                    marker(),
                    quad(record(), field("xs"), cell.clone()),
                    quad(cell.clone(), node(vocab::RDF_FIRST), item.clone()),
                    quad(cell, node(vocab::RDF_REST), node(vocab::RDF_NIL)),
                ],
                item.into(),
            )
        }
    }
}

/// A value given as a list item itself (`xs: [value]`) rather than a field.
fn value_case(at: At, value: Term) -> Vec<Quad> {
    match at {
        At::Record => vec![marker(), quad(record(), field("x"), value)],
        At::ListItem => {
            let cell = BlankNode::new_unchecked("cell");
            vec![
                marker(),
                quad(record(), field("xs"), cell.clone()),
                quad(cell.clone(), node(vocab::RDF_FIRST), value),
                quad(cell, node(vocab::RDF_REST), node(vocab::RDF_NIL)),
            ]
        }
    }
}

fn refused(quads: &[Quad], why_contains: &str, case: &str) {
    match strict(quads) {
        Err(leftover) => assert!(
            leftover.why.contains(why_contains),
            "{case}: expected {why_contains:?}, got {leftover:?}"
        ),
        Ok(value) => panic!("{case}: expected a leftover, decoded {value}"),
    }
}

#[test]
fn the_encodings_own_graph_decodes_strictly() {
    let value = json!({
        "$type": LEXICON,
        "text": "hello",
        "n": -42,
        "zero": 0,
        "yes": true,
        "no": false,
        "nothing": null,
        "empty": [],
        "list": [1, "two", {"three": 3}, [4]],
        "nested": {"deeper": {"deepest": "x"}},
        "odd key é": "escaped",
    });
    let quads = encode(&value, &record(), &record(), LEXICON).unwrap();
    // As a body would arrive: the default graph.
    let quads: Vec<Quad> = quads
        .into_iter()
        .map(|q| Quad::new(q.subject, q.predicate, q.object, GraphName::DefaultGraph))
        .collect();
    assert_eq!(strict(&quads).unwrap(), value);
}

#[test]
fn a_record_with_no_type_triple_and_simple_literals_decodes() {
    let quads = vec![
        marker(),
        quad(record(), field("text"), Literal::new_simple_literal("hi")),
        quad(record(), field("s"), typed("typed", "string")),
    ];
    assert_eq!(strict(&quads).unwrap(), json!({"text": "hi", "s": "typed"}));
}

#[test]
fn a_missing_marker_is_refused() {
    refused(
        &[quad(record(), field("x"), Literal::new_simple_literal("a"))],
        "no lexicon marker",
        "no marker",
    );
}

#[test]
fn each_extra_triple_is_refused_on_the_record_and_as_a_list_item() {
    for at in [At::Record, At::ListItem] {
        let (graph, subject) = base(at);
        let with = |extra: Vec<Quad>| {
            let mut quads = graph.clone();
            quads.extend(extra);
            quads
        };
        refused(
            &with(vec![quad(
                node("https://elsewhere.example/x"),
                field("x"),
                Literal::new_simple_literal("a"),
            )]),
            "never reaches",
            &format!("{at:?}: an extra subject"),
        );
        refused(
            &with(vec![quad(
                subject.clone(),
                node(vocab::RDF_TYPE),
                node("https://schema.org/Thing"),
            )]),
            "rdf:type",
            &format!("{at:?}: an extra rdf:type"),
        );
        let second_marker = quad(
            subject.clone(),
            node(vocab::LEXICON),
            Literal::new_simple_literal("com.example.other"),
        );
        refused(
            &with(vec![second_marker]),
            "marker",
            &format!("{at:?}: a second marker"),
        );
        refused(
            &with(vec![quad(
                subject.clone(),
                node("at://com.example.other#x"),
                Literal::new_simple_literal("a"),
            )]),
            "another lexicon",
            &format!("{at:?}: a foreign-lexicon field"),
        );
        refused(
            &with(vec![
                quad(subject.clone(), field("x"), Literal::new_simple_literal("a")),
                quad(subject.clone(), field("x"), Literal::new_simple_literal("b")),
            ]),
            "twice",
            &format!("{at:?}: a field given twice"),
        );
        refused(
            &with(vec![quad(
                subject.clone(),
                node(&format!("at://{LEXICON}#%61")),
                Literal::new_simple_literal("a"),
            )]),
            "",
            &format!("{at:?}: a non-canonical escape"),
        );
        refused(
            &with(vec![quad(
                subject.clone(),
                node("https://schema.org/name"),
                Literal::new_simple_literal("a"),
            )]),
            "no field",
            &format!("{at:?}: a foreign predicate"),
        );
    }
}

#[test]
fn each_bad_value_is_refused_as_a_field_and_as_a_list_item() {
    let cases: Vec<(Term, &str, &str)> = vec![
        (node("https://example.com/").into(), "IRI", "an IRI value"),
        (typed("5.0", "decimal"), "no floats", "xsd:decimal"),
        (typed("5.0E0", "double"), "no floats", "xsd:double"),
        (typed("1", "boolean"), "boolean", "\"1\"^^xsd:boolean"),
        (typed("+01", "integer"), "canonical", "\"+01\"^^xsd:integer"),
        (typed("01", "integer"), "canonical", "\"01\"^^xsd:integer"),
        (typed("-0", "integer"), "canonical", "\"-0\"^^xsd:integer"),
        (
            typed("9223372036854775808", "integer"),
            "out of range",
            "past i64",
        ),
        (
            Literal::new_language_tagged_literal_unchecked("hi", "en").into(),
            "language",
            "a language-tagged string",
        ),
        (typed("2026-01-01", "date"), "datatype", "another datatype"),
    ];
    for at in [At::Record, At::ListItem] {
        for (value, why, case) in &cases {
            refused(
                &value_case(at, value.clone()),
                why,
                &format!("{at:?}: {case}"),
            );
        }
    }
}

#[test]
fn the_canonical_literals_are_accepted() {
    for (value, expected) in [
        (typed("0", "integer"), json!(0)),
        (typed("-7", "integer"), json!(-7)),
        (typed("9223372036854775807", "integer"), json!(i64::MAX)),
        (typed("true", "boolean"), json!(true)),
        (typed("false", "boolean"), json!(false)),
        (node(vocab::JSON_NULL).into(), Value::Null),
        (node(vocab::RDF_NIL).into(), json!([])),
    ] {
        assert_eq!(
            strict(&value_case(At::Record, value.clone())).unwrap(),
            json!({"x": expected})
        );
        assert_eq!(
            strict(&value_case(At::ListItem, value)).unwrap(),
            json!({"xs": [expected]})
        );
    }
}

fn a_list(cell: &BlankNode, extra: Vec<Quad>) -> Vec<Quad> {
    let mut quads = vec![
        marker(),
        quad(record(), field("xs"), cell.clone()),
        quad(
            cell.clone(),
            node(vocab::RDF_FIRST),
            Literal::new_simple_literal("a"),
        ),
    ];
    quads.extend(extra);
    quads
}

#[test]
fn a_list_cell_is_exactly_one_first_and_one_rest() {
    let cell = BlankNode::new_unchecked("c");
    let nil = || quad(cell.clone(), node(vocab::RDF_REST), node(vocab::RDF_NIL));
    refused(
        &a_list(
            &cell,
            vec![
                nil(),
                quad(cell.clone(), field("x"), Literal::new_simple_literal("y")),
            ],
        ),
        "list cell",
        "a field on a list cell",
    );
    refused(
        &a_list(
            &cell,
            vec![
                nil(),
                quad(
                    cell.clone(),
                    node(vocab::RDF_FIRST),
                    Literal::new_simple_literal("b"),
                ),
            ],
        ),
        "second rdf:first",
        "a second rdf:first",
    );
    let other = BlankNode::new_unchecked("d");
    refused(
        &a_list(
            &cell,
            vec![
                nil(),
                quad(cell.clone(), node(vocab::RDF_REST), other.clone()),
                quad(
                    other.clone(),
                    node(vocab::RDF_FIRST),
                    Literal::new_simple_literal("b"),
                ),
                quad(other, node(vocab::RDF_REST), node(vocab::RDF_NIL)),
            ],
        ),
        "second rdf:rest",
        "a second rdf:rest",
    );
    refused(
        &a_list(
            &cell,
            vec![quad(
                cell.clone(),
                node(vocab::RDF_REST),
                node("https://example.com/"),
            )],
        ),
        "IRI or a literal",
        "an rdf:rest to an IRI",
    );
    refused(
        &a_list(
            &cell,
            vec![quad(
                cell.clone(),
                node(vocab::RDF_REST),
                Literal::new_simple_literal("x"),
            )],
        ),
        "IRI or a literal",
        "an rdf:rest to a literal",
    );
    refused(&a_list(&cell, vec![]), "both", "a cell with no rdf:rest");
}

#[test]
fn a_cycle_a_shared_node_and_deep_nesting_are_errors_not_crashes() {
    let a = BlankNode::new_unchecked("a");
    let b = BlankNode::new_unchecked("b");
    refused(
        &[
            marker(),
            quad(record(), field("x"), a.clone()),
            quad(a.clone(), field("y"), b.clone()),
            quad(b, field("z"), a.clone()),
        ],
        "second time",
        "a cycle",
    );
    refused(
        &[
            marker(),
            quad(record(), field("x"), a.clone()),
            quad(record(), field("y"), a),
        ],
        "second time",
        "a shared blank node",
    );
    let l = BlankNode::new_unchecked("l");
    refused(
        &[
            marker(),
            quad(record(), field("xs"), l.clone()),
            quad(
                l.clone(),
                node(vocab::RDF_FIRST),
                Literal::new_simple_literal("a"),
            ),
            quad(l.clone(), node(vocab::RDF_REST), l),
        ],
        "second time",
        "a looping rdf:rest",
    );
    let mut quads = vec![marker()];
    let mut parent: NamedOrBlankNode = record().into();
    for i in 0..10_000 {
        let child = BlankNode::new_unchecked(format!("n{i}"));
        quads.push(quad(parent, field("x"), child.clone()));
        parent = child.into();
    }
    refused(&quads, "128", "10,000 levels");
}
