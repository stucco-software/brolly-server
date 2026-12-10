//! Relocation (stage 4c, H10): bring a pod to the `/~/at/` layout, once.
//!
//! A resync plus a move, from the current head's MST:
//!
//! 1. **Write** every record to `/~/at/{c}/{r}`, ACLs first, in the same
//!    write as the first record they cover: `/~/at/.acl` if the namespace
//!    has none; for a new collection, 4b's `{root}{c}/.acl` carried over
//!    with every IRI under the old container rebased onto the new one, or
//!    [`layout::collection_acl`] when there was none
//!    ([`layout::ensure_collection`]); a record's own `.acl` and `.meta`,
//!    carried and rebased. An ACL that exists is never rewritten (H0), a
//!    collection container that exists keeps the ACL it has, or none (4b,
//!    Decision E), and a collection none of whose records has a place under
//!    `/~/at/` gets none. A record already there and decoding equal is left.
//! 2. **Remove** every record resource under `/~/at/` the MST lacks. A
//!    resource at a record's position that is not one (no lexicon marker:
//!    something the member put in a `/~/at/` that predates this part), and
//!    anything at a malformed one, is kept and logged.
//! 3. **Clear the old location:** in each root child named like an NSID,
//!    each resource carrying that NSID's lexicon marker that decodes equal
//!    to the MST's record at that key, or was last modified more than
//!    [`MARGIN_MS`] before the cutover. A marker-carrying resource modified
//!    since was written by a Solid app into what is by then ordinary
//!    storage: kept and logged. Other content stays. The container (and its
//!    `.acl`) goes once nothing is left in it, if it was ours.
//! 4. **Mark:** the pod head, at the head relocated from, and
//!    `brolly:layout "at"`.
//!
//! Steps 1–3 are planned from one snapshot of the pod and written in chunks
//! of at most [`CHUNK`] resources, one `Pod::write` each, never splitting
//! what must land together. Every step is idempotent, so a relocation that stops
//! (any failure stops it, before the mark) starts over on the next run and
//! skips what landed.
//!
//! The caller holds the member lock throughout (H10, *The lock*);
//! `brolly-admin` runs with the server stopped instead.

use std::collections::{BTreeMap, HashMap, HashSet};

use atrium_api::types::string::Nsid;
use atrium_repo::Cid;
use brolly_identity::db::{DbError, User};
use brolly_identity::{routing, webid};
use brolly_store::reserved::Class;
use brolly_store::resources::{Content, Pod, PodRead, PodWrite};
use brolly_store::{StoreError, StoreManager, modified_ms};
use oxigraph::model::{GraphNameRef, NamedNode, NamedNodeRef, NamedOrBlankNode, Quad, Term};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::blocks::PodBlocks;
use crate::head::{self, Current};
use crate::ingest;
use crate::layout;
use crate::repo::RepoError;
use crate::resync::{self, RepoRecord, Report};
use crate::state;

/// At most this many resources per `Pod::write` (H10).
pub const CHUNK: usize = 500;

/// The cutover's margin either way, keeping the resource when in doubt.
pub const MARGIN_MS: i64 = 60_000;

/// What a relocation did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Moved {
    /// Records written under `/~/at/`.
    pub written: usize,
    /// Records already there, decoding equal.
    pub unchanged: usize,
    /// Record resources under `/~/at/` the MST lacks, removed.
    pub removed: usize,
    /// Old-location record copies, and emptied old containers, removed.
    pub cleared: usize,
    /// ACLs and `.meta`s carried from the old location.
    pub carried: usize,
    /// Resources left where they were, and logged: not records, or written
    /// at the old location after the cutover.
    pub kept: Vec<String>,
    /// MST records with no position under `/~/at/` (a pre-4b rkey naming an
    /// auxiliary), left in the repo and logged.
    pub skipped: Vec<String>,
    /// `Pod::write`s steps 1–3 took.
    pub chunks: usize,
}

