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
    for table in ["report_evidence", "moderation_actions", "account_limits"] {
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

async fn raw_action(
    h: &Harness,
    action: &str,
    outcome: &str,
    reverses: Option<uuid::Uuid>,
) -> Result<uuid::Uuid, sqlx::Error> {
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
    raw_action(&h, "restore_post", "failed", Some(removal))
        .await
        .unwrap();
    raw_action(&h, "restore_post", "pending", Some(removal))
        .await
        .unwrap();
    assert!(
        raw_action(&h, "restore_post", "done", Some(removal))
            .await
            .is_err(),
        "one live reversal per action"
    );
}

// --- Task 1.3: moderation_db -----------------------------------------------------

use brolly_server::moderation_db::{self as mdb, ActionKind, NewAction, Outcome, Resolution};

fn days(n: i64) -> time::Duration {
    time::Duration::days(n)
}

async fn admin(h: &Harness, username: &str) -> Member {
    let m = member(h, username).await;
    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1")
        .bind(m.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    m
}

async fn user_of(h: &Harness, m: &Member) -> brolly_identity::db::User {
    brolly_identity::db::find_by_id(&h.db.pool, m.id)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn resolve_happens_once() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = raw_report(&h, &alice, &bob).await;
    let later = time::OffsetDateTime::now_utc() + days(180);
    let mut conn = h.db.pool.acquire().await.unwrap();
    assert!(
        mdb::resolve(&mut conn, id, Some(alice.id), Resolution::Dismissed, later)
            .await
            .unwrap()
    );
    assert!(
        !mdb::resolve(&mut conn, id, Some(alice.id), Resolution::Actioned, later)
            .await
            .unwrap()
    );
    let row = mdb::report(&h.db.pool, id).await.unwrap().unwrap();
    assert_eq!(row.resolution.as_deref(), Some("dismissed"));
    assert_eq!(row.resolver_name.as_deref(), Some("alice"));
    assert_eq!(mdb::count_open(&h.db.pool).await.unwrap(), 0);
}

#[tokio::test]
async fn purge_removes_only_past_evidence() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let due = raw_report(&h, &alice, &bob).await;
    let kept = raw_report(&h, &alice, &bob).await;
    let open = raw_report(&h, &alice, &bob).await;
    let mut conn = h.db.pool.acquire().await.unwrap();
    for id in [due, kept, open] {
        mdb::insert_evidence(
            &mut conn,
            id,
            "https://bob.brolly.test/~/notes/x",
            &json!({"content": "x"}),
        )
        .await
        .unwrap();
    }
    let now = time::OffsetDateTime::now_utc();
    mdb::resolve(&mut conn, due, None, Resolution::Actioned, now - days(1))
        .await
        .unwrap();
    mdb::resolve(&mut conn, kept, None, Resolution::Actioned, now + days(1))
        .await
        .unwrap();
    drop(conn);
    assert_eq!(mdb::purge_evidence(&h.db.pool, now, 100).await.unwrap(), 1);
    assert!(mdb::evidence(&h.db.pool, due).await.unwrap().is_empty());
    assert_eq!(mdb::evidence(&h.db.pool, kept).await.unwrap().len(), 1);
    assert_eq!(mdb::evidence(&h.db.pool, open).await.unwrap().len(), 1);
}

#[tokio::test]
async fn deleted_targets_get_a_purge_time() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = raw_report(&h, &alice, &bob).await;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(bob.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let at = time::OffsetDateTime::now_utc() + days(180);
    assert_eq!(
        mdb::set_purge_for_deleted_targets(&h.db.pool, at)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        mdb::set_purge_for_deleted_targets(&h.db.pool, at)
            .await
            .unwrap(),
        0,
        "once"
    );
    let row = mdb::report(&h.db.pool, id).await.unwrap().unwrap();
    assert!(row.resolved_at.is_none(), "it stays open");
    assert!(row.evidence_purge_after.is_some());
}

#[tokio::test]
async fn actions_page_newest_first_and_filter_by_member() {
    let h = on_both().await;
    let keeper = user_of(&h, &admin(&h, "keeper").await).await;
    let bob = user_of(&h, &member(&h, "bob").await).await;
    let carol = user_of(&h, &member(&h, "carol").await).await;
    let mut conn = h.db.pool.acquire().await.unwrap();
    let first = mdb::insert_action(
        &mut conn,
        &NewAction::by(&keeper, ActionKind::Limit, Some(&bob), "one"),
    )
    .await
    .unwrap();
    let second = mdb::insert_action(
        &mut conn,
        &NewAction::by(&keeper, ActionKind::Suspend, Some(&carol), "two"),
    )
    .await
    .unwrap();
    let third = mdb::insert_action(
        &mut conn,
        &NewAction::by(&keeper, ActionKind::Unlimit, Some(&bob), "three"),
    )
    .await
    .unwrap();
    drop(conn);
    let all: Vec<_> = mdb::actions(&h.db.pool, None, None, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.id)
        .collect();
    assert_eq!(all, vec![third, second, first]);
    let bobs: Vec<_> = mdb::actions(&h.db.pool, Some(bob.id), None, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.id)
        .collect();
    assert_eq!(bobs, vec![third, first]);
}

#[tokio::test]
async fn warnings_skip_reports_and_unfinished_actions() {
    let h = on_both().await;
    let keeper = user_of(&h, &admin(&h, "keeper").await).await;
    let bob = user_of(&h, &member(&h, "bob").await).await;
    let mut conn = h.db.pool.acquire().await.unwrap();
    let limit = mdb::insert_action(
        &mut conn,
        &NewAction::by(&keeper, ActionKind::Limit, Some(&bob), ""),
    )
    .await
    .unwrap();
    mdb::insert_action(
        &mut conn,
        &NewAction::by(&keeper, ActionKind::DismissReport, Some(&bob), ""),
    )
    .await
    .unwrap();
    mdb::insert_action(
        &mut conn,
        &NewAction::by(&keeper, ActionKind::ResolveReport, Some(&bob), ""),
    )
    .await
    .unwrap();
    for outcome in [Outcome::Pending, Outcome::Failed] {
        let mut new = NewAction::by(&keeper, ActionKind::RemovePost, Some(&bob), "");
        new.outcome = outcome;
        mdb::insert_action(&mut conn, &new).await.unwrap();
    }
    drop(conn);
    let warned: Vec<_> = mdb::warnings_for(&h.db.pool, bob.id, 50)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.id)
        .collect();
    assert_eq!(warned, vec![limit]);
}

