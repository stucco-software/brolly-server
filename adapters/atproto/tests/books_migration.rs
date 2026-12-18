//! The books migration, against seeded rows (stage 4c, H1, H4).
//!
//! Its job: take the repos and the log as the old binary left them, give
//! every repo an `announced_rev` (its latest `#commit` in the log, or its
//! own rev where the log has none), mark dirty every repo whose last
//! announcement is behind its head, and widen the log to `#sync`. So the
//! test builds the old shape for real: everything before this migration,
//! then rows the old binary could have written, then the full migrator, as
//! a deploy runs it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_identity::db::{self, MIGRATOR};
use sqlx::PgPool;
use uuid::Uuid;

/// Everything before the books. The full migrator then applies the rest.
async fn pre_change_schema() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    let before = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version < 20261209000001)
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

const R1: &str = "3kaaaaaaaaaab";
const R2: &str = "3kaaaaaaaaaac";
const R3: &str = "3kaaaaaaaaaad";
const R9: &str = "3kaaaaaaaaaaj";
/// The zero TID: below every rev, so "nothing is known to be announced".
const ZERO: &str = "2222222222222";

/// A member and their repo's head, as the old binary's genesis wrote them:
/// one insert, so `created_at` and `updated_at` are one `now()`.
async fn a_repo(pool: &PgPool, username: &str, did_plc: Option<&str>, rev: &str) -> Uuid {
    let id = old_user(pool, username).await;
    sqlx::query("UPDATE users SET did_plc = $1 WHERE id = $2")
        .bind(did_plc)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO atproto_repos (user_id, root_cid, rev) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(format!("bafyreiroot{username}"))
        .bind(rev)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// The head moved since genesis, as `state::advance` leaves it: a later
/// `updated_at`.
async fn advanced(pool: &PgPool, user: Uuid) {
    sqlx::query(
        "UPDATE atproto_repos SET updated_at = created_at + interval '1 minute' WHERE user_id = $1",
    )
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

async fn a_commit_row(pool: &PgPool, did: &str, rev: &str) {
    sqlx::query(
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev)
         VALUES ('commit', $1, $2, $3)",
    )
    .bind(did)
    .bind(format!("bafyreicommit{rev}"))
    .bind(rev)
    .execute(pool)
    .await
    .unwrap();
}

async fn books_of(pool: &PgPool, user: Uuid) -> (String, String, bool) {
    let (rev, announced): (String, String) =
        sqlx::query_as("SELECT rev, announced_rev FROM atproto_repos WHERE user_id = $1")
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap();
    let (dirty,): (bool,) =
        sqlx::query_as("SELECT EXISTS (SELECT 1 FROM atproto_dirty_repos WHERE user_id = $1)")
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap();
    (rev, announced, dirty)
}

#[tokio::test]
async fn every_repo_gets_what_was_announced_and_a_gap_is_marked_dirty() {
    let (_db, pool) = pre_change_schema().await;

    // alice, did:plc, every commit announced.
    let alice_did = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";
    let alice = a_repo(&pool, "alice", Some(alice_did), R2).await;
    advanced(&pool, alice).await;
    a_commit_row(&pool, alice_did, R1).await;
    a_commit_row(&pool, alice_did, R2).await;

    // bob, did:web, whose last announcement failed: the head is at R3, the
    // log's last commit for him at R1. An identity row after it is not an
    // announcement, and bobby's later commit is not bob's: the match is the
    // DID's whole first host label.
    let bob = a_repo(&pool, "bob", None, R3).await;
    advanced(&pool, bob).await;
    a_commit_row(&pool, "did:web:bob.brolly.test", R1).await;
    sqlx::query("INSERT INTO atproto_firehose (kind, did) VALUES ('identity', $1)")
        .bind("did:web:bob.brolly.test")
        .execute(&pool)
        .await
        .unwrap();
    a_commit_row(&pool, "did:web:bobby.brolly.test", R9).await;

    // carol, still at genesis and never announced: genesis is her starting
    // value, since no event announces it.
    let carol = a_repo(&pool, "carol", None, R1).await;

    MIGRATOR
        .run(&pool)
        .await
        .expect("the books migration applies");

    assert_eq!(books_of(&pool, alice).await, (R2.into(), R2.into(), false));
    assert_eq!(
        books_of(&pool, bob).await,
        (R3.into(), R1.into(), true),
        "a trailing gap from before this part is the pass's to announce"
    );
    assert_eq!(books_of(&pool, carol).await, (R1.into(), R1.into(), false));

    // The relocation columns exist and say "not yet".
    let (unrelocated,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM atproto_repos
          WHERE relocated_at IS NULL AND relocation_attempted_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(unrelocated, 3);
}

#[tokio::test]
async fn the_backfill_never_errs_high_on_the_older_shapes_of_the_log() {
    // Where the log can't vouch for a head, the head is unannounced: that
    // costs one #sync at the head (Decision I), while a value too high would
    // hide an unannounced commit for good.
    let (_db, pool) = pre_change_schema().await;

    // dan has a did:plc, and the log holds commits for him only under his
    // did:web, from before the PLC era. They are his announcements: the last
    // is at R1, and his head moved on to R2 without one.
    let dan = a_repo(&pool, "dan", Some("did:plc:dddddddddddddddddddddddd"), R2).await;
    advanced(&pool, dan).await;
    a_commit_row(&pool, "did:web:dan.brolly.test", R1).await;

    // erin's last event's derived rev is past her derived head (the TID
    // conversion raised only did:plc heads to their events). That event
    // announced that head, so her books start at her head.
    let erin = a_repo(&pool, "erin", None, R2).await;
    advanced(&pool, erin).await;
    a_commit_row(&pool, "did:web:erin.brolly.test", R1).await;
    a_commit_row(&pool, "did:web:erin.brolly.test", R3).await;

    // frank's head moved past genesis, and the log holds nothing for him:
    // his first write's announcement failed, or the log was pruned.
    let frank = a_repo(&pool, "frank", Some("did:plc:ffffffffffffffffffffffff"), R2).await;
    advanced(&pool, frank).await;

    // gina is still at genesis, with nothing in the log: genesis is announced
    // by no event, so she is clean.
    let gina = a_repo(&pool, "gina", Some("did:plc:gggggggggggggggggggggggg"), R1).await;

    // A member who left: their repo cascaded, their did:web rows did not. A
    // newcomer with the same username, still at genesis, inherits only a
    // lower announced_rev: one #sync, never a hidden commit.
    let gone = a_repo(&pool, "gone", None, R1).await;
    a_commit_row(&pool, "did:web:gone.brolly.test", R1).await;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(gone)
        .execute(&pool)
        .await
        .unwrap();
    let newcomer = a_repo(&pool, "gone", Some("did:plc:nnnnnnnnnnnnnnnnnnnnnnnn"), R2).await;

    MIGRATOR
        .run(&pool)
        .await
        .expect("the books migration applies");

    assert_eq!(books_of(&pool, dan).await, (R2.into(), R1.into(), true));
    assert_eq!(
        books_of(&pool, erin).await,
        (R2.into(), R2.into(), false),
        "announced_rev never starts past the head"
    );
    assert_eq!(
        books_of(&pool, frank).await,
        (R2.into(), ZERO.into(), true),
        "a moved head the log can't vouch for is unannounced"
    );
    assert_eq!(books_of(&pool, gina).await, (R1.into(), R1.into(), false));
    assert_eq!(
        books_of(&pool, newcomer).await,
        (R2.into(), R1.into(), true)
    );
    let (dirty,): (i64,) = sqlx::query_as("SELECT count(*) FROM atproto_dirty_repos")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(dirty, 3);

    // The zero TID is a TID: whoever reads it back parses it.
    atrium_api::types::string::Tid::new(ZERO.into()).expect("the zero TID parses");

    // A second run at startup applies nothing and changes nothing.
    MIGRATOR.run(&pool).await.expect("a re-run is a no-op");
    assert_eq!(books_of(&pool, frank).await, (R2.into(), ZERO.into(), true));
}

#[tokio::test]
async fn the_log_takes_sync_rows_and_only_well_formed_ones() {
    let (_db, pool) = pre_change_schema().await;
    MIGRATOR.run(&pool).await.unwrap();
    let did = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";

    // A sync names the commit it lands on and that commit's rev.
    sqlx::query(
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev) VALUES ('sync', $1, 'bafyreicommit', $2)",
    )
    .bind(did)
    .bind(R1)
    .execute(&pool)
    .await
    .expect("a sync row");
    // Without its commit, or carrying a commit's pointers, it is refused.
    for refused in [
        "INSERT INTO atproto_firehose (kind, did, rev) VALUES ('sync', $1, '3kaaaaaaaaaab')",
        "INSERT INTO atproto_firehose (kind, did, commit_cid) VALUES ('sync', $1, 'bafyreicommit')",
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev, since_rev)
         VALUES ('sync', $1, 'bafyreicommit', '3kaaaaaaaaaac', '3kaaaaaaaaaab')",
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev, prev_cid)
         VALUES ('sync', $1, 'bafyreicommit', '3kaaaaaaaaaac', 'bafyreiprev')",
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev, prev_data)
         VALUES ('sync', $1, 'bafyreicommit', '3kaaaaaaaaaac', 'bafyreidata')",
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev) VALUES ('reset', $1, 'bafyreicommit', '3kaaaaaaaaaab')",
    ] {
        assert!(
            sqlx::query(refused).bind(did).execute(&pool).await.is_err(),
            "{refused}"
        );
    }

    // announced_rev is NOT NULL. An insert that forgets it (an older image's
    // genesis, after a rollback) gets the zero TID, so the repo reads as
    // unannounced and heals with one #sync; genesis names it.
    let older = db::create_user(&pool, "older", None, "correct-horse-battery", "member")
        .await
        .unwrap()
        .id;
    sqlx::query(
        "INSERT INTO atproto_repos (user_id, root_cid, rev) VALUES ($1, 'bafyreiroot', $2)",
    )
    .bind(older)
    .bind(R1)
    .execute(&pool)
    .await
    .expect("an older image's genesis still inserts");
    assert_eq!(
        books_of(&pool, older).await,
        (R1.into(), ZERO.into(), false)
    );
    assert!(
        sqlx::query("UPDATE atproto_repos SET announced_rev = NULL WHERE user_id = $1")
            .bind(older)
            .execute(&pool)
            .await
            .is_err(),
        "announced_rev is never null"
    );

    let user = db::create_user(&pool, "dave", None, "correct-horse-battery", "member")
        .await
        .unwrap()
        .id;
    let genesis = atrium_api::types::string::Tid::new(R1.into()).unwrap();
    brolly_atproto::state::create(&pool, user, "bafyreiroot", &genesis)
        .await
        .unwrap();
    assert_eq!(books_of(&pool, user).await, (R1.into(), R1.into(), false));
}

