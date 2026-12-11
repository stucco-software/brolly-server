//! Resync: the pod from the repo (stage 4b, H7).
//!
//! The pod copy of a record is written after its commit and, until part c,
//! a failure there is logged rather than fatal. This rebuilds a member's
//! record resources from their repo: what the repo holds is written where
//! the pod differs; a resource a record write made and the repo no longer
//! holds is removed. It runs from `brolly-admin atproto resync` against a
//! **stopped** server — the store refuses a second process — and never
//! touches anything a record write did not make (Decision I).
//!
//! It also moves the pod head (stage 4c, H10): to the head it rebuilt
//! from, and only when every record landed. It never writes the layout
//! mark, and never moves a pod head backwards.
//!
//! Idempotent: a second run writes nothing.
//!
//! From Rollout 3 (stage 4c, H0, H10) records live at
//! `{root}at/{collection}/{rkey}`, and this rebuilds them there. A pod not
//! yet relocated is relocated instead ([`crate::relocate`]); `rebuild`
//! refuses one.

use std::collections::HashSet;

use atrium_api::types::string::Nsid;
use atrium_repo::Cid;
use brolly_domain::vocab;
use brolly_identity::db::{DbError, User};
use brolly_identity::{routing, webid};
use brolly_store::resources::{Kind, Pod, PodRead};
use brolly_store::{StoreError, StoreManager};
use oxigraph::model::{GraphNameRef, Literal, NamedNodeRef, NamedOrBlankNodeRef, TermRef};
use serde_json::Value;
use sqlx::PgPool;

use crate::blocks::PodBlocks;
use crate::head::{self, Current};
use crate::ingest;
use crate::layout;
use crate::relocate::{self, RelocateError, Relocated};
use crate::repo::{self, RepoError};
use crate::state;

/// One record the repo holds, as the wire carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoRecord {
    pub collection: String,
    pub rkey: String,
    /// `data_model::to_json` of the committed block — the JSON
    /// `ingest_written` writes — or why the block could not be read. An
    /// unreadable record is reported, and its resource is left as it is.
    pub value: Result<Value, String>,
}

/// What a resync did: resources written (missing or different), left alone
/// (already decoding to the record), removed (no record any more), and
/// `(resource, error)` for each that could not be written or removed.
///
/// A relocation (stage 4c, H10) reports here too, and adds what it left
/// where it was and logged: `kept` resources, `skipped` records, and up to
/// `relocate::NAMED` of them by name. A resync leaves those empty.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub written: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: Vec<(String, String)>,
    pub kept: usize,
    pub skipped: usize,
    pub named: Vec<String>,
}

/// Why a member was not resynced: taken down, no repo, or a fault.
#[derive(Debug)]
pub enum ResyncError {
    Inactive(String),
    NoRepo(String),
    Db(DbError),
    Repo(RepoError),
    Store(StoreError),
    /// `rebuild` on a pod not yet relocated to `/~/at/` (stage 4c, H10):
    /// relocate it instead.
    NotRelocated(String),
    Relocate(RelocateError),
}

impl std::fmt::Display for ResyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResyncError::Inactive(u) => {
                write!(f, "{u} is not active; a taken-down member is not resynced")
            }
            ResyncError::NoRepo(u) => write!(f, "{u} has no repo"),
            ResyncError::Db(e) => write!(f, "database: {e}"),
            ResyncError::Repo(e) => write!(f, "{e}"),
            ResyncError::Store(e) => write!(f, "store: {e}"),
            ResyncError::NotRelocated(username) => {
                write!(f, "{username}'s pod has not been relocated to /~/at/ yet")
            }
            ResyncError::Relocate(e) => write!(f, "relocation: {e}"),
        }
    }
}

impl std::error::Error for ResyncError {}

impl From<RepoError> for ResyncError {
    fn from(e: RepoError) -> Self {
        ResyncError::Repo(e)
    }
}

impl From<StoreError> for ResyncError {
    fn from(e: StoreError) -> Self {
        ResyncError::Store(e)
    }
}

/// Every record in the repo at `root` (the head commit), in key order: one
/// read of the commit and one walk of the MST. A record whose block cannot
/// be read, or whose key is not `collection/rkey`, is listed with its error
/// rather than ending the walk or being skipped, so it reaches
/// [`Report::failed`] and a head is never written past it.
pub async fn records(blocks: &mut PodBlocks, root: Cid) -> Result<Vec<RepoRecord>, RepoError> {
    let mut out = Vec::new();
    for (key, cid) in repo::entries(blocks, root).await? {
        let Some((collection, rkey)) = key.split_once('/') else {
            out.push(not_a_record_key(&key));
            continue;
        };
        let value = repo::record_at(blocks, cid)
            .await
            .map_err(|e| e.to_string());
        out.push(RepoRecord {
            collection: collection.to_string(),
            rkey: rkey.to_string(),
            value,
        });
    }
    Ok(out)
}

