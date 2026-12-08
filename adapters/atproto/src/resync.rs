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
//! Idempotent: a second run writes nothing.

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
use crate::ingest;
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
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub written: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: Vec<(String, String)>,
}

/// Why a member was not resynced: taken down, no repo, or a fault.
#[derive(Debug)]
pub enum ResyncError {
    Inactive(String),
    NoRepo(String),
    Db(DbError),
    Repo(RepoError),
    Store(StoreError),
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
/// be read is listed with its error rather than ending the walk.
pub async fn records(blocks: &mut PodBlocks, root: Cid) -> Result<Vec<RepoRecord>, RepoError> {
    let mut out = Vec::new();
    for (key, cid) in repo::entries(blocks, root).await? {
        let Some((collection, rkey)) = key.split_once('/') else {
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

/// Bring the pod under `root` into line with `records` (H7).
///
/// 1. Each record's resource is written through [`ingest::write_resource`] —
///    H1's put and H3's ACL rule, **not** the canonical layer — unless its
///    graph already decodes to the record.
/// 2. A resource is removed only when all hold: it is a direct, non-container
///    member of `{root}{nsid}/` for a valid NSID; its graph carries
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

    let read = pod.read_store();
    let containers = match read.members(root) {
        Ok(containers) => containers,
        Err(e) => {
            report.failed.push((root.to_string(), e.to_string()));
            return report;
        }
    };
    for container in containers {
        let Some(nsid) = container
            .strip_prefix(root)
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

/// Is `resource` an RDF document carrying the faithful marker for `nsid`?
fn is_record_resource(read: &impl PodRead, resource: &str, nsid: &str) -> Result<bool, StoreError> {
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

/// Resync one member: their repo's records into their pod. Refuses a member
/// who is not active, whose pod already answers 404 (`server/src/pod.rs`).
pub async fn resync(
    pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
) -> Result<Report, ResyncError> {
    if !user.is_active() {
        return Err(ResyncError::Inactive(user.username.clone()));
    }
    let head = state::load(pool, user.id)
        .await
        .map_err(ResyncError::Db)?
        .ok_or_else(|| ResyncError::NoRepo(user.username.clone()))?;
    let root: Cid = head
        .root_cid
        .parse()
        .map_err(|e| RepoError::Repo(format!("the stored repo root is not a CID: {e}")))?;
    let mut blocks = PodBlocks::new(stores.repo_blocks(user.id)?);
    let records = records(&mut blocks, root).await?;
    let pod = stores.pod(user.id)?;
    Ok(reconcile(
        &pod,
        &routing::storage_root(&user.username, base_domain),
        &webid::webid(&user.username, base_domain),
        &records,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ROOT: &str = "https://alice.brolly.test/~/";
    const WEBID: &str = "https://alice.brolly.test/profile#me";

    #[test]
    fn a_record_that_cannot_be_read_is_reported_kept_and_the_rest_resynced() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        let post = |text: &str| json!({"$type": "app.bsky.feed.post", "text": text});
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
        let report = reconcile(&pod, ROOT, WEBID, &records);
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
    }
}
