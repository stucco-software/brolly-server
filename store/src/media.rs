//! A protocol upload's mark and description (stage 4d, P3), and the public
//! grant a referenced upload gets (P7).
//!
//! The mark lives in the upload's `.meta`, beside its alt text: which
//! protocol uploaded it (`brolly:uploadedVia`) and when
//! (`brolly:uploadedAt`). Every description write goes through
//! [`description`], which keeps the mark, so a Mastodon alt-text edit can't
//! erase what the cleanup reads.

use brolly_domain::vocab;
use oxigraph::model::{GraphName, GraphNameRef, Literal, NamedNode, NamedOrBlankNode, Quad, Term};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::StoreError;
use crate::resources::PodRead;

/// Which protocol uploaded a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    ATProto,
    Mastodon,
}

impl Via {
    fn iri(self) -> &'static str {
        match self {
            Via::ATProto => vocab::BROLLY_VIA_ATPROTO,
            Via::Mastodon => vocab::BROLLY_VIA_MASTODON,
        }
    }
}

/// A protocol upload's mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mark {
    pub via: Via,
    /// `None` when the literal is there but doesn't parse: a doubt, which keeps.
    pub uploaded_at: Option<OffsetDateTime>,
}

impl Mark {
    pub fn now(via: Via) -> Self {
        Self {
            via,
            uploaded_at: Some(OffsetDateTime::now_utc()),
        }
    }
}

fn iri(s: &str) -> NamedNode {
    NamedNode::new_unchecked(s)
}

fn meta_graph(resource: &str) -> NamedNode {
    iri(&format!("{resource}.meta"))
}

/// Directly in `{root}media/`, and not an auxiliary.
pub fn in_media(root: &str, iri: &str) -> bool {
    iri.strip_prefix(&format!("{root}media/"))
        .is_some_and(|rest| {
            !rest.is_empty()
                && !rest.contains('/')
                && !rest.ends_with(".acl")
                && !rest.ends_with(".meta")
        })
}

/// The objects of `<resource> predicate ?o` in `resource`'s `.meta`.
fn objects(r: &impl PodRead, resource: &str, predicate: &str) -> Result<Vec<Term>, StoreError> {
    let graph = meta_graph(resource);
    let subject = NamedOrBlankNode::NamedNode(iri(resource));
    r.quads_for_pattern(
        Some((&subject).into()),
        Some(iri(predicate).as_ref()),
        None,
        Some(GraphNameRef::NamedNode(graph.as_ref())),
    )
    .map(|quad| quad.map(|q| q.object).map_err(StoreError::from))
    .collect()
}

/// The mark on `resource`, from its `.meta`. A missing or unknown
/// `uploadedVia` is no mark. An absent or unparseable `uploadedAt` is a mark
/// without a time.
pub fn mark(r: &impl PodRead, resource: &str) -> Result<Option<Mark>, StoreError> {
    let via = objects(r, resource, vocab::BROLLY_UPLOADED_VIA)?
        .into_iter()
        .find_map(|term| match term {
            Term::NamedNode(n) if n.as_str() == vocab::BROLLY_VIA_ATPROTO => Some(Via::ATProto),
            Term::NamedNode(n) if n.as_str() == vocab::BROLLY_VIA_MASTODON => Some(Via::Mastodon),
            _ => None,
        });
    let Some(via) = via else {
        return Ok(None);
    };
    let uploaded_at = objects(r, resource, vocab::BROLLY_UPLOADED_AT)?
        .into_iter()
        .find_map(|term| match term {
            Term::Literal(l) => OffsetDateTime::parse(l.value(), &Rfc3339).ok(),
            _ => None,
        });
    Ok(Some(Mark { via, uploaded_at }))
}

/// `resource`'s alt text, from its `.meta`.
pub fn alt(r: &impl PodRead, resource: &str) -> Option<String> {
    crate::collection::literal_in(
        r,
        resource,
        vocab::BROLLY_ALT_TEXT,
        &format!("{resource}.meta"),
    )
}

/// An `xsd:dateTime` in UTC with millisecond precision.
fn date_time(at: OffsetDateTime) -> Result<String, StoreError> {
    let at = at.to_offset(time::UtcOffset::UTC);
    let at = at
        .replace_nanosecond(at.millisecond() as u32 * 1_000_000)
        .map_err(|e| StoreError::Backend(e.to_string()))?;
    at.format(&Rfc3339)
        .map_err(|e| StoreError::Backend(e.to_string()))
}

