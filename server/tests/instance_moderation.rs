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

// --- Task 3.1: the hold is owner-only -------------------------------------------

use axum::body::Body;
use axum::http::{Request, header};

const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0x0d, 0x49, 0x48, 0x44, 0x52, 0, 0, 0,
    1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0x1f, 0x15, 0xc4, 0x89,
];

/// A request to `owner`'s pod: anonymous, or as `viewer` with a Solid token
/// our issuer minted.
async fn pod_call(
    h: &Harness,
    owner: &Member,
    viewer: Option<&Member>,
    method: &str,
    path: &str,
    body: Option<(&str, Vec<u8>)>,
) -> Reply {
    let host = format!("{}.{BASE}", owner.username);
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, &host);
    if let Some(viewer) = viewer {
        let (authorization, proof) =
            solid_headers(h, &viewer.webid(), method, &format!("https://{host}{path}"));
        request = request
            .header(header::AUTHORIZATION, authorization)
            .header("dpop", proof);
    }
    let body = match body {
        Some((content_type, bytes)) => {
            request = request.header(header::CONTENT_TYPE, content_type);
            Body::from(bytes)
        }
        None => Body::empty(),
    };
    send(h, request.body(body).unwrap()).await
}

fn root_of(m: &Member) -> String {
    format!("https://{}.{BASE}/~/", m.username)
}

/// Mark `path` in `owner`'s pod held, as the instance's write would.
fn mark_held(h: &Harness, owner: &Member, path: &str) {
    let resource = format!("https://{}.{BASE}{path}", owner.username);
    let pod = h.stores.pod(owner.id).unwrap();
    pod.write(|w| {
        w.put(
            &format!("{resource}.meta"),
            brolly_store::resources::Content::Auxiliary(&brolly_solid::hold::mark(
                &resource,
                brolly_solid::hold::FOR_REMOVE_POST,
                &[(brolly_solid::hold::HELD_BY, "test")],
            )),
        )?;
        Ok(())
    })
    .unwrap();
}

/// Give `path` in `owner`'s pod a public-read ACL, as the owner might.
fn make_public(h: &Harness, owner: &Member, path: &str) {
    let resource = format!("https://{}.{BASE}{path}", owner.username);
    let pod = h.stores.pod(owner.id).unwrap();
    pod.write(|w| {
        w.put(
            &format!("{resource}.acl"),
            brolly_store::resources::Content::Auxiliary(&brolly_store::media::public_acl(
                &resource,
                &owner.webid(),
            )),
        )?;
        Ok(())
    })
    .unwrap();
}

/// A public Turtle document at `path` in `owner`'s pod, held or not.
async fn a_document(h: &Harness, owner: &Member, path: &str, held: bool) {
    let put = pod_call(
        h,
        owner,
        Some(owner),
        "PUT",
        path,
        Some((
            "text/turtle",
            b"<#it> <http://schema.org/name> \"held\" .".to_vec(),
        )),
    )
    .await;
    assert!(put.status.is_success(), "put: {} {}", put.status, put.body);
    make_public(h, owner, path);
    if held {
        mark_held(h, owner, path);
    }
}

const HELD_DOC: &str = "/~/moderation/held/notes/01J5ZP7WQC5V1TQ3M8BRFNV8HA";

#[tokio::test]
async fn held_resources_are_404_to_everyone_but_the_owner() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    // A public ACL the owner wrote doesn't open it.
    a_document(&h, &alice, HELD_DOC, true).await;
    for method in ["GET", "HEAD", "OPTIONS"] {
        let anonymous = pod_call(&h, &alice, None, method, HELD_DOC, None).await;
        assert_eq!(
            anonymous.status,
            StatusCode::NOT_FOUND,
            "anonymous {method}"
        );
        let other = pod_call(&h, &alice, Some(&bob), method, HELD_DOC, None).await;
        assert_eq!(
            other.status,
            StatusCode::NOT_FOUND,
            "another member {method}"
        );
    }
    for aux in [".acl", ".meta"] {
        let anonymous = pod_call(&h, &alice, None, "GET", &format!("{HELD_DOC}{aux}"), None).await;
        assert_eq!(anonymous.status, StatusCode::NOT_FOUND, "{aux}");
    }
    let delete = pod_call(&h, &alice, Some(&bob), "DELETE", HELD_DOC, None).await;
    assert_eq!(delete.status, StatusCode::NOT_FOUND);
    let owner = pod_call(&h, &alice, Some(&alice), "GET", HELD_DOC, None).await;
    assert_eq!(owner.status, StatusCode::OK);
}

#[tokio::test]
async fn the_owners_wac_allow_on_a_held_resource_has_no_public_modes() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    a_document(&h, &alice, HELD_DOC, true).await;
    let owner = pod_call(&h, &alice, Some(&alice), "GET", HELD_DOC, None).await;
    let allow = owner
        .headers
        .get("wac-allow")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(allow.contains("user=\""), "{allow}");
    assert!(!allow.contains("public=\"read"), "{allow}");
    // The same document unheld still says public read.
    a_document(&h, &alice, "/~/open/doc", false).await;
    let open = pod_call(&h, &alice, Some(&alice), "GET", "/~/open/doc", None).await;
    let allow = open.headers.get("wac-allow").unwrap().to_str().unwrap();
    assert!(allow.contains("public=\"read"), "{allow}");
}

#[tokio::test]
async fn the_owner_can_read_and_delete_held_posts() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    a_document(&h, &alice, HELD_DOC, true).await;
    let read = pod_call(&h, &alice, Some(&alice), "GET", HELD_DOC, None).await;
    assert_eq!(read.status, StatusCode::OK);
    assert!(read.body.contains("held"));
    let deleted = pod_call(&h, &alice, Some(&alice), "DELETE", HELD_DOC, None).await;
    assert!(
        deleted.status.is_success(),
        "{} {}",
        deleted.status,
        deleted.body
    );
}

#[tokio::test]
async fn an_unmarked_resource_in_a_members_own_held_folder_stays_public() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    a_document(&h, &alice, "/~/moderation/held/mine", false).await;
    let anonymous = pod_call(&h, &alice, None, "GET", "/~/moderation/held/mine", None).await;
    assert_eq!(anonymous.status, StatusCode::OK);
}

async fn profile_page(h: &Harness, owner: &Member) -> Reply {
    let request = Request::builder()
        .uri("/profile")
        .header(header::HOST, format!("{}.{BASE}", owner.username))
        .header(header::ACCEPT, "text/html")
        .body(Body::empty())
        .unwrap();
    send(h, request).await
}

#[tokio::test]
async fn a_held_image_is_not_eligible_as_a_profile_image_or_avatar() {
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    let path = "/~/moderation/held/media/01J5ZP7WQC5V1TQ3M8BRFNV8HA";
    let put = pod_call(
        &h,
        &alice,
        Some(&alice),
        "PUT",
        path,
        Some(("image/png", PNG.to_vec())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.body);
    make_public(&h, &alice, path);
    let target = format!("https://alice.{BASE}{path}");
    let pod = h.stores.pod(alice.id).unwrap();
    pod.write(|w| {
        w.insert(&[oxigraph::model::Quad::new(
            oxigraph::model::NamedNode::new_unchecked(alice.webid()),
            oxigraph::model::NamedNode::new_unchecked(brolly_domain::vocab::FOAF_DEPICTION),
            oxigraph::model::NamedNode::new_unchecked(&target),
            oxigraph::model::GraphName::NamedNode(oxigraph::model::NamedNode::new_unchecked(
                format!("https://alice.{BASE}/profile"),
            )),
        )])
    })
    .unwrap();
    // Unheld, public: the page shows it.
    assert!(profile_page(&h, &alice).await.body.contains(&target));
    mark_held(&h, &alice, path);
    assert!(
        !profile_page(&h, &alice).await.body.contains(&target),
        "a held image is no profile image"
    );
    // The avatar check, as the server calls it.
    let root = root_of(&alice);
    let read = pod.read_store();
    let held = |t: &str| brolly_solid::hold::is_held_iri(&read, &root, t);
    assert_eq!(
        brolly_atproto::profile::media_ref_unless(&read, &target, &root, &held),
        Err(brolly_atproto::profile::Ineligible::Held)
    );
}

#[tokio::test]
async fn with_moderation_off_nothing_is_refused() {
    let h = moderation_off().await;
    let alice = member(&h, "alice").await;
    a_document(&h, &alice, HELD_DOC, true).await;
    let anonymous = pod_call(&h, &alice, None, "GET", HELD_DOC, None).await;
    assert_eq!(anonymous.status, StatusCode::OK);
}

// --- Task 3.2: removing a note ----------------------------------------------------

use brolly_server::moderation::{self, ActionError};

/// Upload an image as `m`; its media id back.
/// A Mastodon upload: its API id and its path segment under `/~/media/`.
async fn upload(h: &Harness, m: &Member) -> (String, String) {
    let boundary = "----brollytest";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\n\
         Content-Type: image/png\r\n\r\nPNG-BYTES\r\n--{boundary}--\r\n"
    );
    let reply = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/api/v1/media")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {}", m.token))
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "upload: {}", reply.body);
    let json = reply.json();
    let url = json["url"].as_str().unwrap();
    (
        json["id"].as_str().unwrap().to_string(),
        url.rsplit('/').next().unwrap().to_string(),
    )
}

fn note_id_of(status: &Value) -> String {
    iri_of(status).rsplit('/').next().unwrap().to_string()
}

fn held_note(m: &Member, status: &Value) -> String {
    format!("{}moderation/held/notes/{}", root_of(m), note_id_of(status))
}

fn meta_literal(h: &Harness, m: &Member, resource: &str, predicate: &str) -> Option<String> {
    let pod = h.stores.pod(m.id).unwrap();
    brolly_solid::hold::literal(&pod.read_store(), resource, predicate)
}

fn exists_in_pod(h: &Harness, m: &Member, resource: &str) -> bool {
    use brolly_store::resources::PodRead;
    let pod = h.stores.pod(m.id).unwrap();
    pod.read_store().meta(resource).unwrap().is_some()
}

