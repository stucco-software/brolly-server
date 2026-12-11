//! Relocation (stage 4c, H10): a pod in 4b's layout brought to `/~/at/`,
//! once. Every pod here has the ATProto guard installed, as every pod will
//! from Task 3.4 on.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use atrium_api::types::string::Tid;
use brolly_atproto::blocks::PodBlocks;
use brolly_atproto::head::{self, Current};
use brolly_atproto::layout::{self, AtLayout};
use brolly_atproto::relocate::{self, Moved, RelocateError, Relocated};
use brolly_atproto::resync::RepoRecord;
use brolly_atproto::{ingest, keys, record, repo, state};
use brolly_domain::vocab;
use brolly_identity::db::{self, MIGRATOR, User};
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, Pod, PodRead};
use brolly_store::{StoreError, StoreManager};
use oxigraph::model::{GraphNameRef, NamedNode, NamedNodeRef, Quad, TermRef};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const ROOT: &str = "https://alice.brolly.test/~/";
const AT: &str = "https://alice.brolly.test/~/at/";
const WEBID: &str = "https://alice.brolly.test/profile#me";
const POST: &str = "app.bsky.feed.post";

fn post(text: &str) -> Value {
    json!({"$type": POST, "text": text, "createdAt": "2026-12-09T00:00:00.000Z"})
}

fn record(rkey: &str, value: Value) -> RepoRecord {
    RepoRecord {
        collection: POST.into(),
        rkey: rkey.into(),
        value: Ok(value),
    }
}

/// 4b's place for a post, and this part's.
fn old(rkey: &str) -> String {
    format!("{ROOT}{POST}/{rkey}")
}
fn new(rkey: &str) -> String {
    format!("{AT}{POST}/{rkey}")
}

/// The head relocation ends at.
fn head() -> Current {
    Current {
        root: "bafyreihead".into(),
        rev: Tid::new("3kccccccccccc".into()).unwrap(),
        pod_behind: true,
    }
}

/// A cutover after every write in these tests, and one before.
fn later() -> i64 {
    layout::now_ms() + 600_000
}
fn earlier() -> i64 {
    layout::now_ms() - 600_000
}

fn guarded(dir: &std::path::Path) -> StoreManager {
    StoreManager::open(dir, 4, 60)
        .unwrap()
        .with_reserved(Arc::new(AtLayout))
}

fn a_pod() -> (tempfile::TempDir, StoreManager, Arc<Pod>) {
    let dir = tempfile::tempdir().unwrap();
    let stores = guarded(dir.path());
    let pod = stores.pod(Uuid::new_v4()).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();
    (dir, stores, pod)
}

/// `value` at `resource` as the old path wrote it: plain `put`, at 4b's
/// (open) location.
fn old_copy(pod: &Pod, resource: &str, value: &Value) {
    let quads = ingest::record_quads(value, resource).unwrap();
    pod.write(|w| w.put(resource, Content::Rdf(&quads)).map(|_| ()))
        .unwrap();
}

fn exists(pod: &Pod, resource: &str) -> bool {
    pod.read_store().meta(resource).unwrap().is_some()
}

fn graph(pod: &Pod, iri: &str) -> Vec<Quad> {
    pod.read_store()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(iri))),
        )
        .map(Result::unwrap)
        .collect()
}

/// Whether the ACL at `acl` grants something `acl:accessTo` `target`.
fn grants_access_to(pod: &Pod, acl: &str, target: &str) -> bool {
    let access_to = format!("{}accessTo", vocab::ACL);
    pod.read_store()
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked(&access_to)),
            Some(TermRef::NamedNode(NamedNodeRef::new_unchecked(target))),
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(acl))),
        )
        .next()
        .is_some()
}

fn done(relocated: Result<Relocated, RelocateError>) -> Moved {
    match relocated.unwrap() {
        Relocated::Done(moved) => moved,
        Relocated::AlreadyMarked => panic!("expected a relocation, got AlreadyMarked"),
    }
}

fn marked(pod: &Pod) -> bool {
    head::relocated(&pod.read_store()).unwrap()
}

/// An ACL with an app grant and the owner, on 4b's collection.
fn an_app_grant(container: &str) -> Vec<Quad> {
    let acl = format!("{container}.acl");
    let n = |s: &str| NamedNode::new_unchecked(s);
    let t = |s: &str, p: &str, o: &str| {
        Quad::new(n(s), n(&format!("{}{p}", vocab::ACL)), n(o), n(&acl))
    };
    let app = format!("{acl}#app");
    let owner = format!("{acl}#owner");
    vec![
        t(&app, "origin", "https://app.example"),
        t(&app, "agent", WEBID),
        t(&app, "accessTo", container),
        t(&app, "default", container),
        t(&app, "mode", &format!("{}Read", vocab::ACL)),
        t(&owner, "agent", WEBID),
        t(&owner, "accessTo", container),
        t(&owner, "default", container),
        t(&owner, "mode", &format!("{}Control", vocab::ACL)),
    ]
}

