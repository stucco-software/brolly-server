//! The books against a real Postgres (stage 4c, H4).
//!
//! What matters: an announcement and the `announced_rev` that records it
//! commit together or not at all; a commit on the announced history is a
//! `#commit` and one past a lost announcement a `#sync`; the mirror only
//! moves forward; the dirty marks queue oldest first and go with the member.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use atrium_api::types::string::Tid;
use brolly_atproto::books::{self, Announced};
use brolly_atproto::firehose::{self, Action, NewCommit, NewOp, SyncEvent};
use brolly_atproto::state;
use brolly_identity::db::{self, MIGRATOR};
use sqlx::PgPool;
use uuid::Uuid;

const DID: &str = "did:web:alice.brolly.test";

async fn fresh() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");
    let pool = db.pool.clone();
    (db, pool)
}

async fn a_user(pool: &PgPool, username: &str) -> Uuid {
    db::create_user(pool, username, None, "correct-horse-battery", "member")
        .await
        .expect("create user")
        .id
}

/// A real CID, deterministic in the seed.
fn a_cid(seed: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(seed.as_bytes());
    let mh = atrium_repo::Multihash::wrap(atrium_repo::blockstore::SHA2_256, &digest)
        .expect("a digest always wraps");
    atrium_repo::Cid::new_v1(atrium_repo::blockstore::DAG_CBOR, mh).to_string()
}

/// A signed commit, as far as the books care.
struct Commit {
    cid: String,
    prev: String,
    prev_data: String,
    record: String,
    rev: Tid,
    since: Tid,
}

impl Commit {
    /// The `n`th commit, based on `since`.
    fn after(n: u32, since: &Tid) -> Self {
        Commit {
            cid: a_cid(&format!("commit{n}")),
            prev: a_cid(&format!("commit{}", n - 1)),
            prev_data: a_cid(&format!("data{}", n - 1)),
            record: a_cid(&format!("record{n}")),
            rev: brolly_atproto::tid::mint_after(since),
            since: since.clone(),
        }
    }

    /// What `xrpc::announce` hands the books.
    fn new_commit(&self) -> NewCommit<'_> {
        NewCommit {
            did: DID,
            commit_cid: &self.cid,
            prev_cid: Some(&self.prev),
            rev: &self.rev,
            since_rev: Some(&self.since),
            prev_data: Some(&self.prev_data),
            ops: vec![NewOp {
                action: Action::Create,
                path: format!("app.bsky.feed.post/{}", self.rev.as_str()),
                record_cid: Some(self.record.clone()),
                prev_cid: None,
            }],
        }
    }
}

/// Alice's repo at genesis, as `state::create` leaves it.
async fn a_repo(pool: &PgPool) -> (Uuid, Tid) {
    let user = a_user(pool, "alice").await;
    let genesis = Tid::new("3kaaaaaaaaaaa".into()).unwrap();
    state::create(pool, user, &a_cid("commit0"), &genesis)
        .await
        .unwrap();
    (user, genesis)
}

/// The old path's compare-and-set, which moves the mirror before it
/// announces.
async fn advance(pool: &PgPool, user: Uuid, from: &str, to: &Commit) {
    state::advance(pool, user, from, &to.cid, &to.rev)
        .await
        .unwrap();
}

async fn announce(pool: &PgPool, user: Uuid, base: &Tid, commit: &Commit) -> Announced {
    let mut tx = pool.begin().await.unwrap();
    let announced = books::announce_in(&mut tx, user, base, &commit.new_commit())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    announced
}

async fn sync(pool: &PgPool, user: Uuid, root: &str, rev: &Tid) -> SyncEvent {
    let mut tx = pool.begin().await.unwrap();
    let event = books::sync_in(&mut tx, user, DID, root, rev).await.unwrap();
    tx.commit().await.unwrap();
    event
}

#[tokio::test]
async fn a_commit_on_the_announced_history_is_its_own_commit() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    advance(&pool, user, &a_cid("commit0"), &c1).await;

    let Announced::Commit(event) = announce(&pool, user, &genesis, &c1).await else {
        panic!("announced_rev equals the base: a #commit");
    };
    assert_eq!(event.rev, c1.rev);
    assert_eq!(event.ops.len(), 1);

    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (c1.cid.clone(), c1.rev.clone(), c1.rev.clone())
    );
    assert!(matches!(
        firehose::since(&pool, None, 10).await.unwrap().as_slice(),
        [firehose::Event::Commit(_)]
    ));
}

