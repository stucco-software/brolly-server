//! Relocation (stage 4c, H10): bring a pod to the `/~/at/` layout, once.
//!
//! A resync plus a move, from the current head's MST:
//!
//! 1. **Write** every record to `/~/at/{c}/{r}`, in one write with
//!    everything that must move with it: for a new collection, its ACL (4b's
//!    `{root}{c}/.acl` carried over with every IRI under the old container
//!    rebased onto the new one, or [`layout::collection_acl`] when there is
//!    none); the record's own `.acl` and `.meta`, carried and rebased; and
//!    the clear of its old copy (step 3). `/~/at/` and its ACL come first,
//!    if missing. An ACL that exists is never rewritten (H0), a collection
//!    container that exists keeps the ACL it has, or none (4b, Decision E),
//!    and a collection none of whose records has a place under `/~/at/`
//!    gets none. A record already there and decoding equal is left. A
//!    record with no place (a pre-4b rkey naming an auxiliary), or whose
//!    place holds something that isn't a record, is skipped: it stays in
//!    the repo, and its old copy stays in the pod.
//! 2. **Remove** every record resource under `/~/at/` the MST lacks. A
//!    resource at a record's position that is not one (no lexicon marker:
//!    something the member put in a `/~/at/` that predates this part), and
//!    anything at a malformed one, is kept and logged.
//! 3. **Clear the old location:** in each root child named like an NSID,
//!    each resource carrying that NSID's lexicon marker that decodes equal
//!    to the MST's record at that key, or was last modified more than
//!    [`MARGIN_MS`] before the cutover. A copy of an MST record goes only
//!    in the same write that puts or confirms that record under `/~/at/`.
//!    A marker-carrying resource modified since the cutover was written by
//!    a Solid app into what is by then ordinary storage: kept and logged.
//!    Other content stays. The container (and its `.acl`) goes once nothing
//!    is left in it, if it was ours and its collection landed under
//!    `/~/at/`, and if it has no `.meta`.
//!
//!    Nothing is removed that would take an auxiliary with it which exists
//!    nowhere else: an old copy or container whose `.acl` or `.meta`
//!    differs from the one already at its new place (a run that stopped
//!    after carrying it, then an edit) is kept and logged, and the one at
//!    the new place is never rewritten.
//! 4. **Mark:** the pod head, at the head relocated from, and
//!    `brolly:layout "at"`.
//!
//! Steps 1–3 are planned from one snapshot of the pod and written in chunks
//! of at most [`CHUNK`] resources, one `Pod::write` each, never splitting
//! what must land together. Solid writes don't take the member lock, so
//! each write re-reads what it changes: an auxiliary is carried as it is
//! then, and an old copy (or container) is removed only if it is still as
//! planned (the same version; still empty, its ACL unchanged), else kept and
//! logged. Every step is idempotent, so a relocation that stops (any
//! failure stops it, before the mark) starts over on the next run and
//! skips what landed.
//!
//! The caller holds the member lock until the relocation has finished (H10,
//! *The lock*); `brolly-admin` runs with the server stopped instead.
//!
//! [`relocate_again`] (and [`run_again`], `brolly-admin atproto relocate
//! --force`) runs steps 1–3 on a pod that already carries the mark: the
//! repair for a pod marked wrongly, and the way a record skipped because
//! its place under `/~/at/` held something else is placed once that place
//! is cleared.

use std::collections::{BTreeMap, HashSet};

use atrium_api::types::string::Nsid;
use atrium_repo::Cid;
use brolly_identity::db::{DbError, User};
use brolly_identity::{routing, webid};
use brolly_store::reserved::Class;
use brolly_store::resources::{Content, Kind, Pod, PodRead, PodWrite};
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

/// How many kept and skipped resources [`Moved::report`] names.
pub const NAMED: usize = 10;