#[test]
fn records_move_under_at_and_the_copies_they_replace_go() {
    let (_dir, _stores, pod) = a_pod();
    let records = [record("3kaaa", post("one")), record("3kbbb", post("two"))];
    for r in &records {
        old_copy(&pod, &old(&r.rkey), r.value.as_ref().unwrap());
    }
    let old_container = format!("{ROOT}{POST}/");
    let old_acl = format!("{old_container}.acl");
    let grants = ingest::collection_acl(&old_container, WEBID);
    pod.write(|w| w.put(&old_acl, Content::Auxiliary(&grants)).map(|_| ()))
        .unwrap();

    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &records,
        &head(),
        later(),
    ));
    assert_eq!(
        (
            moved.written,
            moved.unchanged,
            moved.removed,
            moved.cleared,
            moved.carried,
            moved.chunks
        ),
        (2, 0, 0, 3, 1, 1),
        "{moved:?}"
    );
    for r in &records {
        assert_eq!(
            ingest::read(&pod.read_store(), &new(&r.rkey)).as_ref(),
            r.value.as_ref().ok()
        );
        assert!(!exists(&pod, &old(&r.rkey)), "{}", r.rkey);
    }
    assert!(!exists(&pod, &old_container) && !exists(&pod, &old_acl));

    let new_container = format!("{AT}{POST}/");
    let new_acl = format!("{new_container}.acl");
    assert!(grants_access_to(&pod, &new_acl, &new_container), "rebased");
    assert!(
        graph(&pod, &new_acl)
            .iter()
            .all(|q| !q.to_string().contains(&old_container)),
        "nothing still names the old container"
    );
    assert!(grants_access_to(&pod, &format!("{AT}.acl"), AT));

    let written = head::read(&pod.read_store()).unwrap().unwrap();
    assert_eq!(
        (
            written.root.as_str(),
            written.rev.as_str(),
            written.relocated
        ),
        ("bafyreihead", "3kccccccccccc", true)
    );
    assert!(matches!(
        relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()),
        Ok(Relocated::AlreadyMarked)
    ));
}

#[test]
fn a_drifted_copy_goes_only_when_it_predates_the_cutover() {
    // The repo wins once, at relocation (Decision H). A copy a Solid app
    // changed, or wrote, before Rollout 3 is a stale copy; one it wrote
    // after is the member's, at what is by then ordinary storage.
    for (cutover, gone) in [(later(), true), (earlier(), false)] {
        let (_dir, _stores, pod) = a_pod();
        let records = [record("3kaaa", post("from the repo"))];
        old_copy(&pod, &old("3kaaa"), &post("edited over Solid"));
        old_copy(&pod, &old("3kzzz"), &post("written over Solid"));

        let moved = done(relocate::relocate(
            &pod,
            ROOT,
            WEBID,
            &records,
            &head(),
            cutover,
        ));
        assert_eq!(
            ingest::read(&pod.read_store(), &new("3kaaa")).unwrap()["text"],
            "from the repo"
        );
        for rkey in ["3kaaa", "3kzzz"] {
            assert_eq!(exists(&pod, &old(rkey)), !gone, "{rkey}, cutover {cutover}");
            assert_eq!(moved.kept.contains(&old(rkey)), !gone, "{moved:?}");
        }
        assert_eq!(exists(&pod, &format!("{ROOT}{POST}/")), !gone);
        assert!(marked(&pod));
    }
}

#[test]
fn a_copy_equal_to_the_repo_goes_even_after_the_cutover() {
    let (_dir, _stores, pod) = a_pod();
    let records = [record("3kaaa", post("same"))];
    old_copy(&pod, &old("3kaaa"), &post("same"));
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &records,
        &head(),
        earlier(),
    ));
    assert!(!exists(&pod, &old("3kaaa")));
    assert_eq!(
        moved.cleared, 2,
        "the copy and its emptied container: {moved:?}"
    );
}

#[test]
fn a_record_the_repo_no_longer_holds_goes_from_at_and_a_foreign_one_stays() {
    let (_dir, _stores, pod) = a_pod();
    let other = json!({"$type": "com.example.other", "x": 1});
    for (rkey, value) in [
        ("3kaaa", post("kept")),
        ("3kgone", post("gone")),
        ("3kforeign", other),
    ] {
        let quads = ingest::record_quads(&value, &new(rkey)).unwrap();
        pod.write(|w| w.put_record(&new(rkey), &quads).map(|_| ()))
            .unwrap();
    }
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("kept"))],
        &head(),
        later(),
    ));
    assert_eq!((moved.unchanged, moved.removed), (1, 1), "{moved:?}");
    assert!(exists(&pod, &new("3kaaa")) && !exists(&pod, &new("3kgone")));
    assert!(
        exists(&pod, &new("3kforeign")),
        "another lexicon's marker is not this collection's record"
    );
    assert!(moved.kept.contains(&new("3kforeign")));
}

#[test]
fn a_dotted_folder_that_holds_no_records_is_untouched() {
    let (_dir, _stores, pod) = a_pod();
    let site = format!("{ROOT}www.example.com/index.html");
    let notes = format!("{ROOT}notes/x");
    pod.write(|w| {
        w.put(&site, Content::Rdf(&[]))?;
        w.put(&notes, Content::Rdf(&[]))?;
        Ok(())
    })
    .unwrap();
    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &[], &head(), later()));
    assert_eq!(moved.cleared, 0, "{moved:?}");
    assert!(exists(&pod, &site) && exists(&pod, &format!("{ROOT}www.example.com/")));
    assert!(exists(&pod, &notes));
    assert!(
        exists(&pod, AT),
        "the namespace exists for a member with no records"
    );
}

