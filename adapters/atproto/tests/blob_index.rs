//! The record → blob index and the media cleanup queue's tables (stage 4d,
//! P7, P9), and the index's own SQL.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_identity::db::{self, MIGRATOR};
use sqlx::PgPool;
use uuid::Uuid;

async fn fresh() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");
    let pool = db.pool.clone();
    (db, pool)
}

async fn a_user(pool: &PgPool, username: &str) -> Uuid {
    db::create_user(pool, username, None, "correct-horse-battery", "member")
        .await
        .unwrap()
        .id
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_migrations_create_the_index_the_stamp_and_the_queue() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let digest = "a".repeat(64);

    sqlx::query(
        "INSERT INTO atproto_record_blobs (user_id, record_path, cid, rev) VALUES ($1, 'app.bsky.feed.post/3k', 'bafkrei', '3kaaaaaaaaaaa')",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO atproto_record_blob_heads (user_id, rev) VALUES ($1, '3kaaaaaaaaaaa')",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO media_cleanup (user_id, digest, due_at) VALUES ($1, $2, now())")
        .bind(alice)
        .bind(&digest)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO media_cutover (cutover_at) VALUES (now())")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO media_backfill (user_id) VALUES ($1)")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();

    // A digest that isn't 64 lowercase hex fails the CHECK.
    for bad in ["not-a-digest", &"A".repeat(64), &"a".repeat(63)] {
        let refused = sqlx::query(
            "INSERT INTO media_cleanup (user_id, digest, due_at) VALUES ($1, $2, now())",
        )
        .bind(alice)
        .bind(bad)
        .execute(&pool)
        .await;
        assert!(refused.is_err(), "{bad} was accepted");
    }
    // One cutover, ever.
    assert!(
        sqlx::query("INSERT INTO media_cutover (cutover_at) VALUES (now())")
            .execute(&pool)
            .await
            .is_err()
    );

    // Deleting the member empties every per-member table.
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    for table in [
        "atproto_record_blobs",
        "atproto_record_blob_heads",
        "media_cleanup",
        "media_backfill",
    ] {
        assert_eq!(count(&pool, table).await, 0, "{table}");
    }
}

#[tokio::test]
async fn cid_order_is_bytewise() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    for cid in ["a-lower", "B-upper"] {
        sqlx::query(
            "INSERT INTO atproto_record_blobs (user_id, record_path, cid, rev) VALUES ($1, 'c/r', $2, 'r')",
        )
        .bind(alice)
        .bind(cid)
        .execute(&pool)
        .await
        .unwrap();
    }
    let cids: Vec<String> = sqlx::query_scalar("SELECT cid FROM atproto_record_blobs ORDER BY cid")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(cids, ["B-upper", "a-lower"]);
}