impl Moved {
    /// As a resync reports it, for `brolly-admin atproto resync`.
    pub fn report(&self) -> Report {
        Report {
            written: self.written,
            unchanged: self.unchanged,
            removed: self.removed + self.cleared,
            failed: Vec::new(),
        }
    }
}

/// How a relocation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relocated {
    Done(Moved),
    /// The pod already carried the mark: nothing was moved.
    AlreadyMarked,
}

/// Why a relocation stopped. Every one of these leaves no mark.
#[derive(Debug)]
pub enum RelocateError {
    /// An MST record block could not be read: repo corruption.
    Unreadable {
        resource: String,
        error: String,
    },
    /// A record could not be encoded.
    Encode {
        resource: String,
        error: String,
    },
    /// Chunk `chunk` (zero-based; the mark's write is the last index) failed.
    Write {
        chunk: usize,
        error: StoreError,
    },
    Store(StoreError),
    Repo(RepoError),
    Db(DbError),
    NoRepo(String),
    /// The blocking task didn't finish.
    Task(String),
}

impl std::fmt::Display for RelocateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelocateError::Unreadable { resource, error } => {
                write!(f, "the repo's record for {resource} can't be read: {error}")
            }
            RelocateError::Encode { resource, error } => write!(f, "{resource}: {error}"),
            RelocateError::Write { chunk, error } => write!(f, "write {chunk}: {error}"),
            RelocateError::Store(e) => write!(f, "store: {e}"),
            RelocateError::Repo(e) => write!(f, "repo: {e}"),
            RelocateError::Db(e) => write!(f, "db: {e}"),
            RelocateError::NoRepo(username) => write!(f, "{username} has no repo"),
            RelocateError::Task(e) => write!(f, "the relocation's pod work did not finish: {e}"),
        }
    }
}

impl std::error::Error for RelocateError {}

impl From<StoreError> for RelocateError {
    fn from(e: StoreError) -> Self {
        RelocateError::Store(e)
    }
}

impl From<RepoError> for RelocateError {
    fn from(e: RepoError) -> Self {
        RelocateError::Repo(e)
    }
}

impl From<DbError> for RelocateError {
    fn from(e: DbError) -> Self {
        RelocateError::Db(e)
    }
}

/// One write relocation makes.
#[derive(Debug)]
enum Step {
    /// `/~/at/` and its ACL, whichever is missing
    /// ([`layout::ensure_namespace`]): `missing` of the two.
    Namespace {
        missing: usize,
    },
    /// A new collection's default ACL ([`layout::ensure_collection`]), for a
    /// collection container 4b left without one.
    CollectionAcl(String),
    /// An ACL or a `.meta` carried from the old location, unless one is
    /// already there.
    Auxiliary {
        resource: String,
        quads: Vec<Quad>,
    },
    Record {
        resource: String,
        quads: Vec<Quad>,
    },
    /// A record under `/~/at/` the MST lacks.
    RemoveRecord(String),
    /// An old-location copy, or an emptied old container (an `Open` path,
    /// so plain `remove`).
    Clear(String),
}

impl Step {
    /// How many resources the step writes, for [`CHUNK`].
    fn size(&self) -> usize {
        match self {
            Step::Namespace { missing } => *missing,
            Step::CollectionAcl(_)
            | Step::Auxiliary { .. }
            | Step::Record { .. }
            | Step::RemoveRecord(_)
            | Step::Clear(_) => 1,
        }
    }
}

/// Relocate `pod` to the head `head`, whose MST holds `records` (H10).
/// Synchronous: callers on the runtime use [`run`], which runs it in
/// `spawn_blocking`.
pub fn relocate(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    head: &Current,
    cutover_ms: i64,
) -> Result<Relocated, RelocateError> {
    if pod.read(|r| head::relocated(r))? {
        return Ok(Relocated::AlreadyMarked);
    }
    let (units, mut moved) = pod.read(|read| Ok(plan(pod, read, root, records, cutover_ms)))??;
    let chunks = chunked(units);
    moved.chunks = chunks.len();
    for (index, chunk) in chunks.iter().enumerate() {
        pod.write(|w| {
            chunk
                .iter()
                .try_for_each(|step| apply(w, root, webid, step))
        })
        .map_err(|error| RelocateError::Write {
            chunk: index,
            error,
        })?;
    }
    pod.write(|w| {
        head::write(w, &head.root, &head.rev)?;
        head::mark_relocated(w)
    })
    .map_err(|error| RelocateError::Write {
        chunk: chunks.len(),
        error,
    })?;
    Ok(Relocated::Done(moved))
}