#[test]
fn a_customised_collection_acl_moves_rebased_and_an_existing_one_is_never_rewritten() {
    let (_dir, _stores, pod) = a_pod();
    let old_container = format!("{ROOT}{POST}/");
    let grants = an_app_grant(&old_container);
    pod.write(|w| {
        w.put(&format!("{old_container}.acl"), Content::Auxiliary(&grants))
            .map(|_| ())
    })
    .unwrap();
    old_copy(&pod, &old("3kaaa"), &post("one"));

    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert_eq!(moved.carried, 1);
    let new_container = format!("{AT}{POST}/");
    let new_acl = format!("{new_container}.acl");
    let carried = graph(&pod, &new_acl);
    assert_eq!(carried.len(), grants.len());
    assert!(grants_access_to(&pod, &new_acl, &new_container));
    assert!(
        carried
            .iter()
            .any(|q| q.subject.to_string() == format!("<{new_acl}#app>")),
        "the app grant, rebased onto the new ACL"
    );
    assert!(
        carried
            .iter()
            .all(|q| !q.to_string().contains("agentClass")),
        "never the public default"
    );

    // A second pod whose /~/at/ collection already has an ACL of its own.
    let (_dir2, _stores2, pod2) = a_pod();
    let theirs = an_app_grant(&new_container);
    pod2.write(|w| {
        w.put(&new_container, Content::Container(&[]))?;
        w.put(&new_acl, Content::Auxiliary(&theirs))?;
        Ok(())
    })
    .unwrap();
    let before = pod2.read_store().meta(&new_acl).unwrap().unwrap().version;
    done(relocate::relocate(
        &pod2,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert_eq!(
        pod2.read_store().meta(&new_acl).unwrap().unwrap().version,
        before
    );
}

#[test]
fn a_records_own_acl_and_meta_move_with_it() {
    let (_dir, _stores, pod) = a_pod();
    old_copy(&pod, &old("3kaaa"), &post("one"));
    let acl = format!("{}.acl", old("3kaaa"));
    let meta = format!("{}.meta", old("3kaaa"));
    let n = |s: &str| NamedNode::new_unchecked(s);
    let grant = vec![Quad::new(
        n(&format!("{acl}#me")),
        n(&format!("{}accessTo", vocab::ACL)),
        n(&old("3kaaa")),
        n(&acl),
    )];
    let note = vec![Quad::new(
        n(&old("3kaaa")),
        n("https://example.org/note"),
        n("https://example.org/x"),
        n(&meta),
    )];
    pod.write(|w| {
        w.put(&acl, Content::Auxiliary(&grant))?;
        w.put(&meta, Content::Auxiliary(&note))?;
        Ok(())
    })
    .unwrap();

    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert_eq!(moved.carried, 2, "{moved:?}");
    let new_acl = format!("{}.acl", new("3kaaa"));
    assert!(grants_access_to(&pod, &new_acl, &new("3kaaa")));
    let described = graph(&pod, &format!("{}.meta", new("3kaaa")));
    assert_eq!(described.len(), 1);
    assert_eq!(
        described[0].subject.to_string(),
        format!("<{}>", new("3kaaa"))
    );
    assert!(
        !exists(&pod, &acl) && !exists(&pod, &meta),
        "gone with the old copy"
    );
}

#[test]
fn an_existing_namespace_acl_is_untouched() {
    let (_dir, _stores, pod) = a_pod();
    let at_acl = format!("{AT}.acl");
    pod.write(|w| {
        w.put(AT, Content::Container(&[]))?;
        w.put(&at_acl, Content::Auxiliary(&[]))?;
        Ok(())
    })
    .unwrap();
    let before = pod.read_store().meta(&at_acl).unwrap().unwrap().version;
    done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert_eq!(
        pod.read_store().meta(&at_acl).unwrap().unwrap().version,
        before
    );
    assert!(graph(&pod, &at_acl).is_empty());
}

#[test]
fn what_the_member_put_in_an_at_that_predates_this_part_is_left_and_logged() {
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    let mine = format!("{AT}com.example.notes/mine");
    let readme = format!("{AT}readme");
    {
        let bare = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = bare.pod(user).unwrap();
        pod.write(|w| {
            w.create_root(ROOT)?;
            w.put(&mine, Content::Rdf(&[]))?;
            w.put(&readme, Content::Rdf(&[]))?;
            Ok(())
        })
        .unwrap();
    }
    let stores = guarded(dir.path());
    let pod = stores.pod(user).unwrap();
    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &[], &head(), later()));
    assert!(exists(&pod, &mine) && exists(&pod, &readme));
    assert!(
        moved.kept.contains(&mine) && moved.kept.contains(&readme),
        "{moved:?}"
    );
    assert!(marked(&pod));
}

#[test]
fn a_record_whose_key_names_an_auxiliary_is_skipped_and_logged() {
    // A pre-4b rkey ending .acl or .meta has no place under /~/at/: an
    // auxiliary there is the member's, never a record. Failing on it would
    // leave the pod unrelocatable for ever, so it stays in the repo.
    let (_dir, _stores, pod) = a_pod();
    let records = [
        record("3kaaa", post("one")),
        record("3kaaa.acl", post("aux")),
    ];
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &records,
        &head(),
        later(),
    ));
    assert_eq!(moved.written, 1, "{moved:?}");
    assert_eq!(moved.skipped, vec![new("3kaaa.acl")]);
    assert!(exists(&pod, &new("3kaaa")) && !exists(&pod, &new("3kaaa.acl")));
    assert!(marked(&pod));
}

