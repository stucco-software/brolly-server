//! Instance moderation (spec 2026-12-18, item 3): the reports queue, report
//! evidence, the hold a removed post moves into, restore, limits, the audit
//! log, the console, and what the member acted on is told. Every test runs
//! with the switch on unless it says off, named in its own harness.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use axum::http::StatusCode;
use serde_json::{Value, json};
use support::*;

/// Tier 1 on (reports can be filed) and moderation on.
async fn on_both() -> Harness {
    harness_with(true, true).await
}

/// Tier 1 on, moderation off: today's answers.
async fn moderation_off() -> Harness {
    harness_with(true, false).await
}

// --- Task 1.2: the migration ----------------------------------------------------

#[tokio::test]
async fn the_migration_adds_the_tables() {
    let h = on_both().await;
    for table in [
        "report_evidence",
        "moderation_actions",
        "account_limits",
    ] {
        let (count,): (i64,) = sqlx::query_as(&format!("SELECT count(*) FROM {table}"))
            .fetch_one(&h.db.pool)
            .await
            .unwrap_or_else(|e| panic!("{table}: {e}"));
        assert_eq!(count, 0);
    }
    let (count,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM reports WHERE resolution IS NULL AND resolved_by IS NULL AND evidence_purge_after IS NULL",
    )
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    assert_eq!(count, 0);
}

async fn raw_report(h: &Harness, reporter: &Member, target: &Member) -> uuid::Uuid {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO reports (id, reporter_id, target_id, target_actor, category) VALUES ($1, $2, $3, $4, 'spam')",
    )
    .bind(id)
    .bind(reporter.id)
    .bind(target.id)
    .bind(target.actor())
    .execute(&h.db.pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn a_resolution_without_a_time_is_refused() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = raw_report(&h, &alice, &bob).await;
    let refused = sqlx::query("UPDATE reports SET resolution = 'dismissed' WHERE id = $1")
        .bind(id)
        .execute(&h.db.pool)
        .await;
    assert!(refused.is_err(), "a resolution needs its time");
    let refused = sqlx::query("UPDATE reports SET resolved_at = now() WHERE id = $1")
        .bind(id)
        .execute(&h.db.pool)
        .await;
    assert!(refused.is_err(), "a time needs its resolution");
    sqlx::query("UPDATE reports SET resolved_at = now(), resolution = 'actioned' WHERE id = $1")
        .bind(id)
        .execute(&h.db.pool)
        .await
        .unwrap();
}

async fn raw_action(h: &Harness, action: &str, outcome: &str, reverses: Option<uuid::Uuid>) -> Result<uuid::Uuid, sqlx::Error> {
    let id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO moderation_actions (id, moderator_name, action, outcome, reverses) VALUES ($1, 'keeper', $2, $3, $4)",
    )
    .bind(id)
    .bind(action)
    .bind(outcome)
    .bind(reverses)
    .execute(&h.db.pool)
    .await
    .map(|_| id)
}

#[tokio::test]
async fn a_second_live_reversal_is_refused() {
    let h = on_both().await;
    let removal = raw_action(&h, "remove_post", "done", None).await.unwrap();
    // A failed restore doesn't count: a second attempt may follow it.
    raw_action(&h, "restore_post", "failed", Some(removal)).await.unwrap();
    raw_action(&h, "restore_post", "pending", Some(removal)).await.unwrap();
    assert!(
        raw_action(&h, "restore_post", "done", Some(removal)).await.is_err(),
        "one live reversal per action"
    );
}