#[tokio::test]
async fn a_commit_past_a_lost_announcement_is_a_sync_at_its_own_head() {
    // W0 committed and its announcement was lost; W1, based on W0, must not
    // paper over it with a #commit whose `since` a consumer never saw.
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    advance(&pool, user, &a_cid("commit0"), &c1).await;
    let c2 = Commit::after(2, &c1.rev);
    advance(&pool, user, &c1.cid, &c2).await;

    let Announced::Sync(event) = announce(&pool, user, &c1.rev, &c2).await else {
        panic!("announced_rev is behind the base: a #sync");
    };
    assert_eq!(
        (
            event.did.as_str(),
            event.commit_cid.as_str(),
            event.rev.as_str()
        ),
        (DID, c2.cid.as_str(), c2.rev.as_str())
    );
    assert_eq!(
        state::load(&pool, user)
            .await
            .unwrap()
            .unwrap()
            .announced_rev,
        c2.rev
    );
    let (commits, ops): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM atproto_firehose WHERE kind = 'commit'),
                (SELECT count(*) FROM atproto_firehose_ops)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((commits, ops), (0, 0), "nothing announced as a diff");
}

#[tokio::test]
async fn the_mirror_moves_forward_only() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;

    // The new path announces before anything moved the mirror: it moves.
    let c1 = Commit::after(1, &genesis);
    assert!(matches!(
        announce(&pool, user, &genesis, &c1).await,
        Announced::Commit(_)
    ));
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev),
        (c1.cid.clone(), c1.rev.clone())
    );

    // A pod head ahead of the mirror (a revert, Rollout 1): the pass's
    // #sync at that head moves the mirror up to it.
    let c2 = Commit::after(2, &c1.rev);
    sync(&pool, user, &c2.cid, &c2.rev).await;
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev.clone(), mirror.announced_rev),
        (c2.cid.clone(), c2.rev.clone(), c2.rev.clone())
    );

    // The guard, not a path anything takes (every caller syncs at the
    // current head): an older head, or the same one again, is refused. It
    // would rewind a consumer (Decision I), so nothing is appended and
    // nothing moves.
    let before = log_len(&pool).await;
    for (root, rev) in [(&c1.cid, &c1.rev), (&c2.cid, &c2.rev)] {
        let mut tx = pool.begin().await.unwrap();
        let refused = books::sync_in(&mut tx, user, DID, root, rev).await;
        assert!(
            matches!(refused, Err(books::Error::Stale { .. })),
            "{refused:?}"
        );
        tx.commit().await.unwrap();
    }
    // Nor is a #commit replayed past what was announced.
    let mut tx = pool.begin().await.unwrap();
    let refused = books::announce_in(&mut tx, user, &c1.rev, &c2.new_commit()).await;
    assert!(
        matches!(refused, Err(books::Error::Stale { .. })),
        "{refused:?}"
    );
    tx.commit().await.unwrap();

    assert_eq!(log_len(&pool).await, before, "the log did not grow");
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (c2.cid.clone(), c2.rev.clone(), c2.rev.clone())
    );
}

/// Every row of the log, of any kind, and every op row.
async fn log_len(pool: &PgPool) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM atproto_firehose),
                (SELECT count(*) FROM atproto_firehose_ops)",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_fork_at_the_mirrors_rev_is_refused() {
    // The old path moved the mirror to c1 and has not announced it yet. A
    // different commit at the same rev is a fork, not that commit: neither
    // a #commit nor a #sync may name it.
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    advance(&pool, user, &a_cid("commit0"), &c1).await;
    let fork = Commit {
        cid: a_cid("fork1"),
        rev: c1.rev.clone(),
        ..Commit::after(1, &genesis)
    };

    let mut tx = pool.begin().await.unwrap();
    let refused = books::announce_in(&mut tx, user, &genesis, &fork.new_commit()).await;
    assert!(
        matches!(refused, Err(books::Error::Stale { .. })),
        "{refused:?}"
    );
    let refused = books::sync_in(&mut tx, user, DID, &fork.cid, &fork.rev).await;
    assert!(
        matches!(refused, Err(books::Error::Stale { .. })),
        "{refused:?}"
    );
    tx.commit().await.unwrap();
    assert_eq!(log_len(&pool).await, (0, 0));
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (c1.cid.clone(), c1.rev.clone(), genesis.clone())
    );

    // The commit the mirror does hold is announced: the old path's case.
    assert!(matches!(
        announce(&pool, user, &genesis, &c1).await,
        Announced::Commit(_)
    ));
}