#[test]
fn an_unreadable_record_stops_relocation_before_anything_is_written() {
    let (_dir, _stores, pod) = a_pod();
    let records = [
        record("3kaaa", post("fine")),
        RepoRecord {
            collection: POST.into(),
            rkey: "3kbbb".into(),
            value: Err("the block is missing".into()),
        },
    ];
    match relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()) {
        Err(RelocateError::Unreadable { resource, error }) => {
            assert_eq!(
                (resource, error.as_str()),
                (new("3kbbb"), "the block is missing")
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(!exists(&pod, AT) && !marked(&pod));

    // An MST key that isn't collection/rkey, as resync::records lists it, is
    // named as the key, not as a place under /~/at/.
    let not_a_key = RepoRecord {
        collection: "nonsense".into(),
        rkey: String::new(),
        value: Err("the MST key \"nonsense\" is not collection/rkey".into()),
    };
    match relocate::relocate(&pod, ROOT, WEBID, &[not_a_key], &head(), later()) {
        Err(RelocateError::Unreadable { resource, .. }) => assert_eq!(resource, "nonsense"),
        other => panic!("{other:?}"),
    }
}

/// AtLayout, except that one position stops being a record's position the
/// second time it is asked about: planning sees it `Reserved`, the write
/// is refused, as any store failure mid-relocation would be.
struct FailsOnSecondLook {
    target: String,
    looks: AtomicUsize,
}

impl ReservedSpace for FailsOnSecondLook {
    fn classify(&self, root: &str, resource: &str) -> Class {
        if resource == self.target && self.looks.fetch_add(1, Ordering::SeqCst) >= 1 {
            return Class::Malformed;
        }
        layout::classify(root, resource)
    }
}

#[test]
fn a_failed_chunk_stops_before_the_mark_and_the_next_run_completes() {
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    let rkeys: Vec<String> = (0..600).map(|n| format!("3k{n:011}")).collect();
    let records: Vec<RepoRecord> = rkeys.iter().map(|rkey| record(rkey, post(rkey))).collect();
    {
        let stores = StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(Arc::new(FailsOnSecondLook {
                target: new(&rkeys[550]),
                looks: AtomicUsize::new(0),
            }));
        let pod = stores.pod(user).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        match relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()) {
            Err(RelocateError::Write {
                chunk: 1,
                resource,
                error: StoreError::NotARecord(_),
            }) => assert_eq!(resource, new(&rkeys[550]), "the step that failed"),
            other => panic!("{other:?}"),
        }
        assert!(exists(&pod, &new(&rkeys[0])), "the first chunk landed");
        assert!(!exists(&pod, &new(&rkeys[550])) && !exists(&pod, &new(&rkeys[599])));
        assert!(!marked(&pod), "no mark until every chunk has landed");
    } // the crash: closed between chunks

    let stores = guarded(dir.path());
    let pod = stores.pod(user).unwrap();
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &records,
        &head(),
        later(),
    ));
    assert_eq!(
        (moved.unchanged, moved.written, moved.chunks),
        (497, 103, 1),
        "starts over and skips what landed: {moved:?}"
    );
    assert!(marked(&pod));
}

#[test]
fn a_pod_already_marked_is_not_moved_again() {
    let (_dir, _stores, pod) = a_pod();
    pod.write(head::mark_relocated).unwrap();
    old_copy(&pod, &old("3kaaa"), &post("left"));
    assert!(matches!(
        relocate::relocate(
            &pod,
            ROOT,
            WEBID,
            &[record("3kaaa", post("left"))],
            &head(),
            later()
        ),
        Ok(Relocated::AlreadyMarked)
    ));
    assert!(exists(&pod, &old("3kaaa")) && !exists(&pod, AT));
}