/// `keeper` removes `iri` from `m`, as the console does.
async fn remove(
    h: &Harness,
    keeper: &Member,
    m: &Member,
    iri: &str,
) -> Result<moderation::Removed, ActionError> {
    let keeper = user_of(h, keeper).await;
    let target = user_of(h, m).await;
    moderation::remove_post(&h.state, &keeper, Some(&target), iri, "rule 1", None).await
}

async fn public_ids(h: &Harness) -> Vec<String> {
    get(h, "/api/v1/timelines/public", None).await.ids()
}

#[tokio::test]
async fn removing_a_note_holds_it_and_its_carrier_and_unpublishes_it() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=rule+breaking&visibility=public").await;
    assert!(public_ids(&h).await.contains(&sid(&status)));
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();

    let held = held_note(&bob, &status);
    assert!(exists_in_pod(&h, &bob, &held));
    assert_eq!(
        meta_literal(&h, &bob, &held, brolly_solid::hold::HELD_BY),
        Some(removed.action_id.to_string())
    );
    assert_eq!(
        meta_literal(&h, &bob, &held, brolly_solid::hold::HELD_FROM),
        Some(iri_of(&status))
    );
    // The carrier, with its received time.
    let pod = h.stores.pod(bob.id).unwrap();
    let held_activities: Vec<String> = {
        use brolly_store::resources::PodRead;
        let read = pod.read_store();
        read.quads_for_pattern(
            None,
            Some(
                oxigraph::model::NamedNode::new_unchecked(brolly_solid::hold::HELD_RECEIVED)
                    .as_ref(),
            ),
            None,
            None,
        )
        .filter_map(Result::ok)
        .map(|q| q.subject.to_string())
        .collect()
    };
    assert_eq!(
        held_activities.len(),
        1,
        "the carrier is held with heldReceived"
    );
    assert!(held_activities[0].contains("/moderation/held/activities/"));

    for token in [Some(bob.token.as_str()), Some(alice.token.as_str()), None] {
        let reply = get(&h, &format!("/api/v1/statuses/{}", sid(&status)), token).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }
    assert!(!public_ids(&h).await.contains(&sid(&status)));
    let row = mdb::action(&h.db.pool, removed.action_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.outcome, "done");
    assert_eq!(row.held_iri.as_deref(), Some(held.as_str()));
}

#[tokio::test]
async fn a_follower_loses_the_removed_note() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let status = post_status(&h, &bob, "status=to+my+followers&visibility=private").await;
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token)).await;
    assert!(home.ids().contains(&sid(&status)));
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token)).await;
    assert!(!home.ids().contains(&sid(&status)));
}

#[tokio::test]
async fn the_removed_note_leaves_account_statuses() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=mine&visibility=public").await;
    let uri = format!("/api/v1/accounts/{}/statuses", bob.account_id());
    assert!(
        get(&h, &uri, Some(&bob.token))
            .await
            .ids()
            .contains(&sid(&status))
    );
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    assert!(
        !get(&h, &uri, Some(&bob.token))
            .await
            .ids()
            .contains(&sid(&status))
    );
}

/// Strip a note's carrier from the outbox, as a note a Solid client wrote
/// straight into `/~/notes/` would have none.
fn strip_carrier(h: &Harness, m: &Member, note: &str) {
    let pod = h.stores.pod(m.id).unwrap();
    let outbox = m.outbox();
    pod.write(|w| {
        for carrier in brolly_store::collection::members(&*w, &outbox) {
            let carries = brolly_store::collection::read_record(&*w, &carrier)
                .is_some_and(|a| a["object"]["id"].as_str() == Some(note));
            if carries {
                brolly_activitypub::inbox::remove(w, &outbox, &carrier)
                    .map_err(|e| brolly_store::StoreError::Backend(e.to_string()))?;
            }
        }
        Ok(())
    })
    .unwrap();
}

#[tokio::test]
async fn a_carrierless_note_is_removed_directly() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=no+carrier&visibility=public").await;
    strip_carrier(&h, &bob, &iri_of(&status));
    assert!(record(&h, &bob, &iri_of(&status)).is_some());
    assert!(public_ids(&h).await.contains(&sid(&status)));
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    assert!(record(&h, &bob, &iri_of(&status)).is_none());
    assert!(!public_ids(&h).await.contains(&sid(&status)));
    assert!(exists_in_pod(&h, &bob, &held_note(&bob, &status)));
}

#[tokio::test]
async fn the_attachment_is_copied_then_the_original_goes_with_the_delete() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let (media, slug) = upload(&h, &bob).await;
    let status = post_status(
        &h,
        &bob,
        &format!("status=look&visibility=public&media_ids[]={media}"),
    )
    .await;
    let url = format!("{}media/{slug}", root_of(&bob));
    assert!(exists_in_pod(&h, &bob, &url));
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    assert!(
        !exists_in_pod(&h, &bob, &url),
        "the Delete took the composer's media"
    );
    let held = format!("{}moderation/held/media/{slug}", root_of(&bob));
    assert!(exists_in_pod(&h, &bob, &held));
    assert_eq!(
        meta_literal(&h, &bob, &held, brolly_solid::hold::HELD_FROM),
        Some(url)
    );
    // The bytes are still there, by the held copy.
    let read = pod_call(
        &h,
        &bob,
        Some(&bob),
        "GET",
        &held.replace(&format!("https://bob.{BASE}"), ""),
        None,
    )
    .await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body, "PNG-BYTES");
}

#[tokio::test]
async fn removing_twice_is_already_removed() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=once&visibility=public").await;
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    match remove(&h, &keeper, &bob, &iri_of(&status)).await {
        Err(ActionError::Refused(why)) => assert_eq!(why, "already removed"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn removing_an_author_deleted_note_is_deleted_by_the_author() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=gone&visibility=public").await;
    delete(
        &h,
        &format!("/api/v1/statuses/{}", sid(&status)),
        &bob.token,
    )
    .await;
    match remove(&h, &keeper, &bob, &iri_of(&status)).await {
        Err(ActionError::Refused(why)) => assert_eq!(why, "deleted by the author"),
        other => panic!("{other:?}"),
    }
}

async fn suspend(h: &Harness, m: &Member) {
    let user = user_of(h, m).await;
    brolly_server::provision::disable_account(&h.db.pool, &h.state.commits, &user)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_suspended_authors_note_can_be_removed() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=before+suspension&visibility=public").await;
    suspend(&h, &bob).await;
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    assert!(record(&h, &bob, &iri_of(&status)).is_none());
    assert!(exists_in_pod(&h, &bob, &held_note(&bob, &status)));
}

#[tokio::test]
async fn a_long_error_is_stored_without_breaking_the_reason_check() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let (media, slug) = upload(&h, &bob).await;
    let status = post_status(
        &h,
        &bob,
        &format!("status=x&visibility=public&media_ids[]={media}"),
    )
    .await;
    let detail = "e".repeat(5000);
    moderation::seam::refuse_delete(bob.id, &detail);
    let failed = remove(&h, &keeper, &bob, &iri_of(&status)).await;
    moderation::seam::allow_delete(bob.id);
    match failed {
        Err(ActionError::Failed(why)) => assert_eq!(why, moderation::REMOVAL_FAILED),
        other => panic!("{other:?}"),
    }
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 10)
        .await
        .unwrap();
    assert_eq!(log[0].outcome, "failed");
    assert_eq!(log[0].error.as_deref().map(str::len), Some(5000));
    // The hold stays; the live post keeps its media.
    assert!(exists_in_pod(&h, &bob, &held_note(&bob, &status)));
    assert!(record(&h, &bob, &iri_of(&status)).is_some());
    assert!(exists_in_pod(
        &h,
        &bob,
        &format!("{}media/{slug}", root_of(&bob))
    ));
    // A retry finds the held copy and completes.
    let retried = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    assert!(record(&h, &bob, &iri_of(&status)).is_none());
    assert_eq!(
        meta_literal(
            &h,
            &bob,
            &held_note(&bob, &status),
            brolly_solid::hold::HELD_BY
        ),
        Some(retried.action_id.to_string())
    );
}

// --- Task 3.3: removing a record ----------------------------------------------------

/// A member with a full identity — a DID, a signing key, a repo at genesis
/// and the layout — as signup provisions one, plus a Mastodon token and a
/// session cookie.
async fn repo_member(h: &Harness, username: &str) -> (Member, String) {
    let (user, _) = brolly_server::provision::account(
        &h.db.pool,
        &h.stores,
        username,
        None,
        "correct-horse-battery",
        "member",
        BASE,
        None,
        h.state.media_sync,
    )
    .await
    .expect("provision");
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Phanpy",
        &["https://app.example/cb".into()],
        "read write follow push",
        None,
    )
    .await
    .unwrap();
    let token = brolly_mastodon::oauth::issue_token(
        &h.db.pool,
        &app.app.client_id,
        user.id,
        "read write follow push",
    )
    .await
    .unwrap();
    let session =
        brolly_identity::db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
            .await
            .unwrap();
    (
        Member {
            id: user.id,
            username: username.to_string(),
            token,
        },
        format!("{}={session}", brolly_identity::extract::SESSION_COOKIE),
    )
}

async fn xrpc_post(h: &Harness, cookie: &str, method: &str, body: &Value) -> Reply {
    send(
        h,
        Request::builder()
            .method("POST")
            .uri(format!("/xrpc/{method}"))
            .header(header::HOST, BASE)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
    )
    .await
}

const POST_NSID: &str = "app.bsky.feed.post";

fn a_post(text: &str) -> Value {
    json!({"$type": POST_NSID, "text": text, "createdAt": "2026-12-17T12:00:00.000Z"})
}

async fn create_record(h: &Harness, cookie: &str, rkey: &str, record: Value) {
    let reply = xrpc_post(
        h,
        cookie,
        "com.atproto.repo.createRecord",
        &json!({"collection": POST_NSID, "rkey": rkey, "record": record}),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "create: {}", reply.body);
}

async fn did_of(h: &Harness, m: &Member) -> String {
    user_of(h, m).await.did_plc.unwrap()
}

async fn get_record(h: &Harness, m: &Member, rkey: &str) -> Reply {
    let did = did_of(h, m).await;
    get(
        h,
        &format!("/xrpc/com.atproto.repo.getRecord?repo={did}&collection={POST_NSID}&rkey={rkey}"),
        None,
    )
    .await
}

