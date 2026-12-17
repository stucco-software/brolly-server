# Instance Moderation — Implementation Plan

<!-- doc-paths: skip -->
<!-- The plan names files it creates (the moderation module and its store
     half, the hold module, four admin templates, the migration, ADR 0028, a
     test binary), so not every path it cites resolves until it lands. -->

> **For agentic workers:** REQUIRED: Use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Admins see members' reports in a queue and act on them:
- remove posts, by copying each into the author's own owner-only hold and then deleting it through the ordinary path;
- restore removed posts;
- limit, suspend, dismiss and resolve.

Every action is logged (pending, then done or failed). Reported posts are snapshotted at filing. Bluesky is told through ordinary delete commits and the existing account takedown, and the member acted on is told. Everything ships dormant behind `INSTANCE_MODERATION = false`, a per-instance flag on `AppState`.

**Architecture:** Six chunks.
- **Chunk 1, foundations.** The switch, the harness, the migration, `moderation_db`.
- **Chunk 2, evidence and resolution.** Snapshot at filing, resolution, the purge step.
- **Chunk 3, the hold.** `is_held` and its enforcement points, `remove_post` for notes and records, `restore_post`.
- **Chunk 4, accounts.** Limit and unlimit with every filter and the cache; suspend, unsuspend and delete written to the log.
- **Chunk 5, the console.** Pages, actions, the media route, the member remove page, the log with Restore and Retry, tabs, the overview figure, the same-origin entries.
- **Chunk 6, telling people, docs, the suite.** `moderation_warning` and `admin.report` inside `notifications_for`, dashboard notices, ADR 0028, docs, the final gate.