/// The whole `.meta` graph for `resource`: `alt` replaces whatever alt text
/// was there; `mark: None` keeps whatever mark is there (P3: every
/// description write keeps the mark), its `uploadedAt` verbatim even when it
/// doesn't parse. Write it with `PodWrite::set_description`. Empty when
/// there is nothing to say.
pub fn description(
    r: &impl PodRead,
    resource: &str,
    alt: Option<&str>,
    mark: Option<&Mark>,
) -> Result<Vec<Quad>, StoreError> {
    let graph = GraphName::NamedNode(meta_graph(resource));
    let subject = NamedOrBlankNode::NamedNode(iri(resource));
    let quad = |predicate: &str, object: Term| {
        Quad::new(subject.clone(), iri(predicate), object, graph.clone())
    };
    let mut quads = Vec::new();
    if let Some(text) = alt {
        quads.push(quad(
            vocab::BROLLY_ALT_TEXT,
            Term::Literal(Literal::new_simple_literal(text)),
        ));
    }
    match mark {
        Some(mark) => {
            quads.push(quad(
                vocab::BROLLY_UPLOADED_VIA,
                Term::NamedNode(iri(mark.via.iri())),
            ));
            if let Some(at) = mark.uploaded_at {
                quads.push(quad(
                    vocab::BROLLY_UPLOADED_AT,
                    Term::Literal(Literal::new_typed_literal(
                        date_time(at)?,
                        iri(vocab::XSD_DATE_TIME),
                    )),
                ));
            }
        }
        None => {
            if let Some(kept) = self::mark(r, resource)? {
                quads.push(quad(
                    vocab::BROLLY_UPLOADED_VIA,
                    Term::NamedNode(iri(kept.via.iri())),
                ));
                // Raw, so a time that didn't parse survives as it was.
                for at in objects(r, resource, vocab::BROLLY_UPLOADED_AT)? {
                    quads.push(quad(vocab::BROLLY_UPLOADED_AT, at));
                }
            }
        }
    }
    Ok(quads)
}

/// `resource`'s `.meta` with its mark taken out, or `None` when it carries
/// none. A Solid overwrite of a marked file's bytes writes it, so the file
/// is the member's from then on and the cleanup never judges it (stage 4d,
/// P3). Everything else in the `.meta`, alt text included, is kept.
pub fn unmarked(r: &impl PodRead, resource: &str) -> Result<Option<Vec<Quad>>, StoreError> {
    let graph = meta_graph(resource);
    let subject = NamedOrBlankNode::NamedNode(iri(resource));
    let all: Vec<Quad> = r
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(graph.as_ref())),
        )
        .map(|quad| quad.map_err(StoreError::from))
        .collect::<Result<_, _>>()?;
    let is_mark = |q: &Quad| {
        q.subject == subject
            && (q.predicate.as_str() == vocab::BROLLY_UPLOADED_VIA
                || q.predicate.as_str() == vocab::BROLLY_UPLOADED_AT)
    };
    if !all.iter().any(is_mark) {
        return Ok(None);
    }
    Ok(Some(all.into_iter().filter(|q| !is_mark(q)).collect()))
}