/// Steps 1–3, as units that must each land in one write, from one snapshot
/// `read` of `pod`. Classes come from the pod's own guard.
fn plan(
    pod: &Pod,
    read: &impl PodRead,
    root: &str,
    records: &[RepoRecord],
    cutover_ms: i64,
) -> Result<(Vec<Vec<Step>>, Moved), RelocateError> {
    let at = layout::at_container(root);
    let mut moved = Moved::default();
    let mut units: Vec<Vec<Step>> = Vec::new();

    // Every record must be readable before anything moves.
    let mut by_collection: BTreeMap<&str, Vec<(&str, &Value)>> = BTreeMap::new();
    for record in records {
        match &record.value {
            Ok(value) => by_collection
                .entry(record.collection.as_str())
                .or_default()
                .push((record.rkey.as_str(), value)),
            Err(error) => {
                return Err(RelocateError::Unreadable {
                    resource: format!(
                        "{}{}",
                        layout::collection_container(root, &record.collection),
                        record.rkey
                    ),
                    error: error.clone(),
                });
            }
        }
    }

    // Step 1: the namespace and its ACL…
    let missing = usize::from(read.meta(&at)?.is_none())
        + usize::from(read.meta(&format!("{at}.acl"))?.is_none());
    if missing > 0 {
        units.push(vec![Step::Namespace { missing }]);
    }

    // …then each collection, its ACL with its first record.
    let mut wanted = HashSet::new();
    let mut mst: HashMap<String, &Value> = HashMap::new();
    for (collection, members) in &by_collection {
        let old = format!("{root}{collection}/");
        let new = layout::collection_container(root, collection);
        let new_acl = format!("{new}.acl");
        // The collection's ACL rides with its first record's unit, and only
        // there: a collection none of whose records has a place under /~/at/
        // gets none, since an ACL beside no container governs nothing.
        let mut first = Vec::new();
        let mut first_carried = false;
        if read.meta(&new)?.is_none() && read.meta(&new_acl)?.is_none() {
            let old_acl = format!("{old}.acl");
            if read.meta(&old_acl)?.is_some() {
                first_carried = true;
                first.push(Step::Auxiliary {
                    quads: rebased(&content(read, &old_acl)?, &old, &new, &new_acl),
                    resource: new_acl,
                });
            } else {
                first.push(Step::CollectionAcl(new.clone()));
            }
        }
        for (rkey, value) in members {
            let resource = format!("{new}{rkey}");
            if pod.classify(&resource)? != Class::Reserved {
                tracing::warn!(%resource, "relocation skips a record with no place under /~/at/; it stays in the repo");
                moved.skipped.push(resource);
                continue;
            }
            mst.insert(format!("{collection}/{rkey}"), *value);
            wanted.insert(resource.clone());
            let mut unit = std::mem::take(&mut first);
            if std::mem::take(&mut first_carried) {
                moved.carried += 1;
            }
            for suffix in [".acl", ".meta"] {
                let theirs = format!("{old}{rkey}{suffix}");
                let ours = format!("{resource}{suffix}");
                if read.meta(&theirs)?.is_some() && read.meta(&ours)?.is_none() {
                    moved.carried += 1;
                    unit.push(Step::Auxiliary {
                        quads: rebased(&content(read, &theirs)?, &old, &new, &ours),
                        resource: ours,
                    });
                }
            }
            if ingest::read(read, &resource).as_ref() == Some(*value) {
                moved.unchanged += 1;
            } else {
                let quads =
                    ingest::record_quads(value, &resource).map_err(|e| RelocateError::Encode {
                        resource: resource.clone(),
                        error: e.to_string(),
                    })?;
                unit.push(Step::Record { resource, quads });
                moved.written += 1;
            }
            if !unit.is_empty() {
                units.push(unit);
            }
        }
    }

    // Step 2: what the MST lacks under /~/at/.
    for child in read.members(&at)? {
        if pod.classify(&child)? != Class::Collection {
            tracing::info!(resource = %child, "relocation keeps what the member put in /~/at/");
            moved.kept.push(child);
            continue;
        }
        let Some(nsid) = child
            .strip_prefix(at.as_str())
            .and_then(|rest| rest.strip_suffix('/'))
        else {
            continue;
        };
        for member in read.members(&child)? {
            if wanted.contains(&member) {
                continue;
            }
            if pod.classify(&member)? == Class::Reserved
                && resync::is_record_resource(read, &member, nsid)?
            {
                units.push(vec![Step::RemoveRecord(member)]);
                moved.removed += 1;
            } else {
                tracing::info!(resource = %member, "relocation keeps a resource under /~/at/ that is not this collection's record");
                moved.kept.push(member);
            }
        }
    }

    // Step 3: the old location.
    let floor = cutover_ms.saturating_sub(MARGIN_MS);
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
        let members = read.members(&container)?;
        let mut gone = 0;
        for member in &members {
            if !resync::is_record_resource(read, member, nsid)? {
                continue;
            }
            let rkey = member.strip_prefix(container.as_str()).unwrap_or(member);
            let equal = mst
                .get(&format!("{nsid}/{rkey}"))
                .is_some_and(|value| ingest::read(read, member).as_ref() == Some(*value));
            let stale = read
                .meta(member)?
                .and_then(|meta| modified_ms(&meta.modified))
                .is_some_and(|ms| ms < floor);
            if equal || stale {
                units.push(vec![Step::Clear(member.clone())]);
                moved.cleared += 1;
                gone += 1;
            } else {
                tracing::warn!(resource = %member, "relocation keeps a record copy written at the old location after the cutover");
                moved.kept.push(member.clone());
            }
        }
        let ours = gone > 0
            || by_collection.contains_key(nsid)
            || read
                .meta(&layout::collection_container(root, nsid))?
                .is_some();
        if ours && gone == members.len() {
            units.push(vec![Step::Clear(container.clone())]);
            moved.cleared += 1;
        }
    }
    Ok((units, moved))
}

