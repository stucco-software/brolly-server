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
    // current head): an older head never moves the mirror or what was
    // announced backwards.
    sync(&pool, user, &c1.cid, &c1.rev).await;
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (c2.cid.clone(), c2.rev.clone(), c2.rev.clone())
    );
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
    assert!(
        books::announce_in(&mut tx, user, &genesis, &c1.new_commit())
            .await
            .is_err()
    );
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