fn record_iri(m: &Member, rkey: &str) -> String {
    format!("{}at/{POST_NSID}/{rkey}", root_of(m))
}

fn held_record(m: &Member, rkey: &str) -> String {
    format!("{}moderation/held/at/{POST_NSID}/{rkey}", root_of(m))
}

const RKEY: &str = "3lbbbbbbbbbbb";

async fn commit_ops(h: &Harness) -> Vec<brolly_atproto::firehose::Op> {
    brolly_atproto::firehose::since(&h.db.pool, None, 1000)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|event| match event {
            brolly_atproto::firehose::Event::Commit(commit) => Some(commit.ops),
            _ => None,
        })
        .flatten()
        .collect()
}

#[tokio::test]
async fn removing_a_record_deletes_it_from_the_repo() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    create_record(&h, &cookie, RKEY, a_post("unique-text-to-remove")).await;
    assert_eq!(get_record(&h, &bob, RKEY).await.status, StatusCode::OK);
    let at_uri = format!("at://{}/{POST_NSID}/{RKEY}", did_of(&h, &bob).await);
    remove(&h, &keeper, &bob, &at_uri).await.unwrap();

    let gone = get_record(&h, &bob, RKEY).await;
    assert_ne!(gone.status, StatusCode::OK, "{}", gone.body);
    let did = did_of(&h, &bob).await;
    let car = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getRepo?did={did}"),
        None,
    )
    .await;
    assert_eq!(car.status, StatusCode::OK);
    assert!(!car.body.contains("unique-text-to-remove"));
    let ops = commit_ops(&h).await;
    let last = ops.last().unwrap();
    assert_eq!(last.action, brolly_atproto::firehose::Action::Delete);
    assert_eq!(last.path, format!("{POST_NSID}/{RKEY}"));
    assert!(exists_in_pod(&h, &bob, &held_record(&bob, RKEY)));
    let pod = h.stores.pod(bob.id).unwrap();
    assert!(brolly_atproto::ingest::read(&pod.read_store(), &record_iri(&bob, RKEY)).is_none());
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &held_record(&bob, RKEY)).unwrap()["text"],
        "unique-text-to-remove"
    );
}

async fn upload_blob(h: &Harness, cookie: &str) -> Value {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.extend(std::iter::repeat_n(7u8, 120));
    let reply = send(
        h,
        Request::builder()
            .method("POST")
            .uri("/xrpc/com.atproto.repo.uploadBlob")
            .header(header::HOST, BASE)
            .header(header::COOKIE, cookie)
            .header(header::CONTENT_TYPE, "image/png")
            .body(Body::from(bytes))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "uploadBlob: {}", reply.body);
    reply.json()["blob"].clone()
}

fn with_image(text: &str, blob: &Value) -> Value {
    let mut post = a_post(text);
    post["embed"] = json!({
        "$type": "app.bsky.embed.images",
        "images": [{"image": blob, "alt": ""}],
    });
    post
}

#[tokio::test]
async fn with_media_sync_the_sole_blob_404s() {
    let h = on_both().await;
    if !h.state.media_sync {
        return;
    }
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    let blob = upload_blob(&h, &cookie).await;
    create_record(&h, &cookie, RKEY, with_image("a picture", &blob)).await;
    let did = did_of(&h, &bob).await;
    let cid = blob["ref"]["$link"].as_str().unwrap();
    let uri = format!("/xrpc/com.atproto.sync.getBlob?did={did}&cid={cid}");
    assert_eq!(get(&h, &uri, None).await.status, StatusCode::OK);
    remove(&h, &keeper, &bob, &record_iri(&bob, RKEY))
        .await
        .unwrap();
    // The reference's answer for a blob no record names: 400 BlobNotFound.
    let gone = get(&h, &uri, None).await;
    assert_ne!(gone.status, StatusCode::OK);
    assert!(gone.body.contains("BlobNotFound"), "{}", gone.body);
}

#[tokio::test]
async fn without_media_sync_removal_never_consults_the_index() {
    let base = on_both().await;
    let state = brolly_server::AppState {
        media_sync: false,
        ..base.state.clone()
    };
    let h = Harness {
        router: brolly_server::app(state.clone(), "server/static"),
        state,
        db: brolly_test_support::TestDb {
            url: base.db.url.clone(),
            pool: base.db.pool.clone(),
        },
        dir: std::sync::Arc::clone(&base.dir),
        stores: std::sync::Arc::clone(&base.stores),
    };
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    // A file in /~/media/ the record names, put there by the owner.
    let put = pod_call(
        &h,
        &bob,
        Some(&bob),
        "PUT",
        "/~/media/picture",
        Some(("image/png", PNG.to_vec())),
    )
    .await;
    assert!(put.status.is_success(), "{}", put.body);
    let digest = {
        use brolly_store::resources::PodRead;
        let pod = h.stores.pod(bob.id).unwrap();
        pod.read_store()
            .meta(&format!("{}media/picture", root_of(&bob)))
            .unwrap()
            .unwrap()
            .blob
            .unwrap()
            .digest
    };
    let cid = brolly_atproto::blob::cid_of(&digest).unwrap();
    let blob =
        json!({"$type": "blob", "ref": {"$link": cid}, "mimeType": "image/png", "size": PNG.len()});
    create_record(&h, &cookie, RKEY, with_image("a picture", &blob)).await;
    remove(&h, &keeper, &bob, &record_iri(&bob, RKEY))
        .await
        .unwrap();
    assert_ne!(get_record(&h, &bob, RKEY).await.status, StatusCode::OK);
    assert!(
        exists_in_pod(&h, &bob, &format!("{}media/picture", root_of(&bob))),
        "with media off nothing reads the index, and the original stays"
    );
    assert!(exists_in_pod(
        &h,
        &bob,
        &format!("{}moderation/held/media/picture", root_of(&bob))
    ));
}

#[tokio::test]
async fn media_cleanup_never_deletes_held_media() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let (media, slug) = upload(&h, &bob).await;
    let status = post_status(
        &h,
        &bob,
        &format!("status=x&visibility=public&media_ids[]={media}"),
    )
    .await;
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    let held = format!("{}moderation/held/media/{slug}", root_of(&bob));
    // Held media carries only the held predicates: nothing the cleanup reads.
    let pod = h.stores.pod(bob.id).unwrap();
    assert_eq!(
        brolly_store::media::mark(&pod.read_store(), &held).unwrap(),
        None
    );
    assert!(!brolly_store::media::in_media(&root_of(&bob), &held));
    if h.state.media_sync {
        brolly_server::media::cleanup_step(&h.state, time::OffsetDateTime::now_utc() + days(30))
            .await;
    }
    assert!(exists_in_pod(&h, &bob, &held));
}

#[tokio::test]
async fn a_failed_record_delete_keeps_the_hold_and_the_live_media_and_retries() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    create_record(&h, &cookie, RKEY, a_post("still public")).await;
    moderation::seam::refuse_delete(bob.id, "the commit was refused");
    let failed = remove(&h, &keeper, &bob, &record_iri(&bob, RKEY)).await;
    moderation::seam::allow_delete(bob.id);
    assert!(matches!(failed, Err(ActionError::Failed(_))), "{failed:?}");
    assert_eq!(
        get_record(&h, &bob, RKEY).await.status,
        StatusCode::OK,
        "still public"
    );
    assert!(exists_in_pod(&h, &bob, &held_record(&bob, RKEY)));
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 10)
        .await
        .unwrap();
    assert_eq!(log[0].outcome, "failed");
    remove(&h, &keeper, &bob, &record_iri(&bob, RKEY))
        .await
        .unwrap();
    assert_ne!(get_record(&h, &bob, RKEY).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_removal_deletes_the_version_it_held_when_an_edit_lands_in_between() {
    // 4c-b Task 1.0: the member lock is released between the hold and the
    // delete. An edit landing there makes the delete's swapRecord fail; the
    // hold is redone from the edited record, and the held copy is the
    // version that was deleted.
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    create_record(&h, &cookie, RKEY, a_post("the first words")).await;
    let (router, edit_cookie) = (h.router.clone(), cookie.clone());
    moderation::seam::between_hold_and_delete(bob.id, 1, move || {
        let (router, cookie) = (router.clone(), edit_cookie.clone());
        async move {
            use tower::ServiceExt;
            let response = router
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/xrpc/com.atproto.repo.putRecord")
                        .header(header::HOST, BASE)
                        .header(header::COOKIE, cookie)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(
                            json!({
                                "collection": POST_NSID,
                                "rkey": RKEY,
                                "record": a_post("the edited words"),
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "the edit lands");
        }
    });
    remove(&h, &keeper, &bob, &record_iri(&bob, RKEY))
        .await
        .unwrap();
    assert_ne!(get_record(&h, &bob, RKEY).await.status, StatusCode::OK);
    let pod = h.stores.pod(bob.id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &held_record(&bob, RKEY)).unwrap()["text"],
        "the edited words",
        "the held copy is the version deleted"
    );
    let ops = commit_ops(&h).await;
    let last = ops.last().unwrap();
    assert_eq!(last.action, brolly_atproto::firehose::Action::Delete);
}

#[tokio::test]
async fn a_suspended_authors_record_can_be_removed() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    create_record(&h, &cookie, RKEY, a_post("before suspension")).await;
    suspend(&h, &bob).await;
    remove(&h, &keeper, &bob, &record_iri(&bob, RKEY))
        .await
        .unwrap();
    let pod = h.stores.pod(bob.id).unwrap();
    assert!(brolly_atproto::ingest::read(&pod.read_store(), &record_iri(&bob, RKEY)).is_none());
    assert!(exists_in_pod(&h, &bob, &held_record(&bob, RKEY)));
}

// --- Task 3.4: restoring -----------------------------------------------------------

async fn restore(
    h: &Harness,
    keeper: &Member,
    action: uuid::Uuid,
) -> Result<moderation::Restored, ActionError> {
    let keeper = user_of(h, keeper).await;
    moderation::restore_post(&h.state, &keeper, action, "on appeal").await
}

fn refused_with(result: Result<moderation::Restored, ActionError>, sentence: &str) {
    match result {
        Err(ActionError::Refused(why)) => assert_eq!(why, sentence),
        other => panic!("expected {sentence:?}, got {other:?}"),
    }
}

#[tokio::test]
async fn a_restored_note_answers_by_its_old_id_and_is_not_redelivered() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let status = post_status(&h, &bob, "status=come+back&visibility=public").await;
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    let restored = restore(&h, &keeper, removed.action_id).await.unwrap();
    for token in [Some(bob.token.as_str()), Some(alice.token.as_str()), None] {
        let reply = get(&h, &format!("/api/v1/statuses/{}", sid(&status)), token).await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    }
    let home = get(&h, "/api/v1/timelines/home", Some(&alice.token)).await;
    assert!(!home.ids().contains(&sid(&status)), "not redelivered");
    assert!(
        !exists_in_pod(&h, &bob, &held_note(&bob, &status)),
        "the hold is empty again"
    );
    let row = mdb::action(&h.db.pool, restored.action_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (row.action.as_str(), row.outcome.as_str()),
        ("restore_post", "done")
    );
    assert_eq!(row.reverses, Some(removed.action_id));
}