#[tokio::test]
async fn a_commit_whose_since_is_not_its_base_is_refused() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    let elsewhere = brolly_atproto::tid::mint_after(&c1.rev);

    let mut tx = pool.begin().await.unwrap();
    let refused = books::announce_in(&mut tx, user, &elsewhere, &c1.new_commit()).await;
    assert!(
        matches!(refused, Err(books::Error::BaseMismatch { .. })),
        "{refused:?}"
    );
    tx.commit().await.unwrap();
    assert_eq!(log_len(&pool).await, (0, 0));
    assert_eq!(
        state::load(&pool, user).await.unwrap().unwrap().rev,
        genesis
    );
}

#[tokio::test]
async fn a_sync_is_one_row_at_its_head() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);

    let event = sync(&pool, user, &c1.cid, &c1.rev).await;
    assert_eq!(
        (
            event.did.as_str(),
            event.commit_cid.as_str(),
            event.rev.as_str()
        ),
        (DID, c1.cid.as_str(), c1.rev.as_str())
    );
    let (kind, seq): (String, i64) = sqlx::query_as("SELECT kind, seq FROM atproto_firehose")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((kind.as_str(), seq), ("sync", event.seq));
    assert_eq!(log_len(&pool).await, (1, 0), "one row, no ops");
    assert!(matches!(
        firehose::since(&pool, None, 10).await.unwrap().as_slice(),
        [firehose::Event::Sync(logged)] if *logged == event
    ));
}

#[tokio::test]
async fn a_sync_that_rolls_back_claims_nothing() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);

    let mut tx = pool.begin().await.unwrap();
    books::sync_in(&mut tx, user, DID, &c1.cid, &c1.rev)
        .await
        .unwrap();
    drop(tx);

    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (a_cid("commit0"), genesis.clone(), genesis)
    );
    assert_eq!(log_len(&pool).await, (0, 0));
}