/// Units packed into writes of at most [`CHUNK`] resources, in order; a
/// unit is never split (one larger than a chunk is a chunk of its own).
fn chunked(units: Vec<Vec<Step>>) -> Vec<Vec<Step>> {
    let mut chunks = Vec::new();
    let mut current: Vec<Step> = Vec::new();
    let mut size = 0;
    for unit in units {
        let unit_size: usize = unit.iter().map(Step::size).sum();
        if !current.is_empty() && size + unit_size > CHUNK {
            chunks.push(std::mem::take(&mut current));
            size = 0;
        }
        size += unit_size;
        current.extend(unit);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// One step, inside a chunk's write. Re-checks absence, so a rerun never
/// rewrites an ACL that landed.
fn apply(w: &mut PodWrite<'_>, root: &str, webid: &str, step: &Step) -> Result<(), StoreError> {
    match step {
        Step::Namespace { .. } => layout::ensure_namespace(w, root, webid)?,
        Step::CollectionAcl(container) => layout::ensure_collection(w, root, container, webid)?,
        Step::Auxiliary { resource, quads } => {
            if w.meta(resource)?.is_none() {
                w.put(resource, Content::Auxiliary(quads))?;
            }
        }
        Step::Record { resource, quads } => {
            w.put_record(resource, quads)?;
        }
        Step::RemoveRecord(resource) => {
            w.remove_record(resource)?;
        }
        Step::Clear(resource) => {
            w.remove(resource)?;
        }
    }
    Ok(())
}

/// One graph's quads.
fn content(read: &impl PodRead, resource: &str) -> Result<Vec<Quad>, StoreError> {
    read.quads_for_pattern(
        None,
        None,
        None,
        Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(
            resource,
        ))),
    )
    .map(|quad| quad.map_err(StoreError::from))
    .collect()
}