/// An MST key that is not `collection/rkey`: listed as a record that can't
/// be read, so a resync reports it and writes no head.
fn not_a_record_key(key: &str) -> RepoRecord {
    RepoRecord {
        collection: key.to_string(),
        rkey: String::new(),
        value: Err(format!("the MST key {key:?} is not collection/rkey")),
    }
}

/// Bring the pod under `root` into line with `records` (H7).
///
/// 1. Each record's resource is written through [`ingest::write_resource`] —
///    H1's put and H3's ACL rule, **not** the canonical layer — unless its
///    graph already decodes to the record.
/// 2. A resource is removed only when all hold: it is a direct, non-container
///    member of `{root}at/{nsid}/` for a valid NSID; its graph carries
///    `<resource> brolly:lexicon "{nsid}"`, the marker only a record write
///    into that collection puts there; and no record is at it. Never descends
///    into a subcontainer.
///
/// A fault — an unreadable record, a listing or a resource that cannot be
/// read, a write that fails — goes into [`Report::failed`] and the rest goes
/// on; what was already done stays in the report.
pub fn reconcile(pod: &Pod, root: &str, webid: &str, records: &[RepoRecord]) -> Report {
    let mut report = Report::default();
    let mut wanted = HashSet::with_capacity(records.len());
    for record in records {
        let resource = ingest::resource_iri(root, &record.collection, &record.rkey);
        wanted.insert(resource.clone());
        let value = match &record.value {
            Ok(value) => value,
            Err(e) => {
                report.failed.push((resource, e.clone()));
                continue;
            }
        };
        if ingest::read(&pod.read_store(), &resource).as_ref() == Some(value) {
            report.unchanged += 1;
            continue;
        }
        // Commits only whole: the resource and, for a new collection, its ACL.
        match ingest::in_one_write(pod, |w| ingest::write_resource(w, value, &resource, webid)) {
            Ok(_) => report.written += 1,
            Err(e) => report.failed.push((resource, e.to_string())),
        }
    }

    // The collections under /~/at/ (stage 4c, H0). 4b's root children are
    // relocation's to clear, never resync's.
    let read = pod.read_store();
    let at = layout::at_container(root);
    let containers = match read.members(&at) {
        Ok(containers) => containers,
        Err(e) => {
            report.failed.push((at.clone(), e.to_string()));
            return report;
        }
    };
    for container in containers {
        let Some(nsid) = container
            .strip_prefix(at.as_str())
            .and_then(|rest| rest.strip_suffix('/'))
        else {
            continue;
        };
        if Nsid::new(nsid.to_string()).is_err() {
            continue;
        }
        let members = match read.members(&container) {
            Ok(members) => members,
            Err(e) => {
                report.failed.push((container.clone(), e.to_string()));
                continue;
            }
        };
        for member in members {
            if wanted.contains(&member) {
                continue;
            }
            match is_record_resource(&read, &member, nsid) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    report.failed.push((member, e.to_string()));
                    continue;
                }
            }
            match ingest::in_one_write(pod, |w| ingest::remove_resource(w, root, &member)) {
                Ok(true) => report.removed += 1,
                Ok(false) => {}
                Err(e) => report.failed.push((member, e.to_string())),
            }
        }
    }
    report
}

/// [`reconcile`], then move the pod head to `at`, but only when nothing
/// failed (stage 4c, H10). `reconcile` carries on past a failed write, so a
/// head written regardless could claim records that never landed.
///
/// Never the layout mark: [`head::write`] keeps one it finds and adds none.
/// Never backwards: a pod head already past `at` stays, and that is a
/// failure in the report, not a clean catch-up, because the records were
/// just reconciled to the older head. Callers pass the current head, read
/// under the member lock, so this is a guard, not a path. A head that can't
/// be written, or is past `at`, is one more entry in [`Report::failed`],
/// named by [`head::GRAPH`].
pub fn reconcile_at(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    at: &Current,
) -> Report {
    let mut report = reconcile(pod, root, webid, records);
    if !report.failed.is_empty() {
        return report;
    }
    let moved = pod.write(|w| {
        let ahead = head::read(&*w)?.filter(|pod_head| pod_head.rev.as_str() > at.rev.as_str());
        if ahead.is_none() {
            head::write(w, &at.root, &at.rev)?;
        }
        Ok(ahead)
    });
    match moved {
        Ok(None) => {}
        Ok(Some(ahead)) => report.failed.push((
            head::GRAPH.to_string(),
            format!(
                "the pod head {} is past the rebuild's {}; records were reconciled to an older head",
                ahead.rev.as_str(),
                at.rev.as_str()
            ),
        )),
        Err(e) => report.failed.push((head::GRAPH.to_string(), e.to_string())),
    }
    report
}