#[tokio::test]
async fn limited_ids_reflects_limit_and_unlimit() {
    let h = on_both().await;
    let bob = member(&h, "bob").await;
    let mut conn = h.db.pool.acquire().await.unwrap();
    assert!(mdb::limit(&mut conn, bob.id, None).await.unwrap());
    assert!(!mdb::limit(&mut conn, bob.id, None).await.unwrap());
    drop(conn);
    assert_eq!(mdb::limited_ids(&h.db.pool).await.unwrap(), vec![bob.id]);
    assert!(mdb::is_limited(&h.db.pool, bob.id).await.unwrap());
    let mut conn = h.db.pool.acquire().await.unwrap();
    assert!(mdb::unlimit(&mut conn, bob.id).await.unwrap());
    drop(conn);
    assert!(mdb::limited_ids(&h.db.pool).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_action_survives_both_accounts_deletion() {
    let h = on_both().await;
    let keeper = user_of(&h, &admin(&h, "keeper").await).await;
    let bob = user_of(&h, &member(&h, "bob").await).await;
    let mut conn = h.db.pool.acquire().await.unwrap();
    let id = mdb::insert_action(
        &mut conn,
        &NewAction::by(&keeper, ActionKind::Suspend, Some(&bob), "spam"),
    )
    .await
    .unwrap();
    drop(conn);
    sqlx::query("DELETE FROM users WHERE id = ANY($1)")
        .bind(vec![keeper.id, bob.id])
        .execute(&h.db.pool)
        .await
        .unwrap();
    let row = mdb::action(&h.db.pool, id).await.unwrap().unwrap();
    assert_eq!((row.moderator_id, row.target_id), (None, None));
    assert_eq!(row.moderator_name, "keeper");
    assert_eq!(row.target_name.as_deref(), Some("bob"));
    assert_eq!(row.reason, "spam");
}

// --- Task 2.1: evidence at filing -------------------------------------------------

fn sid(status: &Value) -> String {
    status["id"].as_str().unwrap().to_string()
}

/// `by` reports `target` for `statuses` through the Mastodon API; the
/// report's id back.
async fn file_report(h: &Harness, by: &Member, target: &Member, statuses: &[&Value]) -> uuid::Uuid {
    let mut form = format!(
        "account_id={}&category=spam&comment=please+look",
        target.account_id()
    );
    for status in statuses {
        form.push_str(&format!("&status_ids[]={}", sid(status)));
    }
    let reply = post(h, "/api/v1/reports", &by.token, &form).await;
    assert_eq!(reply.status, StatusCode::OK, "report: {}", reply.body);
    reply.json()["id"].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn filing_captures_evidence() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=buy+my+stuff&visibility=public").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let evidence = mdb::evidence(&h.db.pool, report).await.unwrap();
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0].iri, iri_of(&status));
    assert!(
        evidence[0].object["content"]
            .as_str()
            .unwrap()
            .contains("buy my stuff")
    );
}

