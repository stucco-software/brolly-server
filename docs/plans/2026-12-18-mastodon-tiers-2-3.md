# Mastodon Tiers 2–3 and the Bluesky Account Items — Implementation Plan

<!-- doc-paths: skip -->
<!-- The plan names files it creates (tier 2, edits, polls, lists, filters,
     scheduled, streaming, push and bluesky account modules, pure adapter
     modules, two migrations, ADR 0030, seven test files), so not every path
     it cites resolves until it lands. -->

> **For agentic workers:** REQUIRED: Use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every feature Phanpy, Elk, Ivory and the official app put on screen works inside the instance (bookmarks, edits and history, polls, lists, filters, followed and featured tags, endorsements, account notes, thread mutes, follow options, scheduled posts, live streaming, Web Push), and bsky.app's Settings → Account answers (custom handles, chat verified, clear answers for the rest). Member state lives in pods; Postgres holds only push subscriptions, the VAPID key, the scheduled due-queue and the custom handle column. Everything ships dormant behind four switches.

**Architecture:** Ten chunks.
- **Chunk 1, foundations.** The four switches and harness sweep, the migrations, the event bus (no producers yet), the vocab and settings adapter extensions, `ViewerState` and the render context.
- **Chunk 2, small Tier 2 features.** Bookmarks, account notes, thread mutes, follow options, followed tags, featured tags, endorsements.
- **Chunk 3, edits.**
- **Chunk 4, polls.**
- **Chunk 5, lists and filters.**
- **Chunk 6, scheduled statuses.**
- **Chunk 7, the event producers and streaming.**
- **Chunk 8, Web Push.**
- **Chunk 9, the Bluesky account items.**
- **Chunk 10, ADR 0030, docs, the suite.**

**Tech Stack:** Rust 2024, axum 0.8 (`ws` already on), oxigraph 0.5, sqlx 0.8, `tokio::sync::broadcast`, `tokio-tungstenite` 0.24 (already a dependency, used by tests). **New crates:** `aes-gcm` 0.11, `hkdf` 0.13, `hickory-resolver`; `p256` 0.14 moves from server dev-dependencies to dependencies with `ecdh`; `deny.toml` checked for duplicates.

**Spec:** `docs/specs/2026-12-18-mastodon-tiers-2-3.md`. Read S1–S3 and T10–T12 before Chunk 1, T1, T2 and T6 before Chunk 2, T3 before Chunk 3, T4 before Chunk 4, T5 and T7 before Chunk 5, T8 before Chunk 6, S2 and T13 before Chunk 7, T14 before Chunk 8, T15 before Chunk 9. T9, T11 and T16 apply throughout.

**Execution model (speed mode, as for Tier 1 and moderation).** Implementers write every task in order. Each commit passes `cargo fmt --check`, `cargo check` and `clippy -D warnings`. Tests are written in the same commit as the code they cover, listed here by name with a one-line claim, and run at Task 10.3. Commit locally after each task (`feat(…): … (item 5, Tn)`, ending with the `Co-Authored-By` line); never push.

---

## SPEC CONFLICT notes (read before starting)

