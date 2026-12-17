# Mastodon Tier 1 and Moderation Basics — Implementation Plan

<!-- doc-paths: skip -->
<!-- The plan names files it creates (the social, Mastodon social,
     moderation, state and search modules, the mention, settings and
     sanitize adapters, the reports migration, ADR 0027, three test files),
     so not every path it cites resolves until it lands. -->

> **For agentic workers:** REQUIRED: Use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stock Mastodon apps (Phanpy, Elk, Ivory, the official app) feel complete inside the instance: account timelines, threads, favourites, boosts, pins, mentions, direct messages and conversations, hashtags, search, the directory, markers, preferences, full counts, notifications for all of it, plus blocks, mutes, domain blocks and reports. Every member choice lives in their pod; reports live in Postgres. Three defects (U1–U3) are fixed unconditionally; everything else ships dormant behind `MASTODON_TIER_1 = false`.

**Architecture:** Six chunks.
- **Chunk 1, foundations and the unconditional fixes.** The switch and harnesses; U1 (`social::can_read`, optional auth on `GET /statuses/{id}`); U2 (parent owner); U3 (`ammonia` sanitize at render, escaping in compose); the store's `by_object`, the replies graph and tag key; the settings adapter.
- **Chunk 2, favourites, boosts, pins.** Announce ULIDs and ACLs, Like routing, Undo on both sides, boosts in the home timeline, counts and flags in the Status, the endpoints.
- **Chunk 3, mentions, threads, account statuses.** Mention/hashtag parsing and HTML, addressing and recipients, the tag index and timeline, the reply index and its backfill, context, account statuses, complete Account entities.
- **Chunk 4, notifications, conversations, markers, preferences.**
- **Chunk 5, moderation.** Blocks, mutes, domain blocks, the `Filter` and every enforcement point, relationship fields, reports (migration, rate gate, endpoint).
- **Chunk 6, search, directory, ADR 0027, docs, the suite.**

**Tech Stack:** Rust 2024, axum 0.8, oxigraph 0.5, sqlx 0.8 (Postgres), serde_json, `regex` and `unicode-normalization` (already in `Cargo.lock`), and **one new crate, `ammonia`** (spec D16), added to `adapters/mastodon/Cargo.toml`.

**Spec:** `docs/specs/2026-12-17-mastodon-tier-1.md` (at `5e283c2`). Read U1–U3 and T1 before Chunk 1, T2–T4 and T13's pins before Chunk 2, T5–T7 before Chunk 3, T8, T9 and T13 before Chunk 4, T11–T12 before Chunk 5, T10 before Chunk 6. T14 (routes and off answers) and T16 (errors) apply throughout.

**Execution model (speed mode, as for media).** Implementers write every task in order. Each commit passes `cargo fmt --check`, `cargo check` and `clippy -D warnings`. Tests are written in the same commit as the code they cover, listed here by name with a one-line claim, but not run until Task 6.4 (then one review, then the suite in every combination). Full code is given only where the setup is subtle. Commit locally; never push (the operator approves pushes to main).

---

## SPEC CONFLICT notes (read before starting)

1. **`process_instance(instance, activity)` knows neither the switch nor the base domain**, and the spec has it record reply pointers and tag keys with the switch on. **Resolution:** add `process_instance_with(instance, activity, Social { replies: bool, tags: bool })`; `process_instance` delegates with both false (no caller outside `outbox::deliver` changes). Reply pointers are recorded for every `Create` with an `inReplyTo` (local or not: only local ones are ever read back), so the base domain isn't needed. Task 1.4.
2. **The spec's "`AppState` literals in 20 test files"** is the `media_sync` sweep's count. **Resolution:** the sweep is `grep -rln "media_sync:" server/tests adapters/*/tests` (20 files today); each literal gains `mastodon_tier_1: brolly_test_support::mastodon_tier_1(),` on the line after `media_sync`. Task 1.1.
3. **U1 makes `GET /statuses/{id}` WAC-checked, and existing tests may read a non-public status anonymously.** **Resolution:** run `grep -n "statuses/" server/tests/mastodon_*.rs` and fix each test that reads a followers-only or direct status without the author's token, to send it. These are test corrections, not behaviour kept. Task 1.2.
4. **`timeline::Row` gains `boost_of`**, and `Row` is constructed in `timeline::public` too. **Resolution:** `boost_of: None` there. Task 2.3.
5. **`translate::try_status(note, author, base_domain)` has many callers** and U2, T1, T2 and T6 all need more inputs. **Resolution:** add `translate::Context { parent_owner: Option<Uuid>, counts: Counts, flags: Flags, mentions: Vec<MentionRef>, tier_1: bool }` with `Default`, and `try_status_with(note, author, base, &Context)`; `try_status` delegates with `Context::default()`. U2 is done by the server filling `parent_owner` everywhere it renders (a helper `mastodon_api::render(state, viewer, note, author) -> Option<Value>` that builds the context). Task 1.3.
6. **The three stubbed paths (`favourites`, `conversations`, `markers`) can't stay in `EMPTY_READS` once routed.** **Resolution:** remove them from `EMPTY_READS`; add `pub const FAVOURITES_OFF: &str = "[]"`, `CONVERSATIONS_OFF = "[]"`, `MARKERS_OFF = "{}"` in `instance.rs`; the handlers return `stub(...)` with them when off, after the same auth check the stub did. Task 1.1 removes them and adds tiny "off" handlers; later tasks fill the on branch.
7. **`outbox::as_activity` mints every activity id as a UUIDv4**, and `publish` (Solid `/outbox`) and the Mastodon handlers both rely on it. **Resolution:** `as_activity` takes `ulid_announce: bool`; `publish` passes `state.mastodon_tier_1`. The Mastodon reblog handler builds its `Announce` itself with a ULID id (as `create_status` builds its `Create`). Task 2.1.
8. **`deliver_locally` has no notion of blocks.** **Resolution:** it gains a `filter` step behind the switch (Task 5.2) that reads the recipient's `moderation.ttl` and the author's, through `social::blocks_between(state, a_pod, a_actor, b_pod, b_actor)`.
9. **Time in tests.** Mute expiry and notification ids need a clock. **Resolution:** the settings reader takes `now: OffsetDateTime`; handlers pass `now_utc()`; tests write a mute whose `expiresAt` is already past instead of sleeping.

## Choices this plan pins (the spec left them to the implementer)