/// Everything through the books' first migration, as id.stucco.software
/// applied it: the full migrator then applies only what came after.
async fn first_books_schema() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    let through = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version <= 20261209000001)
                .cloned()
                .collect(),
        ),
        ignore_missing: MIGRATOR.ignore_missing,
        locking: MIGRATOR.locking,
        no_tx: MIGRATOR.no_tx,
    };
    through
        .run(&db.pool)
        .await
        .expect("the first books schema applies");
    let pool = db.pool.clone();
    (db, pool)
}

/// A member as the binary that ran 20261209000001 made them: genesis names
/// announced_rev (its own rev), and every later write moved the head and
/// appended to the log through firehose::record, which never touches it.
async fn a_repo_after_the_first_books(pool: &PgPool, username: &str, rev: &str) -> Uuid {
    let id = old_user(pool, username).await;
    sqlx::query(
        "INSERT INTO atproto_repos (user_id, root_cid, rev, announced_rev) VALUES ($1, $2, $3, $3)",
    )
    .bind(id)
    .bind(format!("bafyreiroot{username}"))
    .bind(rev)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn moved_to(pool: &PgPool, user: Uuid, rev: &str) {
    sqlx::query(
        "UPDATE atproto_repos SET rev = $2, updated_at = created_at + interval '1 minute'
          WHERE user_id = $1",
    )
    .bind(user)
    .bind(rev)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_database_that_ran_the_first_backfill_is_backfilled_again() {
    // id.stucco.software applied 20261209000001 as first written, whose
    // backfill read a head the log couldn't vouch for as announced, then ran
    // the old path on top of it. The follow-up migration redoes the backfill.
    let (_db, pool) = first_books_schema().await;

    // A first write past genesis whose announcement failed: no log row. The
    // first backfill (had it run on this row) called it announced.
    let lost = a_repo_after_the_first_books(&pool, "lost", R1).await;
    moved_to(&pool, lost, R2).await;

    // Two writes, both announced through the old path's firehose::record.
    let fine = a_repo_after_the_first_books(&pool, "fine", R1).await;
    moved_to(&pool, fine, R3).await;
    a_commit_row(&pool, "did:web:fine.brolly.test", R2).await;
    a_commit_row(&pool, "did:web:fine.brolly.test", R3).await;

    // One announced write, then one whose announcement failed.
    let gap = a_repo_after_the_first_books(&pool, "gap", R1).await;
    moved_to(&pool, gap, R3).await;
    a_commit_row(&pool, "did:web:gap.brolly.test", R2).await;

    // Still at genesis.
    let new = a_repo_after_the_first_books(&pool, "new", R1).await;

    MIGRATOR
        .run(&pool)
        .await
        .expect("the follow-up applies over the first books");

    assert_eq!(books_of(&pool, lost).await, (R2.into(), ZERO.into(), true));
    assert_eq!(books_of(&pool, fine).await, (R3.into(), R3.into(), false));
    assert_eq!(books_of(&pool, gap).await, (R3.into(), R2.into(), true));
    assert_eq!(books_of(&pool, new).await, (R1.into(), R1.into(), false));

    MIGRATOR.run(&pool).await.expect("a re-run is a no-op");
}
