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

const R1: &str = "3kaaaaaaaaaab";
const R2: &str = "3kaaaaaaaaaac";
const R3: &str = "3kaaaaaaaaaad";
const R9: &str = "3kaaaaaaaaaaj";

/// A member and their repo's head, as the old binary wrote them.
async fn a_repo(pool: &PgPool, username: &str, did_plc: Option<&str>, rev: &str) -> Uuid {
    let id = db::create_user(pool, username, None, "correct-horse-battery", "member")
        .await
        .unwrap()
        .id;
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
    a_commit_row(&pool, alice_did, R1).await;
    a_commit_row(&pool, alice_did, R2).await;

    // bob, did:web, whose last announcement failed: the head is at R3, the
    // log's last commit for him at R1. An identity row after it is not an
    // announcement, and bobby's later commit is not bob's: the backfill
    // matches `did:web:{username}.` with the dot.
    let bob = a_repo(&pool, "bob", None, R3).await;
    a_commit_row(&pool, "did:web:bob.brolly.test", R1).await;
    sqlx::query("INSERT INTO atproto_firehose (kind, did) VALUES ('identity', $1)")
        .bind("did:web:bob.brolly.test")
        .execute(&pool)
        .await
        .unwrap();
    a_commit_row(&pool, "did:web:bobby.brolly.test", R9).await;

    // carol, never announced anything: her genesis is her starting value.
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
async fn the_backfill_survives_the_older_shapes_of_the_log() {
    // Shapes a deployed log can hold that the happy path does not: a member
    // with a did:plc whose log rows (pruned, or from before the PLC era)
    // name no commit under it; a did:web member whose derived event rev sits
    // past their derived head (the TID conversion raised only did:plc heads
    // to their events, 1, A); and a deleted member's rows, which cascade
    // nothing in the log.
    let (_db, pool) = pre_change_schema().await;

    // dan has a did:plc, and the log holds commits only under a did:web.
    let dan = a_repo(&pool, "dan", Some("did:plc:dddddddddddddddddddddddd"), R2).await;
    a_commit_row(&pool, "did:web:dan.brolly.test", R1).await;

    // erin's last event's derived rev is past her derived head. Nothing
    // announced can be past the head, so her books start at her head.
    let erin = a_repo(&pool, "erin", None, R2).await;
    a_commit_row(&pool, "did:web:erin.brolly.test", R1).await;
    a_commit_row(&pool, "did:web:erin.brolly.test", R3).await;

    // A member who left: their repo cascaded, their log rows did not.
    let gone = a_repo(&pool, "gone", None, R1).await;
    a_commit_row(&pool, "did:web:gone.brolly.test", R1).await;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(gone)
        .execute(&pool)
        .await
        .unwrap();

    MIGRATOR
        .run(&pool)
        .await
        .expect("the books migration applies");

    assert_eq!(books_of(&pool, dan).await, (R2.into(), R2.into(), false));
    assert_eq!(
        books_of(&pool, erin).await,
        (R2.into(), R2.into(), false),
        "announced_rev never starts past the head"
    );
    let (dirty,): (i64,) = sqlx::query_as("SELECT count(*) FROM atproto_dirty_repos")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(dirty, 0);

    // A second run at startup applies nothing and changes nothing.
    MIGRATOR.run(&pool).await.expect("a re-run is a no-op");
    assert_eq!(books_of(&pool, erin).await, (R2.into(), R2.into(), false));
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
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev, since_rev)
         VALUES ('sync', $1, 'bafyreicommit', '3kaaaaaaaaaac', '3kaaaaaaaaaab')",
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev) VALUES ('reset', $1, 'bafyreicommit', '3kaaaaaaaaaab')",
    ] {
        assert!(
            sqlx::query(refused).bind(did).execute(&pool).await.is_err(),
            "{refused}"
        );
    }

    // announced_rev is NOT NULL: an insert that forgets it is refused, and
    // genesis names it.
    let user = db::create_user(&pool, "dave", None, "correct-horse-battery", "member")
        .await
        .unwrap()
        .id;
    assert!(
        sqlx::query(
            "INSERT INTO atproto_repos (user_id, root_cid, rev) VALUES ($1, 'bafyreiroot', $2)"
        )
        .bind(user)
        .bind(R1)
        .execute(&pool)
        .await
        .is_err()
    );
    let genesis = atrium_api::types::string::Tid::new(R1.into()).unwrap();
    brolly_atproto::state::create(&pool, user, "bafyreiroot", &genesis)
        .await
        .unwrap();
    assert_eq!(books_of(&pool, user).await, (R1.into(), R1.into(), false));
}
