//! The hold: where a moderator's removal puts a post (spec 2026-12-18, M3,
//! ADR 0028).
//!
//! A removed post is copied into `/~/moderation/held/` in its author's own
//! pod, then deleted from its public place. What the instance writes there
//! carries `brolly:heldFor` in its `.meta`; that mark, under that prefix, is
//! what makes a resource held (D12). A held resource is the owner's alone,
//! whatever its ACLs say (D3), and the rule is enforced by the server's
//! `AppState`-aware layers, never here: [`is_held`] is a pure store read
//! with no switch.

use brolly_domain::vocab;
use brolly_store::resources::PodRead;
use oxigraph::model::{GraphName, GraphNameRef, Literal, NamedNode, NamedOrBlankNode, Quad, Term};

/// The hold, relative to a storage root.
pub const HELD: &str = "moderation/held/";
/// The moderation folder the hold lives in, relative to a storage root.
pub const MODERATION: &str = "moderation/";

/// When the instance held it.
pub const HELD_AT: &str = "https://brolly.id/ns#heldAt";
/// The moderation action that held it.
pub const HELD_BY: &str = "https://brolly.id/ns#heldBy";
/// Where it was before.
pub const HELD_FROM: &str = "https://brolly.id/ns#heldFrom";
/// Why: `remove_post`, or `container` for a folder the instance made.
pub const HELD_FOR: &str = "https://brolly.id/ns#heldFor";
/// For a held carrier, its outbox entry's received time.
pub const HELD_RECEIVED: &str = "https://brolly.id/ns#heldReceived";
/// For held media, its upload mark under held predicates, so media cleanup
/// (ADR 0026) never sees it as a pending upload.
pub const HELD_UPLOADED_AT: &str = "https://brolly.id/ns#heldUploadedAt";
pub const HELD_UPLOADED_VIA: &str = "https://brolly.id/ns#heldUploadedVia";

/// `heldFor` on a folder the instance made.
pub const FOR_CONTAINER: &str = "container";
/// `heldFor` on a removed post and what it carried.
pub const FOR_REMOVE_POST: &str = "remove_post";

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

/// The resource an auxiliary governs, or the path itself.
fn governed(path: &str) -> &str {
    path.strip_suffix(".acl")
        .or_else(|| path.strip_suffix(".meta"))
        .unwrap_or(path)
}

/// Is `path` (`/~/…`, decoded) in `base`'s pod a held resource: under
/// `/~/moderation/held/` and carrying `brolly:heldFor` in its `.meta`? An
/// auxiliary of a held resource is held with it.
pub fn is_held(store: &impl PodRead, base: &str, path: &str) -> bool {
    let path = governed(path);
    if !path.starts_with(&format!("/~/{HELD}")) {
        return false;
    }
    marked(store, &format!("{base}{path}"))
}

/// [`is_held`] for a full IRI in the pod whose storage root is `root`.
pub fn is_held_iri(store: &impl PodRead, root: &str, resource: &str) -> bool {
    let resource = governed(resource);
    if !resource.starts_with(&format!("{root}{HELD}")) {
        return false;
    }
    marked(store, resource)
}

/// The `heldFor` value on `resource`, from its `.meta`, if any.
pub fn held_for(store: &impl PodRead, resource: &str) -> Option<String> {
    literal(store, resource, HELD_FOR)
}

/// One literal of `<resource> predicate ?o` in `resource`'s `.meta`.
pub fn literal(store: &impl PodRead, resource: &str, predicate: &str) -> Option<String> {
    let graph = iri(&format!("{resource}.meta"));
    let subject = NamedOrBlankNode::NamedNode(iri(resource));
    store
        .quads_for_pattern(
            Some((&subject).into()),
            Some(iri(predicate).as_ref()),
            None,
            Some(GraphNameRef::NamedNode(graph.as_ref())),
        )
        .filter_map(Result::ok)
        .find_map(|q| match q.object {
            Term::Literal(l) => Some(l.value().to_string()),
            Term::NamedNode(n) => Some(n.into_string()),
            _ => None,
        })
}

fn marked(store: &impl PodRead, resource: &str) -> bool {
    held_for(store, resource).is_some()
}