/// Wait until some other session on this database is blocked on a lock:
/// the spawned transaction under test has reached the row it waits for.
async fn until_a_session_waits_on_a_lock(pool: &PgPool) {
    for _ in 0..200 {
        let (waiting,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no session ever waited on a lock");
}

/// Tx1 announces c1 and holds; tx2 announces c2 on c1 and waits on the
/// mirror row; tx1 commits or rolls back; then tx2 finishes.
async fn two_writers(
    commit_first: bool,
) -> (brolly_test_support::TestDb, PgPool, Uuid, Commit, Announced) {
    let (db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    let c2 = Commit::after(2, &c1.rev);
    let c2_rev = c2.rev.clone();

    let mut tx1 = pool.begin().await.unwrap();
    assert!(matches!(
        books::announce_in(&mut tx1, user, &genesis, &c1.new_commit())
            .await
            .unwrap(),
        Announced::Commit(_)
    ));

    let second = tokio::spawn({
        let pool = pool.clone();
        let base = c1.rev.clone();
        async move {
            let mut tx2 = pool.begin().await.unwrap();
            let announced = books::announce_in(&mut tx2, user, &base, &c2.new_commit())
                .await
                .unwrap();
            tx2.commit().await.unwrap();
            (announced, c2)
        }
    });
    until_a_session_waits_on_a_lock(&pool).await;
    assert!(!second.is_finished(), "tx2 waits on tx1's mirror row");

    if commit_first {
        tx1.commit().await.unwrap();
    } else {
        tx1.rollback().await.unwrap();
    }
    let (announced, c2) = second.await.unwrap();
    assert_eq!(c2.rev, c2_rev);
    (db, pool, user, c2, announced)
}

#[tokio::test]
async fn a_second_writer_waits_and_follows_the_first() {
    let (_db, pool, user, c2, announced) = two_writers(true).await;
    let Announced::Commit(event) = announced else {
        panic!("tx1's #commit landed: c2 follows the announced history");
    };
    assert_eq!(event.rev, c2.rev);
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (c2.cid.clone(), c2.rev.clone(), c2.rev.clone())
    );
    assert_eq!(log_len(&pool).await, (2, 2));
}

#[tokio::test]
async fn a_second_writer_after_a_rolled_back_first_is_a_sync() {
    // tx1's #commit rolled back, so nothing announced c1, and c2 (whose
    // since is c1) can't be a #commit a consumer could follow. c2's rev is
    // past the mirror and past what was announced, so it isn't stale: one
    // #sync at c2.
    let (_db, pool, user, c2, announced) = two_writers(false).await;
    let Announced::Sync(event) = announced else {
        panic!("tx1 rolled back: c2 is past a lost announcement");
    };
    assert_eq!(
        (event.commit_cid.as_str(), event.rev.as_str()),
        (c2.cid.as_str(), c2.rev.as_str())
    );
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (c2.cid.clone(), c2.rev.clone(), c2.rev.clone())
    );
    assert_eq!(log_len(&pool).await, (1, 0));
}

/// A member's deletion racing the books: tx A holds the member (clearing
/// their mark, and announcing in `announce_first` order or the other) while
/// `DELETE FROM users` waits; the delete then completes once A commits.
/// Before the books took the member's rows in the deletion's order, A's
/// second statement waited on the delete while the delete waited on A:
/// "deadlock detected".
///
/// With `dirty_cascades_first`, the deletion's cascade reaches
/// `atproto_dirty_repos` before `atproto_repos`. Postgres fires a delete's
/// cascades in trigger-name order, and the names carry OIDs, so the order
/// on a long-lived cluster is not the migrations' order.
async fn a_deletion_during_the_books(announce_first: bool, dirty_cascades_first: bool) {
    let (_db, pool) = fresh().await;
    if dirty_cascades_first {
        // Re-create the repo's foreign key: its trigger takes a newer OID
        // than the dirty table's, and sorts after it.
        sqlx::raw_sql(
            "ALTER TABLE atproto_repos DROP CONSTRAINT atproto_repos_user_id_fkey;
             ALTER TABLE atproto_repos ADD CONSTRAINT atproto_repos_user_id_fkey
               FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE;",
        )
        .execute(&pool)
        .await
        .unwrap();
    }
    let cascades: Vec<(String,)> = sqlx::query_as(
        "SELECT c.conrelid::regclass::text
           FROM pg_trigger t JOIN pg_constraint c ON c.oid = t.tgconstraint
          WHERE t.tgrelid = 'users'::regclass
            AND c.conrelid IN ('atproto_repos'::regclass, 'atproto_dirty_repos'::regclass)
            AND t.tgfoid = 'pg_catalog.\"RI_FKey_cascade_del\"'::regproc
          ORDER BY t.tgname",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let first = if dirty_cascades_first {
        "atproto_dirty_repos"
    } else {
        "atproto_repos"
    };
    assert_eq!(
        cascades.first().map(|(table,)| table.as_str()),
        Some(first),
        "the cascade order this case is about: {cascades:?}"
    );
    let (user, genesis) = a_repo(&pool).await;
    books::mark_dirty(&pool, user).await.unwrap();
    let c1 = Commit::after(1, &genesis);

    let mut tx = pool.begin().await.unwrap();
    if announce_first {
        books::sync_in(&mut tx, user, DID, &c1.cid, &c1.rev)
            .await
            .unwrap();
    } else {
        books::clear_dirty_in(&mut tx, user).await.unwrap();
    }

    let deletion = tokio::spawn({
        let pool = pool.clone();
        async move {
            sqlx::query("DELETE FROM users WHERE id = $1")
                .bind(user)
                .execute(&pool)
                .await
        }
    });
    until_a_session_waits_on_a_lock(&pool).await;
    assert!(!deletion.is_finished(), "the deletion waits on tx A");

    if announce_first {
        books::clear_dirty_in(&mut tx, user).await.unwrap();
    } else {
        books::sync_in(&mut tx, user, DID, &c1.cid, &c1.rev)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();

    let deleted = deletion.await.unwrap().expect("the deletion completes");
    assert_eq!(deleted.rows_affected(), 1);
    assert!(state::load(&pool, user).await.unwrap().is_none());
    assert!(books::dirty(&pool, 10).await.unwrap().is_empty());
    assert_eq!(log_len(&pool).await, (1, 0), "A's #sync landed");
}

#[tokio::test]
async fn clearing_then_syncing_does_not_deadlock_a_deletion() {
    a_deletion_during_the_books(false, false).await;
    a_deletion_during_the_books(false, true).await;
}

#[tokio::test]
async fn syncing_then_clearing_does_not_deadlock_a_deletion() {
    a_deletion_during_the_books(true, false).await;
    a_deletion_during_the_books(true, true).await;
}

#[tokio::test]
async fn an_announcement_that_rolls_back_claims_nothing() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    advance(&pool, user, &a_cid("commit0"), &c1).await;

    let mut tx = pool.begin().await.unwrap();
    books::announce_in(&mut tx, user, &genesis, &c1.new_commit())
        .await
        .unwrap();
    drop(tx);

    assert_eq!(
        state::load(&pool, user)
            .await
            .unwrap()
            .unwrap()
            .announced_rev,
        genesis
    );
    assert!(firehose::since(&pool, None, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn announcing_for_a_member_with_no_repo_is_an_error() {
    let (_db, pool) = fresh().await;
    let user = a_user(&pool, "alice").await;
    let genesis = Tid::new("3kaaaaaaaaaaa".into()).unwrap();
    let c1 = Commit::after(1, &genesis);
    let mut tx = pool.begin().await.unwrap();
    let refused = books::announce_in(&mut tx, user, &genesis, &c1.new_commit()).await;
    assert!(matches!(refused, Err(books::Error::NoRepo)), "{refused:?}");
    let refused = books::sync_in(&mut tx, user, DID, &c1.cid, &c1.rev).await;
    assert!(matches!(refused, Err(books::Error::NoRepo)), "{refused:?}");
}

#[tokio::test]
async fn the_dirty_marks_queue_oldest_first_and_clear() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let bob = a_user(&pool, "bob").await;

    books::mark_dirty(&pool, bob).await.unwrap();
    books::mark_dirty(&pool, alice).await.unwrap();
    // Pin the order rather than race the clock: alice's mark is older.
    sqlx::query(
        "UPDATE atproto_dirty_repos SET marked_at = marked_at - interval '1 minute'
          WHERE user_id = $1",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    let marked_at = |user: Uuid| {
        let pool = pool.clone();
        async move {
            let (at,): (time::OffsetDateTime,) =
                sqlx::query_as("SELECT marked_at FROM atproto_dirty_repos WHERE user_id = $1")
                    .bind(user)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            at
        }
    };
    let first = marked_at(alice).await;

    // Marking again is idempotent and keeps the first mark.
    books::mark_dirty(&pool, alice).await.unwrap();
    assert_eq!(marked_at(alice).await, first);

    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![alice, bob]);
    assert_eq!(books::dirty(&pool, 1).await.unwrap(), vec![alice]);

    books::clear_dirty(&pool, alice).await.unwrap();
    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![bob]);

    // In a transaction: gone only if it commits.
    let mut tx = pool.begin().await.unwrap();
    books::clear_dirty_in(&mut tx, bob).await.unwrap();
    drop(tx);
    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![bob]);
    let mut tx = pool.begin().await.unwrap();
    books::clear_dirty_in(&mut tx, bob).await.unwrap();
    tx.commit().await.unwrap();
    assert!(books::dirty(&pool, 10).await.unwrap().is_empty());

    // Clearing what is not marked is no error.
    books::clear_dirty(&pool, bob).await.unwrap();
}