1. **The test harness has no constructor**; `AppState` is a literal in each test file. **Resolution:** the sweep is `grep -rln "instance_moderation:" server/tests adapters/*/tests`; each literal gains, on the lines after `instance_moderation`, `mastodon_tier_2: brolly_test_support::mastodon_tier_2(), mastodon_streaming: brolly_test_support::mastodon_streaming(), mastodon_push: brolly_test_support::mastodon_push(), bluesky_account: brolly_test_support::bluesky_account(), events: brolly_server::social::events(),`. Task 1.1.
2. **`mastodon_tokens` has no integer id**; its key is `token_hash text`. **Resolution:** `push_subscriptions.token_hash text PRIMARY KEY REFERENCES mastodon_tokens (token_hash) ON DELETE CASCADE`. The authenticated-caller helper in `mastodon_api.rs` must expose the token hash it looked up (add it to the caller struct). Task 1.2 and Task 8.1.
3. **`outbox::deliver` derives recipients itself**, and a vote must go to the author only. **Resolution:** `outbox::deliver_to(state, user, activity, Recipients::Only(vec![actor]))`; `deliver` delegates with `Recipients::Derived`. Task 4.2.
4. **`collection::timeline` takes a type list**; edits add `Update` to it and must not show a note twice. **Resolution:** readers that pass `Create` also pass `Update`, and `timeline::home_with` deduplicates rows by object IRI keeping the newest entry (whose embedded note is the current version). Task 3.2.
5. **`create_status` is one handler**; scheduled posts and the minute pass need its body. **Resolution:** extract `pub(crate) async fn post_status(state, user, params: ComposeParams, now) -> Result<Value, Response>`; the handler parses and calls it. Task 6.1 (but extract in Task 4.1, where polls first touch it, and reuse).
6. **`notifications_for` filters by kind with a closure**; push and streaming need one notification by id. **Resolution:** add `notification_by_id(state, user, id) -> Option<Notification>` that calls `notifications_for` with `wanted` = the id's kind and then picks the id (what `GET /notifications/{id}` already does; factor it out of that handler). Task 7.1.
7. **Media cleanup (ADR 0026) decides "referenced"** from records and notes. **Resolution:** `media::referenced_by_pod_documents(pod)` gains `/~/edits/` and `/~/scheduled/` resources' `brolly:attachment` objects. Task 3.1 (edits), Task 6.1 (scheduled).
8. **Moderation's hold (ADR 0028) moves a note and its `Create`.** **Resolution:** `moderation::remove_post` also copies `/~/edits/{id}` and the note's `Update` activities into the hold, and restore puts them back. Task 3.3.
9. **The handle column is read by `member_by_handle`**, which only parses subdomains. **Resolution:** with `state.bluesky_account`, a handle not under `base` is looked up by `users.atproto_handle`; under `base` as today. Task 9.2.
10. **Time in tests.** Poll expiry, scheduled posts and filter expiry need a clock. **Resolution:** pass `now` into the pure functions and the minute-pass step; tests write already-expired or already-due data instead of sleeping (Tier 1's rule).

## Choices this plan pins

| Question | Answer |
|---|---|
| New class IRIs | `brolly:Bookmark`, `MastodonLists`, `MastodonList`, `MastodonFilters`, `MastodonFilter`, `FilterKeyword`, `FilterStatus`, `FeaturedOnProfile`, `FeaturedTag`, `Endorsement`, `FollowedTag`, `AccountNote`, `ThreadMute`, `PollVote`, `EditHistory`, `EditVersion`, `ScheduledStatus` (`https://brolly.id/ns#…`), consts in `domain/src/vocab.rs`. |
| New predicates | `brolly:status`, `member`, `repliesPolicy`, `exclusive`, `context`, `action`, `keyword`, `wholeWord`, `comment`, `choice`, `pollStartedAt`, `hideTotals`, `showReblogs`, `notify`, `language`, `scheduledAt`, `params`, `attachment`, `version`; `dct:title`, `dct:created` from `DCT`. |
| Entry fragments | `#list-{uuid}`, `#filter-{uuid}`, `#keyword-{uuid}`, `#status-{uuid}`, `#featured-tag-{tag}`, `#endorse-{h}`, `#followed-tag-{tag}`, `#note-{h}`, `#thread-{root id}`, `#vote-{h}`, `#v{n}`, with `h` = first 16 hex of SHA-256 of the IRI. |
| Bus | `pub fn events() -> broadcast::Sender<Event>` with capacity 4096, in `social.rs`. `send` errors ignored. |
| Streaming limits | `PING = 30 s`, `PONG_DEADLINE = 60 s`, `RECHECK = 60 s`, `PER_MEMBER = 16`, `TOTAL = 2000`, `MAX_CLIENT_FRAME = 4096`; an `AtomicUsize` total and a `DashMap`-free `Mutex<HashMap<Uuid, usize>>` per member in `streaming::Connections`, held in `AppState` (default in test literals via `Default`). |
| Push worker | `push::run(state)` spawned in `main.rs` with the switch on; `Semaphore(8)` in flight; per-origin `governor`-free token bucket in a `Mutex<HashMap<String, (Instant, u32)>>`. |
| Push seam | `push::seam::Client` trait (`send(url, headers, body) -> status`), production `hardened_http`; tests install a recording client through `AppState::push_client: Option<Arc<dyn …>>` (None in production). |
| Handle resolver seam | `bluesky_account::Resolve` trait (`txt(name)`, `well_known(domain)`), production `hickory` + `hardened_http`; tests a map, via `AppState::handle_resolver: Option<Arc<dyn …>>`. |
| Migrations | `20261219000001_mastodon_tiers_2_3.sql` (push_subscriptions, instance_vapid_key, scheduled_statuses), `20261219000002_atproto_custom_handles.sql` (`ALTER TABLE users ADD COLUMN atproto_handle text; CREATE UNIQUE INDEX users_atproto_handle_idx ON users (lower(atproto_handle)) WHERE atproto_handle IS NOT NULL;`). Checksum lines added to `migrations/checksums.txt`, rows to `migrations/README.md`. |
| Filter matching | `adapters/mastodon/src/filter.rs`, pure: `text_of(status_json) -> String`, `matches(keyword, whole_word, text) -> bool`, `apply(filters, context, status, now) -> Verdict { Hide, Warn(Vec<FilterResult>), Pass }`. |

## House rules that bite here

- **`brolly-mastodon` never writes** (`server/tests/architecture.rs`): `filter.rs`, `poll.rs`, `lists.rs`, `edits.rs` are pure. Server modules are flat files.
- **No pod read held across an `.await`**; the streaming connection task renders in blocks.
- **Every new route's off answer is exactly today's.** Each test file has an `off` test per route group.
- **Never edit a migration already on origin/main** (nor the reports or moderation migrations).
- **Disk.** Check `df -h /` before builds; clean `target/debug/incremental` only between cargo runs.

## File structure

| File | Responsibility |
|---|---|
| `server/src/tier_2.rs` (new) | `MASTODON_TIER_2`; `ViewerState::load`; settings readers and writers for the new documents. |
| `server/src/mastodon_tier_2.rs` (new) | bookmarks, account notes, thread mutes, followed tags, featured tags, endorsements. |
| `server/src/mastodon_edits.rs` (new) | `PUT /statuses/{id}`, history, source. |
| `server/src/mastodon_polls.rs` (new) | poll get, vote, counting. |
| `server/src/mastodon_lists.rs`, `mastodon_filters.rs`, `mastodon_scheduled.rs` (new) | as named. |
| `server/src/streaming.rs` (new) | `MASTODON_STREAMING`, the WebSocket handler, `Connections`. |
| `server/src/push.rs` (new) | `MASTODON_PUSH`, subscription routes, VAPID, RFC 8291, the worker. |
| `server/src/bluesky_account.rs` (new) | `BLUESKY_ACCOUNT`, `updateHandle`, the account-method answers, `checkAccountStatus`, the resolver. |
| `server/src/social.rs` | `Event`, `Kind`, `events()`. |
| `server/src/outbox.rs` | producers, `deliver_to`, `Update`. |
| `adapters/activitypub/src/processor.rs` | `Update` for notes. |
| `server/src/mastodon_api.rs` | routes, `post_status`, `render` context, notifications kinds, follow options, relationship fields, `notification_by_id`. |
| `adapters/mastodon/src/{filter,poll,lists,edits}.rs` (new), `{translate,timeline,compose,instance,settings}.rs` | pure shapes and stubs. |
| `adapters/atproto/src/plc.rs` | `update_handle`. |
| `server/src/{media,recovery,moderation,xrpc,mastodon_oauth,main,lib}.rs` | as the tasks say. |

---

## Chunk 1: Foundations (S1–S3, T10–T12)

### Task 1.1: The switches

**Files:** Create `server/src/tier_2.rs`, `server/src/streaming.rs`, `server/src/push.rs`, `server/src/bluesky_account.rs` (each with its const and a module doc). Modify `server/src/lib.rs` (modules, `AppState` fields), `server/src/main.rs` (read the four, AND the Mastodon three with `mastodon_tier_1`, log each), `test-support/src/lib.rs` (four helpers, the Mastodon three AND `mastodon_tier_1()`), every `AppState` literal (conflict 1).

- [ ] **Steps:** as S1; `AppState::events` (Task 1.3) goes in the same sweep.
- [ ] **Tests (`server/tests/mastodon_tier_2.rs`, new):** `tier_2_needs_tier_1` (helper with tier 1 off reads false); `with_every_switch_off_the_instance_entities_are_todays` (v1 and v2 instance JSON equal to the pre-change snapshot).
- [ ] **Commit:** `feat(server): the Tier 2, streaming, push and Bluesky account switches, dormant (item 5, S1)`

### Task 1.2: Migrations

**Files:** Create `migrations/20261219000001_mastodon_tiers_2_3.sql` (T8's `scheduled_statuses`, T14's `push_subscriptions` per conflict 2, `instance_vapid_key`), `migrations/20261219000002_atproto_custom_handles.sql`. Modify `migrations/checksums.txt`, `migrations/README.md`.

- [ ] **Tests:** the existing migrations pin test passes with the new checksums; `a_users_custom_handle_is_unique_case_insensitively` (`server/tests/bluesky_account.rs`, new).
- [ ] **Commit:** `feat(migrations): push subscriptions, the VAPID key, the scheduled queue, custom handles (item 5, T8, T14, T15)`

### Task 1.3: The event bus

**Files:** `server/src/social.rs` (`Event`, `Kind`, `events()`), `server/src/lib.rs` (`AppState::events`), `server/src/main.rs`.

- [ ] **Steps:** types as S2; `pub(crate) fn emit(state, event)` that sends only when `state.mastodon_streaming || state.mastodon_push`.
- [ ] **Tests (`social.rs` unit):** `emit_with_both_switches_off_sends_nothing`; `emit_with_no_receiver_is_fine`.
- [ ] **Commit:** `feat(server): an in-process bus of social event pointers (item 5, S2)`

### Task 1.4: Vocab, settings documents, `ViewerState`, the render context

**Files:** `domain/src/vocab.rs`, `adapters/mastodon/src/settings.rs` (new entry kinds and the lists, filters and featured documents' RDF mapping), `server/src/tier_2.rs` (`ViewerState { filters, thread_mutes, followed_tags, lists, follow_options, notes }`, `load(state, user, now)`, writers), `server/src/mastodon_api.rs` (`render` takes `RenderContext`; `translate::Context` gains `bookmarked`, `muted`, `edited_at`, `poll`, `filtered`).

- [ ] **Steps:** one pod read loads every settings document; writers register each document in the private type index on first write; the featured document is written with its public ACL.
- [ ] **Tests (`adapters/mastodon/src/settings.rs` unit):** round-trip per entry kind; `an_unknown_entry_is_kept_on_rewrite`. (`mastodon_tier_2.rs`): `the_featured_document_is_publicly_readable_and_the_others_are_not`.
- [ ] **Commit:** `feat(mastodon): the Tier 2 settings documents and the viewer's state (item 5, S3, T12)`

---

## Chunk 2: Bookmarks, notes, thread mutes, follow options, tags, endorsements (T1, T2, T6)

### Task 2.1: Bookmarks

**Files:** `server/src/mastodon_tier_2.rs`, `adapters/mastodon/src/instance.rs` (`BOOKMARKS_OFF`, out of `EMPTY_READS`), routes.

- [ ] **Tests (`mastodon_tier_2.rs`):** `bookmark_and_list`; `bookmark_is_idempotent`; `unbookmark_removes`; `bookmarks_page_with_link_headers`; `a_bookmark_of_an_unreadable_status_is_404`; `a_bookmarked_status_says_so`; `a_deleted_status_drops_out_of_bookmarks`; `bookmarks_live_in_the_pod_owner_only`; `bookmarks_off_is_the_stub`.
- [ ] **Commit:** `feat(mastodon): bookmarks, one pod resource each (item 5, T1)`

### Task 2.2: Account notes and thread mutes

**Files:** `server/src/mastodon_tier_2.rs`, `server/src/mastodon_api.rs` (`Relationship.note`, `notifications_for` thread-mute drop, `Status.muted`).

- [ ] **Tests:** `a_note_is_stored_and_shown_in_the_relationship`; `an_empty_note_removes_it`; `a_note_over_2000_is_422`; `muting_a_thread_drops_its_notifications`; `a_status_in_a_muted_thread_says_muted`; `muting_a_thread_you_are_not_in_is_422`; `unmute_restores_notifications`; `notes_and_thread_mutes_off_are_404`.
- [ ] **Commit:** `feat(mastodon): private notes on accounts and muted threads (item 5, T2)`

### Task 2.3: Follow options

**Files:** `server/src/mastodon_api.rs` (follow, relationship), `adapters/activitypub/src/follows.rs` or the module holding the edges (options on `Following`/`Requested`, carried on accept), `adapters/mastodon/src/timeline.rs` (`home_with` drops boosts and languages per options), `notifications_for` (`status` kind).

- [ ] **Tests:** `follow_with_reblogs_false_hides_their_boosts`; `follow_with_notify_true_gives_status_notifications`; `follow_with_languages_keeps_only_those`; `following_again_updates_options_without_a_new_follow`; `options_survive_a_request_being_accepted`; `the_relationship_reports_the_options`; `follow_options_off_are_ignored_as_today`.
- [ ] **Commit:** `feat(mastodon): follow with boosts off, with notifications, by language (item 5, T2)`

### Task 2.4: Followed tags

**Files:** `server/src/mastodon_tier_2.rs`, `server/src/mastodon_api.rs` (home merges tag hits).

- [ ] **Tests:** `follow_a_tag_and_list_it`; `a_followed_tags_public_post_reaches_home`; `a_tag_post_already_in_home_shows_once`; `a_blocked_authors_tag_post_stays_out`; `get_tag_says_following`; `an_invalid_tag_is_404`; `followed_tags_off_are_404`.
- [ ] **Commit:** `feat(mastodon): follow hashtags into home (item 5, T6)`

### Task 2.5: Featured tags and endorsements

**Files:** `server/src/mastodon_tier_2.rs`, `server/src/mastodon_social.rs` (account statuses `tagged`), `adapters/mastodon/src/instance.rs` (`max_featured_tags` 10 with tier 2), routes (the Tier 1 `featured_tags` routes get their on branch).

- [ ] **Tests:** `feature_a_tag_and_see_it_on_the_profile_anonymously`; `featured_tag_counts_and_last_status_at`; `the_eleventh_featured_tag_is_422`; `suggestions_are_the_most_used_tags`; `account_statuses_tagged_filters`; `endorse_requires_following`; `endorsements_list_and_show_on_the_profile`; `the_relationship_says_endorsed`; `featured_off_answers_as_today`.
- [ ] **Commit:** `feat(mastodon): featured hashtags and featured accounts on profiles (item 5, T6)`

---

## Chunk 3: Edits (T3)

### Task 3.1: The edit write

**Files:** `server/src/mastodon_edits.rs`, `adapters/mastodon/src/edits.rs` (pure: version struct, history RDF), `adapters/mastodon/src/compose.rs` (re-run compose on the new text, keep the audience), `server/src/media.rs` (conflict 7).

- [ ] **Steps:** T3's pod writes 1–3 in one `Pod::write`; ACL copied for `/~/edits/{id}` on the first edit; the 50-version cap; deleting a status deletes its history in the same write.
- [ ] **Tests (`server/tests/mastodon_edits_polls.rs`, new):** `an_edit_rewrites_the_note_in_place`; `the_history_holds_every_version_oldest_first`; `history_is_readable_by_exactly_the_notes_audience`; `source_is_the_authors_only`; `an_edit_of_someone_elses_status_is_404`; `an_edit_cannot_change_visibility`; `edited_at_is_set`; `the_51st_version_is_422`; `media_dropped_by_an_edit_survives_cleanup_while_history_names_it`; `deleting_the_status_deletes_its_history`; `edits_off_are_404`.
- [ ] **Commit:** `feat(mastodon): edit a post, keeping its history beside it (item 5, T3)`

### Task 3.2: `Update` delivery and processing

**Files:** `server/src/outbox.rs`, `adapters/activitypub/src/processor.rs` (`Update` behind `processor::Flags { undo, update }` (`process_member_with` takes `undo: bool` today); `process_instance_with` updates tag keys), `adapters/mastodon/src/timeline.rs` (conflict 4), every outbox reader's type list (account statuses, search, context).

- [ ] **Tests:** `a_followers_home_shows_the_edited_text`; `a_newly_mentioned_member_receives_the_edit_once`; `an_update_from_a_non_owner_is_refused`; `the_edited_note_shows_once_in_home`; `account_statuses_ignore_update_entries`; `a_public_edit_updates_the_tag_timeline`; `with_tier_2_off_an_update_is_not_processed`.
- [ ] **Commit:** `feat(activitypub): an Update replaces the note a follower holds (item 5, T3)`

### Task 3.3: `update` notifications and moderation

**Files:** `server/src/mastodon_api.rs` (`notifications_for` `update` kind), `server/src/moderation.rs` (conflict 8).

- [ ] **Tests:** `editing_a_boosted_post_notifies_the_booster`; `an_edit_before_the_boost_does_not_notify`; (`server/tests/instance_moderation.rs`) `removing_an_edited_post_holds_its_history`; `restoring_it_restores_the_history`.
- [ ] **Commit:** `feat(mastodon): boosters hear about edits; removals hold the history (item 5, T3)`

---

## Chunk 4: Polls (T4)

### Task 4.1: Creating polls

**Files:** `adapters/mastodon/src/poll.rs` (pure: `Question` shape, options validation, `Poll` entity from note + tally), `server/src/mastodon_api.rs` (extract `post_status`, conflict 5; poll params), `adapters/mastodon/src/translate.rs` and every reader's type checks (`Question` alongside `Note`), `adapters/mastodon/src/instance.rs` (`configuration.polls` with tier 2).

- [ ] **Tests (`mastodon_edits_polls.rs`):** `a_status_with_a_poll_is_a_question`; `multiple_uses_any_of`; `poll_with_media_is_422`; `one_option_or_five_is_422`; `expiry_out_of_range_is_422`; `a_question_renders_in_home_public_account_and_context`; `polls_off_are_ignored_as_today` (the poll params are dropped and a plain note posts, which is today's behaviour).
- [ ] **Commit:** `feat(mastodon): post a poll, as an AS2 Question (item 5, T4)`

### Task 4.2: Voting and counting

**Files:** `server/src/mastodon_polls.rs`, `server/src/outbox.rs` (`deliver_to`, conflict 3), `adapters/mastodon/src/translate.rs` (`is_vote`), `adapters/mastodon/src/timeline.rs`, conversations, context, search, `notifications_for` (skip votes).

- [ ] **Tests:** `a_vote_counts_for_the_author_and_the_voter_sees_own_votes`; `a_second_vote_is_422`; `a_vote_on_an_ended_poll_is_422`; `two_choices_on_a_single_choice_poll_is_422`; `multiple_choice_counts_voters_once`; `votes_received_after_the_end_are_ignored`; `hide_totals_hides_counts_until_the_end_except_for_the_author`; `a_vote_never_shows_in_any_timeline_or_notification_as_a_status`; `a_vote_is_not_in_the_voters_outbox`; `a_vote_goes_only_to_the_author`; `an_unreadable_polls_vote_is_404`; `the_author_may_vote`.
- [ ] **Commit:** `feat(mastodon): vote in polls; votes counted from the author's inbox (item 5, T4)`

### Task 4.3: Poll notifications and edit resets

**Files:** `notifications_for` (`poll`), `server/src/mastodon_edits.rs` (options change resets: `pollStartedAt`).

- [ ] **Tests:** `an_ended_poll_notifies_the_author_and_voters`; `an_open_poll_notifies_nobody`; `editing_the_options_resets_the_votes`; `editing_only_the_text_keeps_the_votes`.
- [ ] **Commit:** `feat(mastodon): poll endings notify; changing the options resets the poll (item 5, T4)`

---

## Chunk 5: Lists and filters (T5, T7)

### Task 5.1: Lists

**Files:** `server/src/mastodon_lists.rs`, `adapters/mastodon/src/lists.rs` (pure: replies policy, exclusive), `server/src/mastodon_api.rs` (unfollow and block remove from lists; home drops exclusive members), `adapters/mastodon/src/instance.rs` (`LISTS_OFF`).

- [ ] **Tests (`server/tests/mastodon_lists_filters.rs`, new):** `create_rename_and_delete_a_list`; `add_and_remove_members`; `adding_someone_not_followed_is_422`; `the_list_timeline_shows_members_posts_and_boosts`; `replies_policy_followed_list_none`; `an_exclusive_lists_members_leave_home`; `unfollowing_removes_from_every_list`; `accounts_lists_names_the_lists`; `the_51st_list_is_422`; `lists_off_are_the_stub_and_404`.
- [ ] **Commit:** `feat(mastodon): lists and list timelines (item 5, T5)`

### Task 5.2: Filters, the store and the endpoints

**Files:** `server/src/mastodon_filters.rs`, `adapters/mastodon/src/filter.rs` (pure), `adapters/mastodon/src/instance.rs` (`FILTERS_OFF`).

- [ ] **Tests (`filter.rs` unit):** `case_insensitive`; `whole_word_boundaries`; `a_keyword_ending_in_punctuation_skips_that_boundary`; `matches_spoiler_media_descriptions_and_poll_options`; `an_expired_filter_matches_nothing`. (`mastodon_lists_filters.rs`): `v2_create_with_keywords`; `keywords_attributes_add_change_destroy`; `filter_statuses_add_and_remove`; `v1_lists_one_filter_per_keyword`; `v1_create_makes_a_one_keyword_v2_filter`; `filters_off_are_the_stub_and_404`.
- [ ] **Commit:** `feat(mastodon): content filters, v2 and v1 (item 5, T7)`

### Task 5.3: Applying filters everywhere

**Files:** `server/src/mastodon_api.rs` (`render` with the context), `server/src/mastodon_social.rs`, `server/src/mastodon_lists.rs`, `notifications_for`.

- [ ] **Tests:** `warn_annotates_in_home`; `hide_drops_in_home_and_lists`; `public_context_applies_to_public_and_tag`; `thread_context_applies_to_context_and_status`; `account_context`; `hide_drops_the_notification`; `a_boost_is_matched_on_the_boosted_post`; `own_posts_are_never_filtered`; `a_status_filter_matches_that_status`.
- [ ] **Commit:** `feat(mastodon): filters warn or hide in every context (item 5, T7)`

---

## Chunk 6: Scheduled statuses (T8)

### Task 6.1: Scheduling and the endpoints

**Files:** `server/src/mastodon_scheduled.rs`, `server/src/mastodon_api.rs` (`scheduled_at` in `create_status`), `server/src/media.rs` (conflict 7), `adapters/mastodon/src/instance.rs` (`SCHEDULED_OFF`).

- [ ] **Tests (`server/tests/mastodon_scheduled.rs`, new):** `scheduled_at_answers_a_scheduled_status_and_posts_nothing`; `too_soon_is_422`; `the_301st_and_the_26th_same_day_are_422`; `list_get_reschedule_delete`; `a_pod_resource_without_a_row_is_listed_and_its_row_recreated`; `a_scheduled_posts_media_survive_cleanup`; `scheduled_off_is_the_stub_and_posts_at_once` (with tier 2 off, `scheduled_at` is ignored, as today).
- [ ] **Commit:** `feat(mastodon): schedule a post; the content waits in the pod (item 5, T8)`

### Task 6.2: Publishing due posts

**Files:** `server/src/recovery.rs` (`publish_due`), `server/src/mastodon_scheduled.rs`.

- [ ] **Tests:** `a_due_post_is_published_by_the_pass_and_removed`; `a_due_post_with_a_poll_and_media_publishes_both`; `a_failing_post_counts_attempts_and_stops_at_five`; `a_row_without_a_resource_is_deleted`; `an_inactive_members_due_post_waits`; `due_posts_wait_while_the_switch_is_off`.
- [ ] **Commit:** `feat(server): the minute pass publishes scheduled posts (item 5, T8)`

---

## Chunk 7: Producers and streaming (S2, T13)

### Task 7.1: Producers

**Files:** `server/src/outbox.rs` (`Delivered`, `Followed`, `Public`), the delete paths (`mastodon_api::delete_status`, the processor's `Delete` delivery in `outbox.rs`, `moderation.rs`), `mastodon_edits.rs` (`Edited`), `mastodon_filters.rs` (`FiltersChanged`), `moderation_db.rs` (`Notice`), `server/src/mastodon_api.rs` (`notification_by_id`, conflict 6).

- [ ] **Tests (`server/tests/mastodon_streaming.rs`, new; subscribe to `state.events` directly):** `a_delivered_post_emits_delivered`; `a_follow_emits_followed`; `a_public_post_emits_public_with_tags`; `a_delete_emits_deleted`; `an_edit_emits_edited`; `a_filter_change_emits_filters_changed`; `a_moderation_warning_emits_notice`; `with_streaming_and_push_off_nothing_is_emitted`.
- [ ] **Commit:** `feat(server): deliveries, deletes, edits and notices announce themselves on the bus (item 5, S2)`

### Task 7.2: The WebSocket endpoint

**Files:** `server/src/streaming.rs`, routes, `adapters/mastodon/src/instance.rs` (streaming URLs).

- [ ] **Steps:** T13: token from the three places, scope, the per-member and total limits, subscribe/unsubscribe, ping/pong, token re-check, client frame limit; `GET /api/v1/streaming/health`.
- [ ] **Tests (`mastodon_streaming.rs`, a `tokio-tungstenite` client):** `the_token_in_the_query_header_or_protocol_connects`; `a_bad_token_is_401_before_upgrade`; `the_17th_connection_is_429`; `subscribe_and_unsubscribe_on_one_socket`; `health_is_ok`; `a_revoked_token_closes_the_socket` (re-check interval shortened through a test constant); `streaming_off_is_404_and_the_instance_has_no_url`.
- [ ] **Commit:** `feat(mastodon): the streaming WebSocket (item 5, T13)`

### Task 7.3: Frames

**Files:** `server/src/streaming.rs`.

- [ ] **Tests:** `user_stream_gets_a_followed_members_post`; `user_stream_gets_a_notification_for_a_favourite`; `user_stream_skips_a_muted_authors_post`; `a_hide_filter_keeps_it_off_the_stream`; `public_stream_gets_public_not_followers_only`; `public_media_only_with_media`; `hashtag_stream_by_tag`; `list_stream_for_members_only_and_only_the_owners_list`; `direct_stream_gets_a_conversation`; `delete_frames_carry_the_bare_id`; `status_update_on_edit`; `filters_changed_on_a_filter_edit`; `a_followed_tag_post_reaches_the_user_stream`; `frames_match_the_rest_rendering` (the payload equals `GET /statuses/{id}` for the viewer).
- [ ] **Commit:** `feat(mastodon): live updates, rendered for each viewer (item 5, T13)`

---

## Chunk 8: Web Push (T14)

### Task 8.1: Keys and subscriptions

**Files:** `server/src/push.rs` (VAPID load-or-create, subscription routes), `server/src/mastodon_api.rs` (caller exposes `token_hash`, conflict 2; `Application.vapid_key`), `adapters/mastodon/src/instance.rs` (`configuration.vapid`), `server/Cargo.toml` (`aes-gcm`, `hkdf`, `p256` `ecdh`).

- [ ] **Tests (`server/tests/mastodon_push.rs`, new):** `the_vapid_key_is_made_once_and_kept`; `subscribe_get_update_delete`; `a_second_subscribe_replaces`; `an_http_endpoint_is_422`; `an_ip_literal_endpoint_is_422`; `a_bad_p256dh_is_422`; `revoking_the_token_or_all_tokens_or_suspending_deletes_the_subscription`; `a_dpop_caller_is_refused_push`; `the_push_scope_is_required`; `push_off_is_404_and_no_vapid_key_is_advertised`.
- [ ] **Commit:** `feat(mastodon): push subscriptions and the instance's VAPID key (item 5, T14)`

### Task 8.2: Encryption and signing

**Files:** `server/src/push.rs` (`encrypt(p256dh, auth, plaintext) -> Vec<u8>`, `vapid_header(key, endpoint, now)`).

- [ ] **Tests (`push.rs` unit):** `rfc_8291_appendix_a_vector` (with the RFC's fixed ephemeral key and salt through a test-only entry); `a_round_trip_decrypts_with_the_subscribers_key`; `the_vapid_jwt_has_aud_exp_sub_and_verifies`.
- [ ] **Commit:** `feat(server): RFC 8291 encryption and RFC 8292 VAPID (item 5, T14)`

### Task 8.3: The worker

**Files:** `server/src/push.rs` (`run`), `server/src/main.rs` (spawn).

- [ ] **Tests (`mastodon_push.rs`, the recording client seam):** `a_mention_pushes_to_a_subscribed_member`; `the_payload_decrypts_to_mastodons_shape`; `alerts_false_sends_nothing`; `policy_followed_and_follower`; `a_muted_authors_favourite_pushes_nothing`; `a_hide_filtered_mention_pushes_nothing`; `a_410_deletes_the_subscription`; `fifty_failures_delete_it`; `a_revoked_tokens_subscription_is_skipped`; `a_members_pushes_arrive_in_order`.
- [ ] **Commit:** `feat(mastodon): push notifications to members' devices (item 5, T14)`

---

## Chunk 9: The Bluesky account items (T15)

### Task 9.1: Chat verification

**Files:** `server/tests/bluesky_account.rs`; fixes, if any, in `server/src/xrpc.rs` / `server/src/appview.rs`.

- [ ] **Tests:** `chat_calls_forward_to_the_resolved_chat_service`; `the_service_auth_jwt_names_the_chat_did_and_the_method`; `an_app_password_without_chat_is_refused`; `a_chat_declaration_record_writes_through_put_record`. These run with every switch value (they assert today's behaviour). If one fails, fix it in this task and say so in the commit.
- [ ] **Commit:** `test(atproto): bsky.app chat goes through the proxy as it should (item 5, T15)`

### Task 9.2: Custom handles

**Files:** `server/src/bluesky_account.rs` (`update_handle`, the resolver seam, `Gate::HandleChange`), `adapters/atproto/src/plc.rs` (`update_handle`), `server/src/xrpc.rs` (`member_by_handle`, conflict 9; route), `server/src/recovery.rs` (handle repair from the PLC log), `server/src/ratelimit.rs`, `server/src/account.rs` or the dashboard template (read-only "Bluesky handle"), `Cargo.toml` (`hickory-resolver`).

- [ ] **Tests (`bluesky_account.rs`, the resolver seam, a fake PLC directory):** `a_custom_domain_with_a_txt_record_becomes_the_handle`; `a_custom_domain_with_well_known_becomes_the_handle`; `the_plc_operation_names_the_new_handle_and_chains_on_prev`; `an_identity_event_is_emitted`; `resolve_handle_finds_the_custom_handle`; `create_session_accepts_the_custom_handle`; `get_session_and_describe_repo_report_it`; `going_back_to_the_default_clears_it`; `another_name_under_the_base_is_refused`; `a_handle_another_member_holds_is_refused`; `a_domain_that_does_not_resolve_to_the_did_is_refused`; `a_did_web_member_is_refused`; `an_app_password_or_oauth_session_is_refused`; `the_eleventh_change_in_a_day_is_429`; `the_minute_pass_repairs_the_column_from_the_plc_log`; `the_username_webid_and_acct_do_not_change`; `update_handle_off_is_501`.
- [ ] **Commit:** `feat(atproto): members can use their own domain as their Bluesky handle (item 5, T15)`

### Task 9.3: The other account methods

**Files:** `server/src/bluesky_account.rs`, `server/src/xrpc.rs` (routes).

- [ ] **Tests:** `email_password_deactivate_delete_point_to_the_dashboard` (one per method, the 400 and its message); `invite_codes_are_empty`; `check_account_status_reads_the_books`; `get_session_reports_email_confirmed`; `account_methods_off_are_501`.
- [ ] **Commit:** `feat(atproto): bsky.app's account settings say where to go (item 5, T15)`

---

## Chunk 10: The record and the suite

### Task 10.1: ADR 0030 and the docs

**Files:** Create `docs/architecture/adr/0030-mastodon-live-events-and-device-state.md` (spec D2, D10, D14, D15, D17: the in-process pointer bus and the one-replica assumption with its way out; scheduled content in the pod and the due time in Postgres; push subscriptions and the VAPID key in Postgres and why; custom handles as a Postgres column with the PLC directory as truth). Modify `docs/architecture/adr/README.md`, `docs/social-api.md` (the new features, "with the instance's switches on" until each flips).

- [ ] **Commit:** `docs(adr): 0030, live events, push and scheduled posts (item 5, Rollout)`

### Task 10.2: Review pass

- [ ] One reviewer over Chunks 1–9 against the spec; fix round. Focus: access checks on every new read path (history, polls, bookmarks, streams, push), the off answers, no pod read across an `.await`, SSRF on push endpoints and handle resolution, the PLC chain under the member lock, and that nothing reaches Bluesky.

### Task 10.3: The whole suite

- [ ] **Step 1:** Run, one combination at a time, cleaning `target/debug/incremental` only between runs:

```bash
for combo in "0 1 0 0 0 0 0 0 0" "0 1 1 1 1 0 0 0 0" "0 1 1 1 1 1 0 0 0" "0 1 1 1 1 1 1 1 1" "1 1 1 1 1 1 1 1 1"; do
  set -- $combo
  BROLLY_TEST_ONE_WRITE_PATH=$1 BROLLY_TEST_PROFILE_SYNC=$2 BROLLY_TEST_MEDIA_SYNC=$3 \
  BROLLY_TEST_MASTODON_TIER_1=$4 BROLLY_TEST_INSTANCE_MODERATION=$5 \
  BROLLY_TEST_MASTODON_TIER_2=$6 BROLLY_TEST_MASTODON_STREAMING=$7 \
  BROLLY_TEST_MASTODON_PUSH=$8 BROLLY_TEST_BLUESKY_ACCOUNT=$9 \
  DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock CARGO_INCREMENTAL=0 \
  cargo test --workspace --no-fail-fast -j 2 > "/tmp/t23-$(echo $combo | tr -d ' ').log" 2>&1
done
```

  `0 1 0 0 0 0 0 0 0` is production today; `0 1 1 1 1 0 0 0 0` production after the big deploy; `0 1 1 1 1 1 1 1 1` these switches on; `1 1 1 1 1 1 1 1 1` everything on.
- [ ] **Step 2:** Triage. Known flakes (PoolTimedOut, `blob_bytes_count_towards_the_pod_quota`, a Docker outage showing as `SocketNotFoundError` en masse) are rerun singly before being called flakes. After a fix, rerun the whole combination.
- [ ] **Step 3:** Report to the controller: counts per combination, failures and fixes. Deploying to test.brolly.cc and the operator's live check are the controller's (spec Rollout 2–4).

---

## Review revisions (binding, 2026-12-18)

The spec's "Review revisions" R1–R14 and its minor items override the task
text above where they differ. What each changes in the tasks:

- **Task 1.1:** the sweep adds every new `AppState` field: `events`,
  `push_client` and `handle_resolver` (both `Option`, seams behind
  `test-hooks`), and `streaming: streaming::Connections` (`Default`).
- **Task 1.2:** `scheduled_statuses.claimed_until timestamptz` (R11);
  `users.atproto_handle_pending text` with its own unique lower-case partial
  index (R12).
- **Task 1.3:** `Event::FiltersChanged` becomes `SettingsChanged { member }`.
- **Task 2.1:** bookmark resources are named `{created ULID}-{status id}`,
  and the listing is capped at the newest 5000. Test
  `bookmark_names_sort_by_time`.
- **Task 2.5:** featured-tag counts come from the index's tag keys by author
  (R10). Test `featured_tag_counts_ignore_unlisted`.
- **Task 3.1:**
  - Edits run under `member_locks` and go through the new
    `outbox::deliver_update`. `publish` keeps refusing `Update`; test
    `a_c2s_update_is_refused`.
  - Grants are re-run for the note, the history and the attachments, with
    the `MEDIA_GONE` check (R3). The history's grants come from
    `read_grants`, and its REST access is `can_read` on the note.
  - A `PUT` on a held note is 404.
- **Task 3.2:**
  - The processor replaces content fields only where a `Create` from the
    same actor is stored, and stores a standalone `Update` only for newly
    named recipients (R1).
  - The note is re-read before each `deliver_locally`.
  - Tests added: `a_follower_since_compose_does_not_receive_the_edit`,
    `an_update_after_a_delete_stores_nothing`.
  - Keep `the_edited_note_shows_once_in_home`, but drop the dedup code
    (conflict 4), which R1 makes unneeded.
- **Task 3.3:** the moderation hold also copies every version's
  attachments. Boosters get `Delivered{Update}` events (R4), tested in
  Task 7.1.
- **Task 4.2:**
  - R5 and R6.
  - Tests added: `a_c2s_forged_vote_is_refused`,
    `a_vote_attributed_to_someone_else_is_ignored`,
    `concurrent_double_votes_count_once`,
    `a_vote_does_not_change_replies_count`, `a_vote_is_not_a_reply_pointer`,
    `hide_totals_leaves_replies_count_alone`.
- **Task 6.2:**
  - The `SKIP LOCKED` claim, the deterministic note id and the 20 s budget
    (R11).
  - Tests added: `a_crash_between_publish_and_delete_does_not_double_post`,
    `two_concurrent_passes_publish_once`.
- **Task 7.1:**
  - `notification_from_entry` replaces `notification_by_id` (R9, conflict
    6).
  - Tests added: `an_edit_emits_delivered_update_to_local_boosters`,
    `a_mute_or_block_change_emits_settings_changed`.
- **Task 7.2:**
  - Apex only.
  - A DPoP caller's connection is re-checked against its token's expiry.
  - Scopes are checked per event.
  - Tests added: `a_read_statuses_token_gets_no_notification_frames`,
    `streaming_on_a_member_subdomain_is_404`,
    `the_connection_counter_drops_on_disconnect`.
- **Task 7.3:**
  - Public payloads are rendered once, anonymously (R9); `public:remote` is
    empty.
  - Tests added: `two_viewers_streams_are_isolated`,
    `a_blocked_authors_post_stays_off_public_and_followed_tag_streams`,
    `a_private_edit_reaches_only_its_recipients`,
    `a_mute_mid_connection_applies`.
- **Task 8.1:**
  - DPoP callers get 422 (R7).
  - `revoke_token`, `revoke_all_for_user` and the suspension sweep delete
    the subscription rows.
  - The VAPID row is written with `ON CONFLICT DO NOTHING`, then selected.
  - WHATWG host checks, refusing the base domain and its subdomains.
  - Test added: `an_endpoint_under_the_base_domain_is_422`.
- **Task 8.2:** `rs` = 4096 and the `0x02` padding are explicit, against the
  Appendix A vector.
- **Task 8.3:**
  - Per-member bounded queues and a sender pool; the receive loop never
    awaits I/O (R8).
  - Scheduled retries, `Retry-After`, a JWT cache per origin.
  - Send-time host re-check.
  - Tests added: `an_unreadable_mention_pushes_nothing`,
    `a_legacy_ip_literal_endpoint_is_refused_at_send_time`,
    `a_burst_of_events_loses_no_push` (more events than the bus capacity
    over a slow fake endpoint), `retry_after_is_honoured`.
- **Task 9.2:**
  - Verify before the lock, reserve the pending column, PLC, record the
    operation only after acceptance, then confirm (R12).
  - The repair reads the local PLC head in one query and emits `#identity`.
  - Only `updateHandle` is gated; `handle_for` and a grep sweep over every
    surface that derives a handle (R13).
  - Disallowed TLDs refused.
  - Tests added: `a_plc_failure_leaves_no_new_head`,
    `two_members_racing_for_one_domain_one_wins`,
    `the_repair_emits_identity`,
    `with_the_switch_off_get_session_still_shows_the_custom_handle`, one
    `custom_handle_in_{get_session,create_session,refresh_session,describe_repo,identity_event,oauth_token}`
    test per surface, and `a_dot_local_handle_is_refused`.
  - Rename `update_handle_off_is_501` to `update_handle_off_is_501_and_reads_still_honour_the_column`.
- **Every chunk:** run that chunk's new test files (in the production
  combination and with its switches on) before the next chunk, not only at
  Task 10.3.
- **Task 10.3:** the gate is five combinations, adding `0 1 1 1 1 1 0 0 0`
  (R14).
