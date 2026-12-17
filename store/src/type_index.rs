//! Announcing a document in a member's private type index, the way a Solid
//! app announces a document it keeps.
//!
//! One shape for every document the server keeps on a member's behalf (the
//! Bluesky preferences, the Mastodon settings and moderation documents): a
//! `solid:TypeRegistration` naming the class and the document, written once.

use brolly_domain::vocab;
use oxigraph::model::{GraphName, GraphNameRef, NamedNode, NamedOrBlankNode, Quad, Term};

use crate::manager::StoreError;
use crate::resources::{PodRead, PodWrite};

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

/// Register `doc` under `class` in the private type index under `root`, at
/// `{index}#{fragment}`, unless something registers the class already.
///
/// An index the member has deleted is left deleted: recreating it here would
/// seat an index without its classes, which is worse than none. And an
/// existing registration for the class, whoever wrote it, is left alone.
pub fn register(
    w: &mut PodWrite<'_>,
    root: &str,
    class: &str,
    doc: &str,
    fragment: &str,
) -> Result<(), StoreError> {
    let (_, _, private) = crate::resources::resource_iris(root);
    if w.meta(&private)?.is_none() {
        return Ok(());
    }
    let index = iri(&private);
    let class = iri(class);
    let registered = w
        .quads_for_pattern(
            None,
            Some(iri(vocab::SOLID_FOR_CLASS).as_ref()),
            Some(Term::NamedNode(class.clone()).as_ref()),
            Some(GraphNameRef::NamedNode(index.as_ref())),
        )
        .next()
        .is_some();
    if registered {
        return Ok(());
    }
    let registration = NamedOrBlankNode::NamedNode(iri(&format!("{private}#{fragment}")));
    let graph = GraphName::NamedNode(index);
    let quad = |predicate: &str, object: Term| {
        Quad::new(registration.clone(), iri(predicate), object, graph.clone())
    };
    w.append(
        &private,
        &[
            quad(
                vocab::RDF_TYPE,
                Term::NamedNode(iri(vocab::SOLID_TYPE_REGISTRATION)),
            ),
            quad(vocab::SOLID_FOR_CLASS, Term::NamedNode(class)),
            quad(vocab::SOLID_INSTANCE, Term::NamedNode(iri(doc))),
        ],
    )?;
    Ok(())
}