/// A record's position, relative to the storage root, that any guard
/// keeping the ATProto layout reserves: relocation asks the pod's guard
/// about it before anything else, and refuses a pod whose guard doesn't
/// answer `Reserved` (no guard at all reads every position `Open`, which
/// would skip every record and still clear and mark).
const PROBE: &str = "at/app.bsky.feed.post/3kaaaaaaaaaaa";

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
    /// Resources left where they were, and logged: not records, written at
    /// the old location after the cutover, changed since the plan, or the
    /// only copy of a skipped record.
    pub kept: Vec<String>,
    /// MST records with no place under `/~/at/` (a pre-4b rkey naming an
    /// auxiliary, or a place holding something else), left in the repo and
    /// logged.
    pub skipped: Vec<String>,
    /// `Pod::write`s steps 1–3 took.
    pub chunks: usize,
}

impl Moved {
    /// As a resync reports it, for `brolly-admin atproto resync`, with what
    /// was kept and skipped counted and up to [`NAMED`] of them named.
    pub fn report(&self) -> Report {
        Report {
            written: self.written,
            unchanged: self.unchanged,
            removed: self.removed + self.cleared,
            failed: Vec::new(),
            kept: self.kept.len(),
            skipped: self.skipped.len(),
            named: self
                .kept
                .iter()
                .chain(&self.skipped)
                .take(NAMED)
                .cloned()
                .collect(),
        }
    }

    /// Add what one chunk's write did.
    fn absorb(&mut self, done: Moved) {
        self.written += done.written;
        self.removed += done.removed;
        self.cleared += done.cleared;
        self.carried += done.carried;
        self.kept.extend(done.kept);
    }
}

/// Whether a relocation stops at a pod already marked (every caller but
/// one) or runs again on it (the operator's repair).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Once,
    Again,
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
    /// An MST record block could not be read, or an MST key is not
    /// `collection/rkey` (then `resource` is the raw key): repo corruption.
    Unreadable {
        resource: String,
        error: String,
    },
    /// Chunk `chunk` (zero-based; the mark's write is the last index) failed
    /// at `resource` (the pod head's graph for the mark; the chunk's commit
    /// when no step failed).
    Write {
        chunk: usize,
        resource: String,
        error: StoreError,
    },
    /// The pod head is past the head being relocated to: the records would
    /// be an older commit's. Nothing is marked (the rule
    /// [`resync::reconcile_at`] keeps).
    HeadAhead {
        pod: String,
        relocating: String,
    },
    /// The storage root given is not the pod's.
    NotThePodsRoot {
        pod: String,
        given: String,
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
            RelocateError::Write {
                chunk,
                resource,
                error,
            } => write!(f, "write {chunk}, at {resource}: {error}"),
            RelocateError::HeadAhead { pod, relocating } => write!(
                f,
                "the pod head {pod} is past the relocation's {relocating}; nothing was marked"
            ),
            RelocateError::NotThePodsRoot { pod, given } => {
                write!(f, "{given} is not the pod's storage root, {pod}")
            }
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
    Namespace { at: String, missing: usize },
    /// A new collection's ACL, `{container}.acl`, unless one is there: 4b's
    /// `{old}.acl` rebased if it is (still) an auxiliary, else
    /// [`layout::ensure_collection`]'s.
    CollectionAcl { container: String, old: String },
    /// A record's own `.acl` or `.meta`, `from` carried to `to` (rebased from
    /// `old` onto `new`) as it is at the write, unless `to` is there or
    /// `from` isn't an auxiliary.
    Carry {
        from: String,
        to: String,
        old: String,
        new: String,
    },
    /// `records[index]` at `resource`, encoded at the write.
    Record { resource: String, index: usize },
    /// A record under `/~/at/` the MST lacks.
    RemoveRecord(String),
    /// An old-location record copy in the old collection container `old`,
    /// removed only if still at `version` and no auxiliary it would take
    /// with it differs from the one already at its place under `new`.
    Clear {
        resource: String,
        version: String,
        old: String,
        new: String,
    },
    /// An emptied old container, removed only if still empty, its ACL still
    /// at `acl_version` and no different from `new`'s, and with no `.meta`.
    ClearContainer {
        container: String,
        new: String,
        acl_version: Option<String>,
    },
}