async fn flags(pool: &PgPool, user: Uuid) -> (bool, bool) {
    sqlx::query_as(
        "SELECT relocation_attempted_at IS NOT NULL, relocated_at IS NOT NULL \
         FROM atproto_repos WHERE user_id = $1",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn run_records_its_attempt_and_finishes_a_crash_between_the_mark_and_postgres() {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");
    let pool = db.pool.clone();
    let dir = tempfile::tempdir().unwrap();
    let stores = guarded(dir.path());
    let (user, commit) = alice_with_a_post(&pool, &stores).await;
    assert_eq!(relocate::due(&pool, 20).await.unwrap(), vec![user.id]);

    let moved = done(relocate::run(&pool, &stores, &user, "brolly.test", later()).await);
    assert_eq!(moved.written, 1);
    assert_eq!(flags(&pool, user.id).await, (true, true));
    let pod = stores.pod(user.id).unwrap();
    let written = head::read(&pod.read_store()).unwrap().unwrap();
    assert_eq!(written.root, commit);
    assert!(written.relocated);
    assert!(relocate::due(&pool, 20).await.unwrap().is_empty());

    // The pod was marked, and the process died before Postgres heard.
    sqlx::query("UPDATE atproto_repos SET relocated_at = NULL WHERE user_id = $1")
        .bind(user.id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        relocate::run(&pool, &stores, &user, "brolly.test", later()).await,
        Ok(Relocated::AlreadyMarked)
    ));
    assert_eq!(flags(&pool, user.id).await, (true, true));
}

/// Alice, with a pod and a repo holding one post; answers her and the
/// commit's CID.
async fn alice_with_a_post(pool: &PgPool, stores: &StoreManager) -> (User, String) {
    let user = db::create_user(pool, "alice", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    stores
        .pod(user.id)
        .unwrap()
        .write(|w| w.create_root(ROOT))
        .unwrap();
    let (private, _) = keys::generate_pair().unwrap();
    let key = keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = || PodBlocks::new(stores.repo_blocks(user.id).unwrap());
    let (root, rev) = repo::create(blocks(), "did:web:alice.brolly.test", &key)
        .await
        .unwrap();
    let write = repo::PlannedWrite::create(
        POST,
        Some("3kaaaaaaaaaaa"),
        &post("from the repo"),
        record::Validate::Optimistic,
    )
    .unwrap();
    let applied = repo::apply(blocks(), root, &key, vec![write], &rev)
        .await
        .unwrap();
    state::create(pool, user.id, &applied.commit.to_string(), &applied.rev)
        .await
        .unwrap();
    (user, applied.commit.to_string())
}

#[tokio::test]
async fn a_failed_run_records_its_attempt_and_no_relocation() {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");
    let dir = tempfile::tempdir().unwrap();
    // No guard: relocation refuses rather than moving nothing and marking.
    let stores = StoreManager::open(dir.path(), 4, 60).unwrap();
    let (user, _) = alice_with_a_post(&db.pool, &stores).await;
    assert!(matches!(
        relocate::run(&db.pool, &stores, &user, "brolly.test", later()).await,
        Err(RelocateError::Store(StoreError::NoGuard))
    ));
    assert_eq!(flags(&db.pool, user.id).await, (true, false));
    assert_eq!(relocate::due(&db.pool, 20).await.unwrap(), vec![user.id]);
}

#[tokio::test]
async fn due_takes_the_never_attempted_first_then_the_longest_since_an_attempt() {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");
    let pool = &db.pool;
    let genesis = Tid::new("3kaaaaaaaaaaa".into()).unwrap();
    let mut ids = Vec::new();
    for name in ["a", "b", "c", "d", "e"] {
        let user = db::create_user(pool, name, None, "correct-horse-battery", "member")
            .await
            .unwrap();
        state::create(pool, user.id, "bafyreiroot", &genesis)
            .await
            .unwrap();
        ids.push(user.id);
    }
    let set = |sql: &'static str, id: Uuid| async move {
        sqlx::query(sql).bind(id).execute(pool).await.unwrap();
    };
    set(
        "UPDATE atproto_repos SET relocation_attempted_at = now() - interval '1 hour' WHERE user_id = $1",
        ids[0],
    )
    .await;
    set(
        "UPDATE atproto_repos SET relocation_attempted_at = now() - interval '2 hours' WHERE user_id = $1",
        ids[1],
    )
    .await;
    set(
        "UPDATE atproto_repos SET relocated_at = now(), relocation_attempted_at = now() WHERE user_id = $1",
        ids[4],
    )
    .await;
    let mut never = vec![ids[2], ids[3]];
    never.sort();
    let expected = [never, vec![ids[1], ids[0]]].concat();
    assert_eq!(relocate::due(pool, 20).await.unwrap(), expected);
    assert_eq!(relocate::due(pool, 2).await.unwrap(), expected[..2]);
}

#[test]
fn an_unguarded_pod_is_refused_and_nothing_is_touched() {
    // With no guard every position is Open: every record would be
    // "skipped", every stale copy cleared, and the pod marked.
    let dir = tempfile::tempdir().unwrap();
    let stores = StoreManager::open(dir.path(), 4, 60).unwrap();
    let pod = stores.pod(Uuid::new_v4()).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();
    old_copy(&pod, &old("3kaaa"), &post("one"));
    let (acl, meta) = auxiliaries_of(&pod, &old("3kaaa"));
    match relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ) {
        Err(RelocateError::Store(StoreError::NoGuard)) => {}
        other => panic!("{other:?}"),
    }
    assert!(!marked(&pod) && !exists(&pod, AT));
    assert!(exists(&pod, &old("3kaaa")) && exists(&pod, &acl) && exists(&pod, &meta));
}

/// An `.acl` and a `.meta` on `resource`; answers their IRIs.
fn auxiliaries_of(pod: &Pod, resource: &str) -> (String, String) {
    let acl = format!("{resource}.acl");
    let meta = format!("{resource}.meta");
    let n = |s: &str| NamedNode::new_unchecked(s);
    let grant = vec![Quad::new(
        n(&format!("{acl}#me")),
        n(&format!("{}accessTo", vocab::ACL)),
        n(resource),
        n(&acl),
    )];
    let note = vec![Quad::new(
        n(resource),
        n("https://example.org/note"),
        n("https://example.org/x"),
        n(&meta),
    )];
    pod.write(|w| {
        w.put(&acl, Content::Auxiliary(&grant))?;
        w.put(&meta, Content::Auxiliary(&note))?;
        Ok(())
    })
    .unwrap();
    (acl, meta)
}

#[test]
fn a_record_whose_place_holds_something_else_is_skipped_and_its_old_copy_kept() {
    // Something at a record's position under /~/at/ that is not a record
    // (no lexicon marker) is the member's: kept, and the record skipped. Its
    // old copy is the only copy in the pod, so it stays too.
    let (_dir, _stores, pod) = a_pod();
    pod.write(|w| w.put_record(&new("3kaaa"), &[]).map(|_| ()))
        .unwrap();
    old_copy(&pod, &old("3kaaa"), &post("one"));
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert_eq!((moved.written, moved.cleared), (0, 0), "{moved:?}");
    assert_eq!(moved.skipped, vec![new("3kaaa")]);
    assert!(
        moved.kept.contains(&new("3kaaa")) && moved.kept.contains(&old("3kaaa")),
        "{moved:?}"
    );
    assert!(
        ingest::read(&pod.read_store(), &new("3kaaa")).is_none(),
        "not overwritten"
    );
    assert!(exists(&pod, &old("3kaaa")));
    assert!(marked(&pod));
}

#[test]
fn an_old_container_whose_records_were_all_skipped_keeps_its_acl() {
    // Nothing of the collection landed under /~/at/, so its ACL was carried
    // nowhere: the old container and its ACL stay, emptied or not.
    let (_dir, _stores, pod) = a_pod();
    let old_container = format!("{ROOT}{POST}/");
    let old_acl = format!("{old_container}.acl");
    let grants = an_app_grant(&old_container);
    pod.write(|w| w.put(&old_acl, Content::Auxiliary(&grants)).map(|_| ()))
        .unwrap();
    old_copy(&pod, &old("3kzzz"), &post("deleted from the repo"));
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa.acl", post("no place"))],
        &head(),
        later(),
    ));
    assert_eq!(
        moved.cleared, 1,
        "the stale copy, not the container: {moved:?}"
    );
    assert!(!exists(&pod, &old("3kzzz")));
    assert!(exists(&pod, &old_container) && exists(&pod, &old_acl));
}

