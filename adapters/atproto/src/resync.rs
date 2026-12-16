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
use brolly_store::reserved::Class;
use brolly_store::resources::{Kind, Pod, PodRead};
use brolly_store::{StoreError, StoreManager};
use oxigraph::model::{GraphNameRef, Literal, NamedNodeRef, NamedOrBlankNodeRef, TermRef};
use serde_json::Value;
use sqlx::PgPool;

use crate::blocks::PodBlocks;
use crate::books;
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
/// `relocate::NAMED` of them by name. A resync reports the same for a
/// record it leaves in place ([`reconcile`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub written: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub failed: Vec<(String, String)>,
    pub kept: usize,
    pub skipped: usize,
    pub named: Vec<String>,
    /// A partly failed rebuild left the pod headless (stage 4c, H10): its
    /// head was older than the head rebuilt to (or already gone), so the
    /// recovery pass's next catch-up is the whole rebuild and prune. False
    /// when the head was kept (at or past the target, or an unrelocated
    /// pod's), and after a clean rebuild.
    pub headless: bool,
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
    /// The dirty mark a rebuild takes first could not be written, so the
    /// pod was not touched (stage 4c, H4's order).
    Unmarked(DbError),
    /// [`resync`]'s rebuild failed after its dirty mark: the member is left
    /// dirty, and the recovery pass finishes it.
    Rebuild(Box<ResyncError>),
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
            ResyncError::Unmarked(e) => write!(
                f,
                "the dirty mark could not be written, so the pod was not touched: {e}"
            ),
            ResyncError::Rebuild(e) => write!(f, "{e}"),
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
///    graph already decodes to the record. With one profile on
///    (`profile_document` is `Some`), the owner's `profile/self` lands
///    through [`ingest::ingest_profile`] instead, which also replaces the
///    WebID's name and bio (stage 4c, part e, P3).
/// 2. A resource is removed only when all hold: it is a direct, non-container
///    member of `{root}at/{nsid}/` for a valid NSID; its graph carries
///    `<resource> brolly:lexicon "{nsid}"`, the marker only a record write
///    into that collection puts there; and no record is at it. Never descends
///    into a subcontainer.
///
/// A fault — an unreadable record, a listing or a resource that cannot be
/// read, a write that fails — goes into [`Report::failed`] and the rest goes
/// on; what was already done stays in the report. A pod whose guard doesn't
/// reserve a record's position is one fault, and nothing is written.
///
/// Left in place and reported, as relocation leaves them (stage 4c, H10),
/// not failures, so a catch-up still ends at its head: a record with no
/// place under `/~/at/` (a pre-4b rkey naming an auxiliary) is `skipped`;
/// a place holding something that isn't this collection's record (the
/// member's, from a `/~/at/` that predates Rollout 3) is `kept`, and the
/// record skipped with it.
///
/// `profile_document` is one profile's replace (part e, P3): `Some` (the
/// recovery pass's repair, with the switch on) lands the owner's
/// profile/self through `ingest::ingest_profile`, inside the record's own
/// write; `None` (admin resync, or the switch off) never touches the WebID.
pub fn reconcile(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    profile_document: Option<&str>,
    media: bool,
) -> Report {
    let mut report = Report::default();
    match layout::pod_is_guarded(pod, root) {
        Ok(true) => {}
        Ok(false) => {
            report
                .failed
                .push((root.to_string(), StoreError::NoGuard.to_string()));
            return report;
        }
        Err(e) => {
            report.failed.push((root.to_string(), e.to_string()));
            return report;
        }
    }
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
        match left_in_place(pod, &resource, &record.collection) {
            Ok(None) => {}
            Ok(Some(Left::NoPlace)) => {
                tracing::warn!(%resource, "resync skips a record with no place under /~/at/; it stays in the repo");
                report.skipped += 1;
                name(&mut report, &resource);
                continue;
            }
            Ok(Some(Left::Taken)) => {
                tracing::warn!(%resource, "resync keeps what holds a record's place under /~/at/, and skips the record");
                report.kept += 1;
                name(&mut report, &resource);
                continue;
            }
            Err(e) => {
                report.failed.push((resource, e.to_string()));
                continue;
            }
        }
        if ingest::read(&pod.read_store(), &resource).as_ref() == Some(value) {
            report.unchanged += 1;
            continue;
        }
        let landing_profile = profile_document.filter(|_| {
            record.collection == crate::profile::COLLECTION && record.rkey == crate::profile::RKEY
        });
        // Commits only whole: the resource and, for a new collection, its
        // ACL, and with one profile on, the WebID's name and bio.
        let written = match landing_profile {
            Some(document) => ingest::in_one_write(pod, |w| {
                ingest::ingest_profile(w, value, &resource, webid, document, media)
            }),
            None => ingest::in_one_write(pod, |w| {
                ingest::write_resource(w, value, &resource, webid, media)
            }),
        };
        match written {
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

/// Every record resource under `/~/at/` (stage 4c, H0), as
/// `(collection/rkey, resource)`: a direct member of a collection container
/// named by an NSID, carrying that lexicon's faithful marker, as
/// [`reconcile`] judges one. A member's own files there are not listed.
/// The one write sequence's catch-up from no pod head removes the ones the
/// base's MST lacks, inside its pod write.
pub fn record_resources(
    read: &impl PodRead,
    root: &str,
) -> Result<Vec<(String, String)>, StoreError> {
    let at = layout::at_container(root);
    let mut found = Vec::new();
    for container in read.members(&at)? {
        let Some(nsid) = container
            .strip_prefix(at.as_str())
            .and_then(|rest| rest.strip_suffix('/'))
        else {
            continue;
        };
        if Nsid::new(nsid.to_string()).is_err() {
            continue;
        }
        for member in read.members(&container)? {
            let Some(rkey) = member.strip_prefix(container.as_str()) else {
                continue;
            };
            if rkey.is_empty() || rkey.contains('/') {
                continue;
            }
            if is_record_resource(read, &member, nsid)? {
                found.push((format!("{nsid}/{rkey}"), member.clone()));
            }
        }
    }
    Ok(found)
}

/// Why [`reconcile`] leaves a record's resource as it is.
enum Left {
    /// No place under `/~/at/` for it.
    NoPlace,
    /// Its place holds something that isn't this collection's record.
    Taken,
}

/// Whether the record at `resource`, of `collection`, is left in place.
fn left_in_place(pod: &Pod, resource: &str, collection: &str) -> Result<Option<Left>, StoreError> {
    if pod.classify(resource)? != Class::Reserved {
        return Ok(Some(Left::NoPlace));
    }
    pod.read(|r| {
        Ok(
            (r.meta(resource)?.is_some() && !is_record_resource(r, resource, collection)?)
                .then_some(Left::Taken),
        )
    })
}

/// Name `resource` in the report, up to `relocate::NAMED` names.
fn name(report: &mut Report, resource: &str) {
    if report.named.len() < relocate::NAMED {
        report.named.push(resource.to_string());
    }
}

/// [`reconcile`], then move the pod head to `at`, but only when nothing
/// failed (stage 4c, H10). `reconcile` carries on past a failed write, so a
/// head written regardless could claim records that never landed.
///
/// When something failed, a relocated pod's head is dropped and its layout
/// mark kept ([`head::forget`]), unless the head is at or past `at`. `reconcile`
/// writes one record per transaction, so a partly failed rebuild leaves
/// some of `at`'s records in a pod whose head still names an older commit,
/// and the pod then holds what that head's MST doesn't: the one write
/// path's catch-up, which diffs the pod head against the mirror, would never
/// see a key this rebuild wrote and a later commit removed. A headless pod
/// claims nothing, and its next catch-up (the pass's or a write's) is the
/// whole rebuild and prune. An unrelocated pod keeps its head: the pass
/// relocates it rather than catching it up, and relocation ends at the
/// current head whatever was there.
///
/// A head already at `at` is kept too (Chunk 4's final review): the records
/// this rebuild wrote are `at`'s own, so the head claims nothing it didn't
/// before. On the one write path such a head is often ahead of the mirror
/// (a write whose announcement failed), and until the pass announces it, it
/// is the only pointer to that commit. Dropped, the pass would rebuild the
/// pod to the mirror and prune a write its client was told had landed.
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
    profile_document: Option<&str>,
    media: bool,
) -> Report {
    let mut report = reconcile(pod, root, webid, records, profile_document, media);
    if !report.failed.is_empty() {
        let forgotten = pod.write(|w| {
            // At or past `at`: the records just written are that head's own
            // (or an older one's), so its claim gets no worse by keeping it.
            let not_older =
                head::read(&*w)?.is_some_and(|pod_head| pod_head.rev.as_str() >= at.rev.as_str());
            if not_older {
                Ok(false)
            } else {
                head::forget(w)
            }
        });
        match forgotten {
            Ok(dropped) => report.headless = dropped,
            Err(e) => report.failed.push((
                head::GRAPH.to_string(),
                format!("a partly rebuilt pod's head could not be dropped: {e}"),
            )),
        }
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
pub fn is_record_resource(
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
///
/// `replace` is one profile's switch for the pass's repair; admin resync
/// passes `false` (stage 4c, part e, P3).
pub async fn rebuild(
    _pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
    head: &Current,
    replace: bool,
    media: bool,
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
    let document = replace.then(|| webid::profile_document(&user.username, base_domain));
    tokio::task::spawn_blocking(move || {
        reconcile_at(
            &pod,
            &storage,
            &webid,
            &records,
            &at,
            document.as_deref(),
            media,
        )
    })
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
/// A relocated pod's rebuild marks the member dirty first (H4's order: the
/// mark before the pod is touched), so a rebuild that fails part way, which
/// leaves the pod headless ([`reconcile_at`]), is the recovery pass's to
/// finish: the pass reads dirty rows, and Rollout 7's gate ("a pod behind
/// its mirror always has a dirty row") must see it. A mark that can't be
/// written refuses the resync ([`ResyncError::Unmarked`]). A clean rebuild
/// deletes the row itself when nothing is unannounced (the mirror's
/// `announced_rev` is the head it rebuilt to), by H3 step 7's rule; a head
/// past the last announcement leaves it for the pass's `#sync`. A
/// relocation is relocation's: the pass's relocation half finds an
/// unrelocated pod without a row.
///
/// No member lock: `brolly-admin` runs with the server stopped, so nothing
/// else can write the pod (H10, *The lock*). That rests on the store: a
/// running server holds its stores' locks, so `open_stores` fails in
/// `brolly-admin` rather than opening them a second time.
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
    books::mark_dirty(pool, user.id)
        .await
        .map_err(ResyncError::Unmarked)?;
    let report = rebuild(pool, stores, user, base_domain, &current, false, false)
        .await
        .map_err(|e| ResyncError::Rebuild(Box::new(e)))?;
    if report.failed.is_empty()
        && mirror.announced_rev == current.rev
        && let Err(e) = books::clear_dirty(pool, user.id).await
    {
        // Harmless: the pass finds the pod level and announced, and
        // deletes the row.
        tracing::warn!(error = %e, user = %user.id, "a clean resync's dirty row was not deleted; the recovery pass will");
    }
    Ok(report)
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
            ingest::write_resource(w, &post("there"), &unreadable, WEBID, false)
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
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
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
    fn a_partly_failed_rebuild_of_a_relocated_pod_drops_its_head_and_keeps_the_mark() {
        // Stage 4c, H10 (Task 4.2's re-review): some of the records landed,
        // so the old head would claim a pod it no longer describes. Headless,
        // the next catch-up rebuilds it whole; marked, nothing relocates it.
        let (_dir, pod) = pod();
        pod.write(|w| {
            head::write(
                w,
                "bafyrootold",
                &Tid::new("3kaaaaaaaaaaa".to_string()).unwrap(),
            )?;
            head::mark_relocated(w)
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
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
        assert_eq!((report.written, report.failed.len()), (1, 1), "{report:?}");
        assert_eq!(pod.read(|r| head::read(r)).unwrap(), None, "headless");
        assert!(report.headless, "and the report says so");
        assert!(
            pod.read(|r| head::relocated(r)).unwrap(),
            "the mark is kept"
        );
    }

    #[test]
    fn a_partly_failed_rebuild_keeps_an_unrelocated_pods_head_and_one_ahead() {
        // An unrelocated pod is relocated, not caught up, so its head is not
        // this rule's; and a head past the rebuild's is never dropped, which
        // could fork the repo from the mirror behind it.
        let failing = [RepoRecord {
            collection: "app.bsky.feed.post".into(),
            rkey: "3kaaa".into(),
            value: Err("the block is missing".into()),
        }];
        let old = Tid::new("3kaaaaaaaaaaa".to_string()).unwrap();
        let (_dir, unrelocated) = pod();
        unrelocated
            .write(|w| head::write(w, "bafyrootold", &old))
            .unwrap();
        let report = reconcile_at(
            &unrelocated,
            ROOT,
            WEBID,
            &failing,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
        assert!(!report.headless, "{report:?}");
        assert_eq!(
            unrelocated.read(|r| head::read(r)).unwrap().map(|h| h.root),
            Some("bafyrootold".to_string()),
            "unrelocated: kept"
        );

        let (_other, pod) = pod();
        let ahead = Tid::new("3kccccccccccc".to_string()).unwrap();
        pod.write(|w| {
            head::write(w, "bafyrootahead", &ahead)?;
            head::mark_relocated(w)
        })
        .unwrap();
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &failing,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
        assert!(!report.headless, "{report:?}");
        assert_eq!(
            pod.read(|r| head::read(r)).unwrap().map(|h| h.root),
            Some("bafyrootahead".to_string()),
            "ahead: kept"
        );
    }

    #[test]
    fn a_partly_failed_rebuild_keeps_a_head_already_at_the_rebuilds() {
        // Chunk 4's final review: on the one write path a pod head ahead of
        // the mirror is what a failed announcement leaves, and until the
        // pass announces it, it is the only pointer to the latest commit. A
        // resync at the current head is a rebuild at that same head: the
        // records it wrote are that head's own, so the head's claim gets no
        // worse, and dropping it would let the pass prune a landed commit.
        let (_dir, pod) = pod();
        let target = at("3kbbbbbbbbbbb");
        pod.write(|w| {
            head::write(w, &target.root, &target.rev)?;
            head::mark_relocated(w)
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
        let report = reconcile_at(&pod, ROOT, WEBID, &records, &target, None, false);
        assert_eq!((report.written, report.failed.len()), (1, 1), "{report:?}");
        assert_eq!(
            pod.read(|r| head::read(r))
                .unwrap()
                .map(|h| (h.root, h.rev.as_str().to_string())),
            Some((target.root.clone(), target.rev.as_str().to_string())),
            "a head equal to the rebuild's is kept"
        );
        assert!(!report.headless, "and the report says so");
        assert!(pod.read(|r| head::relocated(r)).unwrap());
    }

    #[test]
    fn a_clean_resync_writes_the_head_keeps_a_mark_and_adds_none() {
        let (_dir, pod) = pod();
        let records = [RepoRecord {
            collection: "app.bsky.feed.post".into(),
            rkey: "3kbbb".into(),
            value: Ok(post("written")),
        }];
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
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
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kccccccccccc"),
            None,
            false,
        );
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
        reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );

        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kaaaaaaaaaaa"),
            None,
            false,
        );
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
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert!(
            report.failed[0]
                .1
                .contains("\"nonsense\" is not collection/rkey"),
            "{report:?}"
        );
        assert_eq!(head::read(&pod.read_store()).unwrap(), None);
    }

    #[test]
    fn a_place_holding_a_members_own_resource_is_kept_and_the_head_still_written() {
        // Stage 4c, H10, as relocation does: a non-record the member put at
        // a record's place before Rollout 3 is theirs, never overwritten,
        // and no failure, so catch-up still ends at the head.
        let (_dir, pod) = pod();
        let theirs = ingest::resource_iri(ROOT, "app.bsky.feed.post", "3kaaa");
        pod.write(|w| w.put_record(&theirs, &[]).map(|_| ()))
            .unwrap();
        let records = [
            RepoRecord {
                collection: "app.bsky.feed.post".into(),
                rkey: "3kaaa".into(),
                value: Ok(post("the repo's")),
            },
            RepoRecord {
                collection: "app.bsky.feed.post".into(),
                rkey: "3kbbb".into(),
                value: Ok(post("written")),
            },
        ];
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
        assert!(report.failed.is_empty(), "{report:?}");
        assert_eq!((report.written, report.kept, report.skipped), (1, 1, 0));
        assert_eq!(report.named, vec![theirs.clone()]);
        assert_eq!(ingest::read(&pod.read_store(), &theirs), None, "untouched");
        assert_eq!(
            head::read(&pod.read_store()).unwrap().unwrap().rev.as_str(),
            "3kbbbbbbbbbbb"
        );
    }

    #[test]
    fn a_record_with_no_place_under_at_is_skipped_and_the_pod_still_caught_up() {
        // A pre-4b rkey naming an auxiliary (relocation's plan note 7): it
        // stays in the repo, and catch-up isn't stuck on it forever.
        let (_dir, pod) = pod();
        let records = [
            RepoRecord {
                collection: "app.bsky.feed.post".into(),
                rkey: "old.acl".into(),
                value: Ok(post("from before 4b")),
            },
            RepoRecord {
                collection: "app.bsky.feed.post".into(),
                rkey: "3kbbb".into(),
                value: Ok(post("written")),
            },
        ];
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
        assert!(report.failed.is_empty(), "{report:?}");
        let nowhere = ingest::resource_iri(ROOT, "app.bsky.feed.post", "old.acl");
        assert_eq!((report.written, report.skipped), (1, 1));
        assert_eq!(report.named, vec![nowhere.clone()]);
        assert!(pod.read_store().meta(&nowhere).unwrap().is_none());
        assert!(head::read(&pod.read_store()).unwrap().is_some());
    }

    #[test]
    fn an_unguarded_pod_is_a_failure_not_a_pod_of_skipped_records() {
        let dir = tempfile::tempdir().unwrap();
        let manager = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        let records = [RepoRecord {
            collection: "app.bsky.feed.post".into(),
            rkey: "3kbbb".into(),
            value: Ok(post("written")),
        }];
        let report = reconcile_at(
            &pod,
            ROOT,
            WEBID,
            &records,
            &at("3kbbbbbbbbbbb"),
            None,
            false,
        );
        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(report.skipped, 0);
        assert_eq!(head::read(&pod.read_store()).unwrap(), None);
    }

    const PROFILE: &str = "https://alice.brolly.test/profile";

    #[test]
    fn a_rebuild_lands_the_profile_only_when_asked_to_replace() {
        // Part e, P3: the pass's repair replaces (Some); admin resync (None)
        // never touches the WebID.
        let profile = RepoRecord {
            collection: "app.bsky.actor.profile".into(),
            rkey: "self".into(),
            value: Ok(json!({"$type": "app.bsky.actor.profile", "displayName": "Alicia"})),
        };
        for (document, expected) in [(Some(PROFILE), vec!["Alicia".to_string()]), (None, vec![])] {
            let (_dir, pod) = pod();
            let report = reconcile_at(
                &pod,
                ROOT,
                WEBID,
                std::slice::from_ref(&profile),
                &at("3kbbbbbbbbbbb"),
                document,
                false,
            );
            assert!(report.failed.is_empty(), "{:?}", report.failed);
            let names: Vec<String> = ingest::profile_literals(
                &pod.read_store(),
                WEBID,
                brolly_domain::vocab::FOAF_NAME,
                PROFILE,
            )
            .unwrap()
            .iter()
            .map(|q| ingest::lexical(q).to_string())
            .collect();
            assert_eq!(names, expected, "{document:?}");
        }
    }
}
