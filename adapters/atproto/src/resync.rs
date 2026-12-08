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
    /// `ingest_written` writes.
    pub value: Value,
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

/// Every record in the repo at `root` (the head commit), in key order.
pub async fn records(blocks: &mut PodBlocks, root: Cid) -> Result<Vec<RepoRecord>, RepoError> {
    let mut out = Vec::new();
    for collection in repo::collections(blocks, root).await? {
        let (listed, _) =
            repo::list_records(blocks, root, &collection, None, usize::MAX, false).await?;
        out.extend(listed.into_iter().map(|listed| RepoRecord {
            collection: collection.clone(),
            rkey: listed.rkey,
            value: listed.value,
        }));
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
pub fn reconcile(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
) -> Result<Report, StoreError> {
    let mut report = Report::default();
    let mut wanted = HashSet::with_capacity(records.len());
    for record in records {
        let resource = ingest::resource_iri(root, &record.collection, &record.rkey);
        wanted.insert(resource.clone());
        if ingest::read(&pod.read_store(), &resource).as_ref() == Some(&record.value) {
            report.unchanged += 1;
            continue;
        }
        // Commits only whole: the resource and, for a new collection, its ACL.
        match ingest::in_one_write(pod, |w| {
            ingest::write_resource(w, &record.value, &resource, webid)
        }) {
            Ok(_) => report.written += 1,
            Err(e) => report.failed.push((resource, e.to_string())),
        }
    }

    let read = pod.read_store();
    for container in read.members(root)? {
        let Some(nsid) = container
            .strip_prefix(root)
            .and_then(|rest| rest.strip_suffix('/'))
        else {
            continue;
        };
        if Nsid::new(nsid.to_string()).is_err() {
            continue;
        }
        for member in read.members(&container)? {
            if wanted.contains(&member) || !is_record_resource(&read, &member, nsid)? {
                continue;
            }
            match ingest::in_one_write(pod, |w| ingest::remove_resource(w, root, &member)) {
                Ok(true) => report.removed += 1,
                Ok(false) => {}
                Err(e) => report.failed.push((member, e.to_string())),
            }
        }
    }
    Ok(report)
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
    )?)
}