#[tokio::test]
async fn a_restored_note_is_back_in_account_statuses_and_its_author_can_delete_it() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let (media, slug) = upload(&h, &bob).await;
    let status = post_status(
        &h,
        &bob,
        &format!("status=with+media&visibility=public&media_ids[]={media}"),
    )
    .await;
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    restore(&h, &keeper, removed.action_id).await.unwrap();
    assert!(public_ids(&h).await.contains(&sid(&status)));
    let uri = format!("/api/v1/accounts/{}/statuses", bob.account_id());
    assert!(
        get(&h, &uri, Some(&bob.token))
            .await
            .ids()
            .contains(&sid(&status))
    );
    let url = format!("{}media/{slug}", root_of(&bob));
    assert!(exists_in_pod(&h, &bob, &url), "the media is back");
    // The author's own delete finds its carrier.
    let deleted = delete(
        &h,
        &format!("/api/v1/statuses/{}", sid(&status)),
        &bob.token,
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK);
    assert!(record(&h, &bob, &iri_of(&status)).is_none());
    assert!(
        !get(&h, &uri, Some(&bob.token))
            .await
            .ids()
            .contains(&sid(&status))
    );
    assert!(
        !exists_in_pod(&h, &bob, &url),
        "and takes the media with it again"
    );
}

#[tokio::test]
async fn a_restored_record_is_recommitted() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    create_record(&h, &cookie, RKEY, a_post("recommitted")).await;
    let removed = remove(&h, &keeper, &bob, &record_iri(&bob, RKEY))
        .await
        .unwrap();
    restore(&h, &keeper, removed.action_id).await.unwrap();
    let after = get_record(&h, &bob, RKEY).await;
    assert_eq!(after.status, StatusCode::OK, "{}", after.body);
    assert_eq!(after.json()["value"]["text"], "recommitted");
    // A fresh commit; the record's CID is its content's, so it is the same
    // bytes as before.
    let ops = commit_ops(&h).await;
    let last = ops.last().unwrap();
    assert_eq!(last.action, brolly_atproto::firehose::Action::Create);
    assert_eq!(last.path, format!("{POST_NSID}/{RKEY}"));
    assert!(!exists_in_pod(&h, &bob, &held_record(&bob, RKEY)));
}

#[tokio::test]
async fn restore_refuses_an_occupied_path() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    create_record(&h, &cookie, RKEY, a_post("first")).await;
    let removed = remove(&h, &keeper, &bob, &record_iri(&bob, RKEY))
        .await
        .unwrap();
    create_record(&h, &cookie, RKEY, a_post("second, same place")).await;
    refused_with(
        restore(&h, &keeper, removed.action_id).await,
        moderation::OCCUPIED,
    );
    assert!(
        exists_in_pod(&h, &bob, &held_record(&bob, RKEY)),
        "the held copy stays"
    );
}

#[tokio::test]
async fn restore_refuses_twice_and_a_failed_removal() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=twice&visibility=public").await;
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    restore(&h, &keeper, removed.action_id).await.unwrap();
    refused_with(
        restore(&h, &keeper, removed.action_id).await,
        moderation::CANT_RESTORE,
    );

    let other = post_status(&h, &bob, "status=failing&visibility=public").await;
    moderation::seam::refuse_delete(bob.id, "refused");
    let _ = remove(&h, &keeper, &bob, &iri_of(&other)).await;
    moderation::seam::allow_delete(bob.id);
    let failed = mdb::actions(&h.db.pool, Some(bob.id), None, 1)
        .await
        .unwrap()[0]
        .id;
    refused_with(restore(&h, &keeper, failed).await, moderation::CANT_RESTORE);
}

#[tokio::test]
async fn restore_of_a_deleted_held_copy_is_refused() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=mine+to+delete&visibility=public").await;
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    let path = held_note(&bob, &status).replace(&format!("https://bob.{BASE}"), "");
    let deleted = pod_call(&h, &bob, Some(&bob), "DELETE", &path, None).await;
    assert!(deleted.status.is_success(), "{}", deleted.body);
    refused_with(
        restore(&h, &keeper, removed.action_id).await,
        moderation::HELD_GONE,
    );
}

#[tokio::test]
async fn an_edited_held_copy_restores_as_edited() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=original+words&visibility=public").await;
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    // The member edits their held copy.
    let held = held_note(&bob, &status);
    let pod = h.stores.pod(bob.id).unwrap();
    pod.write(|w| {
        use brolly_store::resources::PodRead;
        let quads: Vec<oxigraph::model::Quad> = w
            .quads_for_pattern(
                None,
                None,
                None,
                Some(oxigraph::model::GraphNameRef::NamedNode(
                    oxigraph::model::NamedNode::new_unchecked(&held).as_ref(),
                )),
            )
            .filter_map(Result::ok)
            .map(|q| {
                let object = match &q.object {
                    oxigraph::model::Term::Literal(l) if l.value().contains("original words") => {
                        oxigraph::model::Term::Literal(
                            oxigraph::model::Literal::new_simple_literal(
                                l.value().replace("original words", "edited words"),
                            ),
                        )
                    }
                    other => other.clone(),
                };
                oxigraph::model::Quad::new(q.subject, q.predicate, object, q.graph_name)
            })
            .collect();
        w.put(&held, brolly_store::resources::Content::Rdf(&quads))?;
        Ok(())
    })
    .unwrap();
    restore(&h, &keeper, removed.action_id).await.unwrap();
    let note = record(&h, &bob, &iri_of(&status)).unwrap();
    assert!(note.to_string().contains("edited words"), "{note}");
}

#[tokio::test]
async fn a_quota_refused_restore_keeps_the_hold() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=big&visibility=public").await;
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    brolly_identity::db::set_quota(&h.db.pool, bob.id, Some(1), None)
        .await
        .unwrap();
    refused_with(
        restore(&h, &keeper, removed.action_id).await,
        moderation::OVER_QUOTA,
    );
    assert!(exists_in_pod(&h, &bob, &held_note(&bob, &status)));
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 1)
        .await
        .unwrap();
    assert_eq!(
        (log[0].action.as_str(), log[0].outcome.as_str()),
        ("restore_post", "failed")
    );
}

// --- Task 4.1: limit and the cache --------------------------------------------------

async fn limit(h: &Harness, keeper: &Member, m: &Member) {
    let keeper = user_of(h, keeper).await;
    let target = user_of(h, m).await;
    moderation::limit_account(&h.state, &keeper, &target, "noisy", None)
        .await
        .unwrap();
}

async fn unlimit(h: &Harness, keeper: &Member, m: &Member) {
    let keeper = user_of(h, keeper).await;
    let target = user_of(h, m).await;
    moderation::unlimit_account(&h.state, &keeper, &target, "better now")
        .await
        .unwrap();
}

#[tokio::test]
async fn limit_and_unlimit_write_the_log() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    limit(&h, &keeper, &bob).await;
    unlimit(&h, &keeper, &bob).await;
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 10)
        .await
        .unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(
        (log[0].action.as_str(), log[0].reason.as_str()),
        ("unlimit", "better now")
    );
    assert_eq!(
        (log[1].action.as_str(), log[1].reason.as_str()),
        ("limit", "noisy")
    );
    assert_eq!(log[0].reverses, Some(log[1].id));
}

#[tokio::test]
async fn the_cache_clears_on_change() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    assert!(moderation::limited(&h.state).await.is_empty());
    limit(&h, &keeper, &bob).await;
    assert!(moderation::limited(&h.state).await.contains(&bob.id));
    unlimit(&h, &keeper, &bob).await;
    assert!(moderation::limited(&h.state).await.is_empty());
}

#[tokio::test]
async fn concurrent_misses_query_once() {
    let h = on_both().await;
    let (a, b) = tokio::join!(moderation::limited(&h.state), moderation::limited(&h.state));
    assert!(std::sync::Arc::ptr_eq(&a, &b), "one query filled both");
}

// --- Task 4.2: where a limit shows ---------------------------------------------------

async fn tag_ids(h: &Harness, viewer: Option<&Member>) -> Vec<String> {
    get(
        h,
        "/api/v1/timelines/tag/limits",
        viewer.map(|v| v.token.as_str()),
    )
    .await
    .ids()
}

async fn public_ids_for(h: &Harness, viewer: &Member) -> Vec<String> {
    get(h, "/api/v1/timelines/public", Some(&viewer.token))
        .await
        .ids()
}

#[tokio::test]
async fn a_limited_accounts_posts_leave_the_public_and_tag_timelines_for_non_followers() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = sid(&post_status(&h, &bob, "status=loud%20%23limits").await);
    limit(&h, &keeper, &bob).await;
    assert!(!public_ids(&h).await.contains(&status));
    assert!(!public_ids_for(&h, &alice).await.contains(&status));
    assert!(!tag_ids(&h, None).await.contains(&status));
    assert!(!tag_ids(&h, Some(&alice)).await.contains(&status));
    // Bob still sees his own.
    assert!(public_ids_for(&h, &bob).await.contains(&status));
    // The post itself still answers by id.
    let one = get(
        &h,
        &format!("/api/v1/statuses/{status}"),
        Some(&alice.token),
    )
    .await;
    assert_eq!(one.status, StatusCode::OK);
}