**Tech Stack:** Rust 2024, axum 0.8, Askama (the console's templates), oxigraph 0.5, sqlx 0.8. No new crates.

**Spec:** `docs/specs/2026-12-18-instance-moderation.md`. Read these before each chunk:
- Chunk 1: M1 and M10.
- Chunk 2: M2.
- Chunk 3: M3–M5 and M9.
- Chunk 4: M6.
- Chunk 5: M8 and M11.
- Chunk 6: M7.

**Execution model (speed mode, as for Tier 1):**
- Write every task in order and commit locally after each one; never push.
- Each commit passes `cargo fmt --check`, `cargo check` and `clippy -D warnings`.
- Tests are written in the same commit as the code they cover, and run in Task 6.4 (one review, then the suite in every combination).
- Tests run with `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock CARGO_INCREMENTAL=0`, `-j 2` and `--no-fail-fast`.
- Never delete anything under `target/` while cargo runs.

---

## SPEC CONFLICT notes (read before starting)

1. **The flag is per instance, never a global.** Tests build `AppState` as a literal in 21 files, and on and off tests share a process. **Resolution** (spec M3, M10):
   - `brolly_solid::hold::is_held(store, base, path) -> bool` is a pure store read: under `/~/moderation/held/`, and its `.meta` carries `brolly:heldFor`.
   - Callers with `AppState` check `state.instance_moderation` first: `pod.rs`, `social::can_read`, `profile.rs`'s eligibility probe.
   - The ATProto avatar check gets a predicate from its server caller.
   - `ldp` is untouched.

   Task 3.1.
2. **The member lock is a non-reentrant tokio mutex,** and `xrpc::commit_write` (around `xrpc.rs:2057`) and `record_write::write` (`record_write.rs:243`) each take it themselves. **Resolution:**
   - `remove_post` and `restore_post` take the lock with `member_locks::finish_holding` only for their own hold write (or, on restore of a note, the single put-back write), and release it before calling a delete or create path.
   - The handler runs the whole action in `tokio::spawn` and awaits the handle, so a closed tab can't cancel it halfway.

   Tasks 3.2–3.4.
3. **`xrpc::commit_write` is private** and returns a `Response` on error. **Resolution:** make it `pub(crate)`, with no new parameters. `moderation` maps `Err(Response)` to `ActionError::Delete { status, body }`, which is logged and stored in the row's `error`. Task 3.3.
4. **`delete_status`'s body is inline in the handler,** and a note `PUT` by a Solid client has no carrier, so the outbox `Delete` removes nothing. **Resolution:**
   - Factor `pub(crate) async fn delete_note(state, author: &User, note_iri: &str) -> Result<Value, DeleteNoteError>`. The handler keeps its auth and response mapping.
   - `remove_post` re-reads the IRI after it. If the note is still there, one pod write removes it and its `.acl`, and the instance processor runs on a synthesized `Delete` (not delivered) for the index and reply pointers.

   Task 3.2.
5. **Notification ids are compared as text** (`mastodon_api.rs` paging, `mastodon_state.rs` marker count and `GET /notifications/{id}`). **Resolution:**
   - Mint `{time}|moderation_warning|{action id}` and `{time}|admin.report|{report id}`, with `{time}` in the existing ids' format.
   - Merge them, and apply the limit filter, inside `notifications_for`, so every caller agrees.

   Task 6.1 (and 4.2 for the filter).
6. **The AppState literal sweep:** `grep -rln "mastodon_tier_1:" server/tests adapters/*/tests` (21 files). Each gains `instance_moderation: brolly_test_support::instance_moderation(),` on the next line. `src/bin/admin.rs` builds no `AppState`, so nothing changes there. Task 1.1.
7. **The outbox Delete removes the outbox entry and its carrier `Create`** (`outbox.rs` around 364–416, `processor.rs` around 126–155). **Resolution:**
   - The hold keeps the carrier at `held/activities/<id>`, with `brolly:heldReceived`.
   - Restore puts it back, then calls `inbox::deliver(w, outbox, create, received)` in the same pod write, delivering to no one.

   Tasks 3.2 and 3.4.

---

## Chunk 1: Foundations

### Task 1.1: The switch and the harness

**Files:**
- Create: `server/src/moderation.rs` (the const and module docs only, for now)
- Modify:
  - `server/src/lib.rs`: `pub mod moderation; pub mod moderation_db;`, plus `AppState::instance_moderation: bool` and `AppState::limited_cache`;
  - `server/src/main.rs`;
  - `test-support/src/lib.rs`: `instance_moderation()`;
  - the 21 test files.

- [ ] `pub const INSTANCE_MODERATION: bool = false;`, documented like `MASTODON_TIER_1` ("flip after `MASTODON_TIER_1`, once verified on test.brolly.cc").
- [ ] Add `limited_cache: Arc<tokio::sync::Mutex<Option<(Instant, Arc<HashSet<Uuid>>)>>>` on `AppState`, default `None`. It's filled in Task 4.1.
- [ ] The test-support helper reads `BROLLY_TEST_INSTANCE_MODERATION == "1"`.
- [ ] Sweep (conflict 6).
- [ ] Commit: `feat(server): the instance moderation switch, dormant (item 3, M10)`

### Task 1.2: The migration

**Files:**
- Create: `migrations/20261218000001_instance_moderation.sql` (spec M1, verbatim: the resolution CHECK, and `reverses`, `outcome`, `error` with the one-reversal index)
- Modify:
  - `migrations/checksums.txt`: add the line in the existing format. Run the migrations pin test once and copy the checksum it reports.
  - `migrations/README.md`: `instance_moderation*` → brolly-server.

- [ ] Tests: the migrations pin test passes, plus these in `instance_moderation.rs`:
  - `the_migration_adds_the_tables`;
  - `a_resolution_without_a_time_is_refused`;
  - `a_second_live_reversal_is_refused`.
- [ ] Commit: `feat(migrations): moderation actions, evidence, limits, report resolution (item 3, M1)`

### Task 1.3: `moderation_db`

**Files:**
- Create: `server/src/moderation_db.rs`

Functions (all `&PgPool` or `&mut PgConnection`, `sqlx::Error` out):
- **Reports:**
  - `open_reports(pool, before, limit)`;
  - `resolved_reports(pool, before, limit)`;
  - `report(pool, id)`;
  - `count_open(pool)`;
  - `resolve(conn, id, by, Resolution, purge_after) -> bool`: only if still open.
- **Evidence:**
  - `insert_evidence(conn, report_id, iri, &Value)`;
  - `evidence(pool, report_id)`;
  - `evidence_iri_in(pool, report_id, iri) -> bool`, for the media route: the IRI is a reported status or one of its attachments;
  - `purge_evidence(pool, now, limit) -> u64`: any report past `evidence_purge_after`, open or not;
  - `set_purge_for_deleted_targets(pool, purge_after) -> u64`.
- **Actions:**
  - `insert_action(conn, &NewAction) -> Uuid`, where `NewAction` has an `outcome`;
  - `set_outcome(pool, id, Outcome, error: Option<&str>)`;
  - `actions(pool, member, before, limit)`;
  - `action(pool, id)`;
  - `actions_for_target(pool, target, limit)`;
  - `warnings_for(pool, target, limit)`: `remove_post`, `restore_post`, `limit`, `unlimit` and `unsuspend` rows, `outcome = 'done'` only;
  - `has_live_reversal(pool, id)`;
  - `done_removal_of(pool, subject_iri) -> Option<Uuid>`.
- **Limits:** `limit(conn, user, by)`, `unlimit(conn, user)`, `limited_ids(pool)`, `is_limited(pool, user)`.

`ReportRow` joins the reporter's and target's usernames (`LEFT JOIN users`).

- [ ] Tests:
  - `resolve_happens_once`;
  - `purge_removes_only_past_evidence`;
  - `deleted_targets_get_a_purge_time`;
  - `actions_page_newest_first_and_filter_by_member`;
  - `warnings_skip_reports_and_unfinished_actions`;
  - `limited_ids_reflects_limit_and_unlimit`;
  - `an_action_survives_both_accounts_deletion`.
- [ ] Commit: `feat(server): moderation_db, the queue, log, evidence and limits (item 3, M1)`

---

## Chunk 2: Evidence and resolution

### Task 2.1: Evidence at filing

**Files:**
- Modify: `server/src/mastodon_moderation.rs` (`report`)

- [ ] With `state.instance_moderation`, run the `reports` insert in a transaction, and `insert_evidence` for each validated IRI in the same transaction (`collection::read_record` on the target's pod). A note that fails to read stores `{"unavailable": true}`.
- [ ] With moderation off, keep the existing single insert unchanged.
- [ ] Tests:
  - `filing_captures_evidence`;
  - `evidence_outlives_the_author_deleting_the_post`;
  - `with_moderation_off_no_evidence_is_captured`.
- [ ] Commit: `feat(mastodon): a report snapshots what it reports (item 3, M2)`

### Task 2.2: Resolution and the purge step

**Files:**
- Modify:
  - `server/src/moderation.rs`: `resolve_report(state, admin, id, Resolution, reason)`, `EVIDENCE_RETENTION` (180 days), and `pass_step(state, now) -> (u64, u64)`;
  - `server/src/recovery.rs`: call `pass_step` when `state.instance_moderation`, and add `PassReport::evidence_purged` and `PassReport::evidence_scheduled`, logged like the media counters.

- [ ] `resolve_report` resolves the report and writes a `done` `dismiss_report` or `resolve_report` row, in one transaction.
- [ ] `pass_step`: `set_purge_for_deleted_targets(now + EVIDENCE_RETENTION)`, then `purge_evidence(now, 100)`.
- [ ] Tests:
  - `resolving_sets_the_purge_date_and_logs`;
  - `the_pass_purges_due_evidence`;
  - `the_pass_schedules_a_deleted_targets_evidence`.

  Update `PassReport` literal tests to include the new fields.
- [ ] Commit: `feat(server): reports resolve, and their evidence is purged after 180 days (item 3, M2)`

---

## Chunk 3: The hold

### Task 3.1: `is_held` and where it's enforced

**Files:**
- Create: `adapters/solid/src/hold.rs` (the `HELD` prefix, the vocabulary IRIs `heldAt`, `heldBy`, `heldFrom`, `heldFor`, `heldReceived`, `heldUploadedAt` and `heldUploadedVia`, and `is_held(store, base, path)`, which reads the path's `.meta` for `brolly:heldFor`)
- Modify:
  - `server/src/pod.rs`: for a held path and any subject but the owner, 404 before `ldp`, on every method; for the owner, drop `public=` modes from `WAC-Allow` on a held path;
  - `server/src/social.rs` (`can_read`);
  - `server/src/profile.rs` (the `granted_modes` probe);
  - `adapters/atproto/src/profile.rs`: the avatar eligibility check gains `held: &dyn Fn(&str) -> bool`, and its server caller passes `|p| state.instance_moderation && is_held(...)`.

  Each check runs only with `state.instance_moderation`.

- [ ] **Unit tests in `hold.rs`:** marked → held; unmarked under the prefix → not held; outside the prefix → not held.
- [ ] **Integration tests:**
  - `held_resources_are_404_to_everyone_but_the_owner`: anonymous, another member, and a public ACL written by the owner, on GET, HEAD and OPTIONS;
  - `the_owners_wac_allow_on_a_held_resource_has_no_public_modes`;
  - `the_owner_can_read_and_delete_held_posts`;
  - `an_unmarked_resource_in_a_members_own_held_folder_stays_public`;
  - `a_held_image_is_not_eligible_as_a_profile_image_or_avatar`;
  - `with_moderation_off_nothing_is_refused`.
- [ ] Commit: `feat(server): the hold is owner-only whatever its ACLs say (item 3, M3)`

### Task 3.2: Removing a note

**Files:**
- Modify:
  - `server/src/mastodon_api.rs`: factor out `delete_note` (conflict 4);
  - `server/src/moderation.rs`: `remove_post`, `Target` classification, `ensure_hold` (containers with an owner-only `.acl` and `heldFor "container"`, the way `layout::ensure` makes `/~/at/`), `hold_note` (the note, its `.acl`, the carrier via `processor::carriers` with `heldReceived`), and `hold_media` (copy the resource, its `.acl` and `.meta`, with the upload mark under the held predicates).

- [ ] **Order (spec M4):**
  1. Classify the IRI; refuse "already removed" (`done_removal_of`) or "deleted by the author".
  2. Insert a `pending` row.
  3. Take the lock and write the hold under `finish_holding`, then release the lock.
  4. Run `delete_note`.
  5. Re-read the IRI, and remove a carrierless note directly.
  6. Set the row `done`, or `failed` with `error`.
- [ ] **Retry:** if the held copy exists with equal content, skip to step 4.
- [ ] Tests:
  - `removing_a_note_holds_it_and_its_carrier_and_unpublishes_it`;
  - `a_follower_loses_the_removed_note`;
  - `the_removed_note_leaves_account_statuses`;
  - `a_carrierless_note_is_removed_directly`;
  - `the_attachment_is_copied_then_the_original_goes_with_the_delete`;
  - `removing_twice_is_already_removed`;
  - `removing_an_author_deleted_note_is_deleted_by_the_author`;
  - `a_suspended_authors_note_can_be_removed`;
  - `a_long_error_is_stored_without_breaking_the_reason_check`.
- [ ] Commit: `feat(server): a moderator removes a note into its author's hold (item 3, M4)`

### Task 3.3: Removing a record

**Files:**
- Modify:
  - `server/src/xrpc.rs`: `commit_write` becomes `pub(crate)` (conflict 3);
  - `server/src/moderation.rs`: `hold_record`, plus blobs. Each CID resolves to `/~/media/` by `brolly:blobDigest` and is copied with `hold_media`. After the delete commit, and only with `state.media_sync` and an exact index, each blob that `blob_index::referenced_any` reports unreferenced has its original removed in a follow-up write under the lock.

- [ ] Accept both `https://…/~/at/<nsid>/<rkey>` and `at://<did>/<nsid>/<rkey>` (DID → member through `db::find_by_did`). Refuse an IRI that isn't the target member's.
- [ ] **Tests,** under `ONE_WRITE_PATH` from the env:
  - `removing_a_record_deletes_it_from_the_repo`: `getRecord` not found, `getRepo` CAR without it, the firehose's last commit has a delete op for the path;
  - `with_media_sync_the_sole_blob_404s` (skips unless `media_sync()`);
  - `without_media_sync_removal_never_consults_the_index` (a `media_sync: false` literal);
  - `media_cleanup_never_deletes_held_media`;
  - `a_failed_record_delete_keeps_the_hold_and_the_live_media_and_retries`: refuse inserts into `atproto_firehose` as `xrpc.rs`'s helpers do, remove, allow, retry;
  - `a_suspended_authors_record_can_be_removed`.
- [ ] Commit: `feat(server): a moderator removes a Bluesky record; the repo deletes it in a commit (item 3, M4, M9)`

### Task 3.4: Restoring

**Files:**
- Modify: `server/src/moderation.rs` (`restore_post(state, admin, action_id, reason)`)

- [ ] **Refusals (M5):**
  - the action isn't a `done` `remove_post`;
  - `has_live_reversal`;
  - the held `.meta`'s `heldBy` isn't this action;
  - the held copy is gone.
- [ ] Insert a `pending` `restore_post` row with `reverses`.
- [ ] **Note:** one pod write under the lock (`finish_holding`):
  1. refuse if the original path exists;
  2. copy media back, re-marked from the held predicates;
  3. put the note and its `.acl` back;
  4. put the carrier back;
  5. `inbox::deliver(w, outbox, create, received)`;
  6. run the instance processor on the `Create` for index and reply pointers;
  7. remove the held copies.
- [ ] **Record:**
  1. copy blobs back under the lock, then release it;
  2. `PlannedWrite::create` through `commit_write`;
  3. map the quota refusal to "over quota", and `Deferred` or any other refusal to "restore failed";
  4. on success, remove the held copies under the lock.
- [ ] Set `done` or `failed`.
- [ ] Tests:
  - `a_restored_note_answers_by_its_old_id_and_is_not_redelivered`;
  - `a_restored_note_is_back_in_account_statuses_and_its_author_can_delete_it`;
  - `a_restored_record_is_recommitted`;
  - `restore_refuses_an_occupied_path`;
  - `restore_refuses_twice_and_a_failed_removal`;
  - `restore_of_a_deleted_held_copy_is_refused`;
  - `an_edited_held_copy_restores_as_edited`;
  - `a_quota_refused_restore_keeps_the_hold`.
- [ ] Commit: `feat(server): a removed post can be restored, outbox and all (item 3, M5)`

---

## Chunk 4: Accounts

### Task 4.1: Limit and the cache

**Files:**
- Modify: `server/src/moderation.rs`:
  - `limit_account` and `unlimit_account` each write the limit row and a `done` action, then set `limited_cache` to `None` after commit;
  - `limited(state)`, single-flight under the mutex (M6).

- [ ] Tests:
  - `limit_and_unlimit_write_the_log`;
  - `the_cache_clears_on_change`;
  - `concurrent_misses_query_once` (count queries with a wrapper, or assert the `Arc`s are pointer-equal).
- [ ] Commit: `feat(server): limit and unlimit an account (item 3, M6)`

### Task 4.2: Where a limit shows

**Files:**
- Modify:
  - `server/src/mastodon_api.rs`: the public timeline; the Account's `limited` when moderation is on and the viewer isn't the account; and the notification filter inside `notifications_for`;
  - `server/src/mastodon_social.rs` (`tag_timeline`);
  - `server/src/mastodon_search.rs`: accounts, statuses and the directory.

- [ ] "The viewer follows them" uses the viewer's following set, read once per request.
- [ ] An exact `lookup` and resolve with an exact handle are unaffected.
- [ ] **Tests:**
  - `a_limited_accounts_posts_leave_the_public_and_tag_timelines_for_non_followers`;
  - `a_follower_still_sees_them`;
  - `the_directory_and_search_leave_them_out`;
  - `exact_lookup_still_finds_them`;
  - `their_mention_of_a_non_follower_does_not_notify_in_list_by_id_or_count`;
  - `their_mention_of_a_follower_does`;
  - `unlimit_brings_the_notification_back`;
  - `the_account_says_limited_to_others_only`;
  - with moderation off, `limited` is absent and nothing is filtered.
- [ ] Commit: `feat(mastodon): a limited account stays off public places (item 3, M6)`

### Task 4.3: Suspend, unsuspend and delete, logged

**Files:**
- Modify: `server/src/admin.rs`, `server/templates/admin/confirm.html`

- [ ] **`ConfirmPage`** gains `reason_field: bool` and `report: Option<Uuid>`, both off with moderation off; the template wraps the inputs in `{% if reason_field %}`.
- [ ] **Forms:** disable, enable and delete take `Result<Form<ModerationForm>, FormRejection>` (all fields optional), so a POST with no body still works.
- [ ] **With moderation on:**
  - disable and enable write a `done` `suspend` or `unsuspend` row (`unsuspend` sets `reverses` to the latest `done` `suspend`), and with `report`, resolve it `actioned`;
  - delete inserts a `pending` `delete_account` row before deleting, then sets `done` or `failed`. `target_id` is then nulled by the cascade, and `target_name` keeps the name.
- [ ] Tests:
  - `suspend_from_a_report_resolves_it_and_logs`;
  - `enable_logs_unsuspend`;
  - `delete_logs_pending_then_done_and_the_row_survives`;
  - `a_bodyless_disable_post_still_works`;
  - `with_moderation_off_the_confirm_page_is_unchanged`, comparing to today's rendered HTML captured as a string in the test.
- [ ] Commit: `feat(server): suspensions and deletions carry a reason and are logged (item 3, D7)`

---

## Chunk 5: The console

### Task 5.1: The queue, the detail page and the media route

**Files:**
- Create: `server/templates/admin/reports.html`, `server/templates/admin/report.html`
- Modify:
  - `server/src/admin.rs`: the `reports`, `report` and `report_media` handlers; `tabs()` gains "Reports (n)" and "Moderation log" when on; the overview gains the open count;
  - `server/src/lib.rs`: routes.

- [ ] **"Now",** by a server-side read of the target's pod, not `can_read`: "live", "live, edited since the report", "removed by a moderator" (`done_removal_of`) or "deleted by the author". A report whose target is gone shows "account deleted".
- [ ] **"When reported":** the evidence through `translate::try_status` and `sanitize`.
- [ ] **The media route** streams by a server-side read, from the live path or the hold, only when `evidence_iri_in`. It logs `admin` and `iri` with `tracing::info!`.
- [ ] Tests:
  - `the_queue_lists_open_reports_for_admins`;
  - `members_and_moderation_off_get_404`;
  - `the_detail_shows_now_and_when_reported`;
  - `a_followers_only_post_shows_live_to_an_unaddressed_admin`;
  - `the_evidence_is_sanitized_on_render`;
  - `the_media_route_streams_reported_attachments_only`.
- [ ] Commit: `feat(server): the reports queue in the console (item 3, M2, M8)`

### Task 5.2: Actions from a report, and the member remove page

**Files:**
- Create: `server/templates/admin/remove.html`
- Modify:
  - `server/src/admin.rs`: `report_remove`, `report_dismiss`, `report_resolve`; `remove_confirm` and `remove` for `/admin/users/{u}/remove`; `limit_confirm`, `limit` and `unlimit`;
  - `server/src/lib.rs`: routes; `SAME_ORIGIN_FORMS` gains `/admin/reports/` and `/admin/moderation/`.

- [ ] **Report remove:** `iri[]` ⊆ `status_iris` (else 400). Run `remove_post` for each (spawned, conflict 2); resolve `actioned` when every reported IRI is now removed or gone; re-render with per-IRI outcomes.
- [ ] **Member remove:** one IRI (an at-uri or a pod URL under `/~/notes/` or `/~/at/`), `reason`, optional `report`.
- [ ] Map M11's errors.
- [ ] Tests:
  - `remove_from_a_report_resolves_it`;
  - `an_iri_outside_the_report_is_400`;
  - `the_member_page_removes_a_record_by_at_uri_and_by_pod_url`;
  - `the_member_page_refuses_another_members_iri`;
  - `dismiss_and_resolve_log_and_resolve`;
  - `limit_guard_refuses_self_and_last_admin`;
  - `every_new_post_is_refused_cross_origin`;
  - `a_reason_over_1000_is_400`.
- [ ] Commit: `feat(server): act on a report, or on any post of a member (item 3, M8, M11)`

### Task 5.3: The moderation log, Restore and Retry

**Files:**
- Create: `server/templates/admin/moderation.html`
- Modify: `server/src/admin.rs`: `moderation_log`, `restore_confirm` (showing the held content, and the no-redelivery and strongRef notes) and `restore`

- [ ] Show Restore on a `done`, unreversed `remove_post`. Show Retry (a link to the member remove page prefilled with `subject_iri`) on a `failed` one, or a `pending` one older than 15 minutes, labelled "interrupted".
- [ ] Tests:
  - `the_log_lists_newest_first_and_filters_by_member`;
  - `restore_from_the_log`;
  - `restore_of_a_non_removal_is_404`;
  - `an_old_pending_row_shows_interrupted_with_retry`.
- [ ] Commit: `feat(server): the moderation log, with restore and retry (item 3, M5, M8)`

---

## Chunk 6: Telling people, docs, the suite

### Task 6.1: Notifications

**Files:**
- Modify:
  - `server/src/moderation.rs`: `notices_for(state, viewer)`, holding `warnings_for` rows, plus open reports for admins whose reporter and target both still exist;
  - `server/src/mastodon_api.rs`: merge inside `notifications_for` with the time-shaped ids (conflict 5); add the `AccountWarning` and `Report` entity JSON, with the reporter as the notification's `account`; `types[]` and `exclude_types[]` honour `moderation_warning` and `admin.report`.

- [ ] Tests:
  - `the_author_gets_a_moderation_warning`;
  - `a_limit_warns_silence`;
  - `dismissals_resolutions_and_failed_actions_never_warn`;
  - `admins_get_admin_report_until_resolved_with_the_reporter`;
  - `members_never_get_admin_report`;
  - `a_deleted_reporters_report_gives_no_notification`;
  - `moderation_ids_sort_by_time_among_the_rest`;
  - `get_by_id_and_unread_count_see_them`;
  - `both_kinds_dismiss_raw_and_encoded`;
  - with moderation off, no new types appear.
- [ ] Commit: `feat(mastodon): moderation warnings and admin report notifications (item 3, M7)`

### Task 6.2: Dashboard notices

**Files:**
- Modify: `server/src/account.rs` and its template: a "Moderation notices" section, shown only with moderation on and only when there are any.

- [ ] Test: `the_dashboard_lists_notices`.
- [ ] Commit: `feat(server): the dashboard shows moderation notices (item 3, M7)`

### Task 6.3: ADR 0028 and docs

**Files:**
- Create: `docs/architecture/adr/0028-a-removal-moves-into-the-members-hold.md`. It records D2, D3, D4, D12 and D14, and the alternatives it rejected: an overlay, deletion, a PDS takedownRef, and a process-wide flag.
- Modify:
  - `docs/architecture/adr/README.md`;
  - `docs/social-api.md`: limited accounts, and the two notification types;
  - `docs/deploying.md`: the flip order, Tier 1 then moderation.

- [ ] Commit: `docs(adr): 0028, a removal moves into the member's hold (item 3, Rollout)`

### Task 6.4: Review and the suite

- [ ] Self-review the whole diff against the spec. Check:
  - **privacy:** evidence and the media route are admin-only; the hold is owner-only at every enforcement point; `admin.report` goes only to admins;
  - **switch-off parity:** routes answer 404, confirmation pages are unchanged, `is_held` is never consulted;
  - **locking:** no path holds the member lock across `commit_write`, `record_write::write` or `delete_note`;
  - **failure order:** the hold is never lost, and every pod-touching action has a row before it starts.
- [ ] Run the full suite in each of these combinations of `ONE_WRITE_PATH PROFILE_SYNC MEDIA_SYNC MASTODON_TIER_1 INSTANCE_MODERATION`:
  - `0 1 0 0 0`;
  - `0 1 1 1 1`;
  - `0 1 0 0 1`;
  - `1 1 1 1 1`.

  Log each run to `/tmp/im-<combo>.log`. Known flakes are PoolTimedOut, `blob_bytes_count_towards_the_pod_quota`, and Docker errors when the disk is full; rerun that binary alone before calling something a failure. Check `df -h /` between combinations, and that OrbStack is running.
- [ ] Commit any fixes as `fix(...): ... (item 3, fixes)`.
