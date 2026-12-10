//! The cutover (stage 4c, H10) against a real Postgres: recorded once, from
//! the first start of Rollout 3, and kept.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_atproto::layout;
use brolly_identity::db::MIGRATOR;

#[tokio::test]
async fn the_cutover_is_recorded_once_and_kept() {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");

    assert_eq!(layout::cutover(&db.pool, 1_000).await.unwrap(), 1_000);
    assert_eq!(
        layout::cutover(&db.pool, 2_000).await.unwrap(),
        1_000,
        "a later start reads the first one's cutover"
    );
    let (rows,): (i64,) = sqlx::query_as("SELECT count(*) FROM atproto_layout")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    assert!(
        sqlx::query("INSERT INTO atproto_layout (singleton, cutover_ms) VALUES (FALSE, 3)")
            .execute(&db.pool)
            .await
            .is_err(),
        "one row, ever"
    );
}