/// The composer's public shape (outbox `write_acl`, `ReadGrant::Public`):
/// `#owner` Read/Write/Control for the owner, `#read-0` Read for
/// `foaf:Agent`, both `accessTo` the resource.
pub fn public_acl(resource: &str, owner: &str) -> Vec<Quad> {
    let acl = format!("{resource}.acl");
    let graph = GraphName::NamedNode(iri(&acl));
    let mode = |m: &str| format!("{}{m}", vocab::ACL);
    let triple = |s: &str, p: &str, o: &str| {
        Quad::new(
            NamedOrBlankNode::NamedNode(iri(s)),
            iri(p),
            Term::NamedNode(iri(o)),
            graph.clone(),
        )
    };
    let owner_auth = format!("{acl}#owner");
    let read_auth = format!("{acl}#read-0");
    vec![
        triple(&owner_auth, &mode("accessTo"), resource),
        triple(&owner_auth, &mode("mode"), &mode("Read")),
        triple(&owner_auth, &mode("mode"), &mode("Write")),
        triple(&owner_auth, &mode("mode"), &mode("Control")),
        triple(&owner_auth, &mode("agent"), owner),
        triple(&read_auth, &mode("accessTo"), resource),
        triple(&read_auth, &mode("mode"), &mode("Read")),
        triple(&read_auth, &mode("agentClass"), vocab::FOAF_AGENT),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::Content;

    const ROOT: &str = "https://alice.brolly.test/~/";
    const FILE: &str = "https://alice.brolly.test/~/media/x";

    fn pod() -> (tempfile::TempDir, std::sync::Arc<crate::resources::Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let stores = crate::StoreManager::open(dir.path(), 4, 60).unwrap();
        let user = uuid::Uuid::new_v4();
        let pod = stores.pod(user).unwrap();
        let digest = stores.blobs(user).unwrap().put(b"x").unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        pod.write(|w| {
            w.put(
                FILE,
                Content::Binary(crate::resources::BlobMeta {
                    digest,
                    media_type: "image/png".into(),
                    byte_size: 1,
                }),
            )
            .map(|_| ())
        })
        .unwrap();
        (dir, pod)
    }

    fn set(pod: &crate::resources::Pod, quads: &[Quad]) {
        pod.write(|w| w.set_description(FILE, quads).map(|_| ()))
            .unwrap();
    }

    #[test]
    fn in_media_is_direct_children_only() {
        assert!(in_media(ROOT, &format!("{ROOT}media/x")));
        assert!(!in_media(ROOT, &format!("{ROOT}media/a/b")));
        assert!(!in_media(ROOT, &format!("{ROOT}media/x.acl")));
        assert!(!in_media(ROOT, &format!("{ROOT}media/x.meta")));
        assert!(!in_media(ROOT, &format!("{ROOT}media/")));
        assert!(!in_media(ROOT, &format!("{ROOT}other/x")));
    }

    #[test]
    fn description_keeps_an_existing_mark_when_none_is_given() {
        let (_dir, pod) = pod();
        let marked = Mark::now(Via::ATProto);
        let quads = pod
            .read(|r| description(r, FILE, None, Some(&marked)))
            .unwrap();
        set(&pod, &quads);
        let rewritten = pod
            .read(|r| description(r, FILE, Some("a dog"), None))
            .unwrap();
        set(&pod, &rewritten);
        let read = pod.read(|r| mark(r, FILE)).unwrap().unwrap();
        assert_eq!(read.via, Via::ATProto);
        assert_eq!(
            read.uploaded_at.map(|t| t.unix_timestamp()),
            marked.uploaded_at.map(|t| t.unix_timestamp())
        );
        assert_eq!(
            pod.read(|r| Ok(alt(r, FILE))).unwrap().as_deref(),
            Some("a dog")
        );
    }

    #[test]
    fn description_replaces_alt_and_writes_a_given_mark() {
        let (_dir, pod) = pod();
        let first = pod
            .read(|r| description(r, FILE, Some("old"), None))
            .unwrap();
        set(&pod, &first);
        assert!(pod.read(|r| mark(r, FILE)).unwrap().is_none());
        let second = pod
            .read(|r| description(r, FILE, Some("new"), Some(&Mark::now(Via::Mastodon))))
            .unwrap();
        set(&pod, &second);
        assert_eq!(
            pod.read(|r| Ok(alt(r, FILE))).unwrap().as_deref(),
            Some("new")
        );
        let read = pod.read(|r| mark(r, FILE)).unwrap().unwrap();
        assert_eq!(read.via, Via::Mastodon);
        assert!(read.uploaded_at.is_some());
    }

    #[test]
    fn an_unparseable_uploaded_at_reads_as_a_mark_without_a_time() {
        let (_dir, pod) = pod();
        let graph = GraphName::NamedNode(meta_graph(FILE));
        let subject = NamedOrBlankNode::NamedNode(iri(FILE));
        set(
            &pod,
            &[
                Quad::new(
                    subject.clone(),
                    iri(vocab::BROLLY_UPLOADED_VIA),
                    Term::NamedNode(iri(vocab::BROLLY_VIA_ATPROTO)),
                    graph.clone(),
                ),
                Quad::new(
                    subject,
                    iri(vocab::BROLLY_UPLOADED_AT),
                    Term::Literal(Literal::new_simple_literal("last tuesday")),
                    graph,
                ),
            ],
        );
        let read = pod.read(|r| mark(r, FILE)).unwrap().unwrap();
        assert_eq!(read.via, Via::ATProto);
        assert_eq!(read.uploaded_at, None);
        // And a description write keeps the doubt verbatim.
        let kept = pod.read(|r| description(r, FILE, Some("x"), None)).unwrap();
        assert!(kept.iter().any(|q| matches!(
            &q.object,
            Term::Literal(l) if l.value() == "last tuesday"
        )));
    }

    #[test]
    fn public_acl_grants_the_owner_everything_and_agents_read() {
        let owner = "https://alice.brolly.test/profile#me";
        let quads = public_acl(FILE, owner);
        let acl = format!("{FILE}.acl");
        let has = |s: &str, p: &str, o: &str| {
            quads.iter().any(|q| {
                q.graph_name == GraphName::NamedNode(iri(&acl))
                    && q.subject == NamedOrBlankNode::NamedNode(iri(s))
                    && q.predicate.as_str() == p
                    && q.object == Term::NamedNode(iri(o))
            })
        };
        let a = |t: &str| format!("{}{t}", vocab::ACL);
        let owner_auth = format!("{acl}#owner");
        let read_auth = format!("{acl}#read-0");
        for m in ["Read", "Write", "Control"] {
            assert!(has(&owner_auth, &a("mode"), &a(m)), "{m}");
        }
        assert!(has(&owner_auth, &a("agent"), owner));
        assert!(has(&owner_auth, &a("accessTo"), FILE));
        assert!(has(&read_auth, &a("mode"), &a("Read")));
        assert!(has(&read_auth, &a("agentClass"), vocab::FOAF_AGENT));
        assert!(has(&read_auth, &a("accessTo"), FILE));
        assert_eq!(quads.len(), 8);
    }
}