impl Step {
    /// How many resources the step writes, for [`CHUNK`].
    fn size(&self) -> usize {
        match self {
            Step::Namespace { missing, .. } => *missing,
            Step::CollectionAcl { .. }
            | Step::Carry { .. }
            | Step::Record { .. }
            | Step::RemoveRecord(_)
            | Step::Clear { .. }
            | Step::ClearContainer { .. } => 1,
        }
    }

    /// The resource the step writes, to name a failure.
    fn resource(&self) -> String {
        match self {
            Step::Namespace { at, .. } => at.clone(),
            Step::CollectionAcl { container, .. } => format!("{container}.acl"),
            Step::Carry { to, .. } => to.clone(),
            Step::Record { resource, .. }
            | Step::RemoveRecord(resource)
            | Step::Clear { resource, .. } => resource.clone(),
            Step::ClearContainer { container, .. } => container.clone(),
        }
    }
}

/// What every step's write needs besides the step.
struct Context<'a> {
    root: &'a str,
    webid: &'a str,
    records: &'a [RepoRecord],
}

/// How the mark's write ended.
enum Mark {
    Written,
    Already,
    Ahead(String),
}

/// Relocate `pod` to the head `head`, whose MST holds `records` (H10).
/// Synchronous: callers on the runtime use [`run`], which runs it in
/// `spawn_blocking`.
///
/// The caller holds the member lock until this returns, so no record write
/// moves the head while the records are moved. Refuses, before writing
/// anything, a `root` that isn't the pod's storage root (`StoreError::NoRoot`
/// or [`RelocateError::NotThePodsRoot`]), a pod with no ATProto guard
/// (`StoreError::NoGuard`) and a pod head past `head`
/// ([`RelocateError::HeadAhead`]); the mark's own write refuses the last
/// again.
pub fn relocate(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    head: &Current,
    cutover_ms: i64,
) -> Result<Relocated, RelocateError> {
    relocate_in(Mode::Once, pod, root, webid, records, head, cutover_ms)
}

/// [`relocate`] whether or not the pod carries the mark: steps 1–3 again,
/// then the pod head at `head` and the mark (kept if present). For an
/// operator repairing a pod marked wrongly, or placing a record whose place
/// was taken when the pod was relocated. Never [`Relocated::AlreadyMarked`].
pub fn relocate_again(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    head: &Current,
    cutover_ms: i64,
) -> Result<Moved, RelocateError> {
    match relocate_in(Mode::Again, pod, root, webid, records, head, cutover_ms)? {
        Relocated::Done(moved) => Ok(moved),
        Relocated::AlreadyMarked => Ok(Moved::default()),
    }
}

