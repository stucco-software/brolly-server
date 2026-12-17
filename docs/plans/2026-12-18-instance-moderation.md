# Instance Moderation — Implementation Plan

<!-- doc-paths: skip -->
<!-- The plan names files it creates (the moderation module and its store
     half, three admin templates, the migration, ADR 0028, a test binary),
     so not every path it cites resolves until it lands. -->

> **For agentic workers:** REQUIRED: Use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Admins see members' reports in a queue and can act on them: remove posts (by moving them into the author's own owner-only hold), restore them, limit, suspend, dismiss and resolve. Every action is logged, reported posts are snapshotted at filing, Bluesky is told through ordinary delete commits and the existing account takedown, and the member acted on is told. Everything ships dormant behind `INSTANCE_MODERATION = false`.

**Architecture:** Six chunks.
- **Chunk 1, foundations.** The switch, the harness, the migration, `moderation_db`.
- **Chunk 2, evidence and the queue's data.** Snapshot at filing, resolution, the purge step.
- **Chunk 3, the hold.** The `ldp` overlay, `remove_post` for notes and records with their media, `restore_post`, the failure order.
- **Chunk 4, accounts.** Limit and unlimit with every filter and the cache, suspend, unsuspend and delete written to the log.
- **Chunk 5, the console.** Pages, actions, tabs, the overview figure, the same-origin entries.
- **Chunk 6, telling people, docs, the suite.** `moderation_warning`, `admin.report`, dashboard notices, ADR 0028, docs, the final gate.