#[tokio::test]
async fn a_follower_still_sees_them() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let status = sid(&post_status(&h, &bob, "status=loud%20%23limits").await);
    limit(&h, &keeper, &bob).await;
    assert!(public_ids_for(&h, &alice).await.contains(&status));
    assert!(tag_ids(&h, Some(&alice)).await.contains(&status));
}

fn account_ids(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect()
}

async fn discoverable(h: &Harness, m: &Member) {
    let reply = call(
        h,
        "PATCH",
        "/api/v1/accounts/update_credentials",
        Some(&m.token),
        Some("discoverable=true"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
}

#[tokio::test]
async fn the_directory_and_search_leave_them_out() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bobby = member(&h, "bobby").await;
    discoverable(&h, &bobby).await;
    let status = sid(&post_status(&h, &bobby, "status=findable+words").await);
    limit(&h, &keeper, &bobby).await;
    h.state.directory.invalidate().await;
    let list = get(&h, "/api/v1/directory", Some(&alice.token))
        .await
        .json();
    assert!(!account_ids(&list).contains(&bobby.account_id()));
    let found = get(&h, "/api/v2/search?q=bob&type=accounts", Some(&alice.token))
        .await
        .json();
    assert!(!account_ids(&found["accounts"]).contains(&bobby.account_id()));
    let found = get(
        &h,
        "/api/v2/search?q=findable&type=statuses",
        Some(&alice.token),
    )
    .await
    .json();
    assert!(
        !found["statuses"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == status.as_str())
    );
}

#[tokio::test]
async fn exact_lookup_still_finds_them() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    limit(&h, &keeper, &bob).await;
    let found = get(&h, "/api/v1/accounts/lookup?acct=bob", None).await;
    assert_eq!(found.status, StatusCode::OK);
    assert_eq!(found.json()["id"], bob.account_id());
    let found = get(&h, "/api/v2/search?q=bob&type=accounts", Some(&alice.token))
        .await
        .json();
    assert_eq!(account_ids(&found["accounts"]), vec![bob.account_id()]);
}

async fn kinds(h: &Harness, m: &Member) -> Vec<String> {
    get(h, "/api/v1/notifications", Some(&m.token))
        .await
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["type"].as_str().unwrap().to_string())
        .collect()
}

async fn unread(h: &Harness, m: &Member) -> i64 {
    get(h, "/api/v1/notifications/unread_count", Some(&m.token))
        .await
        .json()["count"]
        .as_i64()
        .unwrap()
}

#[tokio::test]
async fn their_mention_of_a_non_follower_does_not_notify_in_list_by_id_or_count() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    post_status(&h, &bob, "status=hey+%40alice").await;
    let before = get(&h, "/api/v1/notifications", Some(&alice.token))
        .await
        .json();
    let id = before[0]["id"].as_str().unwrap().to_string();
    assert_eq!(before[0]["type"], "mention");
    limit(&h, &keeper, &bob).await;
    assert!(!kinds(&h, &alice).await.contains(&"mention".to_string()));
    let one = get(
        &h,
        &format!("/api/v1/notifications/{}", urlencoding(&id)),
        Some(&alice.token),
    )
    .await;
    assert_eq!(one.status, StatusCode::NOT_FOUND);
    assert_eq!(unread(&h, &alice).await, 0);
}

fn urlencoding(s: &str) -> String {
    s.replace('|', "%7C")
}

#[tokio::test]
async fn their_mention_of_a_follower_does() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    limit(&h, &keeper, &bob).await;
    post_status(&h, &bob, "status=hey+%40alice").await;
    assert!(kinds(&h, &alice).await.contains(&"mention".to_string()));
}

#[tokio::test]
async fn unlimit_brings_the_notification_back() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    limit(&h, &keeper, &bob).await;
    post_status(&h, &bob, "status=hey+%40alice").await;
    assert!(!kinds(&h, &alice).await.contains(&"mention".to_string()));
    unlimit(&h, &keeper, &bob).await;
    assert!(kinds(&h, &alice).await.contains(&"mention".to_string()));
}

#[tokio::test]
async fn the_account_says_limited_to_others_only() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    limit(&h, &keeper, &bob).await;
    let path = format!("/api/v1/accounts/{}", bob.account_id());
    assert_eq!(
        get(&h, &path, Some(&alice.token)).await.json()["limited"],
        true
    );
    assert_eq!(get(&h, &path, None).await.json()["limited"], true);
    assert!(
        get(&h, &path, Some(&bob.token))
            .await
            .json()
            .get("limited")
            .is_none()
    );
    let me = get(&h, "/api/v1/accounts/verify_credentials", Some(&bob.token))
        .await
        .json();
    assert!(me.get("limited").is_none());
    let status = post_status(&h, &bob, "status=mine").await;
    assert!(status["account"].get("limited").is_none());
}

#[tokio::test]
async fn with_moderation_off_limited_is_absent_and_nothing_is_filtered() {
    let h = moderation_off().await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = sid(&post_status(&h, &bob, "status=hey+%40alice+%23limits").await);
    // A limit row left behind by a switch flipped back off.
    let mut conn = h.db.pool.acquire().await.unwrap();
    mdb::limit(&mut conn, bob.id, None).await.unwrap();
    drop(conn);
    let path = format!("/api/v1/accounts/{}", bob.account_id());
    assert!(
        get(&h, &path, Some(&alice.token))
            .await
            .json()
            .get("limited")
            .is_none()
    );
    assert!(public_ids(&h).await.contains(&status));
    assert!(tag_ids(&h, Some(&alice)).await.contains(&status));
    assert!(kinds(&h, &alice).await.contains(&"mention".to_string()));
}

// --- Task 4.3: suspend, unsuspend and delete, logged ----------------------------------

/// A console request as `m`, signed in with a session cookie, on the apex.
async fn console(h: &Harness, m: &Member, method: &str, uri: &str, form: Option<&str>) -> Reply {
    use axum::body::Body;
    use axum::http::{Request, header};
    let cookie = session(h, m).await;
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, BASE)
        .header(
            header::COOKIE,
            format!("{}={cookie}", brolly_identity::extract::SESSION_COOKIE),
        );
    let body = match form {
        Some(form) => {
            request = request.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            Body::from(form.to_string())
        }
        None => Body::empty(),
    };
    send(h, request.body(body).unwrap()).await
}

#[tokio::test]
async fn suspend_from_a_report_resolves_it_and_logs() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=spam").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let page = console(
        &h,
        &keeper,
        "GET",
        &format!("/admin/users/bob/disable?report={report}"),
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("name=\"reason\""), "{}", page.body);
    assert!(page.body.contains(&report.to_string()), "{}", page.body);
    let done = console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/disable",
        Some(&format!("reason=spam+account&report={report}")),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(!user_of(&h, &bob).await.is_active());
    let row = mdb::report(&h.db.pool, report).await.unwrap().unwrap();
    assert_eq!(row.resolution.as_deref(), Some("actioned"));
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 10)
        .await
        .unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].action, "suspend");
    assert_eq!(log[0].reason, "spam account");
    assert_eq!(log[0].report_id, Some(report));
}

#[tokio::test]
async fn enable_logs_unsuspend() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/disable",
        Some("reason=x"),
    )
    .await;
    let done = console(&h, &keeper, "POST", "/admin/users/bob/enable", Some("")).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(user_of(&h, &bob).await.is_active());
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 10)
        .await
        .unwrap();
    assert_eq!(log[0].action, "unsuspend");
    assert_eq!(log[0].reverses, Some(log[1].id));
}

#[tokio::test]
async fn delete_logs_pending_then_done_and_the_row_survives() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let done = console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/delete",
        Some("confirm=bob&reason=asked+to+leave"),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    type Row = (Option<uuid::Uuid>, Option<String>, String, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT target_id, target_name, action, outcome, reason FROM moderation_actions",
    )
    .fetch_all(&h.db.pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(
            None,
            Some("bob".to_string()),
            "delete_account".to_string(),
            "done".to_string(),
            "asked to leave".to_string()
        )]
    );
    let _ = bob;
}

#[tokio::test]
async fn a_bodyless_disable_post_still_works() {
    for moderation in [true, false] {
        let h = harness_with(true, moderation).await;
        let keeper = admin(&h, "keeper").await;
        let bob = member(&h, "bob").await;
        let done = console(&h, &keeper, "POST", "/admin/users/bob/disable", None).await;
        assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
        assert!(!user_of(&h, &bob).await.is_active());
        let done = console(&h, &keeper, "POST", "/admin/users/bob/enable", None).await;
        assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
        assert!(user_of(&h, &bob).await.is_active());
    }
}

/// The disable confirmation as it renders today, moderation off.
const DISABLE_PAGE_TODAY: &str = r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Disable @bob? — brolly.test</title>
  <link rel="stylesheet" href="/static/tokens.css">
  <link rel="stylesheet" href="/static/brolly.css">
  
  
  <link rel="icon" type="image/png" sizes="96x96" href="/static/favicon/favicon-96x96.png">
  <link rel="shortcut icon" href="/static/favicon/favicon.ico">
  <link rel="apple-touch-icon" sizes="180x180" href="/static/favicon/apple-touch-icon.png">
</head>
<body>
  <a class="skip-link" href="#main">Skip to content</a>
  
  <header class="shell-header">
    <div class="wrap shell-header-inner">
      
      <a class="brand" href="/account">brolly.test</a>
      <nav class="shell-nav" aria-label="Primary">
        
<a href="/account">Account</a>
<form method="post" action="/logout" class="nav-form">
  <button type="submit" class="button-link">Log out</button>
</form>
      </nav>
    </div>
  </header>
  
  <main id="main" class="shell-main">
    
<div class="wrap">
  <div class="dashboard dashboard-wide">
    <h1>Disable @bob?</h1>
    
<nav class="dashboard-tabs" aria-label="Admin sections">
  <ul>
    
    <li>
      <a href="/admin">Overview</a>
    </li>
    
    <li>
      <a href="/admin/users" aria-current="page">Members</a>
    </li>
    
    <li>
      <a href="/admin/invites">Invites</a>
    </li>
    
    <li>
      <a href="/admin/agents">Agents</a>
    </li>
    
    <li>
      <a href="/admin/integrations">Integrations</a>
    </li>
    
  </ul>