#[tokio::test]
async fn a_requeued_mark_goes_to_the_back_of_the_queue() {
    // The recovery pass requeues a member whose repair failed, so members
    // that keep failing can't stay at the front and starve the rest.
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let bob = a_user(&pool, "bob").await;
    books::mark_dirty(&pool, alice).await.unwrap();
    books::mark_dirty(&pool, bob).await.unwrap();
    sqlx::query(
        "UPDATE atproto_dirty_repos SET marked_at = marked_at - interval '1 minute'
          WHERE user_id = $1",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![alice, bob]);

    books::requeue(&pool, alice).await.unwrap();
    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![bob, alice]);

    // Requeueing what is not marked marks nothing.
    books::clear_dirty(&pool, bob).await.unwrap();
    books::requeue(&pool, bob).await.unwrap();
    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![alice]);
}

#[tokio::test]
async fn a_deleted_members_mark_goes_with_them() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    books::mark_dirty(&pool, alice).await.unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    assert!(books::dirty(&pool, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn is_dirty_says_whether_a_member_is_marked() {
    let (_db, pool) = fresh().await;
    let (user, _) = a_repo(&pool).await;
    assert!(!books::is_dirty(&pool, user).await.unwrap());
    books::mark_dirty(&pool, user).await.unwrap();
    assert!(books::is_dirty(&pool, user).await.unwrap());
    books::clear_dirty(&pool, user).await.unwrap();
    assert!(!books::is_dirty(&pool, user).await.unwrap());
}