/// Is `resource` an RDF document carrying the faithful marker for `nsid`?
pub(crate) fn is_record_resource(
    read: &impl PodRead,
    resource: &str,
    nsid: &str,
) -> Result<bool, StoreError> {
    if read
        .meta(resource)?
        .is_none_or(|meta| meta.kind != Kind::RdfSource)
    {
        return Ok(false);
    }
    let node = NamedNodeRef::new_unchecked(resource);
    let marker = Literal::new_simple_literal(nsid);
    Ok(read
        .quads_for_pattern(
            Some(NamedOrBlankNodeRef::NamedNode(node)),
            Some(NamedNodeRef::new_unchecked(vocab::LEXICON)),
            Some(TermRef::Literal(marker.as_ref())),
            Some(GraphNameRef::NamedNode(node)),
        )
        .next()
        .transpose()?
        .is_some())
}

/// Rebuild one member's record resources from their repo at `head`, then
/// write the pod head ([`reconcile_at`]). No activity check: the recovery
/// pass, catch-up and relocation rebuild every pod, active or not (stage
/// 4c, H4, H10). The pod work runs on a blocking thread, so a large pod
/// doesn't hold a runtime worker.
///
/// Catch-up happens at `/~/at/` only: a pod without the layout mark is
/// refused ([`ResyncError::NotRelocated`]) and relocated instead, which
/// ends at the current head too.
///
/// The caller holds the member lock (or the server is stopped), and `head`
/// was read under it. Reconcile removes the record resources the given
/// records don't hold, so a rebuild at a head older than the pod's would
/// regress records a later commit wrote; the lock keeps the head from
/// moving between the read and the rebuild. [`reconcile_at`] still reports
/// a pod head past `head` as a failure rather than moving it back.
pub async fn rebuild(
    _pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
    head: &Current,
) -> Result<Report, ResyncError> {
    if !stores.pod(user.id)?.read(|r| head::relocated(r))? {
        return Err(ResyncError::NotRelocated(user.username.clone()));
    }
    let root: Cid = head
        .root
        .parse()
        .map_err(|e| RepoError::Repo(format!("the head's root is not a CID: {e}")))?;
    let mut blocks = PodBlocks::new(stores.repo_blocks(user.id)?);
    let records = records(&mut blocks, root).await?;
    let pod = stores.pod(user.id)?;
    let storage = routing::storage_root(&user.username, base_domain);
    let webid = webid::webid(&user.username, base_domain);
    let at = head.clone();
    tokio::task::spawn_blocking(move || reconcile_at(&pod, &storage, &webid, &records, &at))
        .await
        .map_err(|e| {
            ResyncError::Store(StoreError::Backend(format!(
                "the resync's pod work did not finish: {e}"
            )))
        })
}