</nav>
    <section class="dashboard-card dashboard-card-wide">
      <ul>
        
        <li>They are signed out everywhere and can&#39;t sign in.</li>
        
        <li>Every app they authorised loses access — Solid, Bluesky and Mastodon apps, and agent credentials.</li>
        
        <li>Their pod, profile, posts and repository stop being served. Relays are told the account is taken down.</li>
        
        <li>Nothing is deleted. Enabling them again restores everything except app access; they sign their apps in again.</li>
        
      </ul>

      

      <form method="post" action="/admin/users/bob/disable" class="stack-form">
        
        <button type="submit">Disable</button>
        <a href="/admin/users">Cancel</a>
      </form>
    </section>
  </div>
</div>

  </main>
  
  <footer class="shell-footer">
    <div class="wrap">
      <p class="fine-print">
<a href="https://www.brolly.id">Source</a>

</p>
      <p class="footer-fine">Your data lives in your pod. Take it with you whenever you like.</p>
    </div>
  </footer>
  
</body>
</html>"##;

#[tokio::test]
async fn with_moderation_off_the_confirm_page_is_unchanged() {
    let h = moderation_off().await;
    let keeper = admin(&h, "keeper").await;
    member(&h, "bob").await;
    let page = console(
        &h,
        &keeper,
        "GET",
        "/admin/users/bob/disable?report=00000000-0000-0000-0000-000000000000",
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.body, DISABLE_PAGE_TODAY);
    // No log rows with the switch off.
    console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/disable",
        Some("reason=x"),
    )
    .await;
    console(&h, &keeper, "POST", "/admin/users/bob/enable", None).await;
    console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/delete",
        Some("confirm=bob"),
    )
    .await;
    let (count,): (i64,) = sqlx::query_as("SELECT count(*) FROM moderation_actions")
        .fetch_one(&h.db.pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

// --- Task 5.1: the queue, the detail page and the media route ---------------------

async fn console_from(h: &Harness, m: &Member, uri: &str, form: &str, origin: &str) -> Reply {
    use axum::body::Body;
    use axum::http::{Request, header};
    let cookie = session(h, m).await;
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::HOST, BASE)
        .header(header::ORIGIN, origin)
        .header(
            header::COOKIE,
            format!("{}={cookie}", brolly_identity::extract::SESSION_COOKIE),
        )
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form.to_string()))
        .unwrap();
    send(h, request).await
}

fn enc(s: &str) -> String {
    form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[tokio::test]
async fn the_queue_lists_open_reports_for_admins() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=spam").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let queue = console(&h, &keeper, "GET", "/admin/reports", None).await;
    assert_eq!(queue.status, StatusCode::OK, "{}", queue.body);
    assert!(queue.body.contains(&format!("/admin/reports/{report}")));
    assert!(queue.body.contains("@bob"));
    assert!(queue.body.contains("Reports (1)"), "the tab counts");
    let overview = console(&h, &keeper, "GET", "/admin", None).await;
    assert!(overview.body.contains("Open reports"));
    console(
        &h,
        &keeper,
        "POST",
        &format!("/admin/reports/{report}/dismiss"),
        Some("reason=fine"),
    )
    .await;
    let queue = console(&h, &keeper, "GET", "/admin/reports", None).await;
    assert!(!queue.body.contains(&format!("/admin/reports/{report}")));
    let resolved = console(&h, &keeper, "GET", "/admin/reports?resolved=1", None).await;
    assert!(resolved.body.contains(&format!("/admin/reports/{report}")));
}

#[tokio::test]
async fn members_and_moderation_off_get_404() {
    let paths = [
        "/admin/reports".to_string(),
        format!("/admin/reports/{}", uuid::Uuid::nil()),
        format!("/admin/reports/{}/media?iri=x", uuid::Uuid::nil()),
        "/admin/moderation".to_string(),
        format!("/admin/moderation/{}/restore", uuid::Uuid::nil()),
        "/admin/users/bob/limit".to_string(),
        "/admin/users/bob/remove".to_string(),
    ];
    let h = on_both().await;
    let alice = member(&h, "alice").await;
    member(&h, "bob").await;
    for path in &paths {
        let reply = console(&h, &alice, "GET", path, None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "member at {path}");
    }
    let h = moderation_off().await;
    let keeper = admin(&h, "keeper").await;
    member(&h, "bob").await;
    for path in &paths {
        let reply = console(&h, &keeper, "GET", path, None).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "off at {path}");
    }
    for path in [
        "/admin/users/bob/limit",
        "/admin/users/bob/unlimit",
        "/admin/users/bob/remove",
    ] {
        let reply = console(&h, &keeper, "POST", path, Some("")).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "off POST {path}");
    }
    let page = console(&h, &keeper, "GET", "/admin", None).await;
    assert!(!page.body.contains("Reports ("));
    assert!(!page.body.contains("Open reports"));
    let page = console(&h, &keeper, "GET", "/admin/users", None).await;
    assert!(!page.body.contains("/limit"));
}

#[tokio::test]
async fn the_detail_shows_now_and_when_reported() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let one = post_status(&h, &bob, "status=first+offending+words").await;
    let two = post_status(&h, &bob, "status=second+offending+words").await;
    let three = post_status(&h, &bob, "status=third+offending+words").await;
    let report = file_report(&h, &alice, &bob, &[&one, &two, &three]).await;
    let page = console(
        &h,
        &keeper,
        "GET",
        &format!("/admin/reports/{report}"),
        None,
    )
    .await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("first offending words"));
    assert!(page.body.contains("please look"), "the comment");
    assert!(page.body.contains("<strong>Now:</strong> live"));
    // The snapshot differs from the live note: edited since.
    sqlx::query(
        "UPDATE report_evidence SET object = jsonb_set(object, '{content}', '\"<p>older</p>\"') WHERE iri = $1",
    )
    .bind(iri_of(&one))
    .execute(&h.db.pool)
    .await
    .unwrap();
    remove(&h, &keeper, &bob, &iri_of(&two)).await.unwrap();
    delete(&h, &format!("/api/v1/statuses/{}", sid(&three)), &bob.token).await;
    let page = console(
        &h,
        &keeper,
        "GET",
        &format!("/admin/reports/{report}"),
        None,
    )
    .await;
    assert!(
        page.body.contains("live, edited since the report"),
        "{}",
        page.body
    );
    assert!(page.body.contains("removed by a moderator"));
    assert!(page.body.contains("deleted by the author"));
    // The snapshot is still what the reporter saw.
    assert!(page.body.contains("third offending words"));
}

#[tokio::test]
async fn a_followers_only_post_shows_live_to_an_unaddressed_admin() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    let status = post_status(&h, &bob, "status=for+followers&visibility=private").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let page = console(
        &h,
        &keeper,
        "GET",
        &format!("/admin/reports/{report}"),
        None,
    )
    .await;
    assert!(
        page.body.contains("<strong>Now:</strong> live"),
        "{}",
        page.body
    );
    assert!(page.body.contains("for followers"));
}

#[tokio::test]
async fn the_evidence_is_sanitized_on_render() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=hello").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    sqlx::query(
        "UPDATE report_evidence SET object = jsonb_set(object, '{content}', to_jsonb('<p>kept</p><script>alert(1)</script><img src=x onerror=alert(2)>'::text))",
    )
    .execute(&h.db.pool)
    .await
    .unwrap();
    let page = console(
        &h,
        &keeper,
        "GET",
        &format!("/admin/reports/{report}"),
        None,
    )
    .await;
    assert!(page.body.contains("kept"));
    assert!(!page.body.contains("<script>alert"), "{}", page.body);
    assert!(!page.body.contains("onerror"));
}

#[tokio::test]
async fn the_media_route_streams_reported_attachments_only() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let (media, slug) = upload(&h, &bob).await;
    let (_, other) = upload(&h, &bob).await;
    let status = post_status(
        &h,
        &bob,
        &format!("status=look&visibility=public&media_ids[]={media}"),
    )
    .await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let url = format!("{}media/{slug}", root_of(&bob));
    let path = format!("/admin/reports/{report}/media?iri={}", enc(&url));
    let got = console(&h, &keeper, "GET", &path, None).await;
    assert_eq!(got.status, StatusCode::OK, "{}", got.body);
    assert_eq!(got.body, "PNG-BYTES");
    let unreported = format!(
        "/admin/reports/{report}/media?iri={}",
        enc(&format!("{}media/{other}", root_of(&bob)))
    );
    assert_eq!(
        console(&h, &keeper, "GET", &unreported, None).await.status,
        StatusCode::NOT_FOUND
    );
    // A member never gets it.
    assert_eq!(
        console(&h, &alice, "GET", &path, None).await.status,
        StatusCode::NOT_FOUND
    );
    // After removal, from the hold.
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    let got = console(&h, &keeper, "GET", &path, None).await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.body, "PNG-BYTES");
}

// --- Task 5.2: actions from a report, and the member remove page --------------------

#[tokio::test]
async fn remove_from_a_report_resolves_it() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=spam").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let done = console(
        &h,
        &keeper,
        "POST",
        &format!("/admin/reports/{report}/remove"),
        Some(&format!("iri={}&reason=spam", enc(&iri_of(&status)))),
    )
    .await;
    assert_eq!(done.status, StatusCode::OK, "{}", done.body);
    assert!(done.body.contains("removed"));
    assert!(!public_ids(&h).await.contains(&sid(&status)));
    let row = mdb::report(&h.db.pool, report).await.unwrap().unwrap();
    assert_eq!(row.resolution.as_deref(), Some("actioned"));
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 10)
        .await
        .unwrap();
    assert_eq!(log[0].action, "remove_post");
    assert_eq!(log[0].report_id, Some(report));
}

#[tokio::test]
async fn an_iri_outside_the_report_is_400() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=spam").await;
    let other = post_status(&h, &bob, "status=fine").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let refused = console(
        &h,
        &keeper,
        "POST",
        &format!("/admin/reports/{report}/remove"),
        Some(&format!("iri={}&reason=x", enc(&iri_of(&other)))),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(
        refused
            .body
            .contains("that post isn&#39;t part of this report")
            || refused.body.contains("that post isn't part of this report"),
        "{}",
        refused.body
    );
    assert!(public_ids(&h).await.contains(&sid(&other)));
}

