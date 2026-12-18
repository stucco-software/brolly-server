//! The Bluesky account items (spec 2026-12-18, T15): custom handles, chat
//! through the proxy, and clear answers for the account methods the
//! dashboard owns.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use support::*;

// --- Task 1.2: the migration ------------------------------------------------------

#[tokio::test]
async fn a_users_custom_handle_is_unique_case_insensitively() {
    let h = harness_switched(Switches::off()).await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    sqlx::query("UPDATE users SET atproto_handle = 'alice.example' WHERE id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let taken = sqlx::query("UPDATE users SET atproto_handle = 'ALICE.example' WHERE id = $1")
        .bind(bob.id)
        .execute(&h.db.pool)
        .await;
    assert!(taken.is_err(), "a second holder, in any case, is refused");
    // The pending reservation has its own uniqueness.
    sqlx::query("UPDATE users SET atproto_handle_pending = 'x.example' WHERE id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let raced = sqlx::query("UPDATE users SET atproto_handle_pending = 'X.EXAMPLE' WHERE id = $1")
        .bind(bob.id)
        .execute(&h.db.pool)
        .await;
    assert!(raced.is_err());
    // NULL is the default handle, and many hold it.
    let (nulls,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM users WHERE atproto_handle IS NULL")
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    assert_eq!(nulls, 1);
}