/// A held resource's `.meta`: `heldFor` and whatever `extra` literals the
/// caller adds (`heldAt`, `heldBy`, `heldFrom`, …), about `resource`, in the
/// graph `{resource}.meta`.
pub fn mark(resource: &str, held_for: &str, extra: &[(&str, &str)]) -> Vec<Quad> {
    let graph = GraphName::NamedNode(iri(&format!("{resource}.meta")));
    let subject = NamedOrBlankNode::NamedNode(iri(resource));
    std::iter::once((HELD_FOR, held_for))
        .chain(extra.iter().copied())
        .map(|(predicate, value)| {
            Quad::new(
                subject.clone(),
                iri(predicate),
                Term::Literal(Literal::new_simple_literal(value)),
                graph.clone(),
            )
        })
        .collect()
}

/// An owner-only ACL for a folder the instance makes: the owner may read,
/// write and control it and everything in it. Absolute IRIs, in the graph
/// `{container}.acl`.
pub fn owner_only_acl(container: &str, webid: &str) -> Vec<Quad> {
    let acl = format!("{container}.acl");
    let graph = GraphName::NamedNode(iri(&acl));
    let auth = NamedOrBlankNode::NamedNode(iri(&format!("{acl}#owner")));
    let term = |local: &str| iri(&format!("{}{local}", vocab::ACL));
    let mut quads = vec![
        Quad::new(
            auth.clone(),
            iri(vocab::RDF_TYPE),
            Term::NamedNode(term("Authorization")),
            graph.clone(),
        ),
        Quad::new(
            auth.clone(),
            term("agent"),
            Term::NamedNode(iri(webid)),
            graph.clone(),
        ),
        Quad::new(
            auth.clone(),
            term("accessTo"),
            Term::NamedNode(iri(container)),
            graph.clone(),
        ),
        Quad::new(
            auth.clone(),
            term("default"),
            Term::NamedNode(iri(container)),
            graph.clone(),
        ),
    ];
    for mode in ["Read", "Write", "Control"] {
        quads.push(Quad::new(
            auth.clone(),
            term("mode"),
            Term::NamedNode(term(mode)),
            graph.clone(),
        ));
    }
    quads
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use brolly_store::resources::Content;

    const BASE: &str = "https://alice.example";
    const ROOT: &str = "https://alice.example/~/";

    fn pod() -> (tempfile::TempDir, brolly_store::StoreManager) {
        let dir = tempfile::tempdir().unwrap();
        let stores = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
        (dir, stores)
    }

    fn put(w: &mut brolly_store::resources::PodWrite<'_>, resource: &str, held: bool) {
        let doc = iri(resource);
        let quad = Quad::new(
            doc.clone(),
            iri("http://schema.org/name"),
            Term::Literal(Literal::new_simple_literal("x")),
            GraphName::NamedNode(doc),
        );
        w.put(resource, Content::Rdf(&[quad])).unwrap();
        if held {
            w.put(
                &format!("{resource}.meta"),
                Content::Auxiliary(&mark(resource, FOR_REMOVE_POST, &[(HELD_BY, "a")])),
            )
            .unwrap();
        }
    }

    #[test]
    fn marked_under_the_prefix_is_held_and_nothing_else_is() {
        let (_dir, stores) = pod();
        let id = uuid::Uuid::new_v4();
        let pod = stores.pod(id).unwrap();
        pod.write(|w| {
            w.create_root(ROOT)?;
            put(w, &format!("{ROOT}moderation/held/notes/a"), true);
            put(w, &format!("{ROOT}moderation/held/notes/b"), false);
            put(w, &format!("{ROOT}notes/c"), true);
            Ok(())
        })
        .unwrap();
        let read = pod.read_store();
        assert!(is_held(&read, BASE, "/~/moderation/held/notes/a"));
        assert!(is_held(&read, BASE, "/~/moderation/held/notes/a.acl"));
        assert!(is_held(&read, BASE, "/~/moderation/held/notes/a.meta"));
        assert!(
            !is_held(&read, BASE, "/~/moderation/held/notes/b"),
            "unmarked"
        );
        assert!(!is_held(&read, BASE, "/~/notes/c"), "outside the prefix");
        assert!(is_held_iri(
            &read,
            ROOT,
            &format!("{ROOT}moderation/held/notes/a")
        ));
        assert!(!is_held_iri(&read, ROOT, &format!("{ROOT}notes/c")));
    }
}