/// Resync one member (`brolly-admin atproto resync`). An unrelocated pod is
/// relocated (stage 4c, H10: from Rollout 3, resync *is* a relocation),
/// recording the cutover first if no server start has. A relocated one is
/// rebuilt at `/~/at/` from the current head, never the mirror alone, so it
/// can't move a pod head backwards. Refuses a member who is not active,
/// whose pod already answers 404 (`server/src/pod.rs`); the pass relocates
/// those.
///
/// No member lock: `brolly-admin` runs with the server stopped, so nothing
/// else can write the pod (H10, *The lock*).
pub async fn resync(
    pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
) -> Result<Report, ResyncError> {
    if !user.is_active() {
        return Err(ResyncError::Inactive(user.username.clone()));
    }
    let mirror = state::load(pool, user.id)
        .await
        .map_err(ResyncError::Db)?
        .ok_or_else(|| ResyncError::NoRepo(user.username.clone()))?;
    // One snapshot, so the root, the rev and the mark are one commit's (plan
    // note 9).
    let (pod_head, relocated) = stores
        .pod(user.id)?
        .read(|r| Ok((head::read(r)?, head::relocated(r)?)))?;
    if !relocated {
        let cutover = layout::cutover(pool, layout::now_ms())
            .await
            .map_err(ResyncError::Db)?;
        match relocate::run(pool, stores, user, base_domain, cutover)
            .await
            .map_err(ResyncError::Relocate)?
        {
            Relocated::Done(moved) => return Ok(moved.report()),
            Relocated::AlreadyMarked => {}
        }
    }
    let current = head::current(pod_head.as_ref(), &mirror);
    rebuild(pool, stores, user, base_domain, &current).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use atrium_api::types::string::Tid;
    use serde_json::json;

    const ROOT: &str = "https://alice.brolly.test/~/";
    const WEBID: &str = "https://alice.brolly.test/profile#me";

    fn pod() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(std::sync::Arc::new(crate::layout::AtLayout));
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        (dir, pod)
    }

    fn post(text: &str) -> Value {
        json!({"$type": "app.bsky.feed.post", "text": text})
    }

    /// A head to resync to, at `rev`.
    fn at(rev: &str) -> Current {
        Current {
            root: format!("bafyroot{rev}"),
            rev: Tid::new(rev.to_string()).unwrap(),
            pod_behind: true,
        }
    }

    #[test]
    fn a_record_that_cannot_be_read_is_reported_kept_the_rest_resynced_and_no_head_written() {
        let (_dir, pod) = pod();
        let unreadable = ingest::resource_iri(ROOT, "app.bsky.feed.post", "3kaaa");
        ingest::in_one_write(&pod, |w| {
            ingest::write_resource(w, &post("there"), &unreadable, WEBID)
        })
        .unwrap();

        let records = [
            RepoRecord {
                collection: "app.bsky.feed.post".into(),
                rkey: "3kaaa".into(),
                value: Err("the block is missing".into()),
            },
            RepoRecord {
                collection: "app.bsky.feed.post".into(),
                rkey: "3kbbb".into(),
                value: Ok(post("written")),
            },
        ];
        let report = reconcile_at(&pod, ROOT, WEBID, &records, &at("3kbbbbbbbbbbb"));
        assert_eq!((report.written, report.removed), (1, 0), "{report:?}");
        assert_eq!(
            report.failed,
            vec![(unreadable.clone(), "the block is missing".to_string())]
        );
        assert_eq!(
            ingest::read(&pod.read_store(), &unreadable),
            Some(post("there")),
            "a record the repo holds but could not be read is never removed"
        );
        assert_eq!(
            head::read(&pod.read_store()).unwrap(),
            None,
            "a head written after a failure would claim a record that never landed (H10)"
        );
    }

    #[test]
    fn a_clean_resync_writes_the_head_keeps_a_mark_and_adds_none() {
        let (_dir, pod) = pod();
        let records = [RepoRecord {
            collection: "app.bsky.feed.post".into(),
            rkey: "3kbbb".into(),
            value: Ok(post("written")),
        }];
        let report = reconcile_at(&pod, ROOT, WEBID, &records, &at("3kbbbbbbbbbbb"));
        assert!(report.failed.is_empty(), "{report:?}");
        let written = head::read(&pod.read_store()).unwrap().unwrap();
        assert_eq!(
            (
                written.root.as_str(),
                written.rev.as_str(),
                written.relocated
            ),
            ("bafyroot3kbbbbbbbbbbb", "3kbbbbbbbbbbb", false),
            "the head, and never the layout mark (H10)"
        );

        // A mark already there is kept.
        pod.write(head::mark_relocated).unwrap();
        let report = reconcile_at(&pod, ROOT, WEBID, &records, &at("3kccccccccccc"));
        assert!(report.failed.is_empty(), "{report:?}");
        let marked = head::read(&pod.read_store()).unwrap().unwrap();
        assert_eq!(marked.rev.as_str(), "3kccccccccccc");
        assert!(marked.relocated);
    }

    #[test]
    fn a_rebuild_at_a_head_older_than_the_pod_head_leaves_it_and_is_not_clean() {
        let (_dir, pod) = pod();
        let records = [RepoRecord {
            collection: "app.bsky.feed.post".into(),
            rkey: "3kbbb".into(),
            value: Ok(post("written")),
        }];
        reconcile_at(&pod, ROOT, WEBID, &records, &at("3kbbbbbbbbbbb"));

        let report = reconcile_at(&pod, ROOT, WEBID, &records, &at("3kaaaaaaaaaaa"));
        assert_eq!(report.unchanged, 1, "{report:?}");
        assert_eq!(
            report.failed,
            vec![(
                head::GRAPH.to_string(),
                "the pod head 3kbbbbbbbbbbb is past the rebuild's 3kaaaaaaaaaaa; \
                 records were reconciled to an older head"
                    .to_string()
            )],
            "no caller may read this as a clean catch-up"
        );
        assert_eq!(
            head::read(&pod.read_store()).unwrap().unwrap().rev.as_str(),
            "3kbbbbbbbbbbb",
            "never backwards"
        );
    }

    #[test]
    fn a_key_that_is_not_collection_rkey_is_a_failure_and_writes_no_head() {
        let (_dir, pod) = pod();
        let records = [not_a_record_key("nonsense")];
        let report = reconcile_at(&pod, ROOT, WEBID, &records, &at("3kbbbbbbbbbbb"));
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert!(
            report.failed[0]
                .1
                .contains("\"nonsense\" is not collection/rkey"),
            "{report:?}"
        );
        assert_eq!(head::read(&pod.read_store()).unwrap(), None);
    }
}