/// `quads` moved into `graph`, with every IRI that starts with `from`
/// rebased onto `to`, so a grant on the old container or a record in it
/// names the new one.
pub fn rebased(quads: &[Quad], from: &str, to: &str, graph: &str) -> Vec<Quad> {
    let moved = |node: &NamedNode| match node.as_str().strip_prefix(from) {
        Some(rest) => NamedNode::new_unchecked(format!("{to}{rest}")),
        None => node.clone(),
    };
    let graph = NamedNode::new_unchecked(graph);
    quads
        .iter()
        .map(|quad| {
            let subject = match &quad.subject {
                NamedOrBlankNode::NamedNode(node) => NamedOrBlankNode::NamedNode(moved(node)),
                other => other.clone(),
            };
            let object = match &quad.object {
                Term::NamedNode(node) => Term::NamedNode(moved(node)),
                other => other.clone(),
            };
            Quad::new(subject, quad.predicate.clone(), object, graph.clone())
        })
        .collect()
}

/// Relocate one member (H10): record the attempt, walk the current head's
/// MST, [`relocate`] on a blocking thread, then record `relocated_at`. A pod
/// already marked only records `relocated_at`, which finishes a crash
/// between the mark and Postgres. No activity check: every pod is
/// relocated. The caller holds the member lock.
pub async fn run(
    pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
    cutover_ms: i64,
) -> Result<Relocated, RelocateError> {
    record_attempt(pool, user.id).await?;
    let mirror = state::load(pool, user.id)
        .await?
        .ok_or_else(|| RelocateError::NoRepo(user.username.clone()))?;
    let pod = stores.pod(user.id)?;
    // One snapshot, so the root, the rev and the mark are one commit's (plan
    // note 9).
    let (pod_head, marked) = pod.read(|r| Ok((head::read(r)?, head::relocated(r)?)))?;
    if marked {
        record_relocated(pool, user.id).await?;
        return Ok(Relocated::AlreadyMarked);
    }
    let current = head::current(pod_head.as_ref(), &mirror);
    let root: Cid = current
        .root
        .parse()
        .map_err(|e| RepoError::Repo(format!("the head's root is not a CID: {e}")))?;
    let mut blocks = PodBlocks::new(stores.repo_blocks(user.id)?);
    let records = resync::records(&mut blocks, root).await?;
    let storage = routing::storage_root(&user.username, base_domain);
    let owner = webid::webid(&user.username, base_domain);
    let relocated = tokio::task::spawn_blocking(move || {
        relocate(&pod, &storage, &owner, &records, &current, cutover_ms)
    })
    .await
    .map_err(|e| RelocateError::Task(e.to_string()))??;
    record_relocated(pool, user.id).await?;
    Ok(relocated)
}

/// `relocation_attempted_at`, on every attempt, first (H10 step 4).
pub async fn record_attempt(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query("UPDATE atproto_repos SET relocation_attempted_at = now() WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// `relocated_at`, once the mark is in the pod. Kept if already set.
pub async fn record_relocated(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE atproto_repos SET relocated_at = now() WHERE user_id = $1 AND relocated_at IS NULL",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Up to `limit` members still to relocate, never attempted first, then the
/// longest since their last attempt, so pods that keep failing can't starve
/// the rest (H4's Cost).
pub async fn due(pool: &PgPool, limit: i64) -> Result<Vec<Uuid>, DbError> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT user_id FROM atproto_repos WHERE relocated_at IS NULL \
         ORDER BY relocation_attempted_at ASC NULLS FIRST, user_id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}
