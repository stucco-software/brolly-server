//! The profile pending table (one-profile spec, P4): the migration's heal
//! rows, and the bookkeeping the callers, `publish` and the pass keep.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use atrium_api::types::string::Tid;
use brolly_atproto::profile_pending::{self, Due};
use brolly_atproto::{books, state};
use brolly_identity::db::{self, MIGRATOR};
use sqlx::PgPool;
use uuid::Uuid;

/// Everything before this part's migration.
async fn pre_change_schema() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    let before = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version < 20261215000001)
                .cloned()
                .collect(),
        ),
        ignore_missing: MIGRATOR.ignore_missing,
        locking: MIGRATOR.locking,
        no_tx: MIGRATOR.no_tx,
    };
    before.run(&db.pool).await.expect("the old schema applies");
    let pool = db.pool.clone();
    (db, pool)
}

async fn fresh() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");
    let pool = db.pool.clone();
    (db, pool)
}

async fn a_user(pool: &PgPool, username: &str) -> Uuid {
    old_user(pool, username).await
}

/// A member row on an older schema: a raw insert, because `db::create_user`
/// returns every column today's `User` has, and an older schema lacks the
/// newer ones (`atproto_handle`, spec 2026-12-18 T15).
async fn old_user(pool: &PgPool, username: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO users (id, username, password_hash, role) VALUES ($1, $2, 'x', 'member') \
         RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(username)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A real CID, deterministic in the seed.
fn a_cid(seed: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(seed.as_bytes());
    let mh = atrium_repo::Multihash::wrap(atrium_repo::blockstore::SHA2_256, &digest).unwrap();
    atrium_repo::Cid::new_v1(atrium_repo::blockstore::DAG_CBOR, mh).to_string()
}

async fn with_a_repo(pool: &PgPool, username: &str) -> Uuid {
    let user = a_user(pool, username).await;
    let genesis = Tid::new("3kaaaaaaaaaaa".into()).unwrap();
    state::create(pool, user, &a_cid(username), &genesis)
        .await
        .unwrap();
    user
}

async fn rows(pool: &PgPool) -> Vec<(Uuid, bool)> {
    sqlx::query_as("SELECT user_id, heal FROM atproto_profile_pending ORDER BY user_id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_migration_marks_every_member_with_a_repo_for_the_heal() {
    let (_db, pool) = pre_change_schema().await;
    let alice = with_a_repo(&pool, "alice").await;
    let _bob = a_user(&pool, "bob").await; // no repo: signup didn't finish
    let carol = with_a_repo(&pool, "carol").await;

    MIGRATOR
        .run(&pool)
        .await
        .expect("the migration applies over rows");

    let mut expected = vec![(alice, true), (carol, true)];
    expected.sort();
    assert_eq!(rows(&pool).await, expected);
}

#[tokio::test]
async fn ensure_creates_a_row_once_and_says_so() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let created = profile_pending::ensure(&pool, alice).await.unwrap();
    assert!(created.is_some());
    assert_eq!(
        profile_pending::marked_at(&pool, alice).await.unwrap(),
        created
    );
    assert_eq!(
        profile_pending::ensure(&pool, alice).await.unwrap(),
        None,
        "already there"
    );
    assert_eq!(rows(&pool).await, vec![(alice, false)]);
}

#[tokio::test]
async fn mark_moves_marked_at_on_and_keeps_heal() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    sqlx::query("INSERT INTO atproto_profile_pending (user_id, heal) VALUES ($1, true)")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    let before = profile_pending::marked_at(&pool, alice)
        .await
        .unwrap()
        .unwrap();
    profile_pending::mark(&pool, alice).await.unwrap();
    let after = profile_pending::marked_at(&pool, alice)
        .await
        .unwrap()
        .unwrap();
    assert!(after > before);
    assert_eq!(rows(&pool).await, vec![(alice, true)]);

    let bob = a_user(&pool, "bob").await;
    profile_pending::mark(&pool, bob).await.unwrap();
    assert!(
        profile_pending::marked_at(&pool, bob)
            .await
            .unwrap()
            .is_some(),
        "mark inserts too"
    );
}

#[tokio::test]
async fn clearing_matches_only_the_mark_that_was_seen() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let seen = profile_pending::ensure(&pool, alice)
        .await
        .unwrap()
        .unwrap();
    profile_pending::mark(&pool, alice).await.unwrap(); // a later edit
    assert!(
        !profile_pending::clear_seen(&pool, alice, seen)
            .await
            .unwrap()
    );
    let now = profile_pending::marked_at(&pool, alice)
        .await
        .unwrap()
        .unwrap();
    assert!(
        profile_pending::clear_seen(&pool, alice, now)
            .await
            .unwrap()
    );
    assert_eq!(rows(&pool).await, vec![]);
}

#[tokio::test]
async fn a_caller_never_clears_a_heal_row_and_the_pass_does() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    sqlx::query("INSERT INTO atproto_profile_pending (user_id, heal) VALUES ($1, true)")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    let seen = profile_pending::marked_at(&pool, alice)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !profile_pending::clear_seen(&pool, alice, seen)
            .await
            .unwrap()
    );
    assert!(
        profile_pending::clear_healed(&pool, alice, seen)
            .await
            .unwrap()
    );
    assert_eq!(rows(&pool).await, vec![]);
}

#[tokio::test]
async fn delete_and_requeue() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let first = profile_pending::ensure(&pool, alice)
        .await
        .unwrap()
        .unwrap();
    profile_pending::requeue(&pool, alice).await.unwrap();
    assert!(
        profile_pending::marked_at(&pool, alice)
            .await
            .unwrap()
            .unwrap()
            > first
    );
    profile_pending::delete(&pool, alice).await.unwrap();
    profile_pending::delete(&pool, alice).await.unwrap(); // nothing there: no error
    assert_eq!(rows(&pool).await, vec![]);
}

#[tokio::test]
async fn due_is_oldest_first_and_skips_inactive_and_dirty_members() {
    let (_db, pool) = fresh().await;
    let alice = with_a_repo(&pool, "alice").await;
    let bob = with_a_repo(&pool, "bob").await;
    let carol = with_a_repo(&pool, "carol").await;
    let dave = with_a_repo(&pool, "dave").await;
    for member in [carol, alice, bob, dave] {
        profile_pending::mark(&pool, member).await.unwrap();
    }
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(bob)
        .execute(&pool)
        .await
        .unwrap();
    books::mark_dirty(&pool, dave).await.unwrap();

    assert_eq!(
        profile_pending::due(&pool, 50).await.unwrap(),
        vec![
            Due {
                user_id: carol,
                heal: false
            },
            Due {
                user_id: alice,
                heal: false
            },
        ]
    );
    assert_eq!(profile_pending::due(&pool, 1).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_row_goes_with_its_member() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    profile_pending::mark(&pool, alice).await.unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(rows(&pool).await, vec![]);
}
