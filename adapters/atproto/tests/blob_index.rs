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

// --- the index's SQL (stage 4d, P7) -----------------------------------------------

use atrium_api::types::string::Tid;
use brolly_atproto::blob::{cid_of, digest_of};
use brolly_atproto::blob_index::{self, IndexRow, Indexed};
use brolly_atproto::firehose::Action;
use brolly_atproto::repo::{Applied, AppliedOp};
use serde_json::json;

fn rev(n: u32) -> Tid {
    // Thirteen base32-sortable characters; the suffix orders them.
    let alphabet = b"234567abcdefghijklmnopqrstuvwxyz";
    let last = alphabet[n as usize % 32] as char;
    Tid::new(format!("3kaaaaaaaaaa{last}")).unwrap()
}

fn a_root() -> atrium_repo::Cid {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(b"root");
    let mh = atrium_repo::Multihash::wrap(atrium_repo::blockstore::SHA2_256, &digest).unwrap();
    atrium_repo::Cid::new_v1(atrium_repo::blockstore::DAG_CBOR, mh)
}

fn blob_cid(seed: u8) -> String {
    cid_of(&format!("{seed:02x}").repeat(32)).unwrap()
}

fn naming(cids: &[&str]) -> serde_json::Value {
    let images: Vec<_> = cids
        .iter()
        .map(|cid| {
            json!({"image": {"$type": "blob", "ref": {"$link": cid}, "mimeType": "image/png", "size": 10}, "alt": ""})
        })
        .collect();
    json!({"$type": "app.bsky.feed.post", "text": "x", "createdAt": "2026-12-16T00:00:00.000Z",
           "embed": {"$type": "app.bsky.embed.images", "images": images}})
}

fn op(path: &str, record: Option<serde_json::Value>) -> AppliedOp {
    AppliedOp {
        action: if record.is_some() {
            Action::Create
        } else {
            Action::Delete
        },
        path: path.to_string(),
        record_cid: None,
        prev_cid: None,
        record: record.map(|r| brolly_atproto::data_model::record_from_json(&r).unwrap()),
        status: None,
    }
}

fn applied(base: u32, at: u32, ops: Vec<AppliedOp>) -> Applied {
    Applied {
        commit: a_root(),
        rev: rev(at),
        since_rev: rev(base),
        prev_data: a_root(),
        ops,
    }
}

async fn stamp_at(pool: &PgPool, user: Uuid, at: u32) {
    let mut conn = pool.acquire().await.unwrap();
    blob_index::replace_in(&mut conn, user, rev(at).as_str(), &[])
        .await
        .unwrap();
}

async fn apply(pool: &PgPool, user: Uuid, base: u32, a: &Applied) -> Indexed {
    let mut conn = pool.acquire().await.unwrap();
    blob_index::apply_in(&mut conn, user, rev(base).as_str(), a)
        .await
        .unwrap()
}

#[tokio::test]
async fn apply_in_advances_only_from_the_base() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let x = blob_cid(1);
    let write = applied(1, 2, vec![op("app.bsky.feed.post/a", Some(naming(&[&x])))]);

    // Never built: behind, nothing written.
    assert_eq!(apply(&pool, alice, 1, &write).await, Indexed::Behind);
    assert_eq!(count(&pool, "atproto_record_blobs").await, 0);
    assert_eq!(blob_index::stamp(&pool, alice).await.unwrap(), None);

    stamp_at(&pool, alice, 1).await;
    assert_eq!(
        apply(&pool, alice, 1, &write).await,
        Indexed::Advanced {
            dereferenced: vec![]
        }
    );
    assert!(blob_index::is_referenced(&pool, alice, &x).await.unwrap());
    assert_eq!(
        blob_index::stamp(&pool, alice).await.unwrap().as_deref(),
        Some(rev(2).as_str())
    );
    // A write from a stale base is behind again.
    assert_eq!(apply(&pool, alice, 1, &write).await, Indexed::Behind);
}

#[tokio::test]
async fn apply_in_reports_a_cid_that_lost_its_last_row() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let x = blob_cid(1);
    stamp_at(&pool, alice, 1).await;
    apply(
        &pool,
        alice,
        1,
        &applied(
            1,
            2,
            vec![
                op("app.bsky.feed.post/a", Some(naming(&[&x]))),
                op("app.bsky.feed.post/b", Some(naming(&[&x]))),
            ],
        ),
    )
    .await;
    assert_eq!(
        apply(
            &pool,
            alice,
            2,
            &applied(2, 3, vec![op("app.bsky.feed.post/a", None)])
        )
        .await,
        Indexed::Advanced {
            dereferenced: vec![]
        }
    );
    assert_eq!(
        apply(
            &pool,
            alice,
            3,
            &applied(3, 4, vec![op("app.bsky.feed.post/b", None)])
        )
        .await,
        Indexed::Advanced {
            dereferenced: vec![digest_of(&x).unwrap()]
        }
    );
}