**Tech Stack:** Rust 2024, axum 0.8, Askama (the console's templates), oxigraph 0.5, sqlx 0.8. No new crates.

**Spec:** `docs/specs/2026-12-18-instance-moderation.md`. Read M1 and M10 before Chunk 1, M2 before Chunk 2, M3–M5 and M9 before Chunk 3, M6 before Chunk 4, M8 and M11 before Chunk 5, M7 before Chunk 6.

**Execution model (speed mode, as for Tier 1).** Write every task in order and commit locally after each one; never push. Each commit passes `cargo fmt --check`, `cargo check` and `clippy -D warnings`. Tests are written in the same commit as the code they cover, and run in Task 6.4 (one review, then the suite in every combination). Tests: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock CARGO_INCREMENTAL=0`, `-j 2`, `--no-fail-fast`. Never delete anything under `target/` while cargo runs.

---

## SPEC CONFLICT notes (read before starting)

1. **`ldp` has no config struct** and some twenty entry points. **Resolution** (spec M3): `pub static HOLD_OVERLAY: AtomicBool` in `adapters/solid/src/ldp.rs`, with `pub fn set_hold_overlay(on: bool)`. `main.rs` calls it once from `AppState::instance_moderation`. `brolly_test_support`'s harness constructor calls it from `instance_moderation()`. `check` reads it with `Ordering::Relaxed`. Task 3.1.
2. **`xrpc::commit_write` is private** and returns a `Response` on error. **Resolution:** make it `pub(crate)`. `moderation` maps its `Err(Response)` to `RemoveError::Delete(status)` by reading the response status, and logs the body. Task 3.3.
3. **`delete_status`'s body is inline in the handler.** **Resolution:** factor `pub(crate) async fn delete_note(state, author: &User, note_iri: &str) -> Result<Value, DeleteNoteError>` (returns the deleted status JSON). The handler keeps its auth and response mapping. Behaviour unchanged, and existing tests cover that. Task 3.2.
4. **The disable, enable and delete handlers** must write audit rows only with the switch on. Their confirmation page must render exactly as today with it off. **Resolution:** `ConfirmPage` gains `reason_field: bool` and `report: Option<Uuid>`, both false/None when off. The template wraps the new inputs in `{% if reason_field %}`. Task 4.3.
5. **Notifications are assembled in `mastodon_api::notifications`** from the inbox scan (Tier 1). **Resolution:** after the inbox list is built, merge `moderation::notices_for(state, viewer)` (warnings, plus reports for admins) by `created_at`, before paging. Ids `w|…` and `r|…` go through the existing dismissed set and id parsing. Task 6.1.
6. **The AppState literal sweep:** `grep -rln "mastodon_tier_1:" server/tests adapters/*/tests` (21 files). Each gains `instance_moderation: brolly_test_support::instance_moderation(),` on the next line. `brolly-admin`'s `AppState` constructions get `instance_moderation: false`. Task 1.1.

---

## Chunk 1: Foundations

### Task 1.1: The switch and the harness

**Files:**
- Create: `server/src/moderation.rs` (the const and module docs only, for now)
- Modify: `server/src/lib.rs` (`pub mod moderation; pub mod moderation_db;`, `AppState::instance_moderation: bool`, `AppState::limited_cache`), `server/src/main.rs`, `server/src/bin/*` where `AppState` is built, `test-support/src/lib.rs` (`instance_moderation()`), the 21 test files

- [ ] `pub const INSTANCE_MODERATION: bool = false;`, documented like `MASTODON_TIER_1` ("flip after `MASTODON_TIER_1`, once verified on test.brolly.cc").
- [ ] `limited_cache: Arc<RwLock<Option<(Instant, Arc<HashSet<Uuid>>)>>>` on `AppState` (default `None`). It's filled in Task 4.1.
- [ ] The test-support helper reads `BROLLY_TEST_INSTANCE_MODERATION == "1"`.
- [ ] Sweep (conflict 6).
- [ ] Commit: `feat(server): the instance moderation switch, dormant (item 3, M10)`

### Task 1.2: The migration

**Files:**
- Create: `migrations/20261218000001_instance_moderation.sql` (spec M1, verbatim)
- Modify: `migrations/checksums.txt` (the line in the existing format; compute it the way the pin test expects: run the migrations pin test once and copy the reported checksum), `migrations/README.md` (`instance_moderation*` → brolly-server)

- [ ] Tests: the migrations pin test passes. `server/tests/instance_moderation.rs::the_migration_adds_the_tables`: a fresh harness can insert one row into each new table and the new `reports` columns.
- [ ] Commit: `feat(migrations): moderation actions, evidence, limits, report resolution (item 3, M1)`

### Task 1.3: `moderation_db`

**Files:**
- Create: `server/src/moderation_db.rs`

Functions (all `&PgPool` or `&mut PgConnection`, `sqlx::Error` out):
- `open_reports(pool, before: Option<OffsetDateTime>, limit) -> Vec<ReportRow>`
- `resolved_reports(pool, before, limit)`
- `report(pool, id) -> Option<ReportRow>`
- `count_open(pool) -> i64`
- `resolve(conn, id, by: Uuid, resolution: Resolution, purge_after: OffsetDateTime) -> bool`: only if still open; returns whether it resolved.
- `insert_evidence(conn, report_id, iri, &Value)` and `evidence(pool, report_id) -> Vec<(String, Value, OffsetDateTime)>`.
- `purge_evidence(pool, now, limit) -> u64`: deletes evidence rows for up to `limit` reports past `evidence_purge_after`.
- `insert_action(conn, &NewAction) -> Uuid`
- `actions(pool, member: Option<Uuid>, before, limit) -> Vec<ActionRow>`
- `action(pool, id)`
- `actions_for_target(pool, target, limit)`
- `limit(conn, user, by)`, `unlimit(conn, user)`, `limited_ids(pool) -> HashSet<Uuid>`, `is_limited(pool, user)`

`ReportRow` carries everything in `reports` plus the reporter's and target's usernames, joined (`LEFT JOIN users`).

- [ ] Tests in `instance_moderation.rs`:
  - `resolve_happens_once` (a second resolve answers false);
  - `purge_removes_only_past_evidence`;
  - `actions_page_newest_first_and_filter_by_member`;
  - `limited_ids_reflects_limit_and_unlimit`;
  - `an_action_survives_both_accounts_deletion` (`SET NULL`, names kept).
- [ ] Commit: `feat(server): moderation_db, the queue, log, evidence and limits (item 3, M1)`

---

## Chunk 2: Evidence and resolution

### Task 2.1: Evidence at filing

**Files:**
- Modify: `server/src/mastodon_moderation.rs` (`report`)

- [ ] With `state.instance_moderation`, run the `reports` insert in a transaction. For each validated IRI, read the note (`collection::read_record` on the target's pod) and `insert_evidence` in the same transaction. If reading a note fails, store `{"unavailable": true}` for it rather than failing the report. With moderation off, keep the existing single insert path unchanged.
- [ ] Tests:
  - `filing_captures_evidence`;
  - `evidence_outlives_the_author_deleting_the_post`;
  - `with_moderation_off_no_evidence_is_captured`.
- [ ] Commit: `feat(mastodon): a report snapshots what it reports (item 3, M2)`

### Task 2.2: Resolution and the purge step

**Files:**
- Modify: `server/src/moderation.rs` (`resolve_report(state, admin, id, Resolution, reason)`, `const EVIDENCE_RETENTION: time::Duration = 180 days`, `pub async fn pass_step(state, now) -> u64`), `server/src/recovery.rs` (call `pass_step` when `state.instance_moderation`; `PassReport::evidence_purged`, logged in the pass line like the media counters)

- [ ] `resolve_report` writes `resolve`, and a `dismiss_report` or `resolve_report` action row, in one transaction.
- [ ] Tests:
  - `resolving_sets_the_purge_date_and_logs`;
  - `the_pass_purges_due_evidence`;
  - `the_pass_reports_evidence_purged`.

  Update any `PassReport` literal tests to include the new field, defaulting to 0.
- [ ] Commit: `feat(server): reports resolve, and their evidence is purged after 180 days (item 3, M2)`

---

## Chunk 3: The hold

### Task 3.1: The overlay

**Files:**
- Modify: `adapters/solid/src/ldp.rs` (`HOLD_OVERLAY`, `set_hold_overlay`, a `held(path)` helper: path starts with `/~/moderation/held/` or equals `/~/moderation/held`, and the rule in `check` right after the owner short-circuit), `server/src/main.rs`, `test-support/src/lib.rs` (call `set_hold_overlay(instance_moderation())` in the harness constructor)

- [ ] **Unit tests in `ldp.rs`:**
  - with the overlay on, a non-owner is refused Read, Write and Control on `held/x` even with a public ACL;
  - the owner is allowed;
  - with the overlay off, the ACL decides.
- [ ] **Integration tests in `instance_moderation.rs`:**
  - `held_resources_are_owner_only_over_http`, with an anonymous reader, another member, and a public ACL written by the owner;
  - `the_owner_can_read_and_delete_held_posts`.
- [ ] Commit: `feat(solid): the hold is owner-only whatever its ACLs say (item 3, M3)`

### Task 3.2: Removing a note

**Files:**
- Modify: `server/src/mastodon_api.rs` (factor `delete_note`, conflict 3), `server/src/moderation.rs` (`remove_post`, its `Target` classification, `hold_note`, `hold_media`, the `.meta` triples `brolly:heldAt`/`heldBy`/`heldFrom`/`heldFor`, `ensure_hold` creating `/~/moderation/` and `held/` with an owner-only `.acl` inside the write, the way `layout::ensure` does for `/~/at/`)

- [ ] **Order (spec M4):**
  1. Take the member lock.
  2. Classify the IRI.
  3. Copy the note and its `.acl` into the hold. Move each sole-referenced attachment under `/~/media/` into `held/media/` (a `quads_for_pattern(None, as:attachment, NamedNode(media), None)` over the member's pod, excluding this note's graph).
  4. Run `delete_note`.
  5. Write the action row.
- [ ] **On a failed delete:** keep the hold, write the action row with `reason` suffixed " (removal failed: …)", and return `RemoveError::Delete`.
- [ ] **On a retry:** if the held copy exists with equal content, skip to the delete.
- [ ] Tests:
  - `removing_a_note_holds_it_and_unpublishes_it`;
  - `a_follower_loses_the_removed_note`;
  - `a_sole_attachment_moves_with_the_note`;
  - `a_shared_attachment_stays`;
  - `removing_twice_is_already_removed`;
  - `removing_an_author_deleted_note_is_already_removed`.
- [ ] Commit: `feat(server): a moderator removes a note into its author's hold (item 3, M4)`

### Task 3.3: Removing a record

**Files:**
- Modify: `server/src/xrpc.rs` (`commit_write` `pub(crate)`, conflict 2), `server/src/moderation.rs` (`hold_record`; blobs: for each CID in the record, `blob_index::referenced_any` minus this record, and if sole, move the `/~/media/` file whose `brolly:blobDigest` matches into `held/media/` without the `uploadedVia` mark)

- [ ] Accept both `https://…/~/at/<nsid>/<rkey>` and `at://<did>/<nsid>/<rkey>` (DID → member through `db::find_by_did`).
- [ ] **Tests**, each under `ONE_WRITE_PATH` from the env:
  - `removing_a_record_deletes_it_from_the_repo`: `getRecord` not found, `getRepo` CAR without it, the firehose's last commit has a delete op for the path;
  - `the_removed_records_blob_is_held_and_not_served`: `getBlob` 404, and the held file exists;
  - `media_cleanup_never_deletes_held_media`: run the cleanup step past 24 h, and the held file stays;
  - `a_failed_record_delete_keeps_the_hold_and_retries`: refuse inserts into `atproto_firehose` as in `xrpc.rs`'s helpers, remove, allow, remove again.
- [ ] Commit: `feat(server): a moderator removes a Bluesky record; the repo deletes it in a commit (item 3, M4, M9)`

### Task 3.4: Restoring

**Files:**
- Modify: `server/src/moderation.rs` (`restore_post(state, admin, action_id, reason)`)

- [ ] **Note:**
  1. Refuse if `/~/notes/<id>` exists.
  2. Move held media back to `/~/media/`.
  3. Move the note and its `.acl` back.
  4. Re-index through the instance processor's indexing for a public or unlisted note: the same call `outbox::deliver` makes for the instance actor, invoked with the stored `Create` reconstructed from the note. Don't deliver to anyone.
- [ ] **Record:** refuse if the path exists, move blobs back (re-marking `uploadedVia` from the held `.meta`'s original), then `PlannedWrite::create(collection, rkey, record)` through `commit_write`.
- [ ] Write a `restore_post` action row referencing the original.
- [ ] Tests:
  - `a_restored_note_answers_by_its_old_id_and_is_not_redelivered`;
  - `a_restored_record_is_recommitted`;
  - `restore_refuses_an_occupied_path`.
- [ ] Commit: `feat(server): a removed post can be restored (item 3, M5)`

### Task 3.5: The startup check

**Files:**
- Modify: `server/src/moderation.rs` (`startup_check(state)`), `server/src/main.rs` (spawned after migrations when on)

- [ ] For each active member, if `/~/moderation/held/` exists and holds a resource with no `brolly:heldFor` in its `.meta`, `tracing::warn!` with the username and the path. It changes nothing.
- [ ] Test: `an_unmarked_hold_is_logged_not_moved`. Capture with `tracing-test` if it's already a dev-dependency; otherwise assert the function's returned list.
- [ ] Commit: `feat(server): the flip logs pods with their own /~/moderation/held/ (item 3, D12)`

---

## Chunk 4: Accounts

### Task 4.1: Limit and the cache

**Files:**
- Modify: `server/src/moderation.rs` (`limit_account`, `unlimit_account`, each writing the row, the action and clearing `limited_cache`; `limited(state) -> Arc<HashSet<Uuid>>`, refilled after 30 s, single-flight: take the write lock, re-check, query)

- [ ] Tests:
  - `limit_and_unlimit_write_the_log`;
  - `the_cache_clears_on_change`.
- [ ] Commit: `feat(server): limit and unlimit an account (item 3, M6)`

### Task 4.2: Where a limit shows

**Files:**
- Modify: `server/src/mastodon_api.rs` (public timeline, the Account's `limited` in `author_for` when moderation is on and the viewer isn't the account, notifications filter), Tier 1's tag timeline, `server/src/mastodon_search.rs` (accounts and statuses), the directory (Tier 1's `mastodon_search.rs` or wherever `directory` lives)

- [ ] "The viewer follows them" uses the viewer's following set, read once per request (Tier 1's `follows::following`).
- [ ] An exact `lookup` and resolve with an exact handle are unaffected.
- [ ] **Tests:**
  - `a_limited_accounts_posts_leave_the_public_timeline_for_non_followers`;
  - `a_follower_still_sees_them`;
  - `the_directory_and_search_leave_them_out`;
  - `exact_lookup_still_finds_them`;
  - `their_mention_of_a_non_follower_does_not_notify`;
  - `their_mention_of_a_follower_does`;
  - `unlimit_brings_the_notification_back`;
  - `the_account_says_limited_to_others_only`;
  - with moderation off, `limited` is absent and nothing is filtered.
- [ ] Commit: `feat(mastodon): a limited account stays off public places (item 3, M6)`

### Task 4.3: Suspend, unsuspend and delete, logged

**Files:**
- Modify: `server/src/admin.rs` (conflict 4; disable, enable and delete accept `reason` and `report`; when moderation is on they write `suspend`, `unsuspend` or `delete_account` rows, and with `report`, resolve it `actioned`), `server/templates/admin/confirm.html`

- [ ] Write the delete row *before* the account is deleted, in the same request, so `target_id` is set and then nulled by the cascade, and `target_name` keeps it.
- [ ] Tests:
  - `suspend_from_a_report_resolves_it_and_logs`;
  - `enable_logs_unsuspend`;
  - `delete_logs_and_the_row_survives`;
  - `with_moderation_off_the_confirm_page_is_unchanged`, comparing the rendered disable page to a copy of today's HTML captured in the test as a string; strip the CSRF-free parts that vary, such as the username.
- [ ] Commit: `feat(server): suspensions and deletions carry a reason and are logged (item 3, D7)`

---

## Chunk 5: The console

### Task 5.1: The queue and the detail page

**Files:**
- Create: `server/templates/admin/reports.html`, `server/templates/admin/report.html`
- Modify: `server/src/admin.rs` (`reports`, `report` handlers, `tabs()` gaining "Reports (n)" and "Moderation log" when on, overview's open count), `server/src/lib.rs` (routes)

- [ ] **The detail page**, for each reported IRI:
  - **Now:** read live through `social::can_read` as the admin's subject; or find a `remove_post` action with that `subject_iri` and say "removed by a moderator" with the held path; or say "deleted by the author".
  - **When reported:** the evidence rendered through `translate::try_status` and `sanitize`.
- [ ] The prior actions are the target's last 10 rows.
- [ ] Tests:
  - `the_queue_lists_open_reports_for_admins`;
  - `members_and_moderation_off_get_404`;
  - `the_detail_shows_now_and_when_reported`;
  - `the_evidence_is_sanitized_on_render`.
- [ ] Commit: `feat(server): the reports queue in the console (item 3, M8)`

### Task 5.2: Actions from a report

**Files:**
- Modify: `server/src/admin.rs` (`report_remove`, `report_dismiss`, `report_resolve`, plus `limit_confirm`/`limit`/`unlimit` for `/admin/users/{u}/…`), `server/src/lib.rs` (routes; `SAME_ORIGIN_FORMS` gains `/admin/reports/` and `/admin/moderation/`)

- [ ] **Remove:** the posted `iri[]` must be a subset of the report's `status_iris` (else 400). Call `remove_post` for each, and resolve `actioned` when every reported IRI is now removed or gone. Re-render with per-IRI outcomes.
- [ ] Map M11's errors.
- [ ] Tests:
  - `remove_from_a_report_resolves_it`;
  - `an_iri_outside_the_report_is_400`;
  - `dismiss_and_resolve_log_and_resolve`;
  - `limit_guard_refuses_self_and_last_admin`;
  - `every_new_post_is_refused_cross_origin`;
  - `a_reason_over_1000_is_400`.
- [ ] Commit: `feat(server): act on a report from the console (item 3, M8, M11)`

### Task 5.3: The moderation log and restore

**Files:**
- Create: `server/templates/admin/moderation.html`
- Modify: `server/src/admin.rs` (`moderation_log`, `restore_confirm`, `restore`)

- [ ] Tests:
  - `the_log_lists_newest_first_and_filters_by_member`;
  - `restore_from_the_log`;
  - `restore_of_a_non_removal_is_404`.
- [ ] Commit: `feat(server): the moderation log, with restore (item 3, M5, M8)`

---

## Chunk 6: Telling people, docs, the suite

### Task 6.1: Notifications

**Files:**
- Modify: `server/src/moderation.rs` (`notices_for(state, viewer) -> Vec<Notice>`: warnings from `actions_for_target`, and for admins the open reports), `server/src/mastodon_api.rs` (merge, conflict 5; `AccountWarning` and `Report` entity JSON; `types[]`/`exclude_types[]` honour `moderation_warning` and `admin.report`)

- [ ] Tests:
  - `the_author_gets_a_moderation_warning`;
  - `a_limit_warns_silence`;
  - `admins_get_admin_report_until_resolved`;
  - `members_never_get_admin_report`;
  - `w_and_r_ids_dismiss_raw_and_encoded`;
  - with moderation off, no new types appear.
- [ ] Commit: `feat(mastodon): moderation warnings and admin report notifications (item 3, M7)`

### Task 6.2: Dashboard notices

**Files:**
- Modify: `server/src/account.rs`, its template (a "Moderation notices" section, only with moderation on and only when there are any)

- [ ] Test: `the_dashboard_lists_notices`.
- [ ] Commit: `feat(server): the dashboard shows moderation notices (item 3, M7)`

### Task 6.3: ADR 0028 and docs

**Files:**
- Create: `docs/architecture/adr/0028-a-removal-moves-into-the-members-hold.md`, recording D2, D3 and D4 and the alternatives (overlay, deletion, PDS takedownRef)
- Modify: `docs/architecture/adr/README.md`, `docs/social-api.md` (limited accounts, the two notification types), `docs/deploying.md` (the flip order: Tier 1, then moderation)

- [ ] Commit: `docs(adr): 0028, a removal moves into the member's hold (item 3, Rollout)`

### Task 6.4: Review and the suite

- [ ] Self-review the whole diff against the spec:
  - **privacy:** evidence visible only to admins; the hold owner-only; `admin.report` only to admins;
  - **switch-off parity:** routes 404, confirmation pages unchanged, overlay inert;
  - **failure order:** the hold is never lost.
- [ ] Full suite in `ONE_WRITE_PATH PROFILE_SYNC MEDIA_SYNC MASTODON_TIER_1 INSTANCE_MODERATION`:
  - `0 1 0 0 0`;
  - `0 1 1 1 1`;
  - `0 1 0 0 1`;
  - `1 1 1 1 1`.

  Log each to `/tmp/im-<combo>.log`. Known flakes: PoolTimedOut, `blob_bytes_count_towards_the_pod_quota`, and disk-full docker errors; rerun that binary alone before calling something a failure. Check `df -h /` between combos.
- [ ] Commit any fixes as `fix(...): ... (item 3, fixes)`.