#[test]
fn a_members_file_in_an_old_collection_keeps_the_container() {
    let (_dir, _stores, pod) = a_pod();
    let old_container = format!("{ROOT}{POST}/");
    let notes = format!("{old_container}notes");
    old_copy(&pod, &old("3kaaa"), &post("one"));
    pod.write(|w| w.put(&notes, Content::Rdf(&[])).map(|_| ()))
        .unwrap();
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert_eq!(moved.cleared, 1, "{moved:?}");
    assert!(!exists(&pod, &old("3kaaa")));
    assert!(exists(&pod, &notes) && exists(&pod, &old_container));
}

#[test]
fn a_pod_head_past_the_relocations_head_is_refused() {
    let (_dir, _stores, pod) = a_pod();
    let ahead = Tid::new("3kddddddddddd".into()).unwrap();
    pod.write(|w| head::write(w, "bafyreiahead", &ahead))
        .unwrap();
    old_copy(&pod, &old("3kaaa"), &post("one"));
    match relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ) {
        Err(RelocateError::HeadAhead {
            pod: at,
            relocating,
        }) => {
            assert_eq!(
                (at.as_str(), relocating.as_str()),
                ("3kddddddddddd", "3kccccccccccc")
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(!marked(&pod) && !exists(&pod, AT) && exists(&pod, &old("3kaaa")));
    assert_eq!(head::read(&pod.read_store()).unwrap().unwrap().rev, ahead);
}

#[test]
fn the_report_counts_what_was_kept_and_skipped_and_names_some() {
    let moved = Moved {
        kept: (0..30).map(|n| format!("{ROOT}kept{n}")).collect(),
        skipped: vec![new("3kaaa.acl")],
        ..Moved::default()
    };
    let report = moved.report();
    assert_eq!((report.kept, report.skipped), (30, 1));
    assert_eq!(report.named.len(), relocate::NAMED);
    assert_eq!(report.named[0], format!("{ROOT}kept0"));
}

/// AtLayout, except that the first time it is asked about `target` (while
/// relocation plans) it runs `edit` on the pod: a Solid write landing
/// between the plan and the write, which the member lock doesn't stop.
struct EditsWhilePlanning {
    target: String,
    pod: OnceLock<Weak<Pod>>,
    edit: Box<dyn Fn(&Pod) + Send + Sync>,
    fired: AtomicBool,
}

impl ReservedSpace for EditsWhilePlanning {
    fn classify(&self, root: &str, resource: &str) -> Class {
        if resource == self.target
            && !self.fired.swap(true, Ordering::SeqCst)
            && let Some(pod) = self.pod.get().and_then(Weak::upgrade)
        {
            (self.edit)(&pod);
        }
        layout::classify(root, resource)
    }
}

/// A pod whose guard runs `edit` while relocation plans `new(rkey)`.
fn a_pod_edited_while_planning(
    rkey: &str,
    edit: impl Fn(&Pod) + Send + Sync + 'static,
) -> (tempfile::TempDir, StoreManager, Arc<Pod>) {
    let dir = tempfile::tempdir().unwrap();
    let guard = Arc::new(EditsWhilePlanning {
        target: new(rkey),
        pod: OnceLock::new(),
        edit: Box::new(edit),
        fired: AtomicBool::new(false),
    });
    let stores = StoreManager::open(dir.path(), 4, 60)
        .unwrap()
        .with_reserved(guard.clone());
    let pod = stores.pod(Uuid::new_v4()).unwrap();
    guard.pod.set(Arc::downgrade(&pod)).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();
    (dir, stores, pod)
}

#[test]
fn an_old_copy_edited_after_the_plan_is_kept_with_its_auxiliaries() {
    let (_dir, _stores, pod) = a_pod_edited_while_planning("3kaaa", |pod| {
        old_copy(pod, &old("3kaaa"), &post("edited mid-run"));
    });
    old_copy(&pod, &old("3kaaa"), &post("one"));
    let (acl, meta) = auxiliaries_of(&pod, &old("3kaaa"));
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert_eq!(moved.written, 1, "{moved:?}");
    assert_eq!(
        ingest::read(&pod.read_store(), &old("3kaaa")).unwrap()["text"],
        "edited mid-run"
    );
    assert!(exists(&pod, &acl) && exists(&pod, &meta));
    assert!(moved.kept.contains(&old("3kaaa")), "{moved:?}");
    assert!(
        exists(&pod, &format!("{ROOT}{POST}/")),
        "not emptied, so not cleared"
    );
    assert!(marked(&pod));
}

#[test]
fn an_auxiliary_edited_after_the_plan_is_carried_as_edited() {
    let edited = |pod: &Pod| {
        let acl = format!("{}.acl", old("3kaaa"));
        let n = |s: &str| NamedNode::new_unchecked(s);
        let grant = vec![Quad::new(
            n(&format!("{acl}#edited")),
            n(&format!("{}accessTo", vocab::ACL)),
            n(&old("3kaaa")),
            n(&acl),
        )];
        pod.write(|w| w.put(&acl, Content::Auxiliary(&grant)).map(|_| ()))
            .unwrap();
    };
    let (_dir, _stores, pod) = a_pod_edited_while_planning("3kaaa", edited);
    old_copy(&pod, &old("3kaaa"), &post("one"));
    auxiliaries_of(&pod, &old("3kaaa"));
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert_eq!(moved.carried, 2, "{moved:?}");
    let carried = graph(&pod, &format!("{}.acl", new("3kaaa")));
    assert!(
        carried
            .iter()
            .any(|q| q.subject.to_string() == format!("<{}.acl#edited>", new("3kaaa"))),
        "{carried:?}"
    );
}

#[test]
fn an_old_container_that_gains_a_member_after_the_plan_is_kept() {
    let notes = format!("{ROOT}{POST}/notes");
    let added = notes.clone();
    let (_dir, _stores, pod) = a_pod_edited_while_planning("3kaaa", move |pod| {
        pod.write(|w| w.put(&added, Content::Rdf(&[])).map(|_| ()))
            .unwrap();
    });
    old_copy(&pod, &old("3kaaa"), &post("one"));
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert!(!exists(&pod, &old("3kaaa")));
    assert!(exists(&pod, &notes) && exists(&pod, &format!("{ROOT}{POST}/")));
    assert!(moved.kept.contains(&format!("{ROOT}{POST}/")), "{moved:?}");
    assert!(marked(&pod));
}

#[test]
fn an_old_container_with_a_meta_of_its_own_is_kept() {
    // Removing a container takes its .meta with it, and nothing carries a
    // container's description: the member's .meta keeps the container.
    let (_dir, _stores, pod) = a_pod();
    let old_container = format!("{ROOT}{POST}/");
    let described = format!("{old_container}.meta");
    let n = |s: &str| NamedNode::new_unchecked(s);
    let note = vec![Quad::new(
        n(&old_container),
        n("https://example.org/note"),
        n("https://example.org/x"),
        n(&described),
    )];
    pod.write(|w| w.put(&described, Content::Auxiliary(&note)).map(|_| ()))
        .unwrap();
    old_copy(&pod, &old("3kaaa"), &post("one"));
    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert!(!exists(&pod, &old("3kaaa")), "the copy goes");
    assert!(exists(&pod, &old_container) && exists(&pod, &described));
    assert_eq!(graph(&pod, &described).len(), 1);
    assert!(moved.kept.contains(&old_container), "{moved:?}");
}

/// What a run that stopped after carrying `from` (rebased from the old
/// collection onto the new) would have left at `to`.
fn carried_before(pod: &Pod, from: &str, to: &str) {
    let quads: Vec<Quad> = graph(pod, from)
        .into_iter()
        .map(|q| {
            let rebase = |s: String| s.replace(&format!("{ROOT}{POST}/"), &format!("{AT}{POST}/"));
            let node =
                |t: &str| NamedNode::new_unchecked(rebase(t.trim_matches(['<', '>']).to_string()));
            Quad::new(
                node(&q.subject.to_string()),
                q.predicate.clone(),
                node(&q.object.to_string()),
                NamedNode::new_unchecked(to),
            )
        })
        .collect();
    pod.write(|w| w.put(to, Content::Auxiliary(&quads)).map(|_| ()))
        .unwrap();
}

/// Replace the ACL at `acl` with one grant to `agent` on `target`.
fn regrant(pod: &Pod, acl: &str, target: &str, agent: &str) {
    let n = |s: &str| NamedNode::new_unchecked(s);
    let grant = vec![
        Quad::new(
            n(&format!("{acl}#edited")),
            n(&format!("{}accessTo", vocab::ACL)),
            n(target),
            n(acl),
        ),
        Quad::new(
            n(&format!("{acl}#edited")),
            n(&format!("{}agent", vocab::ACL)),
            n(agent),
            n(acl),
        ),
    ];
    pod.write(|w| w.put(acl, Content::Auxiliary(&grant)).map(|_| ()))
        .unwrap();
}

#[test]
fn an_old_records_auxiliary_edited_after_it_was_carried_keeps_the_old_copy() {
    // A run carried the record's .acl and stopped; the member then edited
    // the old one. Clearing the old copy would take the edit with it, and
    // the carried one is never rewritten: both stay.
    let (_dir, _stores, pod) = a_pod();
    old_copy(&pod, &old("3kaaa"), &post("one"));
    let (old_acl, _) = auxiliaries_of(&pod, &old("3kaaa"));
    let new_acl = format!("{}.acl", new("3kaaa"));
    carried_before(&pod, &old_acl, &new_acl);
    let before = pod.read_store().meta(&new_acl).unwrap().unwrap().version;
    regrant(
        &pod,
        &old_acl,
        &old("3kaaa"),
        "https://bob.example/profile#me",
    );

    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert!(exists(&pod, &old("3kaaa")) && exists(&pod, &old_acl));
    assert!(
        graph(&pod, &old_acl)
            .iter()
            .any(|q| q.to_string().contains("bob.example"))
    );
    assert!(moved.kept.contains(&old("3kaaa")), "{moved:?}");
    assert_eq!(
        pod.read_store().meta(&new_acl).unwrap().unwrap().version,
        before
    );
    assert!(exists(&pod, &new("3kaaa")), "the record itself still moved");
}

#[test]
fn an_old_collection_acl_edited_after_it_was_carried_keeps_the_old_container() {
    let (_dir, _stores, pod) = a_pod();
    let old_container = format!("{ROOT}{POST}/");
    let old_acl = format!("{old_container}.acl");
    let new_acl = format!("{AT}{POST}/.acl");
    let grants = an_app_grant(&old_container);
    pod.write(|w| w.put(&old_acl, Content::Auxiliary(&grants)).map(|_| ()))
        .unwrap();
    old_copy(&pod, &old("3kaaa"), &post("one"));
    carried_before(&pod, &old_acl, &new_acl);
    let before = pod.read_store().meta(&new_acl).unwrap().unwrap().version;
    regrant(
        &pod,
        &old_acl,
        &old_container,
        "https://bob.example/profile#me",
    );

    let moved = done(relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ));
    assert!(!exists(&pod, &old("3kaaa")), "the copy goes");
    assert!(exists(&pod, &old_container) && exists(&pod, &old_acl));
    assert!(
        graph(&pod, &old_acl)
            .iter()
            .any(|q| q.to_string().contains("bob.example"))
    );
    assert!(moved.kept.contains(&old_container), "{moved:?}");
    assert_eq!(
        pod.read_store().meta(&new_acl).unwrap().unwrap().version,
        before
    );
}

#[test]
fn a_pod_head_that_moves_past_the_relocation_while_it_runs_is_refused_at_the_mark() {
    let later_rev = Tid::new("3kddddddddddd".into()).unwrap();
    let ahead = later_rev.clone();
    let (_dir, _stores, pod) = a_pod_edited_while_planning("3kaaa", move |pod| {
        pod.write(|w| head::write(w, "bafyreiahead", &ahead))
            .unwrap();
    });
    match relocate::relocate(
        &pod,
        ROOT,
        WEBID,
        &[record("3kaaa", post("one"))],
        &head(),
        later(),
    ) {
        Err(RelocateError::HeadAhead {
            pod: at,
            relocating,
        }) => {
            assert_eq!(
                (at.as_str(), relocating.as_str()),
                ("3kddddddddddd", "3kccccccccccc")
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(!marked(&pod));
    let left = head::read(&pod.read_store()).unwrap().unwrap();
    assert_eq!((left.root.as_str(), left.rev), ("bafyreiahead", later_rev));
}

#[test]
fn a_root_that_is_not_the_pods_is_refused_before_the_guard_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let stores = guarded(dir.path());
    let rootless = stores.pod(Uuid::new_v4()).unwrap();
    assert!(matches!(
        relocate::relocate(&rootless, ROOT, WEBID, &[], &head(), later()),
        Err(RelocateError::Store(StoreError::NoRoot))
    ));
    let (_dir, _stores, pod) = a_pod();
    let bob = "https://bob.brolly.test/~/";
    match relocate::relocate(&pod, bob, WEBID, &[], &head(), later()) {
        Err(RelocateError::NotThePodsRoot { pod: theirs, given }) => {
            assert_eq!((theirs.as_str(), given.as_str()), (ROOT, bob));
        }
        other => panic!("{other:?}"),
    }
    assert!(!marked(&pod) && !exists(&pod, AT));
}

/// `f` on `id`'s pod as a store with no guard sees it: a pod before
/// Rollout 3, or an operator's hand. The stores close after.
fn unguarded(dir: &std::path::Path, id: Uuid, f: impl FnOnce(&Pod)) {
    let stores = StoreManager::open(dir, 4, 60).unwrap();
    f(&stores.pod(id).unwrap());
}

#[test]
fn relocating_again_repairs_a_wrongly_marked_pod_and_places_a_record_whose_place_was_freed() {
    // brolly-admin atproto relocate --force (stage 4c, H10): a pod marked
    // with its records still at 4b's place, one record's place under /~/at/
    // held by something else, which then goes.
    let dir = tempfile::tempdir().unwrap();
    let id = Uuid::new_v4();
    let records = [record("3kaaa", post("one")), record("3kbbb", post("two"))];
    let squatter = new("3kbbb");
    unguarded(dir.path(), id, |pod| {
        pod.write(|w| w.create_root(ROOT)).unwrap();
        for r in &records {
            old_copy(pod, &old(&r.rkey), r.value.as_ref().unwrap());
        }
        pod.write(|w| {
            w.put(&squatter, Content::Rdf(&[]))?;
            head::mark_relocated(w)
        })
        .unwrap();
    });

    {
        let stores = guarded(dir.path());
        let pod = stores.pod(id).unwrap();
        assert_eq!(
            relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()).unwrap(),
            Relocated::AlreadyMarked,
            "every relocation but the forced one leaves a marked pod alone"
        );
        let moved =
            relocate::relocate_again(&pod, ROOT, WEBID, &records, &head(), later()).unwrap();
        assert_eq!(moved.written, 1, "{moved:?}");
        assert_eq!(moved.skipped, vec![squatter.clone()]);
        assert!(exists(&pod, &new("3kaaa")) && !exists(&pod, &old("3kaaa")));
        assert!(
            exists(&pod, &old("3kbbb")),
            "a skipped record keeps its copy"
        );
        assert_eq!(
            head::read(&pod.read_store()).unwrap().unwrap().rev,
            head().rev
        );
        assert!(marked(&pod));
    }

    // The place is cleared (plan (b)'s DELETE, or an operator).
    unguarded(dir.path(), id, |pod| {
        assert!(pod.write(|w| w.remove(&squatter)).unwrap());
    });

    let stores = guarded(dir.path());
    let pod = stores.pod(id).unwrap();
    let moved = relocate::relocate_again(&pod, ROOT, WEBID, &records, &head(), later()).unwrap();
    assert_eq!((moved.written, moved.unchanged), (1, 1), "{moved:?}");
    assert!(
        moved.skipped.is_empty() && moved.kept.is_empty(),
        "{moved:?}"
    );
    for r in &records {
        assert_eq!(
            ingest::read(&pod.read_store(), &new(&r.rkey)).as_ref(),
            r.value.as_ref().ok()
        );
        assert!(!exists(&pod, &old(&r.rkey)), "{}", r.rkey);
    }
    assert!(
        !exists(&pod, &format!("{ROOT}{POST}/")),
        "the emptied old container goes"
    );
    assert!(marked(&pod));
}