| Question | Answer |
|---|---|
| Settings document class IRIs | `brolly:ModerationSettings`, `brolly:MastodonSettings` (`https://brolly.id/ns#…`), new consts in `domain/src/vocab.rs`. |
| New vocab | `brolly:Block`, `Mute`, `DomainBlock`, `Pin`, `agent`, `domain`, `expiresAt`, `hideNotifications`, `status`, `timeline`, `lastReadId`, `version`, `readThrough`, `hiddenThrough`, `clearedBefore`, `dismissed`, `defaultVisibility`, `defaultSensitive`, `defaultLanguage`, `tag`; `dct:created`, `dct:modified` from the existing `DCT` const. |
| Registration in the type index | Same code shape as `atproto::preferences::register`, extracted to `brolly_store::type_index::register(w, root, class, doc, fragment)` and reused by preferences (no behaviour change there). |
| Entry fragments | `#block-{uuid}`, `#mute-{uuid}`, `#domain-{uuid}`, `#pin-{ulid}`, `#marker-{timeline}`, `#conversation-{root ulid}`, `#notifications`, `#preferences`. |
| Writes | Read the document, change the struct, re-encode whole, `w.put` it (as preferences does). Under `Pod::write`, so concurrent writers serialise. |
| Directory cache | `Arc<tokio::sync::RwLock<Option<(Instant, Vec<DirectoryEntry>)>>>` in `AppState`, `social::Directory`, 60 s. `Directory` derives `Clone` and `Default` (`AppState` is `Clone`; the test literals use `Default::default()`). |
| `by_object` | A SPARQL `SELECT` over the pod: members of `collection` whose faithful `at://as2#type` is in `types` and `at://as2#object` is the IRI; returns `Entry` sorted newest first. |
| Notification time normalisation | `social::fixed_width(received_at)`: pad the fraction to nine digits (`2026-12-17T10:00:00.5Z` → `…00.500000000Z`). |
| Reply backfill marker | `<https://brolly.id/index/replies> <https://brolly.id/ns#builtAt> "time"` in the replies graph. |
| Ammonia policy | Built once (`std::sync::LazyLock<ammonia::Builder>`): tags `p br span a`; `a`: `href rel class`; `span`: `class`; URL schemes `http https mailto`; `link_rel(Some("nofollow noopener noreferrer"))`; `set_tag_attribute_value("a","target","_blank")`. |

## House rules that bite here

- **`brolly-mastodon` never writes** (`server/tests/architecture.rs`): `mention.rs`, `settings.rs`, `sanitize.rs` are pure. Server modules are flat files (`server/src/mastodon_social.rs`), never under a `mastodon/` directory, which the lint would scan.
- **No read of a pod is held across an `.await`** (the pattern `notifications` and `deliver` follow): bind what you need inside a block, then await.
- **Every new route's off answer is exactly today's** (T14). Each new test file has an `off` test per route group asserting it.
- **Never edit a pushed migration**; the new one is `20261217000002_reports.sql`, and `migrations/checksums.txt` gains its line (the pin test computes it; copy from the failure message).
- **Disk.** ~7 GB free. Clean `target/debug/incremental` only between cargo runs, never during one.

## File structure

| File | Responsibility |
|---|---|
| `server/src/social.rs` (new) | `MASTODON_TIER_1`, `can_read`, `Filter`, `blocks_between`, `Directory`, `backfill_replies`, `forget_backfill_marker`, `fixed_width`, settings read/write helpers (`moderation(pod, now)`, `write_moderation`, `mastodon_settings`, `write_mastodon_settings`). |
| `server/src/mastodon_social.rs` (new) | favourite, unfavourite, reblog, unreblog, pin, unpin, favourited_by, reblogged_by, favourites, context, account statuses, tag timeline. |
| `server/src/mastodon_moderation.rs` (new) | block, unblock, mute, unmute, blocks, mutes, domain_blocks, reports. |
| `server/src/mastodon_state.rs` (new) | markers, preferences, conversations, notification by id/dismiss/clear/unread_count. |
| `server/src/mastodon_search.rs` (new) | v2 search, accounts search, directory. |
| `server/src/mastodon_api.rs` | U1; shared helpers `pub(crate)`; `render`; notifications kinds; `verify_credentials` source; compose with mentions/preferences; relationship fields; routes. |
| `server/src/outbox.rs` | ULID Announce, Announce ACLs, Like routing, author-side Undo, addressed recipients, block drop. |
| `server/src/follow_lifecycle.rs` | Reject a Follow across a block. |
| `server/src/ratelimit.rs` | `Gate::Report`. |
| `adapters/activitypub/src/processor.rs` | recipient-side Undo; `process_instance_with`. |
| `adapters/mastodon/src/{mention,settings,sanitize}.rs` (new) | pure parsing/HTML, settings RDF mapping, ammonia policy. |
| `adapters/mastodon/src/{compose,translate,timeline,instance}.rs` | escaping, audience, `Context`, boosts, stubs. |
| `store/src/index.rs`, `store/src/collection.rs`, `store/src/type_index.rs` (new) | replies graph, tag key, `by_object`, registration. |
| `migrations/20261217000002_reports.sql` | the table. |
| `server/tests/mastodon_social.rs`, `mastodon_moderation.rs`, `mastodon_search.rs` (new) | integration tests. |

---

## Chunk 1: Foundations and the unconditional fixes (U1–U3, T1's reads, T15)

### Task 1.1: The switch, the harnesses, the routing skeleton

**Files:** Create `server/src/social.rs`. Modify `server/src/lib.rs` (`pub mod social; mastodon_social; mastodon_moderation; mastodon_state; mastodon_search;`, `AppState::mastodon_tier_1`, `AppState::directory`), `server/src/main.rs`, `test-support/src/lib.rs`, the 20 test files (CONFLICT 2), `adapters/mastodon/src/instance.rs` (CONFLICT 6, `featured_tags` stubs), `server/src/mastodon_api.rs` (routes for the three ex-stubs).

- [ ] **Step 1:** `social.rs` with the const and doc comment as spec T15, plus empty module skeletons for the four handler modules (each `use crate::AppState;` and nothing else yet).
- [ ] **Step 2:** `AppState { …, mastodon_tier_1: bool, directory: social::Directory }`. `main.rs`: `let mastodon_tier_1 = brolly_server::social::MASTODON_TIER_1;` beside `media_sync`, logged at start like the others; `directory: social::Directory::default()`.
- [ ] **Step 3:** `brolly_test_support::mastodon_tier_1()` reading `BROLLY_TEST_MASTODON_TIER_1=1` (copy `media_sync()`). Sweep the literals (`perl -0pi -e 's/(media_sync: [^\n]+\n)/$1        mastodon_tier_1: brolly_test_support::mastodon_tier_1(),\n        directory: Default::default(),\n/'` over the 20 files; check indentation by `cargo fmt`).
- [ ] **Step 4:** `instance.rs`: remove `favourites`, `conversations`, `markers` from `EMPTY_READS`; add the three `*_OFF` consts; add `("/api/v1/featured_tags","[]")` to `EMPTY_READS` and a route for `/api/v1/accounts/{id}/featured_tags` returning `[]` publicly (Mastodon serves it unauthenticated). Pin test in `instance.rs` updated.
- [ ] **Step 5:** In `mastodon_api.rs` make `authenticated`, `error`, `not_found`, `unauthorized`, `wrong_host`, `author_for`, `local_author`, `local_username`, `repeated`, `page_limit`, `relationship`, `member`, `fetch_note`, `stub`, `DEFAULT_LIMIT`, `MAX_LIMIT` `pub(crate)`. Add `pub(crate) async fn optional_viewer(state, headers, method, uri) -> Result<Option<(User, Grant, Via)>, Response>`: no `Authorization` header → `Ok(None)`; otherwise `authenticated(...)` mapped to `Some`.
- [ ] **Step 6:** Routes for `GET /api/v1/favourites`, `/api/v1/conversations`, `GET+POST /api/v1/markers` pointing at handlers in `mastodon_social`/`mastodon_state` whose whole body for now is: wrong host → 404; authenticate → refusal; `stub(*_OFF)`.
- [ ] **Tests:** `mastodon_api.rs`: `the_ex_stubs_answer_as_before` (each of the three, with a token, returns the same body and 200; without, 401 as before); `featured_tags_are_empty` (both paths `[]`); `instance.rs` unit pin of `EMPTY_READS`.
- [ ] **Commit:** `feat(server): the Mastodon Tier 1 switch and its harness (item 2, T15)`