#[tokio::test]
async fn evidence_outlives_the_author_deleting_the_post() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=gone+soon&visibility=public").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let deleted = delete(
        &h,
        &format!("/api/v1/statuses/{}", sid(&status)),
        &bob.token,
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert!(record(&h, &bob, &iri_of(&status)).is_none());
    let evidence = mdb::evidence(&h.db.pool, report).await.unwrap();
    assert!(
        evidence[0].object["content"]
            .as_str()
            .unwrap()
            .contains("gone soon")
    );
}

#[tokio::test]
async fn with_moderation_off_no_evidence_is_captured() {
    let h = moderation_off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=hello&visibility=public").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    assert!(mdb::evidence(&h.db.pool, report).await.unwrap().is_empty());
    let (iris,): (Vec<String>,) = sqlx::query_as("SELECT status_iris FROM reports WHERE id = $1")
        .bind(report)
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(iris, vec![iri_of(&status)]);
}

// --- Task 2.2: resolution and the purge step ---------------------------------------

#[tokio::test]
async fn resolving_sets_the_purge_date_and_logs() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = raw_report(&h, &alice, &bob).await;
    let keeper_user = user_of(&h, &keeper).await;
    brolly_server::moderation::resolve_report(
        &h.state,
        &keeper_user,
        id,
        Resolution::Dismissed,
        "not spam",
    )
    .await
    .unwrap();
    let row = mdb::report(&h.db.pool, id).await.unwrap().unwrap();
    let purge = row.evidence_purge_after.unwrap();
    let expected = time::OffsetDateTime::now_utc() + days(180);
    assert!(
        (purge - expected).abs() < time::Duration::minutes(5),
        "{purge}"
    );
    let log = mdb::actions(&h.db.pool, None, None, 10).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].action, "dismiss_report");
    assert_eq!(log[0].reason, "not spam");
    assert_eq!(log[0].report_id, Some(id));
    assert_eq!(log[0].target_id, Some(bob.id));
    assert!(
        brolly_server::moderation::resolve_report(
            &h.state,
            &keeper_user,
            id,
            Resolution::Actioned,
            ""
        )
        .await
        .is_err(),
        "once"
    );
}

#[tokio::test]
async fn the_pass_purges_due_evidence() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = raw_report(&h, &alice, &bob).await;
    let mut conn = h.db.pool.acquire().await.unwrap();
    mdb::insert_evidence(
        &mut conn,
        id,
        "https://bob.brolly.test/~/notes/x",
        &json!({}),
    )
    .await
    .unwrap();
    let past = time::OffsetDateTime::now_utc() - days(1);
    mdb::resolve(&mut conn, id, None, Resolution::Actioned, past)
        .await
        .unwrap();
    drop(conn);
    let report = brolly_server::recovery::pass(&h.state).await;
    assert_eq!(report.evidence_purged, 1);
    assert!(mdb::evidence(&h.db.pool, id).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_pass_schedules_a_deleted_targets_evidence() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let id = raw_report(&h, &alice, &bob).await;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(bob.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let report = brolly_server::recovery::pass(&h.state).await;
    assert_eq!(report.evidence_scheduled, 1);
    let row = mdb::report(&h.db.pool, id).await.unwrap().unwrap();
    assert!(row.resolved_at.is_none());
    assert!(row.evidence_purge_after.is_some());
}