#[tokio::test]
async fn the_member_page_removes_a_record_by_at_uri_and_by_pod_url() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let (bob, cookie) = repo_member(&h, "bob").await;
    create_record(&h, &cookie, RKEY, a_post("one")).await;
    create_record(&h, &cookie, "3lccccccccccc", a_post("two")).await;
    let page = console(&h, &keeper, "GET", "/admin/users/bob/remove", None).await;
    assert_eq!(page.status, StatusCode::OK);
    let did = did_of(&h, &bob).await;
    let at = format!("at://{did}/{POST_NSID}/{RKEY}");
    let done = console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/remove",
        Some(&format!("iri={}&reason=x", enc(&at))),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_ne!(get_record(&h, &bob, RKEY).await.status, StatusCode::OK);
    let done = console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/remove",
        Some(&format!(
            "iri={}&reason=x",
            enc(&record_iri(&bob, "3lccccccccccc"))
        )),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert_ne!(
        get_record(&h, &bob, "3lccccccccccc").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn the_member_page_refuses_another_members_iri() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    member(&h, "bob").await;
    let status = post_status(&h, &alice, "status=mine").await;
    let refused = console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/remove",
        Some(&format!("iri={}&reason=x", enc(&iri_of(&status)))),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(
        refused.body.contains("a post the instance can remove"),
        "{}",
        refused.body
    );
    assert!(public_ids(&h).await.contains(&sid(&status)));
}

#[tokio::test]
async fn dismiss_and_resolve_log_and_resolve() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=meh").await;
    let first = file_report(&h, &alice, &bob, &[&status]).await;
    let second = file_report(&h, &alice, &bob, &[&status]).await;
    let done = console(
        &h,
        &keeper,
        "POST",
        &format!("/admin/reports/{first}/dismiss"),
        Some("reason=not+a+rule"),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    let done = console(
        &h,
        &keeper,
        "POST",
        &format!("/admin/reports/{second}/resolve"),
        Some("reason=talked+to+them"),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER);
    let a = mdb::report(&h.db.pool, first).await.unwrap().unwrap();
    let b = mdb::report(&h.db.pool, second).await.unwrap().unwrap();
    assert_eq!(a.resolution.as_deref(), Some("dismissed"));
    assert_eq!(b.resolution.as_deref(), Some("actioned"));
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 10)
        .await
        .unwrap();
    let kinds: Vec<&str> = log.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(kinds, vec!["resolve_report", "dismiss_report"]);
    // A second dismissal is refused: it's resolved.
    let again = console(
        &h,
        &keeper,
        "POST",
        &format!("/admin/reports/{first}/dismiss"),
        Some("reason=again"),
    )
    .await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn limit_guard_refuses_self_and_last_admin() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let refused = console(
        &h,
        &keeper,
        "POST",
        "/admin/users/keeper/limit",
        Some("reason=x"),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(
        refused.body.contains("your own account"),
        "{}",
        refused.body
    );
    let refused = console(&h, &keeper, "POST", "/admin/users/keeper/disable", Some("")).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    // The page works, and limiting someone else does.
    let page = console(&h, &keeper, "GET", "/admin/users/bob/limit", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("name=\"reason\""));
    let done = console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/limit",
        Some("reason=x"),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(moderation::limited(&h.state).await.contains(&bob.id));
    let users = console(&h, &keeper, "GET", "/admin/users", None).await;
    assert!(users.body.contains("/admin/users/bob/unlimit"));
    let done = console(
        &h,
        &keeper,
        "POST",
        "/admin/users/bob/unlimit",
        Some("reason=y"),
    )
    .await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(!moderation::limited(&h.state).await.contains(&bob.id));
}

#[tokio::test]
async fn every_new_post_is_refused_cross_origin() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let nil = uuid::Uuid::nil();
    for path in [
        format!("/admin/reports/{report}/remove"),
        format!("/admin/reports/{report}/dismiss"),
        format!("/admin/reports/{report}/resolve"),
        "/admin/users/bob/remove".to_string(),
        "/admin/users/bob/limit".to_string(),
        "/admin/users/bob/unlimit".to_string(),
        format!("/admin/moderation/{nil}/restore"),
    ] {
        let refused = console_from(&h, &keeper, &path, "reason=x", "https://evil.example").await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
    }
    let row = mdb::report(&h.db.pool, report).await.unwrap().unwrap();
    assert!(row.resolved_at.is_none());
}

#[tokio::test]
async fn a_reason_over_1000_is_400() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let long = "a".repeat(1001);
    for (path, form) in [
        (
            format!("/admin/reports/{report}/dismiss"),
            format!("reason={long}"),
        ),
        (
            format!("/admin/reports/{report}/remove"),
            format!("iri={}&reason={long}", enc(&iri_of(&status))),
        ),
        (
            "/admin/users/bob/limit".to_string(),
            format!("reason={long}"),
        ),
        (
            "/admin/users/bob/disable".to_string(),
            format!("reason={long}"),
        ),
    ] {
        let refused = console(&h, &keeper, "POST", &path, Some(&form)).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{path}");
        assert!(
            refused.body.contains("a reason is at most 1000 characters"),
            "{path}: {}",
            refused.body
        );
    }
    assert!(user_of(&h, &bob).await.is_active());
    assert!(public_ids(&h).await.contains(&sid(&status)));
}

// --- Task 5.3: the moderation log, restore and retry ---------------------------------

#[tokio::test]
async fn the_log_lists_newest_first_and_filters_by_member() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    limit(&h, &keeper, &alice).await;
    limit(&h, &keeper, &bob).await;
    unlimit(&h, &keeper, &bob).await;
    let log = console(&h, &keeper, "GET", "/admin/moderation", None).await;
    assert_eq!(log.status, StatusCode::OK, "{}", log.body);
    let unlimit_at = log.body.find("unlimit").unwrap();
    let alice_at = log.body.find("@alice").unwrap();
    assert!(unlimit_at < alice_at, "newest first");
    let only_bob = console(&h, &keeper, "GET", "/admin/moderation?member=bob", None).await;
    assert!(only_bob.body.contains("@bob"));
    assert!(!only_bob.body.contains("<td>@alice</td>"));
}

#[tokio::test]
async fn restore_from_the_log() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=wrongly+removed&visibility=public").await;
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    let log = console(&h, &keeper, "GET", "/admin/moderation", None).await;
    let restore_path = format!("/admin/moderation/{}/restore", removed.action_id);
    assert!(log.body.contains(&restore_path));
    let page = console(&h, &keeper, "GET", &restore_path, None).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("wrongly removed"));
    assert!(page.body.contains("sent to followers again"));
    let done = console(&h, &keeper, "POST", &restore_path, Some("reason=sorry")).await;
    assert_eq!(done.status, StatusCode::SEE_OTHER, "{}", done.body);
    assert!(public_ids(&h).await.contains(&sid(&status)));
    // Twice is refused.
    let again = console(&h, &keeper, "POST", &restore_path, Some("reason=again")).await;
    assert_eq!(again.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn restore_of_a_non_removal_is_404() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    limit(&h, &keeper, &bob).await;
    let log = mdb::actions(&h.db.pool, Some(bob.id), None, 1)
        .await
        .unwrap();
    let path = format!("/admin/moderation/{}/restore", log[0].id);
    assert_eq!(
        console(&h, &keeper, "GET", &path, None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        console(&h, &keeper, "POST", &path, Some("reason=x"))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_old_pending_row_shows_interrupted_with_retry() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    sqlx::query(
        "INSERT INTO moderation_actions (id, moderator_id, moderator_name, action, target_id, target_name, subject_iri, outcome, created_at) \
         VALUES ($1, $2, 'keeper', 'remove_post', $3, 'bob', $4, 'pending', now() - interval '20 minutes')",
    )
    .bind(uuid::Uuid::new_v4())
    .bind(keeper.id)
    .bind(bob.id)
    .bind(iri_of(&status))
    .execute(&h.db.pool)
    .await
    .unwrap();
    let log = console(&h, &keeper, "GET", "/admin/moderation", None).await;
    assert!(log.body.contains("interrupted"), "{}", log.body);
    assert!(log.body.contains("/admin/users/bob/remove?iri="));
    assert!(log.body.contains(">Retry<"));
}

// --- Task 6.1: notifications ----------------------------------------------------------

async fn notes_of(h: &Harness, m: &Member, query: &str) -> Vec<Value> {
    let reply = get(h, &format!("/api/v1/notifications{query}"), Some(&m.token)).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    reply.json().as_array().unwrap().clone()
}

fn of_type<'a>(list: &'a [Value], kind: &str) -> Vec<&'a Value> {
    list.iter().filter(|n| n["type"] == kind).collect()
}

#[tokio::test]
async fn the_author_gets_a_moderation_warning() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=bad").await;
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    let list = notes_of(&h, &bob, "").await;
    let warnings = of_type(&list, "moderation_warning");
    assert_eq!(warnings.len(), 1, "{list:?}");
    let warning = &warnings[0]["moderation_warning"];
    assert_eq!(warning["action"], "delete_statuses");
    assert_eq!(warning["text"], "rule 1");
    assert_eq!(warning["status_ids"], json!([sid(&status)]));
    assert_eq!(warning["target_account"]["id"], bob.account_id());
    assert_eq!(warning["appeal"], Value::Null);
    assert_eq!(warnings[0]["account"]["id"], bob.account_id());
}

#[tokio::test]
async fn a_limit_warns_silence() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    limit(&h, &keeper, &bob).await;
    let list = notes_of(&h, &bob, "").await;
    let warnings = of_type(&list, "moderation_warning");
    assert_eq!(warnings.len(), 1);
    assert_eq!(warnings[0]["moderation_warning"]["action"], "silence");
    unlimit(&h, &keeper, &bob).await;
    let list = notes_of(&h, &bob, "").await;
    let actions: Vec<&Value> = of_type(&list, "moderation_warning")
        .iter()
        .map(|n| &n["moderation_warning"]["action"])
        .collect();
    assert_eq!(actions, vec![&json!("none"), &json!("silence")]);
}