### Task 1.2: U1, a status is answered only to who may read it

**Files:** `server/src/social.rs`, `server/src/mastodon_api.rs` (`status`), tests in `server/tests/mastodon_api.rs` (and fixes per CONFLICT 3).

- [ ] **Step 1:** `social::can_read`:

```rust
/// U1: may `viewer` read `iri`, a note or activity in a local pod? The owner
/// always (ADR 0019); otherwise WAC, exactly as the pod's GET decides.
/// Blocks (T11) are checked by callers holding a `Filter`, not here, so this
/// stays the one WAC question and the unconditional fix doesn't depend on
/// the switch.
pub fn can_read(state: &AppState, owner: &User, pod: &Pod, viewer: Option<&User>, iri: &str) -> bool {
    if viewer.is_some_and(|v| v.id == owner.id) {
        return true;
    }
    let base = format!("https://{}.{}", owner.username, state.base_domain);
    let Some(path) = iri.strip_prefix(&base) else { return false };
    let read = pod.read_store();
    let Ok(Some(acl)) = brolly_authz::wac::effective_acl(&read, &base, path) else { return false };
    let agent = match viewer {
        Some(v) => brolly_authz::Agent::webid(&webid::webid(&v.username, &state.base_domain)),
        None => brolly_authz::Agent::anonymous(),
    };
    brolly_authz::wac::authorize(&read, &acl, &agent, brolly_authz::AccessMode::Read).unwrap_or(false)
}
```

  Use the real `Agent` constructors (read `authz/src/lib.rs`; `pod.rs` builds one for the Solid GET — reuse that construction, including the authenticated-agent class, so the answer is identical to the pod's).
- [ ] **Step 2:** `status`: take `method, uri`; `let viewer = optional_viewer(...)?.map(|(u, ..)| u);` after the owner lookup and the note read, `if !social::can_read(&state, &user, &pod, viewer.as_ref(), &iri) { return not_found(); }`.
- [ ] **Tests (`mastodon_api.rs`):** `a_followers_only_status_is_not_found_anonymously`; `…_for_a_non_follower`; `…_is_read_by_a_follower_granted_at_compose`; `…_by_its_author`; `a_direct_status_is_read_only_by_the_addressed_and_the_author` (address via a Solid `/outbox` Note with `to: [bob actor]`, since mentions are Chunk 3); `a_public_and_an_unlisted_status_are_read_anonymously`; `a_bad_token_on_status_is_401`.
- [ ] **Commit:** `fix(server): a status by id answers only who may read it (item 2, U1)`

### Task 1.3: U2 and U3, the parent's author and safe content

**Files:** Create `adapters/mastodon/src/sanitize.rs`. Modify `adapters/mastodon/Cargo.toml` (`ammonia`), `adapters/mastodon/src/{lib,translate,compose}.rs`, `server/src/mastodon_api.rs` (every `try_status` call → `render`).

- [ ] **Step 1:** `sanitize::html(input: &str) -> String` with the pinned policy.
- [ ] **Step 2:** `translate::Context`/`Counts`/`Flags`/`MentionRef` (CONFLICT 5). `try_status_with`: `content` and every `contentMap` value through `sanitize::html`; `in_reply_to_id`/`in_reply_to_account_id` from `context.parent_owner` (both null when `None`). Counts/flags/mentions/tags are used only when `context.tier_1` (filled later; zeros/empties now).
- [ ] **Step 3:** `compose::to_html(text) -> String`: escape `& < > " '`, split `\n\n+` into `<p>…</p>`, `\n` → `<br>`. `compose::note` uses it for `content` and `contentMap`, and sets `source: {content: text, mediaType: "text/plain"}`. Linkification is Task 3.1.
- [ ] **Step 4:** `mastodon_api::render(state, viewer: Option<&User>, note: &Value, author: &Author) -> Option<Value>`: resolves `parent_owner` from `note["inReplyTo"]`'s host (`extract::subdomain_user` → `db::find_by_username`, active), builds `Context { tier_1: state.mastodon_tier_1, .. }`, calls `try_status_with`. Replace every `translate::try_status` call in `mastodon_api.rs` with it (home, public, status, create, delete).
- [ ] **Tests:** unit `sanitize`: `script_is_removed`, `onerror_is_removed`, `javascript_href_is_removed`, `mention_markup_survives`, `links_get_rel_and_target`; unit `compose`: `text_is_escaped_into_paragraphs`, `single_newlines_are_breaks`, `source_keeps_the_text`; unit `translate`: `parent_owner_names_the_reply_target`, `no_parent_owner_is_null`, `content_map_is_sanitized`; integration (`mastodon_compose.rs`): `a_reply_to_bob_names_bobs_account_and_opens` (GET the `in_reply_to_id` → 200, bob's status); `a_script_post_renders_escaped`; `a_solid_outbox_note_with_onerror_renders_stripped`. Existing compose tests asserting raw `content` are updated to the `<p>` form.
- [ ] **Commit:** `fix(mastodon): replies name their parent's author; content is escaped and sanitized (item 2, U2, U3)`

### Task 1.4: The store's reads and the index graphs

**Files:** `store/src/collection.rs` (`by_object`), `store/src/index.rs` (`P_TAG`, replies graph), `store/src/type_index.rs` (new, extracted), `adapters/atproto/src/preferences.rs` (use it), `adapters/activitypub/src/processor.rs` (`process_instance_with`, CONFLICT 1), `domain/src/vocab.rs` (new consts).

- [ ] **Step 1:** `collection::by_object(store, collection, types: &[&str], object: &str) -> Vec<Entry>` (pinned choice). Faithful predicates: reuse the `AS2` term-space helper `collection::record_type` uses.
- [ ] **Step 2:** `index.rs`: `pub const REPLIES: &str = "https://brolly.id/index/replies"; pub const P_TAG: &str = "https://brolly.id/ns#tag";` `P_TAG` joins `ALLOWED_PREDICATES`. Functions: `record_reply(store, reply, parent)`, `forget_reply(store, reply)`, `replies_of(store, parent) -> Vec<String>`, `reply_count(store, parent) -> usize`, `tags_with_prefix(store, prefix, limit) -> Vec<String>`, `public_note_iris_tagged(store, tag, limit, before_published: Option<&str>) -> Vec<String>`, `backfill_marker(store) -> Option<String>`, `set_backfill_marker(store, time)`, `clear_backfill_marker(store)`. `record_note` gains `tags: &[String]` on `NotePointer` (empty by default) and writes one `P_TAG` literal each. `forget_note` already removes the pointer's quads (check it covers new predicates: it removes by subject in the public graph).
- [ ] **Step 3:** `processor::process_instance_with(instance, activity, Social { replies, tags })`: on `Create`, if `replies` and the note has `inReplyTo`, `record_reply` (any audience); if `tags`, pass the note's `Hashtag` names (lowercased) into the pointer for public notes. On `Delete`, `forget_reply` always (harmless when absent). `outbox::deliver` calls it with both = `state.mastodon_tier_1`.
- [ ] **Step 4:** `type_index::register` extracted; preferences calls it; vocab consts.
- [ ] **Tests:** store unit tests: `by_object_finds_likes_of_one_note`, `by_object_ignores_other_types`, `replies_graph_is_not_the_public_timeline` (a reply recorded in `REPLIES` never appears in `public_note_iris`), `forget_reply_removes_it`, `tags_by_prefix_are_distinct`, `tagged_public_notes_newest_first`; activitypub unit: `a_followers_only_reply_gets_a_reply_pointer_and_no_public_row`, `social_off_records_nothing_new`; `preferences` tests keep passing unchanged (registration extracted).
- [ ] **Commit:** `feat(store): reads by object, the replies graph and tag keys (item 2, T1, T5, T6)`

### Task 1.5: The settings adapter and the server's settings helpers

**Files:** Create `adapters/mastodon/src/settings.rs`. Modify `server/src/social.rs`.

- [ ] **Step 1:** `settings.rs`, pure:

```rust
pub struct Moderation { pub blocks: Vec<Block>, pub mutes: Vec<Mute>, pub domains: Vec<DomainBlock> }
pub struct Block { pub key: String, pub agent: String, pub created: String }
pub struct Mute { pub key: String, pub agent: String, pub created: String, pub expires: Option<String>, pub hide_notifications: bool }
pub struct DomainBlock { pub key: String, pub domain: String, pub created: String }
pub struct MastodonSettings { pub preferences: Preferences, pub markers: Vec<Marker>,
    pub pins: Vec<Pin>, pub conversations: Vec<ConversationMark>, pub cleared_before: Option<String>, pub dismissed: Vec<String> }
// …Preferences { visibility: Option<String>, sensitive: Option<bool>, language: Option<String> },
// Marker { timeline, last_read_id, version: u64, updated_at }, Pin { key, status, created },
// ConversationMark { root, read_through: Option<String>, hidden_through: Option<String> }

pub fn read_moderation(quads: impl Iterator<Item = Quad>, doc: &str, now: &str) -> Moderation; // lenient, drops expired mutes
pub fn encode_moderation(m: &Moderation, doc: &str) -> Vec<Quad>;
pub fn read_mastodon(quads: impl Iterator<Item = Quad>, doc: &str) -> MastodonSettings;
pub fn encode_mastodon(s: &MastodonSettings, doc: &str) -> Vec<Quad>;
pub fn moderation_document(root: &str) -> String { format!("{root}settings/moderation.ttl") }
pub fn mastodon_document(root: &str) -> String { format!("{root}settings/mastodon.ttl") }
```

  `now` compares as fixed-width text (both through `fixed_width`).
- [ ] **Step 2:** `social.rs`: `moderation(pod: &Pod, root, now) -> Moderation` (reads the document's graph; missing → empty); `write_moderation(w, root, &Moderation)` (`w.put` the encoded graph as Turtle content, then `type_index::register`); the same pair for `MastodonSettings`.
- [ ] **Tests:** unit `settings`: `moderation_round_trips`, `an_entry_without_an_agent_is_ignored`, `an_expired_mute_reads_as_absent`, `mastodon_settings_round_trip`, `dismissed_ids_round_trip`; integration (`mastodon_api.rs`, switch-independent): `a_settings_document_is_registered_and_readable_as_turtle` (write via the helper in a test, GET it through the pod with the owner's Solid token, find a `brolly:Block` line, find the registration in the private type index).
- [ ] **Commit:** `feat(mastodon): member settings and moderation as pod documents (item 2, T11, T13)`

---

## Chunk 2: Favourites, boosts, pins (T1–T4, T13 pins)

### Task 2.1: Announce ids, Announce ACLs, Like routing, author-side Undo

**Files:** `server/src/outbox.rs`.

- [ ] **Step 1:** `as_activity(body, actor, base, now, ulid_announce)` (CONFLICT 7): for `kind == "Announce" && ulid_announce`, `id = format!("{base}/~/activities/{}", status_id::mint_note_id())`.
- [ ] **Step 2:** `grant_access`: with `state.mastodon_tier_1` (pass it in), an `Announce` gets ACLs for its activity resource only, from `compose::read_grants(activity, followers, snapshot, webid_of)` (the activity has `to`/`cc`). Factor the existing per-resource ACL writing (`write_acl`) so both call it.
- [ ] **Step 3:** `recipients(state, pod, actor, activity, tier_1, undone: Option<&Value>)`:
  - `tier_1 && type == "Like"`: only `inbox_of_actor_or_note(object)`.
  - `tier_1 && type == "Undo"` with `undone` a `Like`: only the undone's object's owner; an `Announce`: the author's followers plus the undone's object's owner.
  - `tier_1`: every `to`/`cc` entry that is a local actor IRI (`local_username`-style check: `https://{u}.{base}/actor`) other than the author is added (T6; harmless now, used from Chunk 3).
  - otherwise today's rules.
- [ ] **Step 4:** author-side Undo in `deliver`: before the write, if `tier_1 && type == "Undo"` and `object` is a string under `{base}/~/activities/` held in the author's outbox with type `Like` or `Announce`, read it (`undone`). In the write closure, for that case: `inbox::remove(w, &author_outbox, undone_id)` and `w.remove(undone_id)` (the resource), and **do not** store the Undo. Recipients get `Some(&undone)`.
- [ ] **Tests (`server/tests/mastodon_social.rs`, new; harness copied from `mastodon_api.rs`):** `a_solid_like_goes_only_to_the_notes_owner` (switch on: carol, a follower of alice, gets nothing in her inbox); `with_the_switch_off_a_like_still_reaches_followers` (today's behaviour pinned); `an_announce_id_is_a_ulid`; `a_public_announce_is_readable_anonymously_through_solid`; `undo_of_a_like_removes_it_from_the_authors_pod`.
- [ ] **Commit:** `feat(server): boosts get status ids and access; favourites go to the owner; undo removes (item 2, T2–T4)`

### Task 2.2: Recipient-side Undo

**Files:** `adapters/activitypub/src/processor.rs`.

- [ ] **Step 1:** `process_member_with(w, inbox, outbox, activity, received, undo: bool)`; `process_member` delegates with `false`. With `undo` and `type == "Undo"` and a string `object` on the actor's origin that is a member of `inbox` and was stored by that actor (`read_activity(...)["actor"] == actor`) with type `Like` or `Announce`: `inbox::remove(w, inbox, object)` and return without storing the Undo. An `Undo` naming nothing carried: return `Ok(())` without storing (only when `undo`; off, today's store-it behaviour).
- [ ] **Step 2:** `deliver_locally` passes `state.mastodon_tier_1`.
- [ ] **Tests:** activitypub unit: `an_undo_removes_the_carried_like`, `an_undo_by_someone_else_removes_nothing`, `an_undo_of_a_follow_is_untouched` (follow lifecycle still handles it), `undo_off_stores_the_undo_as_today`.
- [ ] **Commit:** `feat(activitypub): an undone favourite or boost leaves the recipient's inbox (item 2, T4)`

### Task 2.3: Boosts in the home timeline, counts and flags in the Status

**Files:** `adapters/mastodon/src/{timeline,translate}.rs`, `server/src/mastodon_api.rs` (`render`, `home_timeline`), `server/src/social.rs` (`counts_for`, `flags_for`).

- [ ] **Step 1:** `timeline::Row { …, boost_of: Option<String>, activity: String }`; `home` keeps an `Announce` with a string object as a row with `note: Value::Null`, `boost_of: Some(object)`; `public` sets `None` (CONFLICT 4). `embedded_object` unchanged for `Create`.
- [ ] **Step 2:** `social::counts_for(state, note_iri) -> Counts` (owner's inbox `by_object` for `Like` and `Announce`, `index::reply_count`); `social::flags_for(state, viewer_pod, viewer_outbox, note_iri) -> Flags` (viewer outbox `by_object`; `pinned` from the viewer's settings when the note is theirs). Cache per request in a `HashMap<String, (Counts, Flags)>` held by a `RenderCache` struct passed to `render`.
- [ ] **Step 3:** `render` with the switch on fills counts and flags. A boost row: fetch the target via `fetch_note` and its owner, `can_read(viewer)`, render the target, then `translate::boost(activity, booster_author, target_status, base)` (new pure fn: T2's shape).
- [ ] **Step 4:** `GET /statuses/{id}` with the switch on: on a miss at `/~/notes/{ulid}`, read `/~/activities/{ulid}`; if an `Announce`, `can_read` on it and on its target, render the boost.
- [ ] **Tests (`mastodon_social.rs`):** `a_boost_shows_in_a_followers_home_with_reblog_set`; `a_boost_of_a_deleted_note_is_skipped`; `a_boost_opens_by_its_status_id`; `favourites_count_counts_every_like` (two members favourite through Solid `/outbox`); `favourited_is_the_viewers_own`; `with_the_switch_off_counts_stay_zero`.
- [ ] **Commit:** `feat(mastodon): boosts render, statuses carry real counts and flags (item 2, T1, T2)`

### Task 2.4: The favourite, boost and pin endpoints, and the favourites list

**Files:** `server/src/mastodon_social.rs`, `server/src/mastodon_api.rs` (routes).

- [ ] **Step 1:** a shared `resolve_status(state, viewer, id) -> Result<(User owner, Pod, String iri, Value note), Response>` (decode, active owner, note read, `can_read`; 404 otherwise).
- [ ] **Step 2:** `favourite`/`unfavourite` (T3): idempotency via the viewer's outbox `by_object`; publish through `outbox::deliver` (`Like` with `to: [owner actor]`, `Undo` with `object: like_id`). Answer `render` of the note.
- [ ] **Step 3:** `reblog`/`unreblog` (T3): visibility rule and 422; build the `Announce` (`id` ULID under `/~/activities/`, `to`/`cc` from `compose::audience(visibility, followers)` with `Public`/followers, `object: iri`, `published: now`); answer the boost's status. Unreblog: find the viewer's `Announce` of it, publish `Undo`.
- [ ] **Step 4:** `pin`/`unpin` (T13): own status, not direct, ≤5, idempotent; write `MastodonSettings.pins` under `Pod::write`; drop pins whose note is gone on each write. Answer `render`.
- [ ] **Step 5:** `favourited_by`/`reblogged_by` (T3) with `Link` headers (copy `follow_list`'s header code into a shared `link_header(path, limit, next_cursor, prev_cursor)` in `mastodon_api.rs`).
- [ ] **Step 6:** `favourites` on branch: viewer outbox `Like`s newest first via `collection::timeline(store, outbox, &["Like"], limit, before)`, targets resolved and read-checked, `Link: …?max_id={received_at}`.
- [ ] **Step 7:** `max_pinned_statuses` in `instance::configuration` becomes a parameter (5 on, 0 off).
- [ ] **Tests (`mastodon_social.rs`):** `favourite_round_trip_counts_flags_and_pod` (count 1, flag true, Like in alice's pod; unfavourite: count 0, flag false, Like gone from both pods); `favourite_twice_is_one_like`; `favourite_of_an_unreadable_status_is_404`; `reblog_of_a_private_status_is_422`; `an_author_may_reblog_their_own_private_status`; `reblog_of_a_direct_status_is_422`; `unreblog_removes_it_from_a_followers_home`; `favourited_by_lists_accounts_with_a_link_header`; `favourites_lists_the_viewers_likes_newest_first`; `pin_limit_is_five`; `pin_of_someone_elses_status_is_422`; `pinned_is_true_only_for_the_owner`; `the_routes_are_off_with_the_switch_off` (each answers the wildcard 404; `favourites` answers `[]`).
- [ ] **Commit:** `feat(mastodon): favourite, boost and pin from any client (item 2, T3, T13)`

---

## Chunk 3: Mentions, threads, account statuses (T5–T7)

### Task 3.1: Parsing and HTML

**Files:** Create `adapters/mastodon/src/mention.rs`. Modify `adapters/mastodon/src/compose.rs`.

- [ ] **Step 1:** `mention::scan(text) -> Scan { mentions: Vec<Candidate{ username, domain: Option<String>, range }>, hashtags: Vec<Tag{ text, name, range }>, urls: Vec<Range> }` with the spec's rules (T6). Regexes built once (`LazyLock<Regex>`). Overlaps resolved left to right (a URL containing `@` or `#` wins).
- [ ] **Step 2:** `mention::render(text, scan, resolved: &dyn Fn(&Candidate) -> Option<LocalMention{ username, actor, url }>, base_domain) -> (String html, Vec<Value> tags)`: escapes everything outside matches (reusing `compose::to_html`'s escaping), emits the spec's markup for resolved mentions, hashtags and URLs, unresolved mentions as escaped text; paragraphs and breaks as `to_html`.
- [ ] **Step 3:** `Composition` gains `mentions: Vec<LocalMention>` and `tier_1: bool`. `compose::note` with `tier_1` uses `mention::render` for `content`/`contentMap` and sets `tag`; `audience` takes the mentioned actors (T6 table). `validate` refuses `direct` with no mentions when `tier_1` (`ComposeError::NoRecipients`, the spec's wording).
- [ ] **Tests (unit):** `a_bare_mention_is_local`, `a_mention_at_the_base_domain_is_local`, `a_remote_mention_stays_text`, `an_unknown_name_stays_text`, `a_hyphenated_username_is_one_mention`, `an_email_is_not_a_mention`, `a_trailing_dot_ends_a_url`, `a_digit_only_hashtag_is_not_a_tag`, `hashtag_names_are_nfkc_lowercase`, `markup_is_escaped_around_mentions`, `audience_table_for_every_visibility_with_mentions`, `direct_without_mentions_is_refused_with_tier_1`.
- [ ] **Commit:** `feat(mastodon): mentions, hashtags and links in composed posts (item 2, T6)`

### Task 3.2: Compose with mentions, delivery to the addressed, the tag timeline

**Files:** `server/src/mastodon_api.rs` (`create_status`), `server/src/mastodon_social.rs` (`tag_timeline`), `adapters/mastodon/src/translate.rs` (mentions, tags).

- [ ] **Step 1:** `create_status` with the switch on: `mention::scan` the text; resolve candidates in one query (`SELECT id, username FROM users WHERE username = ANY($1) AND status = 'active'`); fill `Composition.mentions`; `visibility` defaults to the member's `defaultVisibility` (Task 4.4 adds the reader; until then `"public"`).
- [ ] **Step 2:** `translate::try_status_with` with `tier_1`: `mentions` from `context.mentions` (the server maps each `Mention` tag's `href` to a local account), `tags` from `Hashtag` tags (`{name, url}`).
- [ ] **Step 3:** `tag_timeline` (T6): `index::public_note_iris_tagged`, dereference the page, `only_media` filter, `Link`. Optional viewer; filters arrive in Chunk 5.
- [ ] **Tests (`mastodon_social.rs`):** `a_mention_reaches_a_non_follower_and_links`; `a_mentioned_member_reads_a_private_post_naming_them`; `a_direct_message_reaches_only_the_mentioned`; `direct_without_a_local_mention_is_422`; `mentions_and_tags_render_in_the_status`; `the_tag_timeline_lists_public_tagged_posts_only`; `with_the_switch_off_compose_is_as_before` (no tags, `direct` with `@bob` still addresses nobody).
- [ ] **Commit:** `feat(server): mentions address and reach their members; the tag timeline (item 2, T6)`

### Task 3.3: The reply backfill and context

**Files:** `server/src/social.rs` (`backfill_replies`, `forget_backfill_marker`), `server/src/main.rs`, `server/src/mastodon_social.rs` (`context`).

- [ ] **Step 1:** `backfill_replies(state) -> usize`: if `index::backfill_marker` is set, return 0. For each active member (`SELECT id, username FROM users WHERE status = 'active'`), read their outbox `Create`s, `record_reply` for each note with `inReplyTo`; then `set_backfill_marker`. Log `"the reply index was built"` with the count. `main.rs`: with the switch on, call it before listening; with it off, `forget_backfill_marker` (T15).
- [ ] **Step 2:** `context` (T5): ancestors (≤40, stop at first gap), descendants (BFS over `replies_of`, ≤200, depth ≤20, each `can_read`), ordered depth-first then by `published`. Optional viewer. Block filtering arrives in Chunk 5 (leave a `filter.allows(author)` call on a `Filter::none()`).
- [ ] **Tests (`mastodon_social.rs`):** `context_lists_ancestors_oldest_first`; `context_lists_descendants_depth_first`; `a_followers_only_reply_shows_to_a_follower_and_not_to_a_stranger`; `replies_count_counts_local_replies`; `the_backfill_indexes_an_old_reply_once` (compose a reply with the switch off in a harness, start a switch-on harness over the same DB and stores, call `backfill_replies` twice: second returns 0, `reply_count == 1`); `context_of_an_unreadable_status_is_404`.
- [ ] **Commit:** `feat(server): threads, with a reply index built once at the cutover (item 2, T5)`

### Task 3.4: Account statuses and complete accounts

**Files:** `server/src/mastodon_social.rs` (`account_statuses`), `server/src/mastodon_api.rs` (`author_for`, `verify_credentials`), `adapters/mastodon/src/translate.rs` (`Author` counts, nullable `discoverable`), `server/src/activitypub.rs` (actor `discoverable` omitted when absent, switch on), `adapters/solid/src/profile.rs` (`read_explicit_discoverable -> Option<bool>`, the distinction the module already documents).

- [ ] **Step 1:** `Author { …, followers_count: u64, following_count: u64, statuses_count: u64, last_status_at: Option<String>, discoverable: Option<bool> }`. With the switch off the server sets counts 0, `last_status_at: None`, `discoverable: Some(profile.discoverable)` (today's output exactly). On: counts from `follows::followers/following` (local, active: one `ANY($1)` query) and outbox `Create`s; `discoverable` the explicit flag.
- [ ] **Step 2:** `translate::account` emits the new fields (`indexable`, `hide_collections`, `noindex` always false; they are new keys, harmless off — but to keep off output identical, emit them only when `author.tier_1`; add `tier_1: bool` to `Author`).
- [ ] **Step 3:** `account_statuses` (T7) with every filter and `Link`; pinned from the member's `mastodon.ttl`.
- [ ] **Step 4:** `verify_credentials` on: `source` from preferences (Task 4.4 adds the reader; stub defaults now), `follow_requests_count`, `role: null`.
- [ ] **Tests (`mastodon_social.rs`):** `account_statuses_shows_public_posts_anonymously`; `…_shows_followers_only_posts_to_a_granted_follower`; `exclude_replies_keeps_self_replies`; `exclude_reblogs_drops_boosts`; `only_media_keeps_attachments`; `pinned_returns_pins_in_pin_order`; `tagged_filters_by_hashtag`; `account_counts_are_real`; `discoverable_is_null_when_never_chosen`; `with_the_switch_off_accounts_are_unchanged` (counts 0, `discoverable: true`, no new keys).
- [ ] **Commit:** `feat(mastodon): profiles list their posts and real counts (item 2, T7)`

---

## Chunk 4: Notifications, conversations, markers, preferences (T8, T9, T13)

### Task 4.1: Notifications for mentions, favourites, boosts

**Files:** `server/src/mastodon_api.rs` (`notifications`), `server/src/social.rs` (`fixed_width`, `notifications_for`).

- [ ] **Step 1:** Factor today's body into `social::notifications_for(state, user, pod, now) -> Vec<Notification{ id, kind, time, account: Uuid, status: Option<String> }>` (follow kinds exactly as today). With the switch on, add the three kinds from the viewer's inbox (`collection::timeline(store, inbox, &["Create","Like","Announce"], usize::MAX, None)`), ids per T9, then drop: `clearedBefore` and earlier, dismissed ids (blocks and mutes in Chunk 5).
- [ ] **Step 2:** The handler renders `status` with `render` and drops entries whose status is gone or unreadable.
- [ ] **Tests (`mastodon_social.rs`):** `a_mention_notifies`; `a_favourite_notifies_the_author_only`; `a_reblog_notifies_with_the_original`; `own_actions_do_not_notify`; `ids_sort_by_time_across_kinds` (a follow and a favourite interleaved); `follow_ids_keep_their_shape`; `types_filter_the_new_kinds`; `with_the_switch_off_only_follow_kinds_appear`.
- [ ] **Commit:** `feat(mastodon): notifications for mentions, favourites and boosts (item 2, T9)`

### Task 4.2: Notification by id, dismiss, clear, unread count

**Files:** `server/src/mastodon_state.rs`, routes.

- [ ] **Steps:** handlers per T9 over `notifications_for`; dismiss/clear write `MastodonSettings`; `unread_count` against the `notifications` marker (Task 4.3) capped at 100.
- [ ] **Tests (`mastodon_social.rs`):** `a_notification_opens_by_id`; `dismiss_hides_one`; `clear_hides_all_before_now_and_empties_dismissed`; `unread_count_counts_past_the_marker`; `off_routes_are_404`.
- [ ] **Commit:** `feat(mastodon): dismiss and clear notifications (item 2, T9)`

### Task 4.3: Markers

**Files:** `server/src/mastodon_state.rs`.

- [ ] **Steps:** GET with `timeline[]` (both spellings via `repeated`); POST form (`home[last_read_id]`) or JSON (`{"home":{"last_read_id":…}}`), bump `version`, set `updated_at`; off → `stub(MARKERS_OFF)` for GET and the wildcard 404 for POST.
- [ ] **Tests:** `markers_round_trip_and_bump_version`; `markers_accept_json_and_form`; `unknown_timelines_are_omitted`; `markers_off_answer_the_stub`.
- [ ] **Commit:** `feat(mastodon): reading positions sync across clients (item 2, T13)`

### Task 4.4: Preferences

**Files:** `server/src/mastodon_state.rs` (`preferences`), `server/src/mastodon_api.rs` (`update_credentials` `source[…]`, `create_status` defaults, `verify_credentials` source).

- [ ] **Steps:** parse `source[privacy]`, `source[sensitive]`, `source[language]` in all three body shapes (extend `CredentialsUpdate` with `source: Option<SourceUpdate>` for JSON and explicit bracket keys for form and multipart, alongside the existing flag keys); write `MastodonSettings.preferences` only with the switch on (off: ignored, as today). `GET /api/v1/preferences`. `create_status` defaults; `verify_credentials` `source.privacy/sensitive/language`.
- [ ] **Tests (`mastodon_profile_flags.rs`):** `source_privacy_sets_the_default_visibility` (then a compose without `visibility` is `private`); `preferences_reports_them`; `source_fields_in_json_form_and_multipart`; `off_ignores_source_as_today`.
- [ ] **Commit:** `feat(mastodon): posting defaults live in the pod (item 2, T13)`

### Task 4.5: Conversations

**Files:** `server/src/mastodon_state.rs`.

- [ ] **Steps:** T8: collect direct `Create`s from the viewer's inbox and outbox (visibility via `translate`'s derivation, exposed as `translate::visibility_of(note) -> &'static str`), group by root (walk `inReplyTo` within reach, ≤40), build Conversation entities, `unread`/hidden from `MastodonSettings.conversations`; `read` and `DELETE` write marks; `Link` headers.
- [ ] **Tests (`mastodon_social.rs`):** `a_dm_starts_a_conversation_for_both`; `a_reply_joins_its_conversation`; `unread_until_read`; `own_message_is_not_unread`; `delete_hides_until_a_newer_message`; `conversations_off_answer_the_stub`.
- [ ] **Commit:** `feat(mastodon): direct messages as conversations (item 2, T8)`

---

## Chunk 5: Moderation (T11, T12)

### Task 5.1: Blocks, mutes and domain blocks, stored and listed; relationship fields

**Files:** `server/src/mastodon_moderation.rs`, `server/src/mastodon_api.rs` (`relationship`), routes.

- [ ] **Step 1:** `block`: in the viewer's `Pod::write`: add the block (`write_moderation`), `follows::remove` for `Following`, `Follower`, `Pending`, `Requested` with the other's actor, and `inbox::remove` every inbox member whose stored actor is the other. Then the other's `Pod::write`: the four `follows::remove` with the viewer's actor, and purge the viewer's activities from their inbox. Answer the relationship.
- [ ] **Step 2:** `unblock`, `mute` (`duration`, `notifications`), `unmute`, `blocks`, `mutes` (`mute_expires_at`), `domain_blocks` GET/POST/DELETE (own domain 422).
- [ ] **Step 3:** `relationship` with the switch on: `blocking`, `muting`, `muting_notifications` from the viewer's moderation; `blocked_by` from the other's (`social::moderation(other_pod, …)`).
- [ ] **Tests (`server/tests/mastodon_moderation.rs`, new):** `block_removes_follows_both_ways`; `block_purges_both_inboxes`; `unblock_restores_nothing`; `mute_with_duration_expires` (write an already-expired mute through the helper, then `relationships` says `muting: false`); `mute_notifications_false_is_recorded`; `relationships_report_all_five_fields`; `blocks_and_mutes_list_with_link_headers`; `domain_blocks_store_list_and_remove`; `domain_block_of_the_own_domain_is_422`; `moderation_off_routes_are_404_and_relationship_fields_false`.
- [ ] **Commit:** `feat(mastodon): blocks, mutes and domain blocks in the member's pod (item 2, T11)`

### Task 5.2: Enforcement

**Files:** `server/src/social.rs` (`Filter`, `blocks_between`), `server/src/outbox.rs` (`deliver_locally`), `server/src/follow_lifecycle.rs`, `server/src/mastodon_api.rs` (follow, home, public, notifications), `server/src/mastodon_social.rs`, `server/src/mastodon_state.rs`.

- [ ] **Step 1:** `Filter { viewer_actor, blocks: HashSet<String>, mutes: HashMap<String, bool /*hide notifications*/>, blocked_by: std::sync::Mutex<HashMap<String, bool>> }` with `Filter::for_viewer(state, user, pod, now)`, `Filter::none()`, `hides_in_timeline(actor)`, `hides_in_notifications(actor)`, `blocked_either_way(state, actor) -> bool` (lazy per-author read of the author's moderation, cached; a `Mutex`, not a `RefCell`, so handler futures stay `Send`, and never held across an `.await`).
- [ ] **Step 2:** apply per T11's table: `deliver_locally` (drop unless `Delete`/`Undo`, via `blocks_between`); `follow_or_unfollow` 403 across a block; `follow_lifecycle::on_follow` answers `Reject` and records no edge when the recipient blocks the follower; home (blocked and muted, including boosts of and by them); public and tag (when authenticated); account statuses `[]`; status by id, context, favourite, reblog 404 (in `resolve_status` and `status`, with the switch on); notifications; conversations; favourited_by/reblogged_by.
- [ ] **Tests (`mastodon_moderation.rs`), one per table row:** `a_blocked_members_post_is_not_delivered`; `a_blockers_post_is_not_delivered_to_the_blocked`; `follow_across_a_block_is_403`; `an_arriving_follow_from_a_blocked_member_is_rejected`; `home_hides_muted_and_their_boosts`; `public_timeline_hides_blocked_when_signed_in`; `account_statuses_of_a_blocker_are_empty`; `a_blockers_status_is_404_to_the_blocked`; `notifications_drop_blocked_and_muted_with_the_flag`; `a_mute_without_the_flag_keeps_notifications`; `conversations_hide_blocked`; `favourited_by_drops_blocked`; `context_shows_muted_but_not_blocked`.
- [ ] **Commit:** `feat(server): blocks and mutes act everywhere a member reads (item 2, T11)`

### Task 5.3: Reports

**Files:** Create `migrations/20261217000002_reports.sql`. Modify `migrations/checksums.txt`, `server/src/ratelimit.rs` (`Gate::Report`: burst 10, refill one per 6 minutes, keyed by member), `server/src/mastodon_moderation.rs` (`report`), routes.

- [ ] **Steps:** the spec's SQL verbatim; checksum line; endpoint per T12 (form or JSON; `status_ids[]` via `repeated`; each decoded, owned by the target, `can_read` by the reporter → IRIs; insert; Report entity).
- [ ] **Tests (`mastodon_moderation.rs`):** `a_report_stores_a_row`; `report_of_self_is_422`; `report_with_someone_elses_status_is_422`; `report_comment_over_1000_is_422`; `the_eleventh_report_in_an_hour_is_429`; `reports_off_is_404_and_writes_nothing`. Plus the migrations pin test (existing) passes with the new checksum.
- [ ] **Commit:** `feat(server): members can report accounts and posts to the instance (item 2, T12)`

---

## Chunk 6: Search, directory, the record, the suite (T10, Rollout)

### Task 6.1: The directory cache and the directory

**Files:** `server/src/social.rs` (`Directory`), `server/src/mastodon_search.rs` (`directory`), `server/src/mastodon_api.rs` (`update_credentials` invalidates).

- [ ] **Steps:** `Directory::entries(state) -> Vec<DirectoryEntry{ user_id, username, display_name, discoverable: Option<bool>, last_status_at, created_at }>` (rebuild when older than 60 s: one pass over active members' pods, reading the explicit flag, display name, newest outbox `Create`); `invalidate()`. `directory` (T10): explicit `true` only, `order`, `offset`, `limit` (40/80), filtered by the viewer's blocks when a token is sent.
- [ ] **Tests (`server/tests/mastodon_search.rs`, new):** `the_directory_lists_explicit_opt_in_only`; `order_new_is_by_creation`; `order_active_is_by_last_post`; `opting_in_shows_at_once` (invalidation); `directory_off_is_404`.
- [ ] **Commit:** `feat(mastodon): an opt-in member directory (item 2, T10)`

### Task 6.2: Search

**Files:** `server/src/mastodon_search.rs`.

- [ ] **Steps:** URL and handle resolution first; accounts (Postgres prefix + directory display-name substring, `following`, blocks dropped, exact first); hashtags (`index::tags_with_prefix`); statuses (viewer's outbox notes and inbox-carried notes, newest 2,000 entries, case-insensitive substring of `source.content` when present, else `content` with tags stripped; `account_id`); `offset`/`limit`. `GET /api/v1/accounts/search` reuses the accounts half.
- [ ] **Tests (`mastodon_search.rs`):** `a_username_prefix_finds_the_member`; `a_display_name_finds_only_discoverable_members`; `a_local_status_url_resolves_when_readable`; `a_local_status_url_does_not_resolve_when_unreadable`; `a_remote_handle_resolves_nothing`; `statuses_come_only_from_the_viewers_pod`; `hashtags_by_prefix`; `following_true_keeps_followed_accounts`; `blocked_accounts_are_not_found`; `accounts_search_endpoint`; `search_off_is_404`.
- [ ] **Commit:** `feat(mastodon): search for members, tags and your own posts (item 2, T10)`

### Task 6.3: ADR 0027 and the docs

**Files:** Create `docs/architecture/adr/0027-mastodon-social-state-in-the-pod.md` (spec D1, D7, D8, D14: activities in the actor's pod, counts by query; reports in Postgres and why; moderation and Mastodon settings as `/~/settings/` documents registered in the type index; no Bluesky projection). Modify `docs/architecture/adr/README.md` (index line), `docs/social-api.md` (the directory replaces the `listRepos` stopgap section; favourites, boosts, mentions, blocks; "with the instance's Tier 1 switch on" noted until the flip).
- [ ] **Commit:** `docs(adr): 0027, Mastodon social state lives in the pod (item 2, Rollout)`

### Task 6.4: The whole suite

- [ ] **Step 1:** Review pass (one reviewer over Chunks 1–6 against the spec; fix round).
- [ ] **Step 2:** Run, one combination at a time, cleaning `target/debug/incremental` only between runs:

```bash
for combo in "0 1 0 0" "0 1 0 1" "0 1 1 1" "1 1 1 1" "1 1 1 0" "0 0 0 0"; do
  set -- $combo
  BROLLY_TEST_ONE_WRITE_PATH=$1 BROLLY_TEST_PROFILE_SYNC=$2 BROLLY_TEST_MEDIA_SYNC=$3 \
  BROLLY_TEST_MASTODON_TIER_1=$4 DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock \
  CARGO_INCREMENTAL=0 cargo test --workspace --no-fail-fast -j 2 > /tmp/t1-$1-$2-$3-$4.log 2>&1
done
```

  `0 1 0 0` is production today (must be clean: it proves U1–U3 alone); `0 1 0 1` is production after the flip; `0 1 1 1` is production after the media flip too; the rest cover the other switches with Tier 1 on and the all-off baseline.
- [ ] **Step 3:** Triage; known flakes (PoolTimedOut, `blob_bytes_count_towards_the_pod_quota`, disk-full Docker) are rerun singly before being called flakes.
- [ ] **Step 4:** Report to the controller: counts per combination, failures and fixes. Deploy (test.brolly.cc, switch flipped in a worktree copy) and the operator's live check are the controller's (spec Rollout 2–4).