fn relocate_in(
    mode: Mode,
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    head: &Current,
    cutover_ms: i64,
) -> Result<Relocated, RelocateError> {
    match pod.read(|r| r.storage_root())? {
        None => return Err(RelocateError::Store(StoreError::NoRoot)),
        Some(theirs) if theirs != root => {
            return Err(RelocateError::NotThePodsRoot {
                pod: theirs,
                given: root.to_string(),
            });
        }
        Some(_) => {}
    }
    if pod.classify(&format!("{root}{PROBE}"))? != Class::Reserved {
        return Err(RelocateError::Store(StoreError::NoGuard));
    }
    let (marked, pod_head) = pod.read(|r| Ok((head::relocated(r)?, head::read(r)?)))?;
    if marked && mode == Mode::Once {
        return Ok(Relocated::AlreadyMarked);
    }
    if let Some(ahead) = pod_head.filter(|p| p.rev.as_str() > head.rev.as_str()) {
        return Err(RelocateError::HeadAhead {
            pod: ahead.rev.as_str().to_string(),
            relocating: head.rev.as_str().to_string(),
        });
    }
    let (units, mut moved) = pod.read(|read| Ok(plan(pod, read, root, records, cutover_ms)))??;
    let chunks = chunked(units);
    moved.chunks = chunks.len();
    let context = Context {
        root,
        webid,
        records,
    };
    for (index, chunk) in chunks.iter().enumerate() {
        let mut done = Moved::default();
        let mut failed = None;
        pod.write(|w| {
            for step in chunk {
                if let Err(error) = apply(w, &context, step, &mut done) {
                    failed = Some(step.resource());
                    return Err(error);
                }
            }
            Ok(())
        })
        .map_err(|error| RelocateError::Write {
            chunk: index,
            resource: failed
                .take()
                .unwrap_or_else(|| format!("chunk {index}'s commit")),
            error,
        })?;
        moved.absorb(done);
    }
    let mark = pod
        .write(|w| {
            if mode == Mode::Once && head::relocated(&*w)? {
                return Ok(Mark::Already);
            }
            if let Some(ahead) = head::read(&*w)?.filter(|p| p.rev.as_str() > head.rev.as_str()) {
                return Ok(Mark::Ahead(ahead.rev.as_str().to_string()));
            }
            head::write(w, &head.root, &head.rev)?;
            head::mark_relocated(w)?;
            Ok(Mark::Written)
        })
        .map_err(|error| RelocateError::Write {
            chunk: chunks.len(),
            resource: head::GRAPH.to_string(),
            error,
        })?;
    match mark {
        Mark::Written => Ok(Relocated::Done(moved)),
        Mark::Already => Ok(Relocated::AlreadyMarked),
        Mark::Ahead(pod) => Err(RelocateError::HeadAhead {
            pod,
            relocating: head.rev.as_str().to_string(),
        }),
    }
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
    let floor = cutover_ms.saturating_sub(MARGIN_MS);
    let mut moved = Moved::default();
    let mut units: Vec<Vec<Step>> = Vec::new();

    // Every record must be readable before anything moves.
    let mut by_collection: BTreeMap<&str, Vec<(usize, &str, &Value)>> = BTreeMap::new();
    for (index, record) in records.iter().enumerate() {
        match &record.value {
            Ok(value) => by_collection
                .entry(record.collection.as_str())
                .or_default()
                .push((index, record.rkey.as_str(), value)),
            Err(error) => {
                let resource = if record.rkey.is_empty() {
                    // Not collection/rkey: resync::records lists the raw key.
                    record.collection.clone()
                } else {
                    format!(
                        "{}{}",
                        layout::collection_container(root, &record.collection),
                        record.rkey
                    )
                };
                return Err(RelocateError::Unreadable {
                    resource,
                    error: error.clone(),
                });
            }
        }
    }
    // Every MST key, placed or skipped: step 3 never clears their old copies.
    let in_mst: HashSet<String> = records
        .iter()
        .map(|r| format!("{}/{}", r.collection, r.rkey))
        .collect();

    // Step 1: the namespace and its ACL…
    let missing = usize::from(read.meta(&at)?.is_none())
        + usize::from(read.meta(&format!("{at}.acl"))?.is_none());
    if missing > 0 {
        units.push(vec![Step::Namespace {
            at: at.clone(),
            missing,
        }]);
    }

    // …then each record, with its collection's ACL (the first one) and the
    // clear of its old copy.
    let mut wanted = HashSet::new();
    let mut placed = HashSet::new();
    let mut clearing = HashSet::new();
    for (collection, members) in &by_collection {
        let old = format!("{root}{collection}/");
        let new = layout::collection_container(root, collection);
        // The collection's ACL rides with its first placed record's unit,
        // and only there: a collection none of whose records has a place
        // under /~/at/ gets none, since an ACL beside no container governs
        // nothing.
        let mut first = Vec::new();
        if read.meta(&new)?.is_none() && read.meta(&format!("{new}.acl"))?.is_none() {
            first.push(Step::CollectionAcl {
                container: new.clone(),
                old: old.clone(),
            });
        }
        for &(index, rkey, value) in members {
            let resource = format!("{new}{rkey}");
            let old_copy = format!("{old}{rkey}");
            let has_old_copy = resync::is_record_resource(read, &old_copy, collection)?;
            let no_place = pod.classify(&resource)? != Class::Reserved;
            let taken = !no_place
                && read.meta(&resource)?.is_some()
                && !resync::is_record_resource(read, &resource, collection)?;
            if no_place || taken {
                if taken {
                    tracing::warn!(%resource, "relocation keeps what holds a record's place under /~/at/, and skips the record");
                    wanted.insert(resource.clone());
                    moved.kept.push(resource.clone());
                } else {
                    tracing::warn!(%resource, "relocation skips a record with no place under /~/at/; it stays in the repo");
                }
                if has_old_copy {
                    tracing::warn!(resource = %old_copy, "relocation keeps the old copy of a record it skipped");
                    moved.kept.push(old_copy);
                }
                moved.skipped.push(resource);
                continue;
            }
            placed.insert(*collection);
            wanted.insert(resource.clone());
            let mut unit = std::mem::take(&mut first);

            let clear = if has_old_copy {
                let version = read.meta(&old_copy)?.map(|m| m.version);
                let equal = ingest::read(read, &old_copy).as_ref() == Some(value);
                match version {
                    Some(version) if equal || stale(read, &old_copy, floor)? => Some(Step::Clear {
                        resource: old_copy.clone(),
                        version,
                        old: old.clone(),
                        new: new.clone(),
                    }),
                    _ => {
                        tracing::warn!(resource = %old_copy, "relocation keeps a record copy written at the old location after the cutover");
                        moved.kept.push(old_copy.clone());
                        None
                    }
                }
            } else {
                None
            };
            for suffix in [".acl", ".meta"] {
                let from = format!("{old_copy}{suffix}");
                let to = format!("{resource}{suffix}");
                // Carried as it is at the write; planned whenever the old
                // copy goes (which takes its auxiliaries with it) or one is
                // there now.
                if read.meta(&to)?.is_none() && (clear.is_some() || read.meta(&from)?.is_some()) {
                    unit.push(Step::Carry {
                        from,
                        to,
                        old: old.clone(),
                        new: new.clone(),
                    });
                }
            }
            if ingest::read(read, &resource).as_ref() == Some(value) {
                moved.unchanged += 1;
            } else {
                unit.push(Step::Record { resource, index });
            }
            if let Some(clear) = clear {
                clearing.insert(old_copy);
                unit.push(clear);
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
            } else {
                tracing::info!(resource = %member, "relocation keeps a resource under /~/at/ that is not this collection's record");
                moved.kept.push(member);
            }
        }
    }

    // Step 3: the old location, past the MST's own records' copies (step 1).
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
        for member in &members {
            let rkey = member.strip_prefix(container.as_str()).unwrap_or(member);
            if clearing.contains(member)
                || in_mst.contains(&format!("{nsid}/{rkey}"))
                || !resync::is_record_resource(read, member, nsid)?
            {
                continue;
            }
            match read.meta(member)? {
                Some(meta) if stale(read, member, floor)? => {
                    units.push(vec![Step::Clear {
                        resource: member.clone(),
                        version: meta.version,
                        old: container.clone(),
                        new: layout::collection_container(root, nsid),
                    }]);
                    clearing.insert(member.clone());
                }
                _ => {
                    tracing::warn!(resource = %member, "relocation keeps a record copy written at the old location after the cutover");
                    moved.kept.push(member.clone());
                }
            }
        }
        let gone = members.iter().filter(|m| clearing.contains(*m)).count();
        let ours = if by_collection.contains_key(nsid) {
            // Its ACL went with a record that landed, or nowhere.
            placed.contains(nsid)
        } else {
            gone > 0
                || read
                    .meta(&layout::collection_container(root, nsid))?
                    .is_some()
        };
        if ours && gone == members.len() {
            units.push(vec![Step::ClearContainer {
                acl_version: read.meta(&format!("{container}.acl"))?.map(|m| m.version),
                new: layout::collection_container(root, nsid),
                container,
            }]);
        }
    }
    Ok((units, moved))
}