#[tokio::test]
async fn an_update_that_drops_a_blob_dereferences_it() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let (x, y) = (blob_cid(1), blob_cid(2));
    stamp_at(&pool, alice, 1).await;
    apply(
        &pool,
        alice,
        1,
        &applied(
            1,
            2,
            vec![op("app.bsky.feed.post/a", Some(naming(&[&x, &y])))],
        ),
    )
    .await;
    let mut update = op("app.bsky.feed.post/a", Some(naming(&[&y])));
    update.action = Action::Update;
    assert_eq!(
        apply(&pool, alice, 2, &applied(2, 3, vec![update])).await,
        Indexed::Advanced {
            dereferenced: vec![digest_of(&x).unwrap()]
        }
    );
    assert!(!blob_index::is_referenced(&pool, alice, &x).await.unwrap());
    assert!(blob_index::is_referenced(&pool, alice, &y).await.unwrap());
}

#[tokio::test]
async fn replace_in_reports_what_the_rebuild_dropped_and_stamps() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let (x, y) = (blob_cid(1), blob_cid(2));
    let row = |path: &str, cid: &str| IndexRow {
        record_path: path.into(),
        cid: cid.into(),
    };
    let mut conn = pool.acquire().await.unwrap();
    let dropped = blob_index::replace_in(
        &mut conn,
        alice,
        rev(1).as_str(),
        &[row("c/a", &x), row("c/b", &y)],
    )
    .await
    .unwrap();
    assert!(dropped.is_empty());
    let dropped = blob_index::replace_in(&mut conn, alice, rev(2).as_str(), &[row("c/b", &y)])
        .await
        .unwrap();
    drop(conn);
    assert_eq!(dropped, [digest_of(&x).unwrap()]);
    assert_eq!(
        blob_index::stamp(&pool, alice).await.unwrap().as_deref(),
        Some(rev(2).as_str())
    );
    let found = blob_index::referenced_any(&pool, alice, &[x.clone(), y.clone()])
        .await
        .unwrap();
    assert!(found.contains(&y) && !found.contains(&x));
}

#[tokio::test]
async fn list_pages_by_cid_with_a_cursor_and_filters_since() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let mut cids: Vec<String> = (1..=5).map(blob_cid).collect();
    cids.sort();
    // The first two at rev 1, the rest at rev 2.
    let mut conn = pool.acquire().await.unwrap();
    for (i, cid) in cids.iter().enumerate() {
        let at = if i < 2 { 1 } else { 2 };
        sqlx::query(
            "INSERT INTO atproto_record_blobs (user_id, record_path, cid, rev) VALUES ($1, $2, $3, $4)",
        )
        .bind(alice)
        .bind(format!("c/{i}"))
        .bind(cid)
        .bind(rev(at).as_str())
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    drop(conn);

    let mut pages = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let page = blob_index::list(&pool, alice, None, cursor.as_deref(), 2)
            .await
            .unwrap();
        pages.push(page.len());
        let Some(last) = page.last() else { break };
        cursor = Some(last.clone());
    }
    assert_eq!(pages, [2, 2, 1, 0]);

    let since = blob_index::list(&pool, alice, Some(rev(1).as_str()), None, 10)
        .await
        .unwrap();
    assert_eq!(since, cids[2..]);
}

#[tokio::test]
async fn stale_lists_members_whose_stamp_is_not_their_repos_rev() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let bob = a_user(&pool, "bob").await;
    let carol = a_user(&pool, "carol").await;
    for (user, at) in [(alice, 2), (bob, 2), (carol, 2)] {
        brolly_atproto::state::create(&pool, user, &a_root().to_string(), &rev(at))
            .await
            .unwrap();
    }
    // Alice exact, Bob behind, Carol never built but dirty.
    stamp_at(&pool, alice, 2).await;
    stamp_at(&pool, bob, 1).await;
    sqlx::query("INSERT INTO atproto_dirty_repos (user_id) VALUES ($1)")
        .bind(carol)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(blob_index::stale(&pool, 10).await.unwrap(), [bob]);
}