#[tokio::test]
async fn dismissals_resolutions_and_failed_actions_never_warn() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    let first = file_report(&h, &alice, &bob, &[&status]).await;
    let second = file_report(&h, &alice, &bob, &[&status]).await;
    let keeper_user = user_of(&h, &keeper).await;
    moderation::resolve_report(&h.state, &keeper_user, first, Resolution::Dismissed, "no")
        .await
        .unwrap();
    moderation::resolve_report(&h.state, &keeper_user, second, Resolution::Actioned, "ok")
        .await
        .unwrap();
    for outcome in ["failed", "pending"] {
        sqlx::query(
            "INSERT INTO moderation_actions (id, moderator_name, action, target_id, target_name, subject_iri, outcome) \
             VALUES ($1, 'keeper', 'remove_post', $2, 'bob', $3, $4)",
        )
        .bind(uuid::Uuid::new_v4())
        .bind(bob.id)
        .bind(iri_of(&status))
        .bind(outcome)
        .execute(&h.db.pool)
        .await
        .unwrap();
    }
    let list = notes_of(&h, &bob, "").await;
    assert!(of_type(&list, "moderation_warning").is_empty(), "{list:?}");
}

#[tokio::test]
async fn admins_get_admin_report_until_resolved_with_the_reporter() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    let report = file_report(&h, &alice, &bob, &[&status]).await;
    let list = notes_of(&h, &keeper, "").await;
    let reports = of_type(&list, "admin.report");
    assert_eq!(reports.len(), 1, "{list:?}");
    assert_eq!(reports[0]["account"]["id"], alice.account_id());
    let entity = &reports[0]["report"];
    assert_eq!(entity["id"], report.to_string());
    assert_eq!(entity["category"], "spam");
    assert_eq!(entity["comment"], "please look");
    assert_eq!(entity["status_ids"], json!([sid(&status)]));
    assert_eq!(entity["target_account"]["id"], bob.account_id());
    let keeper_user = user_of(&h, &keeper).await;
    moderation::resolve_report(&h.state, &keeper_user, report, Resolution::Dismissed, "")
        .await
        .unwrap();
    let list = notes_of(&h, &keeper, "").await;
    assert!(of_type(&list, "admin.report").is_empty());
}

#[tokio::test]
async fn members_never_get_admin_report() {
    let h = on_both().await;
    admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let carol = member(&h, "carol").await;
    let status = post_status(&h, &bob, "status=x").await;
    file_report(&h, &alice, &bob, &[&status]).await;
    for m in [&alice, &bob, &carol] {
        let list = notes_of(&h, m, "").await;
        assert!(of_type(&list, "admin.report").is_empty());
    }
}

#[tokio::test]
async fn a_deleted_reporters_report_gives_no_notification() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    file_report(&h, &alice, &bob, &[&status]).await;
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(alice.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let list = notes_of(&h, &keeper, "").await;
    assert!(of_type(&list, "admin.report").is_empty());
    // It's still in the queue.
    let queue = console(&h, &keeper, "GET", "/admin/reports", None).await;
    assert!(queue.body.contains("a deleted account"));
}

#[tokio::test]
async fn moderation_ids_sort_by_time_among_the_rest() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    follow(&h, &alice, &bob).await;
    limit(&h, &keeper, &bob).await;
    post_status(&h, &alice, "status=hey+%40bob").await;
    unlimit(&h, &keeper, &bob).await;
    let list = notes_of(&h, &bob, "").await;
    let kinds: Vec<&str> = list.iter().map(|n| n["type"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        vec![
            "moderation_warning",
            "mention",
            "moderation_warning",
            "follow"
        ],
        "{list:?}"
    );
    let ids: Vec<&str> = list.iter().map(|n| n["id"].as_str().unwrap()).collect();
    let mut sorted = ids.clone();
    sorted.sort_by(|a, b| b.cmp(a));
    assert_eq!(ids, sorted);
    // types[] picks them out.
    let only = notes_of(&h, &bob, "?types[]=moderation_warning").await;
    assert_eq!(only.len(), 2);
    let none = notes_of(&h, &bob, "?exclude_types[]=moderation_warning").await;
    assert!(of_type(&none, "moderation_warning").is_empty());
}

#[tokio::test]
async fn get_by_id_and_unread_count_see_them() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    file_report(&h, &alice, &bob, &[&status]).await;
    limit(&h, &keeper, &bob).await;
    let list = notes_of(&h, &bob, "").await;
    let id = list[0]["id"].as_str().unwrap().to_string();
    let one = get(
        &h,
        &format!("/api/v1/notifications/{}", id.replace('|', "%7C")),
        Some(&bob.token),
    )
    .await;
    assert_eq!(one.status, StatusCode::OK, "{}", one.body);
    assert_eq!(one.json()["type"], "moderation_warning");
    assert_eq!(unread(&h, &bob).await, 1);
    let admin_list = notes_of(&h, &keeper, "").await;
    let report_id = admin_list[0]["id"].as_str().unwrap().to_string();
    assert!(report_id.contains("|admin.report|"));
    let one = get(
        &h,
        &format!("/api/v1/notifications/{report_id}"),
        Some(&keeper.token),
    )
    .await;
    assert_eq!(one.status, StatusCode::OK, "{}", one.body);
    assert_eq!(unread(&h, &keeper).await, 1);
}

#[tokio::test]
async fn both_kinds_dismiss_raw_and_encoded() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    file_report(&h, &alice, &bob, &[&status]).await;
    limit(&h, &keeper, &bob).await;
    let warning = notes_of(&h, &bob, "").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let dismissed = post(
        &h,
        &format!("/api/v1/notifications/{warning}/dismiss"),
        &bob.token,
        "",
    )
    .await;
    assert_eq!(dismissed.status, StatusCode::OK, "{}", dismissed.body);
    assert!(of_type(&notes_of(&h, &bob, "").await, "moderation_warning").is_empty());
    let report = of_type(&notes_of(&h, &keeper, "").await, "admin.report")[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let dismissed = post(
        &h,
        &format!(
            "/api/v1/notifications/{}/dismiss",
            report.replace('|', "%7C")
        ),
        &keeper.token,
        "",
    )
    .await;
    assert_eq!(dismissed.status, StatusCode::OK);
    assert!(of_type(&notes_of(&h, &keeper, "").await, "admin.report").is_empty());
}

#[tokio::test]
async fn with_moderation_off_no_new_notification_types_appear() {
    let h = moderation_off().await;
    let keeper = admin(&h, "keeper").await;
    let alice = member(&h, "alice").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=x").await;
    file_report(&h, &alice, &bob, &[&status]).await;
    raw_action(&h, "limit", "done", None).await.unwrap();
    sqlx::query("UPDATE moderation_actions SET target_id = $1")
        .bind(bob.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    for m in [&keeper, &bob] {
        let list = notes_of(&h, m, "").await;
        assert!(of_type(&list, "admin.report").is_empty());
        assert!(of_type(&list, "moderation_warning").is_empty());
    }
}

// --- Task 6.2: dashboard notices ---------------------------------------------------------

#[tokio::test]
async fn the_dashboard_lists_notices() {
    let h = on_both().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let page = console(&h, &bob, "GET", "/account", None).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains("Moderation notices"), "none yet");
    let status = post_status(&h, &bob, "status=bad").await;
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    let page = console(&h, &bob, "GET", "/account", None).await;
    assert!(page.body.contains("Moderation notices"), "{}", page.body);
    assert!(page.body.contains("rule 1"));
    assert!(page.body.contains(&iri_of(&status)));
    assert!(page.body.contains(&held_note(&bob, &status)));
    let h = moderation_off().await;
    let bob = member(&h, "bob").await;
    raw_action(&h, "limit", "done", None).await.unwrap();
    sqlx::query("UPDATE moderation_actions SET target_id = $1")
        .bind(bob.id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let page = console(&h, &bob, "GET", "/account", None).await;
    assert!(!page.body.contains("Moderation notices"));
}

// --- Mastodon Tier 2 (spec 2026-12-18, T3): an edited post's history ------------------

async fn tier_2_and_moderation() -> Harness {
    let mut switches = Switches::tier_2();
    switches.moderation = true;
    harness_switched(switches).await
}

async fn edit_status(h: &Harness, m: &Member, status: &Value, text: &str) {
    let reply = call(
        h,
        "PUT",
        &format!("/api/v1/statuses/{}", status["id"].as_str().unwrap()),
        Some(&m.token),
        Some(&format!("status={text}")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "edit: {}", reply.body);
}

#[tokio::test]
async fn removing_an_edited_post_holds_its_history() {
    let h = tier_2_and_moderation().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=first").await;
    edit_status(&h, &bob, &status, "second").await;
    let id = status["id"].as_str().unwrap();
    let edits = format!("{}edits/{id}", root_of(&bob));
    assert!(exists_in_pod(&h, &bob, &edits));
    remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    assert!(
        !exists_in_pod(&h, &bob, &edits),
        "its audience can't read it"
    );
    assert!(exists_in_pod(
        &h,
        &bob,
        &format!("{}moderation/held/edits/{id}", root_of(&bob))
    ));
}

#[tokio::test]
async fn restoring_it_restores_the_history() {
    let h = tier_2_and_moderation().await;
    let keeper = admin(&h, "keeper").await;
    let bob = member(&h, "bob").await;
    let status = post_status(&h, &bob, "status=first").await;
    edit_status(&h, &bob, &status, "second").await;
    let id = status["id"].as_str().unwrap();
    let removed = remove(&h, &keeper, &bob, &iri_of(&status)).await.unwrap();
    restore(&h, &keeper, removed.action_id).await.unwrap();
    assert!(exists_in_pod(
        &h,
        &bob,
        &format!("{}edits/{id}", root_of(&bob))
    ));
    let history = get(
        &h,
        &format!("/api/v1/statuses/{id}/history"),
        Some(&bob.token),
    )
    .await
    .json();
    assert_eq!(history.as_array().unwrap().len(), 2, "{history}");
    assert!(history[0]["content"].as_str().unwrap().contains("first"));
    assert!(history[1]["content"].as_str().unwrap().contains("second"));
    // The Update is back in the outbox beside the Create.
    let pod = h.stores.pod(bob.id).unwrap();
    let read = pod.read_store();
    let types: Vec<String> = brolly_store::collection::members(&read, &bob.outbox())
        .iter()
        .filter_map(|a| brolly_store::collection::record_type(&read, a))
        .collect();
    assert!(types.iter().any(|t| t == "Create"), "{types:?}");
    assert!(types.iter().any(|t| t == "Update"), "{types:?}");
}