/// Whether `resource` was last modified more than [`MARGIN_MS`] before the
/// cutover (`floor` is the cutover less the margin).
fn stale(read: &impl PodRead, resource: &str, floor: i64) -> Result<bool, StoreError> {
    Ok(read
        .meta(resource)?
        .and_then(|meta| modified_ms(&meta.modified))
        .is_some_and(|ms| ms < floor))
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

/// One step, inside a chunk's write, counted into `done`. Re-reads what it
/// changes, so a rerun never rewrites an ACL that landed and a Solid write
/// since the plan is kept rather than removed.
fn apply(
    w: &mut PodWrite<'_>,
    context: &Context<'_>,
    step: &Step,
    done: &mut Moved,
) -> Result<(), StoreError> {
    match step {
        Step::Namespace { .. } => layout::ensure_namespace(w, context.root, context.webid)?,
        Step::CollectionAcl { container, old } => {
            let acl = format!("{container}.acl");
            let old_acl = format!("{old}.acl");
            if w.meta(&acl)?.is_none() {
                if is_auxiliary(&*w, &old_acl)? {
                    let quads = rebased(&content(&*w, &old_acl)?, old, container, &acl);
                    w.put(&acl, Content::Auxiliary(&quads))?;
                    done.carried += 1;
                } else {
                    layout::ensure_collection(w, context.root, container, context.webid)?;
                }
            }
        }
        Step::Carry { from, to, old, new } => {
            if w.meta(to)?.is_none() && is_auxiliary(&*w, from)? {
                let quads = rebased(&content(&*w, from)?, old, new, to);
                w.put(to, Content::Auxiliary(&quads))?;
                done.carried += 1;
            }
        }
        Step::Record { resource, index } => {
            let value = context
                .records
                .get(*index)
                .and_then(|record| record.value.as_ref().ok())
                .ok_or_else(|| StoreError::Invalid(format!("no record for {resource}")))?;
            let quads = ingest::record_quads(value, resource)
                .map_err(|e| StoreError::Invalid(format!("{resource}: {e}")))?;
            w.put_record(resource, &quads)?;
            done.written += 1;
        }
        Step::RemoveRecord(resource) => {
            if w.remove_record(resource)? {
                done.removed += 1;
            }
        }
        Step::Clear {
            resource,
            version,
            old,
            new,
        } => match w.meta(resource)? {
            None => {}
            Some(meta) if &meta.version != version => {
                tracing::warn!(%resource, "relocation keeps an old record copy changed since it planned");
                done.kept.push(resource.clone());
            }
            Some(_) => {
                let place = format!(
                    "{new}{}",
                    resource.strip_prefix(old.as_str()).unwrap_or(resource)
                );
                if auxiliary_differs(w, resource, &place, old, new)? {
                    tracing::warn!(%resource, "relocation keeps an old record copy whose .acl or .meta differs from the one at its new place");
                    done.kept.push(resource.clone());
                } else {
                    w.remove(resource)?;
                    done.cleared += 1;
                }
            }
        },
        Step::ClearContainer {
            container,
            new,
            acl_version,
        } => {
            if w.meta(container)?.is_none() {
                return Ok(());
            }
            let acl = format!("{container}.acl");
            if !w.members(container)?.is_empty()
                || w.meta(&acl)?.map(|meta| meta.version) != *acl_version
            {
                tracing::warn!(resource = %container, "relocation keeps an old container changed since it planned");
                done.kept.push(container.clone());
            } else if w.meta(&format!("{container}.meta"))?.is_some() {
                // Removing the container would take its description, which
                // nothing carries.
                tracing::warn!(resource = %container, "relocation keeps an old container with a .meta of its own");
                done.kept.push(container.clone());
            } else if differs(w, &acl, &format!("{new}.acl"), container, new)? {
                tracing::warn!(resource = %container, "relocation keeps an old container whose .acl differs from the new collection's");
                done.kept.push(container.clone());
            } else {
                w.remove(container)?;
                done.cleared += 1;
            }
        }
    }
    Ok(())
}

/// Whether removing `resource` would lose an auxiliary of its: an `.acl` or
/// `.meta` beside it that differs, rebased from `old` onto `new`, from the
/// one already beside `place`, which is never rewritten. (One carried in
/// this same write is equal.)
fn auxiliary_differs(
    w: &PodWrite<'_>,
    resource: &str,
    place: &str,
    old: &str,
    new: &str,
) -> Result<bool, StoreError> {
    for suffix in [".acl", ".meta"] {
        let from = format!("{resource}{suffix}");
        let to = format!("{place}{suffix}");
        if differs(w, &from, &to, old, new)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the auxiliaries `from` and `to` both exist and `from`, rebased
/// from `old` onto `new`, holds other statements than `to`.
fn differs(
    read: &impl PodRead,
    from: &str,
    to: &str,
    old: &str,
    new: &str,
) -> Result<bool, StoreError> {
    if !is_auxiliary(read, from)? || read.meta(to)?.is_none() {
        return Ok(false);
    }
    let carried: HashSet<Quad> = rebased(&content(read, from)?, old, new, to)
        .into_iter()
        .collect();
    let there: HashSet<Quad> = content(read, to)?.into_iter().collect();
    Ok(carried != there)
}

/// Whether `resource` exists and is an auxiliary (an ACL or a `.meta`).
fn is_auxiliary(read: &impl PodRead, resource: &str) -> Result<bool, StoreError> {
    Ok(read
        .meta(resource)?
        .is_some_and(|meta| meta.kind == Kind::Auxiliary))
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
pub(crate) fn rebased(quads: &[Quad], from: &str, to: &str, graph: &str) -> Vec<Quad> {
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
/// relocated. The outcome is logged, naming the member: what moved at
/// info, a failure at error.
///
/// The caller holds the member lock until this future **completes**, not
/// merely while it is awaited: the pod work runs on in `spawn_blocking` if
/// the future is dropped, so a caller that can drop it (a timeout, a
/// cancelled pass) must hand the lock to the work itself, as the recovery
/// pass does with `finish_holding`.
pub async fn run(
    pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
    cutover_ms: i64,
) -> Result<Relocated, RelocateError> {
    let outcome = run_in(Mode::Once, pool, stores, user, base_domain, cutover_ms).await;
    log(user, &outcome);
    outcome
}

/// [`run`] with [`relocate_again`]: steps 1–3 whether or not the pod is
/// marked, for `brolly-admin atproto relocate --force`. The same lock rule.
pub async fn run_again(
    pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
    cutover_ms: i64,
) -> Result<Moved, RelocateError> {
    let outcome = run_in(Mode::Again, pool, stores, user, base_domain, cutover_ms).await;
    log(user, &outcome);
    match outcome? {
        Relocated::Done(moved) => Ok(moved),
        Relocated::AlreadyMarked => Ok(Moved::default()),
    }
}

async fn run_in(
    mode: Mode,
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
    if marked && mode == Mode::Once {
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
        relocate_in(mode, &pod, &storage, &owner, &records, &current, cutover_ms)
    })
    .await
    .map_err(|e| RelocateError::Task(e.to_string()))??;
    record_relocated(pool, user.id).await?;
    Ok(relocated)
}

/// A relocation's outcome in the log, naming the member: what moved (and
/// what was kept or skipped, with up to [`NAMED`] of them) at info, a pod
/// already marked at debug, a failure at error.
fn log(user: &User, outcome: &Result<Relocated, RelocateError>) {
    match outcome {
        Ok(Relocated::Done(moved)) => tracing::info!(
            user = %user.id,
            username = %user.username,
            written = moved.written,
            unchanged = moved.unchanged,
            removed = moved.removed,
            cleared = moved.cleared,
            carried = moved.carried,
            kept = moved.kept.len(),
            skipped = moved.skipped.len(),
            chunks = moved.chunks,
            named = ?moved.report().named,
            "a pod was relocated to /~/at/"
        ),
        Ok(Relocated::AlreadyMarked) => tracing::debug!(
            user = %user.id,
            username = %user.username,
            "the pod was already relocated; relocated_at recorded"
        ),
        Err(e) => tracing::error!(
            user = %user.id,
            username = %user.username,
            error = %e,
            "a relocation to /~/at/ stopped before its mark; a later run starts over"
        ),
    }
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
