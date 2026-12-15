# Stage 4c (e): One Profile — Implementation Plan

<!-- doc-paths: skip -->
<!-- The plan names files it creates (the projection and pending modules in
     the ATProto adapter, `server/src/profile_sync.rs`, the pending table's
     migration and its tests), so not every path it cites resolves until it
     lands. -->

> **For agentic workers:** REQUIRED: Use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the WebID's `foaf:name` and `vcard:note` the one profile: every Brolly-side edit (dashboard, Mastodon `update_credentials`, Solid `PUT`/`PATCH /profile`) publishes a projection of them to `app.bsky.actor.profile/self`, every Bluesky-side edit replaces them (unless it only re-sends the old value or Brolly's shortened copy), and profiles that already drifted are healed once. It all ships dormant behind `PROFILE_SYNC = false`.

**Architecture:** Six chunks. Chunk 1 adds the pure projection (`brolly_atproto::profile`), the switch (`AppState.profile_sync`, `BROLLY_TEST_PROFILE_SYNC`), the pending table and its bookkeeping (`brolly_atproto::profile_pending`). Chunk 2 makes every place that lands the owner's `profile/self` in the pod call `ingest::land_profile` when the switch is on (old-path copy, sequence step 6 and its catch-up, the pass's repair; not admin resync). Chunk 3 types the old path's errors. Chunk 4 adds `xrpc::commit_built` (both write paths, built under the member lock, `Author::Projection`) and `profile_sync::publish`. Chunk 5 wires the four Brolly-side writers. Chunk 6 adds the one-time heal, the pass's pending step, and runs the whole suite in all four switch combinations.

**Tech Stack:** Rust 2024, axum 0.8, oxigraph 0.5 / oxrdf, atrium-repo 0.1.8, sqlx 0.8 (Postgres, `time` feature), tokio, unicode-segmentation (already an ATProto-adapter dependency). No new dependencies.

**Spec:** `docs/specs/2026-12-15-one-profile.md`. P1–P7, Testing, Rollout and Decisions A–G are settled; this plan follows them. Read P2 and P3 before Chunk 2, P4 before Chunk 1's Task 1.3, P6 before Chunk 6. The shapes it extends are stage 4c plan (a) (`docs/plans/2026-12-09-atproto-one-write-path-a.md`): `record_write.rs`'s sequence, `xrpc.rs`'s old path, `recovery.rs`'s pass.

---

## SPEC CONFLICT notes (read before starting)

None of these changes the design. Each records where the code makes the spec's literal instruction need a concrete resolution.

1. **P2's `type Build = fn(Current<'_>) -> Option<PlannedWrite>` can't express a refused record.** `PlannedWrite::put` runs the lexicon gate (`record::check_record`) in its constructor and returns `Result<_, RepoError>`. A record whose *kept* fields no longer validate (lexicon drift) is exactly P4's "permanent refusal". **Resolution:** `type Build = fn(Current<'_>) -> Result<Option<PlannedWrite>, RepoError>`; `Err(RepoError::InvalidRecord(_))` is the permanent refusal on both paths. Task 4.1.
2. **P2's `Current.cid: Option<&str>`.** The CID comes out of `repo::get_record_entry` as an `atrium_repo::Cid`, and `RecordSwap::MustBe` takes a `Cid`; a string would be re-parsed with a failure arm that can't happen. **Resolution:** `cid: Option<Cid>` (`Cid` is `Copy`). Task 4.1.
3. **P4's pass clears `WHERE marked_at = $seen` "and `heal` doesn't block it", but `publish` is the only thing that knows `seen`, and P2 makes `publish` clear `AND NOT heal`.** **Resolution:** `profile_sync::publish(state, user)` is `publish_by(state, user, By::Caller)`; the pass calls the crate-private `publish_by(state, user, By::Pass)`, which clears with `profile_pending::clear_healed` (no `heal` condition). Same outcomes otherwise. Tasks 4.1 and 6.2.
4. **P2's "a member with no signing key answers `NoRepo`" vs today's `xrpc::signing_key`, which folds a database error into "no key" (404).** Taken literally, a key-store outage would make the pass *delete* pending rows. **Resolution:** Task 3.1 adds `load_signing_key -> Result<SigningKey, WriteError>` with `WriteError::{NoKey, KeyStore(String), KeyUnreadable}`; `signing_key` keeps answering 404 for both of the first two, and `commit_built` treats `KeyStore` as transient. The sequence already separates them (`Refused::NoKey` vs `Refused::Internal`).
5. **`Author::Projection` and `ingest_written`'s projection flag (P2) have no reader until `commit_built` exists.** An unused enum variant or parameter is `dead_code`, which `clippy -D warnings` refuses. **Resolution:** both land in Task 4.1 with `commit_built`, not in Chunk 2.
6. **Testing's "a permanently refused member is cleared and logged" and P4's heal-failure arm are not reachable through any API.** `profile_sync::build` only sets two strings the gate always accepts, and every record in a repo passed the gate when it was written; a heal fails only on a store fault. **Resolution:** the pass's decision is a pure function (`recovery::settle_pending`) unit-tested for every arm; the integration tests cover the arms the API can reach (published, unchanged, no repo, deferred, transient refusal, failing member, inactive). Task 6.2.
7. **Testing's "† the same edit is applied by a later sequence write's catch-up".** Only the old path leaves a pod behind, and the sequence's catch-up runs only on the sequence. **Resolution:** the test hand-builds a lost copy (`a_commit_nobody_landed` + `advance_and_announce`, the existing helpers) and pins `harness_with_switches(true, true)`; the old path's equivalent is the pass-repair test, pinned `(false, true)`. Likewise "the sequence never defers itself after a `HeadMoved` retry" is sequence-only. Tasks 2.3 and 4.1.
8. **P3's "the two share only the predicate list from `brolly_domain::vocab`".** There is no list in `vocab`; there are two constants, `FOAF_NAME` and `VCARD_NOTE` (and `canonical`'s private table). **Resolution:** `ingest.rs` gets a private `PROFILE_FIELDS: [(Field, &str); 2]` built from those two constants. No change to `brolly-domain`. Task 2.1.
9. **P4's permanent-refusal arm says "clear the row", but P2's `publish` has already re-marked it ("on an error, it marks the member pending again").** A `WHERE marked_at = $seen` clear would then match nothing. **Resolution:** the pass deletes the row unconditionally for a permanent refusal (`profile_pending::delete`), then logs. Task 6.2.
10. **P2's callers "compare `profile::read` before and after", but `brolly_solid::profile::{put, patch}` take their own `ldp::in_write`.** Reads outside that write could straddle another writer and lose an edit (a stale `PUT` racing a dashboard save whose publish already cleared the row). **Resolution:** read inside the adapter's write: `put` and `patch` return `(Profile, Profile)`, the profile before and after, read in their own `ldp::in_write` closure. Their only callers are the two `/profile` handlers. With the switch off the handlers ignore the pair; the reads cost two pattern scans inside a write already taken. The dashboard and `update_credentials` read both inside their one `pod.write`. Task 5.3.
11. **P7's "19 files".** Verified: 18 files under `server/tests/` carry `one_write_path: brolly_test_support::one_write_path(),` (19 literals: `solid_oidc_flow.rs` has two), plus `server/tests/xrpc.rs`, whose `harness_built` writes the shorthand `one_write_path,`. So 19 files, 20 literals. Task 1.2.

12. **P2 step 4 (amended): no empty record for a blank profile.** Taken literally, "answer `None` if the result equals the current record" never holds when there is no record, so a member with a blank name and bio and no record would get a bare `{"$type": "app.bsky.actor.profile"}` published (and, through the heal rows, every such migrated member would). **Resolution (agreed with the controller):** `projected_record` answers `None` when there is no record and the projection is blank (`Projected::default()`). A blank profile with a record still clears the record's two fields. Task 4.1 (unit and † tests) and Task 6.2 (the pass's heal row).

## Choices this plan pins (the spec left them to the implementer)

| Question | Answer |
|---|---|
| The projection's module | `adapters/atproto/src/profile.rs`: `pub const COLLECTION = "app.bsky.actor.profile"`, `RKEY = "self"`, `SELF_PATH = "app.bsky.actor.profile/self"`; `pub enum Field { DisplayName, Description }` with `limits() -> (graphemes, bytes)` and `key() -> &str`; `Projected`; `project`, `project_field(value, field)`, `is_projection_of(incoming, full, field)`. `record_write.rs`'s private `PROFILE_SELF` is replaced by `brolly_atproto::profile::SELF_PATH`. |
| The cut | Trim; pass through if within both limits; otherwise take whole graphemes while the count stays ≤ `max − 1` and the bytes ≤ `max − 3`, `trim_end`, append `…`. A single grapheme too big for the budget gives `"…"`. |
| Pending bookkeeping's module | `adapters/atproto/src/profile_pending.rs` (beside `books.rs`; same crate as the table's sibling): `Due { user_id, heal }`, `ensure -> Option<OffsetDateTime>`, `mark`, `marked_at`, `clear_seen(pool, user, seen) -> bool` (`AND NOT heal`), `clear_healed(pool, user, seen) -> bool`, `delete`, `requeue`, `due(pool, limit)`. Plus `books::is_dirty(pool, user) -> bool`. |
| Skipping in `due` | In SQL: `JOIN users … status = 'active'` and `NOT EXISTS` a dirty row. Rows skipped in Rust would sit at the front of `ORDER BY marked_at` and, 50 inactive members later, starve the queue. A deleted member's row is gone (`ON DELETE CASCADE`). The pass still checks `find_by_id` / `is_active()` for members that changed after the read. |
| `land_profile`'s home | `brolly_atproto::ingest::land_profile(w, record, prior, webid, document) -> Result<(), IngestError>` and `ingest::ingest_profile(w, record, resource, webid, document) -> Result<usize, IngestError>` (reads `prior` from `resource` inside `w`, lands the profile, then puts the resource). A record whose `$type` isn't `app.bsky.actor.profile` is a no-op. |
| Threading the switch into the sequence | `PodPlan.profile_sync: bool` (from `state.profile_sync`), passed to `apply_op` and `catch_up_in`. |
| Threading it into the pass's repair | `resync::reconcile(pod, root, webid, records, profile_document: Option<&str>)`, the same on `reconcile_at`; `resync::rebuild(…, head, replace: bool)`. `Some(document)` (= replace) lands `profile/self` with `ingest_profile`. Admin `resync` passes `false`; the pass passes `state.profile_sync`. |
| `commit_built`'s types | In `server/src/xrpc.rs`: `pub(crate) struct Current<'a> { profile: &'a Profile, record: Option<&'a Value>, cid: Option<Cid> }`, `pub(crate) type Build`, `pub(crate) type Seen = Option<OffsetDateTime>`, `pub(crate) enum Built { Unchanged(Seen), Written(Seen), Deferred }`, `pub(crate) enum BuiltError { NoRepo, Invalid(String), Failed(String) }`, `pub(crate) async fn commit_built(state, user, build) -> Result<Built, BuiltError>`. The shared read is `xrpc::read_current(state, user, blocks, root) -> Result<Reading, String>` (pending row, then WebID, then record). |
| The old path's build | `perform_write(state, user, source: &Source, head) -> Result<Performed, WriteError>`, `Source::{Planned(Vec<PlannedWrite>), Built(Build)}`, `Performed::{Landed(Box<Landed>, Seen), Unchanged(Seen)}` (boxed: `clippy::large_enum_variant`, a `Cid` is 96 bytes). The build runs per attempt after the signing key and before `apply`. |
| The sequence's build | `Batch.writes: Writes` with `Writes::{Planned(Vec<PlannedWrite>), Built(Build)}`; `run` returns `Ran { outcome: Outcome, seen: Seen }` with `Outcome::{Written(Box<Written>), Unchanged, Deferred}` (boxed, as above). The dirty check runs before the loop, for `Built` only; the build runs after `snapshot` and the swap check. `write()` keeps its signature. |
| The old path's race seam | `record_write::seam::after_build(member, times, hook)` (same `test-hooks` module, its own map), fired in `perform_write` right after a `Built` source built `Some`. The sequence keeps `seam::before_pod_write`, which already sits between the build (step 4) and the pod write. |
| `publish`'s bookkeeping | `Unchanged`/`Written` → clear with `seen` (caller: `clear_seen`; pass: `clear_healed`; `seen = None` clears nothing); `NoRepo` → `delete`; `Deferred`/error → `mark`. Clear or mark failures are logged naming the member, never returned. |
| The callers' helpers | `profile_sync::{Ensured, before_edit, after_edit, abandon, changed}`; `abandon` gives up a row the caller made when its pod write failed or changed nothing. `before_edit` is `Ensured::Off` when the switch is off (no database touch at all: "today's behaviour, exactly"). `after_edit` returns whether a publish was started. |
| Dashboard wording | With the switch on and the name or bio changed, the redirect is `/account/profile?saved=true&bluesky=true` and the page says **"Saved. Bluesky will catch up within a minute."** (from the brief, not the spec); otherwise unchanged ("Profile saved."). `Saved` gains `#[serde(default)] bluesky: bool`. |
| The heal | `brolly_atproto::profile::heal(w, record, webid, document) -> Result<Vec<Healed>, StoreError>` with `Healed { field, rule, certain }`, `Rule::{KeptMatching, KeptFirst, KeptOnly, AssertedIncoming, Nothing}`. `profile_sync::heal(state, user)` runs it under the member lock in one `pod.write`, reading the record from the member's pod resource (the pass skips dirty members, so the pod is level with the repo). Each guess is logged at `info`, naming the member, the field and the rule. |
| The pass's step | `recovery::PROFILES_PER_TICK = 50`; runs in `pass()` after the relocation half, only when `state.profile_sync`; never in `startup_run`. `PassReport` gains `profiles`, `profiles_published`, `profiles_unchanged`, `profiles_refused`, `profiles_requeued`. |

## House rules that bite here

- Library crates deny `unwrap`/`expect`/`panic`/`todo`/`print_stdout`/`print_stderr`/`dbg_macro` by workspace clippy lints. Integration test files carry `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]` at the top; a library crate's in-file `mod tests` is covered by the crate-level `#![cfg_attr(test, allow(…))]` already in each `lib.rs`. Do not add a second attribute.
- **Never `git push`. Commit locally only; the controller deploys to test.brolly.cc and pushes after the operator approves.** Trunk-based: commit straight to `main`, every commit green and deployable with `PROFILE_SYNC = false`. No branches, no PRs.
- Pre-commit (lefthook) runs `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `./tools/check-doc-paths.sh`. Run them yourself before `git commit`:
  `cargo fmt --all && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings > /tmp/clippy.log 2>&1; echo clippy=$?; ./tools/check-doc-paths.sh; echo docpaths=$?`
- **Database tests need OrbStack's socket.** Prefix every `cargo test` that touches Postgres (anything in `server/tests/`, the ATProto adapter's `tests/`) with `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock`. Known flakes, not regressions: `connect to test postgres: PoolTimedOut` in a random test, and `store/tests/blobs.rs::blob_bytes_count_towards_the_pod_quota`. Re-run the single test before treating either as real.
- Gate shell chains on cargo's own exit status: `cargo test … > /tmp/x.log 2>&1; echo exit=$?`, never `cargo test … | grep …` as a pass/fail signal.
- The full suite, at the end of every task, in the background (10–15 minutes), low on parallelism and incremental state so the disk holds:
  `rm -rf target/debug/incremental; DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock CARGO_INCREMENTAL=0 cargo test --workspace --no-fail-fast -j 2 > /tmp/full.log 2>&1; echo exit=$?; grep -E "^test .* FAILED" /tmp/full.log | sort -u`
  Expect `exit=0` and no `FAILED` lines (flakes aside, each re-run alone).
- Migrations are forward-only, numbered after `20261210000002`, and run at startup; never edit one once committed. Append its line to `migrations/checksums.txt`: `printf '%s %s\n' 20261215000001 "$(shasum -a 384 migrations/20261215000001_atproto_profile_pending.sql | cut -d' ' -f1)" >> migrations/checksums.txt` (`identity/tests/migrations_are_never_edited.rs` checks it).
- Stage only the files each task names. Never `git add -A` / `git add .`.
- Commit messages: a conventional prefix with `(4c, part e)`, a body that says why, and the trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Never kill processes you did not start.

**Message shapes (new in this part):**

| Where | Status / log | Text |
|---|---|---|
| A caller's pending row can't be ensured | 500 (dashboard: the server error page; Mastodon: `{"error": "Update failed"}`; `/profile`: 500) | (each surface's existing 500) |
| A mark after a change fails | `error!`, naming the member | `marking a profile edit pending failed; it reaches Bluesky only if its own publish succeeds` |
| The pass: permanent refusal | `error!`, naming the member | `the member's Bluesky profile no longer validates and is out of date until the record is fixed; their pending row is cleared` |
| The pass: requeued | `warn!`, naming the member | `a pending profile was not published; it goes to the back of the queue` |
| The pass: heal failed | `warn!` (same line as requeued, with `heal = true`) | as above |

---

## File structure

| File | Change | Chunk |
|---|---|---|
| `adapters/atproto/src/profile.rs` | **Create.** Projection (P1); later the heal (P6). | 1, 6 |
| `adapters/atproto/src/profile_pending.rs` | **Create.** The pending table's bookkeeping (P4). | 1 |
| `adapters/atproto/src/lib.rs` | `pub mod profile;`, `pub mod profile_pending;` | 1 |
| `adapters/atproto/src/books.rs` | `is_dirty`. | 1 |
| `migrations/20261215000001_atproto_profile_pending.sql`, `migrations/checksums.txt` | **Create** / append. | 1 |
| `adapters/atproto/tests/profile_pending.rs` | **Create.** Migration and bookkeeping tests. | 1 |
| `adapters/atproto/tests/books.rs` | `is_dirty` test. | 1 |
| `server/src/profile_sync.rs` | **Create.** `PROFILE_SYNC`; later `publish`, `build`, callers' helpers, `heal`. | 1, 4, 5, 6 |
| `server/src/lib.rs`, `server/src/main.rs` | `pub mod profile_sync;`, `AppState.profile_sync`. | 1 |
| `test-support/src/lib.rs` | `profile_sync()`. | 1 |
| 19 files under `server/tests/` | `profile_sync:` in each `AppState` literal. | 1 |
| `adapters/atproto/src/ingest.rs` | `land_profile`, `ingest_profile`, `profile_literals`, `lexical`. | 2 |
| `adapters/atproto/src/resync.rs` | `profile_document` / `replace` threaded through `reconcile`, `reconcile_at`, `rebuild`. | 2 |
| `server/src/record_write.rs` | `PodPlan.profile_sync`; then `Author::Projection`, `Writes`, `Ran`, `Outcome`, the build; `seam::after_build`. | 2, 4 |
| `server/src/xrpc.rs` | `ingest_written` landing; `WriteError`; `Source`, `Performed`, `commit_built`, `read_current`. | 2, 3, 4 |
| `server/src/recovery.rs` | `rebuild(…, state.profile_sync)`; the pending step. | 2, 6 |
| `server/src/account.rs`, `server/templates/account/profile.html` | The dashboard caller. | 5 |
| `server/src/mastodon_api.rs` | `update_credentials` caller. | 5 |
| `server/src/profile.rs` | `PUT`/`PATCH /profile` callers. | 5 |
| `server/tests/xrpc.rs` | Every integration test of this part (the harness, the members and the helpers live there). | 1–6 |

---

## Chunk 1: Foundations (P1, P4's table, P7)

Ends with: the projection exists and is tested; `AppState.profile_sync` exists, set from `profile_sync::PROFILE_SYNC` (false) in `main.rs` and from `BROLLY_TEST_PROFILE_SYNC` in every harness; the migration fills `atproto_profile_pending` with a heal row per repo, and nothing reads it. No behaviour changes.

> **Note for the plan owner:** `harness_with_profile_sync()`, `harness_without_profile_sync()` and `harness_with_switches()` land in Task 2.2, the first task with a test that pins the switch on. Test-only helpers in an integration test file that nothing calls trip `dead_code` under `clippy --all-targets -D warnings`.

### Task 1.1: The projection (`brolly_atproto::profile`)

**Files:**
- Create: `adapters/atproto/src/profile.rs`
- Modify: `adapters/atproto/src/lib.rs` (module list, lines 9–32)
- Test: `adapters/atproto/src/profile.rs` (`mod tests`)

- [ ] **Step 1: Write the failing tests**

Add `pub mod profile;` to `adapters/atproto/src/lib.rs` between `pub mod preferences;` and `pub mod record;`. Create `adapters/atproto/src/profile.rs` holding only:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    /// One grapheme of 25 bytes: four people joined by three ZWJs.
    const FAMILY: &str = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466}";

    fn graphemes(s: &str) -> usize {
        unicode_segmentation::UnicodeSegmentation::graphemes(s, true).count()
    }

    #[test]
    fn a_value_within_the_limits_passes_through_trimmed() {
        assert_eq!(
            project("  Alice  ", "\nA short bio.\t"),
            Projected {
                display_name: Some("Alice".into()),
                description: Some("A short bio.".into()),
            }
        );
        let exactly = "b".repeat(256);
        assert_eq!(project_field(&exactly, Field::Description), Some(exactly.clone()));
    }

    #[test]
    fn an_empty_or_blank_value_is_none() {
        assert_eq!(project("", "   \n\t"), Projected::default());
    }

    #[test]
    fn a_long_bio_is_cut_at_256_graphemes_with_an_ellipsis() {
        let cut = project_field(&"a".repeat(300), Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", "a".repeat(255)));
        assert_eq!(graphemes(&cut), 256);
    }

    #[test]
    fn trailing_whitespace_is_trimmed_before_the_ellipsis() {
        // The first 255 graphemes end in a space.
        let cut = project_field(&"abcd ".repeat(60), Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", "abcd ".repeat(51).trim_end()));
    }

    #[test]
    fn the_byte_limit_holds_for_multi_byte_text() {
        // 200 graphemes, 5000 bytes: under the grapheme limit, over the
        // byte limit. 102 families (2550 bytes) and the ellipsis (3) fit.
        let cut = project_field(&FAMILY.repeat(200), Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", FAMILY.repeat(102)));
        assert!(cut.len() <= 2560);
    }

    #[test]
    fn a_zwj_sequence_an_emoji_or_a_combining_mark_is_never_split() {
        let accented = "e\u{0301}".repeat(300);
        let cut = project_field(&accented, Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", "e\u{0301}".repeat(255)));

        let emoji = "\u{1F600}".repeat(300);
        let cut = project_field(&emoji, Field::Description).unwrap();
        assert_eq!(cut, format!("{}…", "\u{1F600}".repeat(255)));

        let cut = project_field(&FAMILY.repeat(30), Field::DisplayName).unwrap();
        assert_eq!(cut, format!("{}…", FAMILY.repeat(25)), "640 bytes, ellipsis included");
    }

    #[test]
    fn a_display_name_is_cut_at_64_graphemes() {
        let cut = project_field(&"n".repeat(65), Field::DisplayName).unwrap();
        assert_eq!(cut, format!("{}…", "n".repeat(63)));
        let exactly = "\u{65E5}".repeat(64);
        assert_eq!(project_field(&exactly, Field::DisplayName), Some(exactly.clone()));
    }

    #[test]
    fn a_single_grapheme_too_big_for_the_budget_projects_to_the_ellipsis() {
        let huge = format!("a{}", "\u{0301}".repeat(400));
        assert_eq!(project_field(&huge, Field::DisplayName).as_deref(), Some("…"));
    }

    #[test]
    fn is_projection_of_holds_for_its_own_output_and_fails_for_an_edited_one() {
        let full = "word ".repeat(80);
        let shortened = project_field(&full, Field::Description).unwrap();
        assert!(is_projection_of(&shortened, &full, Field::Description));
        assert!(is_projection_of("Alice", "Alice", Field::DisplayName));
        assert!(!is_projection_of(&format!("{shortened}!"), &full, Field::Description));
        assert!(!is_projection_of("Alicia", "Alice", Field::DisplayName));
    }
}
```

- [ ] **Step 2: Run it and watch it fail**

Run: `cargo test -p brolly-atproto --lib profile:: > /tmp/t.log 2>&1; echo exit=$?; tail -20 /tmp/t.log`
Expected: `exit=101`, compile errors: `cannot find function project`, `Field`, `Projected`.

- [ ] **Step 3: Implement**

Put this above the test module in `adapters/atproto/src/profile.rs`:

```rust
//! The Bluesky profile record as a projection of the WebID (one-profile
//! spec, P1; ADR 0022: the pod is truth).
//!
//! The WebID's `foaf:name` and `vcard:note` are the profile. The record's
//! `displayName` and `description` are what [`project`] makes of them: the
//! value itself when it fits the lexicon's limits, otherwise a copy cut at a
//! grapheme boundary with `…` appended. Brolly never cuts down what a member
//! wrote; only the copy on Bluesky is shortened.

use unicode_segmentation::UnicodeSegmentation;

/// The profile record's collection.
pub const COLLECTION: &str = "app.bsky.actor.profile";
/// Its one record key.
pub const RKEY: &str = "self";
/// Its repo path: the one record whose owner-authored writes reach the
/// WebID (stage 4c, H7, Decision K).
pub const SELF_PATH: &str = "app.bsky.actor.profile/self";

const ELLIPSIS: char = '…';

/// A profile field the projection maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    DisplayName,
    Description,
}

impl Field {
    /// `(maxGraphemes, maxLength)`, the length in UTF-8 bytes, from
    /// `vendor/lexicons/app/bsky/actor/profile.json`.
    pub const fn limits(self) -> (usize, usize) {
        match self {
            Field::DisplayName => (64, 640),
            Field::Description => (256, 2560),
        }
    }

    /// The record's key for the field.
    pub const fn key(self) -> &'static str {
        match self {
            Field::DisplayName => "displayName",
            Field::Description => "description",
        }
    }
}

/// What the record says for a WebID's name and bio. `None` is a field left
/// out of the record.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Projected {
    pub display_name: Option<String>,
    pub description: Option<String>,
}

/// The record's fields for a WebID's name and bio. Pure and total.
pub fn project(name: &str, bio: &str) -> Projected {
    Projected {
        display_name: project_field(name, Field::DisplayName),
        description: project_field(bio, Field::Description),
    }
}

/// One field's projection: `None` when blank, the trimmed value when it fits
/// both limits, otherwise whole graphemes up to one short of the grapheme
/// limit and three bytes short of the byte limit, trimmed at the end, with
/// `…` appended. A grapheme (an emoji, a ZWJ sequence, a letter and its
/// combining marks) is never split.
pub fn project_field(value: &str, field: Field) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let (max_graphemes, max_bytes) = field.limits();
    if value.len() <= max_bytes && value.graphemes(true).count() <= max_graphemes {
        return Some(value.to_string());
    }
    let room_graphemes = max_graphemes - 1;
    let room_bytes = max_bytes - ELLIPSIS.len_utf8();
    let mut end = 0;
    for (taken, (start, grapheme)) in value.grapheme_indices(true).enumerate() {
        if taken == room_graphemes || start + grapheme.len() > room_bytes {
            break;
        }
        end = start + grapheme.len();
    }
    let mut cut = value.get(..end).unwrap_or_default().trim_end().to_string();
    cut.push(ELLIPSIS);
    Some(cut)
}

/// Whether `incoming` is what [`project_field`] makes of `full`. Within the
/// limits the projection is the identity, so this is exact equality there.
/// A blank `full` projects to the absent field, which reads as `""`.
pub fn is_projection_of(incoming: &str, full: &str, field: Field) -> bool {
    project_field(full, field).as_deref().unwrap_or("") == incoming
}
```

- [ ] **Step 4: Run it and watch it pass**

Run: `cargo test -p brolly-atproto --lib profile:: > /tmp/t.log 2>&1; echo exit=$?; grep "test result" /tmp/t.log`
Expected: `exit=0`, `9 passed`.

- [ ] **Step 5: Commit**

Run the pre-commit line from the house rules (`clippy=0`, `docpaths=0`), then:

```bash
git add adapters/atproto/src/profile.rs adapters/atproto/src/lib.rs
git commit -m "feat(atproto): the profile projection, cut at a grapheme boundary (4c, part e, P1)

The WebID's name and bio are the profile; Bluesky's record carries a
copy, shortened to the lexicon's limits with an ellipsis when it must be.
Nothing calls it yet.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 1.2: The switch (`PROFILE_SYNC`, `AppState.profile_sync`)

**Files:**
- Create: `server/src/profile_sync.rs`
- Modify: `server/src/lib.rs` (module list ~line 35; `AppState` ~lines 121–126), `server/src/main.rs` (~line 213), `test-support/src/lib.rs` (after `one_write_path`, line 25), `server/tests/xrpc.rs` (harness, lines 52–150), and the 18 other `server/tests/*.rs` files that hold an `AppState` literal
- Test: `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing test**

In `server/tests/xrpc.rs`, after `harness_built` (before `struct Reply`, ~line 203):

```rust
#[tokio::test]
async fn the_harness_follows_the_profile_switch_the_environment_names() {
    // P7: the suite runs with the switch either way; production reads the
    // const, in `main.rs` only.
    let h = harness().await;
    assert_eq!(h.state.profile_sync, brolly_test_support::profile_sync());
}
```

- [ ] **Step 2: Run it and watch it fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc the_harness_follows_the_profile_switch > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head`
Expected: `exit=101`: `no field profile_sync on type AppState`, `cannot find function profile_sync in crate brolly_test_support`.

- [ ] **Step 3: Implement**

Create `server/src/profile_sync.rs`:

```rust
//! One profile (stage 4c, part e): the WebID's name and bio are the
//! profile, and Bluesky's `app.bsky.actor.profile/self` is their projection
//! (`docs/specs/2026-12-15-one-profile.md`).
//!
//! Dormant behind [`PROFILE_SYNC`]: with it off the server behaves exactly
//! as before, and the pending table the migration fills is never read.

/// The one switch production flips (P7). As with
/// [`crate::record_write::ONE_WRITE_PATH`], only `main.rs` reads it, into
/// [`crate::AppState::profile_sync`]; everything else reads the field, so
/// the test harnesses can run either way (`BROLLY_TEST_PROFILE_SYNC=1`).
pub const PROFILE_SYNC: bool = false;
```

In `server/src/lib.rs`, add `pub mod profile_sync;` after `pub mod profile;`, and in `AppState` after `pub one_write_path: bool,`:

```rust
    /// Whether profile edits flow both ways between the WebID and Bluesky's
    /// profile record (stage 4c, part e). `main` sets it from
    /// [`profile_sync::PROFILE_SYNC`]; a field, not the const read in
    /// place, so the test harnesses can run either way
    /// (`BROLLY_TEST_PROFILE_SYNC=1`).
    pub profile_sync: bool,
```

In `server/src/main.rs`, after `one_write_path: brolly_server::record_write::ONE_WRITE_PATH,`:

```rust
        // One profile's switch (stage 4c, part e, P7).
        profile_sync: brolly_server::profile_sync::PROFILE_SYNC,
```

In `test-support/src/lib.rs`, after `one_write_path()`:

```rust
/// Whether this run turns on one profile (stage 4c, part e):
/// `BROLLY_TEST_PROFILE_SYNC=1`. Every harness that builds an `AppState`
/// reads it, so the whole suite runs either way. The switch production
/// flips is `profile_sync::PROFILE_SYNC`.
pub fn profile_sync() -> bool {
    std::env::var("BROLLY_TEST_PROFILE_SYNC").is_ok_and(|value| value == "1")
}
```

The 18 literal files, in one sweep (each `one_write_path:` line gains a sibling at the same indentation):

```bash
perl -0pi -e 's/^(\s*)one_write_path: brolly_test_support::one_write_path\(\),\n/$&$1profile_sync: brolly_test_support::profile_sync(),\n/mg' $(grep -rl "one_write_path: brolly_test_support::one_write_path()" server/tests)
grep -rc "profile_sync: brolly_test_support::profile_sync()" server/tests | grep -v ":0" | awk -F: '{s+=$2} END {print s}'
```

Expected: `19`.

In `server/tests/xrpc.rs`, give `harness_built` a fourth parameter `profile_sync: bool`, write `profile_sync,` after `one_write_path,` in its `AppState` literal, and pass `brolly_test_support::profile_sync()` from each of the four callers (`xrpc.rs:59, 66, 77, 85`):

```rust
async fn harness_with(appview: Option<std::sync::Arc<brolly_server::appview::AppView>>) -> Harness {
    harness_built(
        appview,
        None,
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
    )
    .await
}

async fn harness_with_cutover(cutover_ms: i64) -> Harness {
    harness_built(
        None,
        Some(cutover_ms),
        brolly_test_support::one_write_path(),
        brolly_test_support::profile_sync(),
    )
    .await
}

async fn harness_with_one_write_path() -> Harness {
    harness_built(None, None, true, brolly_test_support::profile_sync()).await
}

async fn harness_with_old_path() -> Harness {
    harness_built(None, None, false, brolly_test_support::profile_sync()).await
}

async fn harness_built(
    appview: Option<std::sync::Arc<brolly_server::appview::AppView>>,
    cutover_ms: Option<i64>,
    one_write_path: bool,
    profile_sync: bool,
) -> Harness {
```

- [ ] **Step 4: Run it and watch it pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc the_harness_follows_the_profile_switch > /tmp/t.log 2>&1; echo exit=$?` → `exit=0`. Then `BROLLY_TEST_PROFILE_SYNC=1` with the same command → `exit=0`. Then `cargo clippy --workspace --all-targets -- -D warnings > /tmp/clippy.log 2>&1; echo clippy=$?` → `clippy=0` (every literal compiles), and the full suite.

- [ ] **Step 5: Commit**

```bash
git add server/src/profile_sync.rs server/src/lib.rs server/src/main.rs test-support/src/lib.rs $(grep -rl "profile_sync: brolly_test_support::profile_sync()" server/tests) server/tests/xrpc.rs
git commit -m "feat(server): one profile's switch, off (4c, part e, P7)

PROFILE_SYNC is read once, in main, into AppState.profile_sync; the
harnesses read BROLLY_TEST_PROFILE_SYNC so the suite can run either way.
Nothing reads the field yet.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 1.3: The pending table and its bookkeeping

**Files:**
- Create: `migrations/20261215000001_atproto_profile_pending.sql`, `adapters/atproto/src/profile_pending.rs`, `adapters/atproto/tests/profile_pending.rs`
- Modify: `migrations/checksums.txt` (append), `adapters/atproto/src/lib.rs` (module list), `adapters/atproto/src/books.rs` (after `dirty`, ~line 217)
- Test: `adapters/atproto/tests/profile_pending.rs`, `adapters/atproto/tests/books.rs`

- [ ] **Step 1: Write the failing tests**

Create `adapters/atproto/tests/profile_pending.rs`:

```rust
//! The profile pending table (one-profile spec, P4): the migration's heal
//! rows, and the bookkeeping the callers, `publish` and the pass keep.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use atrium_api::types::string::Tid;
use brolly_atproto::profile_pending::{self, Due};
use brolly_atproto::{books, state};
use brolly_identity::db::{self, MIGRATOR};
use sqlx::PgPool;
use uuid::Uuid;

/// Everything before this part's migration.
async fn pre_change_schema() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    let before = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version < 20261215000001)
                .cloned()
                .collect(),
        ),
        ignore_missing: MIGRATOR.ignore_missing,
        locking: MIGRATOR.locking,
        no_tx: MIGRATOR.no_tx,
    };
    before.run(&db.pool).await.expect("the old schema applies");
    let pool = db.pool.clone();
    (db, pool)
}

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

/// A real CID, deterministic in the seed.
fn a_cid(seed: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(seed.as_bytes());
    let mh = atrium_repo::Multihash::wrap(atrium_repo::blockstore::SHA2_256, &digest).unwrap();
    atrium_repo::Cid::new_v1(atrium_repo::blockstore::DAG_CBOR, mh).to_string()
}

async fn with_a_repo(pool: &PgPool, username: &str) -> Uuid {
    let user = a_user(pool, username).await;
    let genesis = Tid::new("3kaaaaaaaaaaa".into()).unwrap();
    state::create(pool, user, &a_cid(username), &genesis)
        .await
        .unwrap();
    user
}

async fn rows(pool: &PgPool) -> Vec<(Uuid, bool)> {
    sqlx::query_as("SELECT user_id, heal FROM atproto_profile_pending ORDER BY user_id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_migration_marks_every_member_with_a_repo_for_the_heal() {
    let (_db, pool) = pre_change_schema().await;
    let alice = with_a_repo(&pool, "alice").await;
    let _bob = a_user(&pool, "bob").await; // no repo: signup didn't finish
    let carol = with_a_repo(&pool, "carol").await;

    MIGRATOR.run(&pool).await.expect("the migration applies over rows");

    let mut expected = vec![(alice, true), (carol, true)];
    expected.sort();
    assert_eq!(rows(&pool).await, expected);
}

#[tokio::test]
async fn ensure_creates_a_row_once_and_says_so() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let created = profile_pending::ensure(&pool, alice).await.unwrap();
    assert!(created.is_some());
    assert_eq!(profile_pending::marked_at(&pool, alice).await.unwrap(), created);
    assert_eq!(profile_pending::ensure(&pool, alice).await.unwrap(), None, "already there");
    assert_eq!(rows(&pool).await, vec![(alice, false)]);
}

#[tokio::test]
async fn mark_moves_marked_at_on_and_keeps_heal() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    sqlx::query("INSERT INTO atproto_profile_pending (user_id, heal) VALUES ($1, true)")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    let before = profile_pending::marked_at(&pool, alice).await.unwrap().unwrap();
    profile_pending::mark(&pool, alice).await.unwrap();
    let after = profile_pending::marked_at(&pool, alice).await.unwrap().unwrap();
    assert!(after > before);
    assert_eq!(rows(&pool).await, vec![(alice, true)]);

    let bob = a_user(&pool, "bob").await;
    profile_pending::mark(&pool, bob).await.unwrap();
    assert!(profile_pending::marked_at(&pool, bob).await.unwrap().is_some(), "mark inserts too");
}

#[tokio::test]
async fn clearing_matches_only_the_mark_that_was_seen() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let seen = profile_pending::ensure(&pool, alice).await.unwrap().unwrap();
    profile_pending::mark(&pool, alice).await.unwrap(); // a later edit
    assert!(!profile_pending::clear_seen(&pool, alice, seen).await.unwrap());
    let now = profile_pending::marked_at(&pool, alice).await.unwrap().unwrap();
    assert!(profile_pending::clear_seen(&pool, alice, now).await.unwrap());
    assert_eq!(rows(&pool).await, vec![]);
}

#[tokio::test]
async fn a_caller_never_clears_a_heal_row_and_the_pass_does() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    sqlx::query("INSERT INTO atproto_profile_pending (user_id, heal) VALUES ($1, true)")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    let seen = profile_pending::marked_at(&pool, alice).await.unwrap().unwrap();
    assert!(!profile_pending::clear_seen(&pool, alice, seen).await.unwrap());
    assert!(profile_pending::clear_healed(&pool, alice, seen).await.unwrap());
    assert_eq!(rows(&pool).await, vec![]);
}

#[tokio::test]
async fn delete_and_requeue() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let first = profile_pending::ensure(&pool, alice).await.unwrap().unwrap();
    profile_pending::requeue(&pool, alice).await.unwrap();
    assert!(profile_pending::marked_at(&pool, alice).await.unwrap().unwrap() > first);
    profile_pending::delete(&pool, alice).await.unwrap();
    profile_pending::delete(&pool, alice).await.unwrap(); // nothing there: no error
    assert_eq!(rows(&pool).await, vec![]);
}

#[tokio::test]
async fn due_is_oldest_first_and_skips_inactive_and_dirty_members() {
    let (_db, pool) = fresh().await;
    let alice = with_a_repo(&pool, "alice").await;
    let bob = with_a_repo(&pool, "bob").await;
    let carol = with_a_repo(&pool, "carol").await;
    let dave = with_a_repo(&pool, "dave").await;
    for member in [carol, alice, bob, dave] {
        profile_pending::mark(&pool, member).await.unwrap();
    }
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(bob)
        .execute(&pool)
        .await
        .unwrap();
    books::mark_dirty(&pool, dave).await.unwrap();

    assert_eq!(
        profile_pending::due(&pool, 50).await.unwrap(),
        vec![
            Due { user_id: carol, heal: false },
            Due { user_id: alice, heal: false },
        ]
    );
    assert_eq!(profile_pending::due(&pool, 1).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_row_goes_with_its_member() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    profile_pending::mark(&pool, alice).await.unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(rows(&pool).await, vec![]);
}
```

Append to `adapters/atproto/tests/books.rs`:

```rust
#[tokio::test]
async fn is_dirty_says_whether_a_member_is_marked() {
    let (_db, pool) = fresh().await;
    let (user, _) = a_repo(&pool).await;
    assert!(!books::is_dirty(&pool, user).await.unwrap());
    books::mark_dirty(&pool, user).await.unwrap();
    assert!(books::is_dirty(&pool, user).await.unwrap());
    books::clear_dirty(&pool, user).await.unwrap();
    assert!(!books::is_dirty(&pool, user).await.unwrap());
}
```

- [ ] **Step 2: Run them and watch them fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto --test profile_pending --test books > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head`
Expected: `exit=101`: `could not find profile_pending in brolly_atproto`, `cannot find function is_dirty in module books`.

- [ ] **Step 3: Implement**

Create `migrations/20261215000001_atproto_profile_pending.sql`:

```sql
-- One profile (stage 4c, part e, P4): members whose Bluesky profile record
-- must be republished from their WebID. Instance bookkeeping, as
-- atproto_dirty_repos is: user ids and timestamps, never member data.
--
-- marked_at moves on with every edit (clock_timestamp()), and a publish
-- clears the row only if marked_at is still the value it read before
-- reading the WebID, so an edit racing a publish survives it.
--
-- heal marks the rows this migration creates: every member with a repo is
-- healed once (P6) by the recovery pass, which alone clears a heal row.
-- Nothing reads this table while PROFILE_SYNC is off.
CREATE TABLE atproto_profile_pending (
    user_id   UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    marked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    heal      BOOLEAN NOT NULL DEFAULT false
);
INSERT INTO atproto_profile_pending (user_id, heal)
    SELECT user_id, true FROM atproto_repos;
```

Then:

```bash
printf '%s %s\n' 20261215000001 "$(shasum -a 384 migrations/20261215000001_atproto_profile_pending.sql | cut -d' ' -f1)" >> migrations/checksums.txt
tail -2 migrations/checksums.txt
```

Add `pub mod profile_pending;` to `adapters/atproto/src/lib.rs` after `pub mod profile;`. Create `adapters/atproto/src/profile_pending.rs`:

```rust
//! Who needs their Bluesky profile republished from their WebID
//! (one-profile spec, P4). The table is `atproto_profile_pending`.
//!
//! - A caller **ensures** a row before its pod write, and remembers whether
//!   it created it ([`ensure`]).
//! - After a change, and after a publish that didn't succeed, it is
//!   **marked**: `marked_at` moves on, `heal` is kept ([`mark`]).
//! - A publish **clears** it only if `marked_at` is what it read, under the
//!   member lock, before it read the WebID ([`clear_seen`]); a caller's
//!   publish never clears a heal row, the pass's does ([`clear_healed`]).

use brolly_identity::db::DbError;
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// A member the pass will publish, and whether they are healed first (P6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub user_id: Uuid,
    pub heal: bool,
}

/// Make sure `user_id` has a row: `Some(marked_at)` when this call created
/// it, `None` when one was already there.
pub async fn ensure(pool: &PgPool, user_id: Uuid) -> Result<Option<OffsetDateTime>, DbError> {
    let created: Option<(OffsetDateTime,)> = sqlx::query_as(
        "INSERT INTO atproto_profile_pending (user_id) VALUES ($1)
         ON CONFLICT (user_id) DO NOTHING RETURNING marked_at",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(created.map(|(at,)| at))
}

/// Mark `user_id` pending now, inserting the row if needed. An existing
/// row keeps its `heal`.
pub async fn mark(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO atproto_profile_pending (user_id, marked_at) VALUES ($1, clock_timestamp())
         ON CONFLICT (user_id) DO UPDATE SET marked_at = clock_timestamp()",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The row's `marked_at`, if there is a row: what a publish reads as
/// `seen` before it reads the WebID.
pub async fn marked_at(pool: &PgPool, user_id: Uuid) -> Result<Option<OffsetDateTime>, DbError> {
    let row: Option<(OffsetDateTime,)> =
        sqlx::query_as("SELECT marked_at FROM atproto_profile_pending WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(at,)| at))
}

/// A caller's clear: the row goes only if it is still the mark `seen` and
/// not a heal row. `true` if it went.
pub async fn clear_seen(pool: &PgPool, user_id: Uuid, seen: OffsetDateTime) -> Result<bool, DbError> {
    let done = sqlx::query(
        "DELETE FROM atproto_profile_pending
          WHERE user_id = $1 AND marked_at = $2 AND NOT heal",
    )
    .bind(user_id)
    .bind(seen)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// The pass's clear, after it has healed: the row goes if it is still the
/// mark `seen`, heal or not. `true` if it went.
pub async fn clear_healed(pool: &PgPool, user_id: Uuid, seen: OffsetDateTime) -> Result<bool, DbError> {
    let done =
        sqlx::query("DELETE FROM atproto_profile_pending WHERE user_id = $1 AND marked_at = $2")
            .bind(user_id)
            .bind(seen)
            .execute(pool)
            .await?;
    Ok(done.rows_affected() == 1)
}

/// Delete the row whatever it says: a member with no repo, or a refusal
/// that no retry can fix.
pub async fn delete(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query("DELETE FROM atproto_profile_pending WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Send the row to the back of the queue, so members that keep failing
/// can't starve the rest (as `books::requeue` does).
pub async fn requeue(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query("UPDATE atproto_profile_pending SET marked_at = now() WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Up to `limit` members to publish, oldest mark first. Members who aren't
/// active, and members with a dirty row (whose repair goes first), are
/// skipped here rather than by the caller: skipped rows left at the front
/// of the order would fill every batch.
pub async fn due(pool: &PgPool, limit: i64) -> Result<Vec<Due>, DbError> {
    let rows: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT p.user_id, p.heal
           FROM atproto_profile_pending p
           JOIN users u ON u.id = p.user_id
          WHERE u.status = 'active'
            AND NOT EXISTS (SELECT 1 FROM atproto_dirty_repos d WHERE d.user_id = p.user_id)
          ORDER BY p.marked_at, p.user_id
          LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(user_id, heal)| Due { user_id, heal })
        .collect())
}
```

In `adapters/atproto/src/books.rs`, after `dirty`:

```rust
/// Whether `user_id` has a dirty row: a member whose pod may be missing a
/// commit (one-profile spec, P2: a publish defers for them).
pub async fn is_dirty(pool: &PgPool, user_id: Uuid) -> Result<bool, DbError> {
    let (dirty,): (bool,) =
        sqlx::query_as("SELECT EXISTS (SELECT 1 FROM atproto_dirty_repos WHERE user_id = $1)")
            .bind(user_id)
            .fetch_one(pool)
            .await?;
    Ok(dirty)
}
```

- [ ] **Step 4: Run them and watch them pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto --test profile_pending --test books > /tmp/t.log 2>&1; echo exit=$?; grep "test result" /tmp/t.log` → `exit=0`. Then `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-identity --test migrations_are_never_edited > /tmp/t.log 2>&1; echo exit=$?` → `exit=0`. Then the full suite.

- [ ] **Step 5: Commit**

```bash
git add migrations/20261215000001_atproto_profile_pending.sql migrations/checksums.txt adapters/atproto/src/profile_pending.rs adapters/atproto/src/lib.rs adapters/atproto/src/books.rs adapters/atproto/tests/profile_pending.rs adapters/atproto/tests/books.rs
git commit -m "feat(atproto): the profile pending table, a heal row per repo (4c, part e, P4)

Members whose Bluesky profile must be republished from their WebID. The
migration marks every member with a repo for the one-time heal; the
bookkeeping clears a row only when it is still the mark a publish saw.
Nothing reads it while PROFILE_SYNC is off.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

## Chunk 2: Bluesky → WebID (P3)

Ends with: with the switch on, every place that lands the owner's `profile/self` in the pod (the old path's copy, the sequence's step 6 and its catch-up, the pass's repair) calls `ingest::land_profile` in the same `PodWrite` as the record: replace, unless the incoming value is the record's own old value (2a) or Brolly's shortened copy (2b). Admin resync and relocation never touch the WebID. With the switch off, nothing changes. Nothing publishes yet, so `Author::Projection` is not here (SPEC CONFLICT 5).

### Task 2.1: `land_profile` and `ingest_profile`

**Files:**
- Modify: `adapters/atproto/src/ingest.rs` (imports, lines 26–32; new functions after `ingest`, ~line 164; tests in `mod tests`, from line 282)
- Test: `adapters/atproto/src/ingest.rs` (`mod tests`)

- [ ] **Step 1: Write the failing tests**

Append inside `mod tests` in `adapters/atproto/src/ingest.rs`:

```rust
    // --- one profile (part e, P3) ----------------------------------------

    fn profile_self() -> String {
        resource(crate::profile::COLLECTION, crate::profile::RKEY)
    }

    /// Land a profile record as every switch-on writer does.
    fn land(store: &Pod, record: &Value) {
        in_one_write(store, |w| {
            ingest_profile(w, record, &profile_self(), WEBID, PROFILE)
        })
        .unwrap();
    }

    /// The WebID's values for `predicate`, sorted.
    fn values(store: &Pod, predicate: &str) -> Vec<String> {
        let mut found: Vec<String> = profile_literals(&store.read_store(), WEBID, predicate, PROFILE)
            .unwrap()
            .iter()
            .map(|q| lexical(q).to_string())
            .collect();
        found.sort();
        found
    }

    /// Replace the WebID's values for `predicate`, as a Brolly-side edit or
    /// a drift would leave them.
    fn set(store: &Pod, predicate: &str, objects: Vec<oxigraph::model::Literal>) {
        store
            .write(|w| {
                let old = profile_literals(&*w, WEBID, predicate, PROFILE)?;
                w.remove_quads(&old)?;
                let new: Vec<Quad> = objects
                    .into_iter()
                    .map(|o| {
                        Quad::new(
                            NamedNode::new_unchecked(WEBID),
                            NamedNode::new_unchecked(predicate),
                            o,
                            oxigraph::model::GraphName::NamedNode(NamedNode::new_unchecked(PROFILE)),
                        )
                    })
                    .collect();
                w.insert(&new)?;
                Ok(())
            })
            .unwrap();
    }

    fn plain(value: &str) -> oxigraph::model::Literal {
        oxigraph::model::Literal::new_simple_literal(value)
    }

    fn profile(name: &str, bio: &str) -> Value {
        json!({"$type": "app.bsky.actor.profile", "displayName": name, "description": bio})
    }

    #[test]
    fn a_profile_write_replaces_name_and_bio_leaving_no_duplicates() {
        let (_dir, store) = store();
        land(&store, &profile("Alice", "First"));
        land(&store, &profile("Alicia", "Second"));
        assert_eq!(values(&store, vocab::FOAF_NAME), ["Alicia"]);
        assert_eq!(values(&store, vocab::VCARD_NOTE), ["Second"]);
        assert_eq!(
            read(&store.read_store(), &profile_self()).unwrap()["displayName"],
            "Alicia",
            "the record landed too"
        );
    }

    #[test]
    fn every_drifted_value_goes_whatever_its_datatype_or_language() {
        let (_dir, store) = store();
        set(
            &store,
            vocab::VCARD_NOTE,
            vec![
                plain("Test test test"),
                oxigraph::model::Literal::new_language_tagged_literal("Hallo", "de").unwrap(),
            ],
        );
        land(&store, &profile("Alice", "One bio"));
        assert_eq!(values(&store, vocab::VCARD_NOTE), ["One bio"]);
    }

    #[test]
    fn our_shortened_copy_keeps_the_full_bio() {
        let (_dir, store) = store();
        let full = "a long bio ".repeat(40).trim_end().to_string();
        set(&store, vocab::VCARD_NOTE, vec![plain(&full)]);
        let shortened =
            crate::profile::project_field(&full, crate::profile::Field::Description).unwrap();
        land(&store, &profile("Alice", &shortened));
        assert_eq!(values(&store, vocab::VCARD_NOTE), [full]);
    }

    #[test]
    fn re_sending_the_records_own_value_keeps_a_newer_brolly_edit() {
        let (_dir, store) = store();
        land(&store, &profile("Alice", "Old bio"));
        set(&store, vocab::VCARD_NOTE, vec![plain("Newer bio")]);
        // An avatar-only edit in a Bluesky app writes back what it read.
        let mut rewrite = profile("Alice", "Old bio");
        rewrite["avatar"] = json!({"$type": "blob", "ref": {"$link": "bafkreiccldh766hwcnuxnf2wh6jgzepf2nlu2lvcllt63eww5p6chi4ity"}, "mimeType": "image/jpeg", "size": 10});
        land(&store, &rewrite);
        assert_eq!(values(&store, vocab::VCARD_NOTE), ["Newer bio"]);
    }

    #[test]
    fn a_blank_or_absent_field_clears_the_predicate() {
        let (_dir, store) = store();
        land(&store, &profile("Alice", "Bio"));
        land(&store, &json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "description": "  "}));
        assert!(values(&store, vocab::VCARD_NOTE).is_empty());
        land(&store, &json!({"$type": "app.bsky.actor.profile"}));
        assert!(values(&store, vocab::FOAF_NAME).is_empty());
    }

    #[test]
    fn with_no_prior_record_a_projection_still_keeps_the_full_value() {
        // Step 2a has nothing to compare against; 2b still applies. Over
        // the limit, so the projection is not the identity.
        let (_dir, store) = store();
        let full = "N".repeat(70);
        set(&store, vocab::FOAF_NAME, vec![plain(&full)]);
        let shortened =
            crate::profile::project_field(&full, crate::profile::Field::DisplayName).unwrap();
        assert_ne!(shortened, full);
        land(&store, &profile(&shortened, ""));
        assert_eq!(values(&store, vocab::FOAF_NAME), [full]);
    }

    #[test]
    fn land_profile_touches_nothing_for_another_type() {
        let (_dir, store) = store();
        set(&store, vocab::FOAF_NAME, vec![plain("Alice")]);
        store
            .write(|w| {
                land_profile(
                    w,
                    &json!({"$type": "app.bsky.feed.post", "displayName": "Mallory"}),
                    None,
                    WEBID,
                    PROFILE,
                )
                .map_err(|e| StoreError::Invalid(e.to_string()))
            })
            .unwrap();
        assert_eq!(values(&store, vocab::FOAF_NAME), ["Alice"]);
    }
```

- [ ] **Step 2: Run them and watch them fail**

Run: `cargo test -p brolly-atproto --lib ingest:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head`
Expected: `exit=101`: `cannot find function ingest_profile`, `profile_literals`, `lexical`, `land_profile`.

- [ ] **Step 3: Implement**

Replace the imports at the top of `adapters/atproto/src/ingest.rs`:

```rust
use atrium_api::types::string::Nsid;
use brolly_domain::{canonical, faithful, vocab};
use brolly_store::StoreError;
use brolly_store::resources::{Content, Pod, PodRead, PodWrite};
use oxigraph::model::{
    GraphName, GraphNameRef, Literal, NamedNode, NamedNodeRef, NamedOrBlankNodeRef, Quad, Term,
};
use serde_json::Value;

use crate::layout;
use crate::profile::{self, Field};
```

After `ingest` (ending ~line 164), add:

```rust
/// The owner's profile fields and the WebID predicates they land on
/// (one-profile spec, P3): `canonical`'s profile mapping, from the same
/// `brolly_domain::vocab` constants the Solid adapter's `profile::write`
/// replaces, so neither adapter depends on the other.
const PROFILE_FIELDS: [(Field, &str); 2] = [
    (Field::DisplayName, vocab::FOAF_NAME),
    (Field::Description, vocab::VCARD_NOTE),
];

/// The WebID's literal values for `predicate` in the profile document, in
/// index order (the order `profile::read` sees), whatever their datatype or
/// language. A drifted profile may hold several. A non-literal object is no
/// name or bio, and is left alone.
pub fn profile_literals(
    r: &impl PodRead,
    webid: &str,
    predicate: &str,
    document: &str,
) -> Result<Vec<Quad>, StoreError> {
    r.quads_for_pattern(
        Some(NamedOrBlankNodeRef::NamedNode(NamedNodeRef::new_unchecked(webid))),
        Some(NamedNodeRef::new_unchecked(predicate)),
        None,
        Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(document))),
    )
    .filter_map(|found| match found {
        Ok(quad) if matches!(quad.object, Term::Literal(_)) => Some(Ok(quad)),
        Ok(_) => None,
        Err(e) => Some(Err(StoreError::Backend(e.to_string()))),
    })
    .collect()
}

/// A literal's lexical form; `""` for any other object.
pub fn lexical(quad: &Quad) -> &str {
    match &quad.object {
        Term::Literal(literal) => literal.value(),
        _ => "",
    }
}

/// A profile record's text for `field`; `""` when absent or not a string.
fn field_text(record: &Value, field: Field) -> &str {
    record.get(field.key()).and_then(Value::as_str).unwrap_or("")
}

/// The owner's `profile/self` reaching the WebID (one-profile spec, P3):
/// replace, unless the incoming value is not news. For each mapped field,
/// inside the caller's `PodWrite`, before the record's resource is put:
///
/// 1. read the WebID's current literals for the predicate;
/// 2. leave them alone when (a) the incoming field equals that field in
///    `prior`, the resource this write replaces (a Bluesky app writing back
///    what it read), or (b) it is what the projection makes of a current
///    value (Brolly's shortened copy, which keeps a long bio whole);
/// 3. otherwise remove every literal for the predicate and assert the
///    incoming value, trimmed. Absent or blank leaves no value: the member
///    cleared it in Bluesky.
///
/// A record of another type is no profile: nothing happens.
pub fn land_profile(
    w: &mut PodWrite<'_>,
    record: &Value,
    prior: Option<&Value>,
    webid: &str,
    document: &str,
) -> Result<(), IngestError> {
    if record_type(record) != Some(profile::COLLECTION) {
        return Ok(());
    }
    for (field, predicate) in PROFILE_FIELDS {
        let incoming = field_text(record, field);
        if prior.is_some_and(|prior| field_text(prior, field) == incoming) {
            continue;
        }
        let current = profile_literals(&*w, webid, predicate, document)?;
        if current
            .iter()
            .any(|quad| profile::is_projection_of(incoming, lexical(quad), field))
        {
            continue;
        }
        w.remove_quads(&current)?;
        let value = incoming.trim();
        if !value.is_empty() {
            w.insert(&[Quad::new(
                NamedNode::new_unchecked(webid),
                NamedNode::new_unchecked(predicate),
                Literal::new_simple_literal(value),
                GraphName::NamedNode(NamedNode::new_unchecked(document)),
            )])?;
        }
    }
    Ok(())
}

/// [`ingest`] for the owner's `profile/self` with one profile on: the
/// resource's current content is `prior`, the WebID is landed by
/// [`land_profile`], then the record is put, all in `w`.
pub fn ingest_profile(
    w: &mut PodWrite<'_>,
    record: &Value,
    resource: &str,
    webid: &str,
    profile_document: &str,
) -> Result<usize, IngestError> {
    let lexicon = record_type(record).ok_or(IngestError::NoType)?;
    let prior = read(&*w, resource);
    land_profile(w, record, prior.as_ref(), webid, profile_document)?;
    put_resource(w, record, lexicon, resource, webid)
}
```

- [ ] **Step 4: Run them and watch them pass**

Run: `cargo test -p brolly-atproto --lib ingest:: > /tmp/t.log 2>&1; echo exit=$?; grep "test result" /tmp/t.log` → `exit=0`, every `ingest::` test passing (the new seven included). Then `cargo clippy --workspace --all-targets -- -D warnings > /tmp/clippy.log 2>&1; echo clippy=$?` → `clippy=0`.

- [ ] **Step 5: Commit**

```bash
git add adapters/atproto/src/ingest.rs
git commit -m "feat(atproto): land_profile replaces the WebID's name and bio unless the write is not news (4c, part e, P3)

A Bluesky write of profile/self replaces foaf:name and vcard:note, except
when it re-sends the record's own old value or Brolly's shortened copy.
Nothing calls it yet.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 2.2: The owner's writes land the profile (old-path copy, sequence step 6)

**Files:**
- Modify: `server/src/xrpc.rs` (`ingest_written`, ~lines 1820–1830), `server/src/record_write.rs` (`PROFILE_SELF` ~line 606, `own_ops` ~623, `PodPlan` ~665, `attempts` ~316, `land_in_pod` ~730, `apply_op` ~788; test `PodPlan` literals)
- Test: `server/tests/xrpc.rs` (new section at the end of the file)

- [ ] **Step 1: Write the failing tests**

Append to `server/tests/xrpc.rs`:

```rust
// --- one profile (stage 4c, part e) ------------------------------------------------

const PROFILE_NSID: &str = brolly_atproto::profile::COLLECTION;
const ALICE_WEBID: &str = "https://alice.brolly.test/profile#me";
const ALICE_PROFILE: &str = "https://alice.brolly.test/profile";
const FOAF_NAME: &str = brolly_domain::vocab::FOAF_NAME;
const VCARD_NOTE: &str = brolly_domain::vocab::VCARD_NOTE;
const AVATAR_LINK: &str = "bafkreiccldh766hwcnuxnf2wh6jgzepf2nlu2lvcllt63eww5p6chi4ity";

/// Both switches named.
async fn harness_with_switches(one_write_path: bool, profile_sync: bool) -> Harness {
    harness_built(None, None, one_write_path, profile_sync).await
}

/// One profile on, on whichever write path the run names (†).
async fn harness_with_profile_sync() -> Harness {
    harness_with_switches(brolly_test_support::one_write_path(), true).await
}

/// One profile off, on whichever write path the run names.
async fn harness_without_profile_sync() -> Harness {
    harness_with_switches(brolly_test_support::one_write_path(), false).await
}

fn avatar() -> serde_json::Value {
    json!({"$type": "blob", "ref": {"$link": AVATAR_LINK}, "mimeType": "image/jpeg", "size": 10000})
}

/// Alice's WebID values for `predicate`, sorted.
fn webid_values(h: &Harness, user_id: uuid::Uuid, predicate: &str) -> Vec<String> {
    let pod = h.stores.pod(user_id).unwrap();
    let mut values: Vec<String> =
        brolly_atproto::ingest::profile_literals(&pod.read_store(), ALICE_WEBID, predicate, ALICE_PROFILE)
            .unwrap()
            .iter()
            .map(|q| brolly_atproto::ingest::lexical(q).to_string())
            .collect();
    values.sort();
    values
}

/// Alice's WebID name and bio set as a Brolly-side writer sets them,
/// without publishing anything.
fn set_webid(h: &Harness, user_id: uuid::Uuid, name: &str, bio: &str) {
    let pod = h.stores.pod(user_id).unwrap();
    pod.write(|w| {
        let existing = brolly_solid::profile::read(&*w, ALICE_WEBID, ALICE_PROFILE);
        brolly_solid::profile::write(
            w,
            ALICE_WEBID,
            ALICE_PROFILE,
            &brolly_solid::profile::Profile {
                display_name: name.into(),
                bio: bio.into(),
                ..existing
            },
        )
    })
    .unwrap();
}

/// `putRecord` of alice's `profile/self`, asserting it landed.
async fn put_profile(h: &Harness, cookie: &str, record: serde_json::Value) -> Reply {
    let r = post_json(
        h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": PROFILE_NSID, "rkey": "self", "record": record}),
        Some(cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r
}

fn profile_of(name: &str, bio: &str) -> serde_json::Value {
    json!({"$type": PROFILE_NSID, "displayName": name, "description": bio})
}

#[tokio::test]
async fn a_bluesky_profile_write_replaces_name_and_bio() {
    // †, P3 step 3: no duplicates, ever.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    put_profile(&h, &cookie, profile_of("Alicia", "Second")).await;
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Second"]);
}

#[tokio::test]
async fn an_avatar_only_rewrite_with_the_shortened_bio_keeps_the_full_one() {
    // †, P3 step 2b (Decision B): a 400-character bio stays whole.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let full = "x".repeat(400);
    set_webid(&h, user_id, "Alice", &full);
    let shortened = brolly_atproto::profile::project_field(
        &full,
        brolly_atproto::profile::Field::Description,
    )
    .unwrap();
    let mut record = profile_of("Alice", &shortened);
    record["avatar"] = avatar();
    put_profile(&h, &cookie, record).await;
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), [full]);
}

#[tokio::test]
async fn an_avatar_only_rewrite_with_the_records_old_bio_keeps_a_newer_brolly_edit() {
    // †, P3 step 2a: the Brolly edit is pending; the app writes back what it read.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "Old bio")).await;
    set_webid(&h, user_id, "Alice", "Newer bio");
    let mut record = profile_of("Alice", "Old bio");
    record["avatar"] = avatar();
    put_profile(&h, &cookie, record).await;
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Newer bio"]);
}

#[tokio::test]
async fn a_blank_description_clears_the_bio() {
    // †, P3 step 3.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "Bio")).await;
    put_profile(&h, &cookie, profile_of("Alice", "")).await;
    assert!(webid_values(&h, user_id, VCARD_NOTE).is_empty());
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);
}

#[tokio::test]
async fn deleting_the_profile_record_leaves_the_webid_alone() {
    // †, Decision C: the WebID is the truth.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "Bio")).await;
    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": PROFILE_NSID, "rkey": "self"}),
        Some(&cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Bio"]);
}

#[tokio::test]
async fn with_the_switch_off_a_profile_write_still_inserts() {
    // P7: today's behaviour, exactly.
    let h = harness_without_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    put_profile(&h, &cookie, profile_of("Alicia", "Second")).await;
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice", "Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["First", "Second"]);
}
```

- [ ] **Step 2: Run them and watch them fail**

Run, on each path:
```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- profile_write profile_record avatar_only blank_description switch_off > /tmp/t$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* (ok|FAILED)" /tmp/t$path.log; done
```
Expected: `exit=101` on both; `a_bluesky_profile_write_replaces_name_and_bio`, `an_avatar_only_rewrite_with_the_shortened_bio_keeps_the_full_one`, `an_avatar_only_rewrite_with_the_records_old_bio_keeps_a_newer_brolly_edit` and `a_blank_description_clears_the_bio` FAILED (duplicates, or an inserted copy); the delete and switch-off tests pass already.

- [ ] **Step 3: Implement**

In `server/src/xrpc.rs`, `ingest_written`, replace the `(_, Some(committed))` arm:

```rust
                (_, Some(committed)) => {
                    let record = brolly_atproto::data_model::to_json(committed);
                    // One profile (part e, P3): with the switch on, the
                    // owner's profile/self replaces the WebID's name and bio
                    // rather than adding beside them.
                    if state.profile_sync && op.path == brolly_atproto::profile::SELF_PATH {
                        ingest::ingest_profile(w, &record, &resource, &webid, &document)?;
                    } else {
                        ingest::ingest(w, &record, &resource, &webid, &document)?;
                    }
                }
```

In `server/src/record_write.rs`:

1. Delete the private `const PROFILE_SELF` (and its doc comment), add `use brolly_atproto::profile;` to the imports, and in `own_ops` write `canonical: author == Author::Owner && op.path == profile::SELF_PATH,`.
2. `PodPlan` gains, as its first field:

```rust
    /// One profile's switch (part e, P3): the owner's profile/self lands
    /// through `ingest::ingest_profile` instead of `ingest::ingest`.
    profile_sync: bool,
```

3. In `attempts`, the plan literal starts `let plan = PodPlan { profile_sync: state.profile_sync,` (keep the other fields).
4. In `land_in_pod`, `plan.ops.iter().try_for_each(|op| apply_op(w, places, op, plan.profile_sync))`.
5. `apply_op`:

```rust
/// One record resource. `write_resource`, `ingest` and `ingest_profile`
/// create a new collection's `.acl`, and `/~/at/.acl` when `/~/at/` has
/// none (H0). With one profile on, the owner's profile/self replaces the
/// WebID's name and bio (part e, P3).
fn apply_op(
    w: &mut PodWrite<'_>,
    places: &Places,
    op: &PodOp,
    profile_sync: bool,
) -> Result<(), IngestError> {
    let path = match op {
        PodOp::Put { path, .. } | PodOp::Remove { path } => path,
    };
    let (collection, rkey) = path
        .split_once('/')
        .ok_or_else(|| IngestError::NotARecordResource(path.clone()))?;
    let resource = ingest::resource_iri(&places.root, collection, rkey);
    match op {
        PodOp::Put {
            value,
            canonical: true,
            ..
        } if profile_sync => {
            ingest::ingest_profile(w, value, &resource, &places.webid, &places.profile)?;
        }
        PodOp::Put {
            value,
            canonical: true,
            ..
        } => {
            ingest::ingest(w, value, &resource, &places.webid, &places.profile)?;
        }
        PodOp::Put { value, .. } => {
            ingest::write_resource(w, value, &resource, &places.webid)?;
        }
        PodOp::Remove { .. } => {
            ingest::remove_resource(w, &places.root, &resource)?;
        }
    }
    Ok(())
}
```

6. `catch_up_in`'s own call becomes `apply_op(w, places, op, false)?;` for now (Task 2.3 threads the switch).
7. The seven `PodPlan` literals in `mod tests` gain `profile_sync: false,` (the plan in `attempts` already starts with `profile_sync`, so it doesn't match):

```bash
perl -0pi -e 's/PodPlan \{\n(\s*)expected:/PodPlan {\n$1profile_sync: false,\n$1expected:/g' server/src/record_write.rs
grep -c "profile_sync: false," server/src/record_write.rs
```

Expected: `7`.

- [ ] **Step 4: Run them and watch them pass**

The Step 2 loop again: `exit=0` on both paths, all six passing. Then `cargo test -p brolly-server --lib record_write > /tmp/t.log 2>&1; echo exit=$?` → `exit=0`; the whole `xrpc` binary on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines.

Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add server/src/xrpc.rs server/src/record_write.rs server/tests/xrpc.rs
git commit -m "feat(server): an owner's profile write replaces the WebID's name and bio, switch on (4c, part e, P3)

The old path's pod copy and the sequence's step 6 land profile/self
through ingest_profile when one profile is on, so a Bluesky edit replaces
the WebID's values instead of adding beside them. Off, nothing changes.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 2.3: A skipped copy lands later (catch-up, the pass's repair; not admin resync)

**Files:**
- Modify: `server/src/record_write.rs` (`catch_up`'s doc ~line 514; `catch_up_in`, ~lines 824–864; `land_in_pod`), `adapters/atproto/src/resync.rs` (`reconcile`'s doc ~172–174, `reconcile` ~194, its write ~244; `reconcile_at` ~395; `rebuild` ~488; `resync` ~575; the 13 test calls), `server/src/recovery.rs` (`repair_into`, ~line 539)
- Test: `server/src/record_write.rs` (`mod tests`), `adapters/atproto/src/resync.rs` (`mod tests`), `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing tests**

Append inside `mod tests` in `server/src/record_write.rs`:

```rust
    #[test]
    fn a_catch_up_lands_the_profile_when_one_profile_is_on() {
        // Part e, P3: the sequence's catch-up applies a Bluesky edit an
        // old-path copy skipped.
        for (profile_sync, expected) in [(true, "Alicia"), (false, "")] {
            let (_dir, _stores, pod, places) = alices_pod();
            let plan = PodPlan {
                profile_sync,
                expected: (None, false),
                catch_up: CatchUp {
                    ops: vec![PodOp::Put {
                        path: profile::SELF_PATH.to_string(),
                        value: serde_json::json!({
                            "$type": "app.bsky.actor.profile",
                            "displayName": "Alicia",
                        }),
                        canonical: false,
                    }],
                    prune_except: None,
                },
                ops: vec![],
                root: "bafyreiexample".into(),
                rev: rev(),
            };
            assert_eq!(land_in_pod(&pod, &places, &plan).unwrap(), PodOutcome::Written);
            let seen = pod
                .read(|r| Ok(brolly_solid::profile::read(r, &places.webid, &places.profile)))
                .unwrap();
            assert_eq!(seen.display_name, expected, "profile_sync = {profile_sync}");
        }
    }
```

Append inside `mod tests` in `adapters/atproto/src/resync.rs`:

```rust
    const PROFILE: &str = "https://alice.brolly.test/profile";

    #[test]
    fn a_rebuild_lands_the_profile_only_when_asked_to_replace() {
        // Part e, P3: the pass's repair replaces (Some); admin resync (None)
        // never touches the WebID.
        let profile = RepoRecord {
            collection: "app.bsky.actor.profile".into(),
            rkey: "self".into(),
            value: Ok(json!({"$type": "app.bsky.actor.profile", "displayName": "Alicia"})),
        };
        for (document, expected) in [(Some(PROFILE), vec!["Alicia".to_string()]), (None, vec![])] {
            let (_dir, pod) = pod();
            let report = reconcile_at(
                &pod,
                ROOT,
                WEBID,
                std::slice::from_ref(&profile),
                &at("3kbbbbbbbbbbb"),
                document,
            );
            assert!(report.failed.is_empty(), "{:?}", report.failed);
            let names: Vec<String> = ingest::profile_literals(
                &pod.read_store(),
                WEBID,
                brolly_domain::vocab::FOAF_NAME,
                PROFILE,
            )
            .unwrap()
            .iter()
            .map(|q| ingest::lexical(q).to_string())
            .collect();
            assert_eq!(names, expected, "{document:?}");
        }
    }
```

Append to `server/tests/xrpc.rs`:

```rust
#[tokio::test]
async fn a_bluesky_edit_whose_old_path_copy_was_skipped_reaches_the_webid_through_the_pass() {
    // P3: the pass's repair applies a Bluesky edit a lost pod copy skipped.
    // Old path only: it alone leaves a pod behind.
    let h = harness_with_switches(false, true).await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    // The next copy finds the pod behind its base and lands nothing.
    lose_the_pod_head(&h, user_id);
    put_profile(&h, &cookie, profile_of("Alicia", "Second")).await;
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"], "the copy was skipped");
    assert!(is_dirty(&h, user_id).await);

    recovery::pass(&h.state).await;

    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Second"]);
    assert!(!is_dirty(&h, user_id).await);
}

#[tokio::test]
async fn a_bluesky_edit_whose_copy_was_skipped_reaches_the_webid_through_a_later_sequence_write() {
    // †'s sequence half (SPEC CONFLICT 7): a lost copy built by hand, the
    // mirror moved and the pod not; the next write's catch-up lands it.
    let h = harness_with_switches(true, true).await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alice", "First")).await;
    let edit = brolly_atproto::repo::PlannedWrite::put(
        PROFILE_NSID,
        "self",
        &profile_of("Alicia", "Second"),
        brolly_atproto::repo::RecordSwap::Any,
        Validate::Optimistic,
    )
    .unwrap();
    let (base, applied) = a_commit_nobody_landed(&h, user_id, vec![edit]).await;
    advance_and_announce(&h.db.pool, user_id, &base, &applied).await;
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);

    create(&h, &cookie, POST, &tid(1), post("after the lost copy")).await;

    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alicia"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Second"]);
}

#[tokio::test]
async fn admin_resync_never_touches_the_webid() {
    // P3's table: admin resync rewrites records, never the WebID.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Alicia", "From Bluesky")).await;
    set_webid(&h, user_id, "Alice", "From Brolly");
    // Make resync rewrite the record: its resource is gone from the pod.
    let pod = h.stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    brolly_atproto::ingest::in_one_write(&pod, |w| {
        brolly_atproto::ingest::remove_resource(w, &root, &resource(PROFILE_NSID, "self"))
    })
    .unwrap();

    let user = db::find_by_id(&h.db.pool, user_id).await.unwrap().unwrap();
    let report = brolly_atproto::resync::resync(&h.db.pool, &h.stores, &user, BASE)
        .await
        .unwrap();
    assert!(report.failed.is_empty(), "{:?}", report.failed);

    assert_eq!(
        record_value(&h, PROFILE_NSID, "self").await["displayName"],
        "Alicia"
    );
    assert!(brolly_atproto::ingest::read(&pod.read_store(), &resource(PROFILE_NSID, "self")).is_some());
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["From Brolly"]);
}
```

- [ ] **Step 2: Run them and watch them fail**

Run:
```bash
cargo test -p brolly-server --lib a_catch_up_lands_the_profile > /tmp/a.log 2>&1; echo exit=$?
cargo test -p brolly-atproto --lib a_rebuild_lands_the_profile > /tmp/b.log 2>&1; echo exit=$?
DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- copy_was_skipped admin_resync_never > /tmp/c.log 2>&1; echo exit=$?; grep -E "^test .* (ok|FAILED)" /tmp/c.log
```
Expected: the first `exit=101` (the assertion for `true` fails: the name is `""`); the second `exit=101` (a compile error: `reconcile_at` takes five arguments); the third `exit=101`, both `copy_was_skipped` tests FAILED (the name stays `Alice`), `admin_resync_never_touches_the_webid` ok.

- [ ] **Step 3: Implement**

In `server/src/record_write.rs`, `catch_up`'s doc comment (~line 514) ends instead:

```rust
/// pod behind (a failed pod copy, or a copy onto a pod already behind),
/// and after Rollout 7 this goes with it. No canonical triples: catch-up is
/// resync's write, not the member's. With one profile on, though, the
/// owner's `profile/self` lands through `ingest::ingest_profile`
/// ([`catch_up_in`]), so a Bluesky edit an old-path copy skipped reaches
/// the WebID (stage 4c, part e, P3).
```

Then give `catch_up_in` a `profile_sync: bool` parameter, call it from `land_in_pod` as `catch_up_in(w, places, &plan.catch_up, plan.profile_sync)`, add this sentence to its doc comment ("With one profile on, the owner's profile/self lands through `ingest_profile`, so a Bluesky edit an old-path copy skipped reaches the WebID (part e, P3)."), and replace its last line `apply_op(w, places, op, false)?;` with:

```rust
        match op {
            PodOp::Put { path, value, .. }
                if profile_sync && path == profile::SELF_PATH =>
            {
                ingest::ingest_profile(w, value, &resource, &places.webid, &places.profile)?;
            }
            _ => apply_op(w, places, op, profile_sync)?,
        }
```

In `adapters/atproto/src/resync.rs`:

0. `reconcile`'s doc, step 1 (~lines 172–174), stops saying the canonical layer is never touched:

```rust
/// 1. Each record's resource is written through [`ingest::write_resource`] —
///    H1's put and H3's ACL rule, **not** the canonical layer — unless its
///    graph already decodes to the record. With one profile on
///    (`profile_document` is `Some`), the owner's `profile/self` lands
///    through [`ingest::ingest_profile`] instead, which also replaces the
///    WebID's name and bio (stage 4c, part e, P3).
```

1. `reconcile` gains `profile_document: Option<&str>` as its last parameter, documented:

```rust
/// `profile_document` is one profile's replace (part e, P3): `Some` (the
/// recovery pass's repair, with the switch on) lands the owner's
/// profile/self through `ingest::ingest_profile`, inside the record's own
/// write; `None` (admin resync, or the switch off) never touches the WebID.
```

and its write becomes:

```rust
        let landing_profile = profile_document.filter(|_| {
            record.collection == crate::profile::COLLECTION && record.rkey == crate::profile::RKEY
        });
        // Commits only whole: the resource and, for a new collection, its
        // ACL, and with one profile on, the WebID's name and bio.
        let written = match landing_profile {
            Some(document) => ingest::in_one_write(pod, |w| {
                ingest::ingest_profile(w, value, &resource, webid, document)
            }),
            None => ingest::in_one_write(pod, |w| ingest::write_resource(w, value, &resource, webid)),
        };
        match written {
            Ok(_) => report.written += 1,
            Err(e) => report.failed.push((resource, e.to_string())),
        }
```

2. `reconcile_at` gains the same last parameter and passes it: `let mut report = reconcile(pod, root, webid, records, profile_document);`.
3. `rebuild` gains `replace: bool` as its last parameter (doc: "`replace` is one profile's switch for the pass's repair; admin resync passes `false`"), and its blocking call becomes:

```rust
    let document = replace.then(|| webid::profile_document(&user.username, base_domain));
    tokio::task::spawn_blocking(move || {
        reconcile_at(&pod, &storage, &webid, &records, &at, document.as_deref())
    })
```

4. `resync` calls `rebuild(pool, stores, user, base_domain, &current, false)`.
5. The 13 test calls gain `None`:

```bash
perl -0pi -e 's/(reconcile_at\(&\w+, ROOT, WEBID, &\w+, &(?:at\("\w+"\)|target))\)/$1, None)/g' adapters/atproto/src/resync.rs
grep -c "ROOT, WEBID, .*, None)" adapters/atproto/src/resync.rs
```

Expected: `13`.

In `server/src/recovery.rs`, `repair_into`'s call becomes:

```rust
        level = match resync::rebuild(
            &state.pool,
            &state.stores,
            &user,
            &state.base_domain,
            &current,
            // One profile (part e, P3): the repair lands a skipped Bluesky
            // edit on the WebID.
            state.profile_sync,
        )
```

- [ ] **Step 4: Run them and watch them pass**

The Step 2 commands again: `exit=0` three times. Then the whole `xrpc` test binary on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines.

Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add server/src/record_write.rs adapters/atproto/src/resync.rs server/src/recovery.rs server/tests/xrpc.rs
git commit -m "feat(atproto): a skipped Bluesky profile edit reaches the WebID through catch-up and repair (4c, part e, P3)

With one profile on, the sequence's catch-up and the recovery pass's
rebuild land profile/self through ingest_profile, so an edit whose old-path
copy failed is applied when its record finally reaches the pod. Admin
resync passes replace = false and never touches the WebID.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

## Chunk 3: Typed old-path errors (P2's refactor)

Ends with: the old path's refusals are a typed `WriteError`, answered on the wire exactly as before. No behaviour changes.

### Task 3.1: Typed old-path errors (`WriteError`)

**Files:**
- Modify: `server/src/xrpc.rs` (`open_repo` ~lines 752–805, `signing_key` ~807–824, `perform_write` ~1522–1623, `commit_write` ~1930, `settle`'s lint comment ~1960–1961; `mod tests` ~3744)
- Test: `server/src/xrpc.rs` (`mod tests`)

A refactor: every response stays byte-for-byte what it was. The guard is the whole `xrpc` suite on both paths, plus one unit test of the mapping.

- [ ] **Step 1: Write the failing test**

Append inside `mod tests` in `server/src/xrpc.rs`:

```rust
    async fn status_and_message(response: Response) -> (StatusCode, String, String) {
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        (
            status,
            body["error"].as_str().unwrap().to_string(),
            body["message"].as_str().unwrap().to_string(),
        )
    }

    #[tokio::test]
    async fn every_write_error_answers_as_the_old_path_did() {
        // One-profile spec, P2: typed for commit_built, unchanged on the wire.
        let cases = [
            (WriteError::NoRepo, 404, "RecordNotFound", "this repository does not exist"),
            (WriteError::Storage, 500, "InternalServerError", "repository storage is unavailable"),
            (WriteError::RootUnreadable, 500, "InternalServerError", "the stored repo root is unreadable"),
            (WriteError::NoKey, 404, "RecordNotFound", "this repository has no signing key"),
            (WriteError::KeyStore("down".into()), 404, "RecordNotFound", "this repository has no signing key"),
            (WriteError::KeyUnreadable, 500, "InternalServerError", "signing key unavailable"),
            (WriteError::SwapCommit, 400, "InvalidSwap", "swapCommit did not match the current repo commit"),
            (WriteError::Unrecorded, 503, "InternalServerError", "the write could not be recorded; try again"),
            (WriteError::Concurrent, 409, "ConcurrentWrite", "the repository moved while this write was in flight"),
            (
                WriteError::MayHaveLanded,
                500,
                "InternalServerError",
                "the write did not finish and may have landed: check with getRecord before retrying",
            ),
            (
                WriteError::Refused(brolly_atproto::repo::RepoError::InvalidRecord("bad".into())),
                400,
                "InvalidRequest",
                "",
            ),
        ];
        for (error, status, code, message) in cases {
            let label = format!("{error:?}");
            let (got_status, got_code, got_message) = status_and_message(error.into_response()).await;
            assert_eq!(got_status.as_u16(), status, "{label}");
            assert_eq!(got_code, code, "{label}");
            if !message.is_empty() {
                assert_eq!(got_message, message, "{label}");
            }
        }
    }
```

- [ ] **Step 2: Run it and watch it fail**

Run: `cargo test -p brolly-server --lib every_write_error > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head -3`
Expected: `exit=101`: `failed to resolve: use of undeclared type WriteError`.

- [ ] **Step 3: Implement**

In `server/src/xrpc.rs`, above `WRITE_ATTEMPTS`:

```rust
/// Why the old path's write did not land, typed (one-profile spec, P2) so
/// `commit_built` can tell a permanent refusal from a transient one, and
/// a member with no repo from a store that couldn't say. `commit_write`
/// answers each exactly as before ([`WriteError::into_response`]).
#[derive(Debug)]
pub(crate) enum WriteError {
    /// The member has no repo row.
    NoRepo,
    /// The mirror, the pod head or the repo blocks could not be read.
    Storage,
    /// The head's root is not a CID.
    RootUnreadable,
    /// The member has no signing key.
    NoKey,
    /// The key store could not say whether there is a key. Answered as
    /// [`WriteError::NoKey`] (as before), but transient to `commit_built`.
    KeyStore(String),
    /// The stored key does not parse.
    KeyUnreadable,
    /// `swapCommit` named another head, or the head moved under it.
    SwapCommit,
    /// `repo::apply` refused.
    Refused(brolly_atproto::repo::RepoError),
    /// The dirty mark could not be written.
    Unrecorded,
    /// The head moved on every attempt.
    Concurrent,
    /// The advance failed after the mark: the write may have landed.
    MayHaveLanded,
}

impl WriteError {
    /// The XRPC answer `commit_write` gave before these were typed.
    pub(crate) fn into_response(self) -> Response {
        match self {
            WriteError::NoRepo => not_found("this repository does not exist"),
            WriteError::Storage => storage_unavailable(),
            WriteError::RootUnreadable => xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the stored repo root is unreadable",
            ),
            WriteError::NoKey => not_found("this repository has no signing key"),
            // Read here, not only through `Debug`, which dead-code analysis
            // ignores.
            WriteError::KeyStore(why) => {
                tracing::warn!(%why, "the key store could not say whether there is a signing key");
                not_found("this repository has no signing key")
            }
            WriteError::KeyUnreadable => xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "signing key unavailable",
            ),
            WriteError::SwapCommit => {
                invalid_swap("swapCommit did not match the current repo commit")
            }
            WriteError::Refused(e) => write_refused(e),
            WriteError::Unrecorded => unrecorded(),
            WriteError::Concurrent => write_conflict(),
            WriteError::MayHaveLanded => xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the write did not finish and may have landed: check with getRecord before retrying",
            ),
        }
    }
}
```

Rename `open_repo`'s body to `async fn open_handle(state: &AppState, user: User, source: HeadSource) -> Result<RepoHandle, WriteError>`, its three refusals becoming `Err(WriteError::NoRepo)`, `Err(WriteError::Storage)` (both the mirror and the pod-head arms, keeping their `tracing::error!` lines) and `Err(WriteError::RootUnreadable)`. Then `open_repo` keeps its signature for every reader:

```rust
async fn open_repo(
    state: &AppState,
    user: User,
    source: HeadSource,
) -> Result<RepoHandle, Response> {
    open_handle(state, user, source)
        .await
        .map_err(WriteError::into_response)
}
```

Replace `signing_key`:

```rust
/// The member's signing key, typed: no key, a key store that couldn't say
/// (one-profile SPEC CONFLICT 4), or a key that doesn't parse.
pub(crate) async fn load_signing_key(state: &AppState, user: &User) -> Result<SigningKey, WriteError> {
    let stored = db::load_key(&state.pool, user.id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .map_err(|e| WriteError::KeyStore(e.to_string()))?;
    let Some((private, _)) = stored else {
        return Err(WriteError::NoKey);
    };
    SigningKey::from_bytes(&private).map_err(|e| {
        tracing::error!(error = %e, "loading a signing key failed");
        WriteError::KeyUnreadable
    })
}

pub(crate) async fn signing_key(state: &AppState, user: &User) -> Result<SigningKey, Response> {
    load_signing_key(state, user)
        .await
        .map_err(WriteError::into_response)
}
```

`perform_write` returns `Result<Landed, WriteError>`; its body changes only in its refusals:

```rust
        let handle = open_handle(state, user.clone(), HeadSource::Current).await?;
        // (the pod_behind debug line stays)
        if let HeadSwap::AtCommit(expected) = &head
            && handle.root.to_string() != *expected
        {
            return Err(WriteError::SwapCommit);
        }
        let key = load_signing_key(state, user).await?;
        let Some(blocks) = handle.blocks() else {
            return Err(WriteError::Storage);
        };
        let applied = brolly_atproto::repo::apply(blocks, handle.root, &key, writes.clone(), &handle.rev)
            .await
            .map_err(WriteError::Refused)?;
        // (the books' comment stays)
        if let Err(e) = brolly_atproto::books::mark_dirty(&state.pool, user.id).await {
            tracing::error!(error = %e, user = %user.id, "marking a write dirty failed; refusing it");
            return Err(WriteError::Unrecorded);
        }
```

and in the advance's arms: `return Err(if matches!(head, HeadSwap::Plain) { WriteError::Concurrent } else { WriteError::SwapCommit });`, `return Err(WriteError::MayHaveLanded);` (after its `tracing::error!`), and `Err(WriteError::Concurrent)` after the loop.

In `commit_write`: `let landed = perform_write(&state, &user, writes, head).await.map_err(WriteError::into_response)?;`.

`settle`'s lint comment (~lines 1960–1961) names `perform_write`, which no longer returns a `Response`:

```rust
// The same `Result<_, Response>` `commit_write` returns; the lint fires
// here only because this one is not `async`.
```

- [ ] **Step 4: Run it and watch it pass**

Run: `cargo test -p brolly-server --lib every_write_error > /tmp/t.log 2>&1; echo exit=$?` → `exit=0`. Then the whole `xrpc` test binary on both paths:
```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```
Expected: `exit=0` twice, no `FAILED`. Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add server/src/xrpc.rs
git commit -m "refactor(server): the old write path's refusals are typed (4c, part e, P2)

perform_write, open_repo and signing_key answer a WriteError, mapped to
exactly the responses they gave, so the projected write can tell a
permanent refusal from a transient one, and a key store that couldn't say
from a member with no key.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

## Chunk 4: Brolly → Bluesky, the projected write (P2)

Ends with: `profile_sync::publish(state, user)` builds `profile/self` from the WebID under the member lock, on either write path, and keeps the pending books; nothing calls it in production yet (Chunk 5 wires the callers, Chunk 6 the pass).

### Task 4.1: `commit_built` and `publish`

**Files:**
- Modify: `server/src/xrpc.rs` (`WriteError`, `Landed` ~1505, `perform_write`, `ingest_written` ~1783, `commit_write`; new section after `settle` ~1990), `server/src/record_write.rs` (`Author` ~73, `Batch` ~80, `write` ~136, `run` ~204, `attempts` ~281; new `projected`, `build_in`; `seam` ~987), `server/src/member_locks.rs` (module doc, lines 7–8), `server/src/profile_sync.rs`
- Test: `server/src/profile_sync.rs` (`mod tests`), `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing tests**

Create the test module at the end of `server/src/profile_sync.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn alice(name: &str, bio: &str) -> Profile {
        Profile {
            display_name: name.into(),
            bio: bio.into(),
            ..Profile::default()
        }
    }

    #[test]
    fn the_projection_replaces_name_and_bio_and_keeps_every_other_field() {
        let current = json!({
            "$type": "app.bsky.actor.profile",
            "displayName": "Old",
            "description": "Old bio",
            "pronouns": "she/her",
            "avatar": {"$type": "blob", "ref": {"$link": "bafkreiccldh766hwcnuxnf2wh6jgzepf2nlu2lvcllt63eww5p6chi4ity"}, "mimeType": "image/jpeg", "size": 10},
            "createdAt": "2026-01-01T00:00:00.000Z",
            "somethingNew": [1, 2, 3],
        });
        let mut expected = current.clone();
        expected["displayName"] = json!("Alice");
        expected["description"] = json!("New bio");
        assert_eq!(projected_record(&alice("Alice", "New bio"), Some(&current)), Some(expected));
    }

    #[test]
    fn a_blank_field_is_removed_from_the_record() {
        let current = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "description": "Bio"});
        assert_eq!(
            projected_record(&alice("Alice", " "), Some(&current)),
            Some(json!({"$type": "app.bsky.actor.profile", "displayName": "Alice"}))
        );
    }

    #[test]
    fn an_equal_record_is_unchanged() {
        let current = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "pronouns": "she/her"});
        assert_eq!(projected_record(&alice("Alice", ""), Some(&current)), None);
    }

    #[test]
    fn with_no_record_one_is_started_from_the_type() {
        assert_eq!(
            projected_record(&alice("Alice", &"x".repeat(300)), None),
            Some(json!({
                "$type": "app.bsky.actor.profile",
                "displayName": "Alice",
                "description": format!("{}…", "x".repeat(255)),
            }))
        );
    }

    #[test]
    fn a_blank_profile_with_no_record_publishes_nothing() {
        // P2 step 4, amended (SPEC CONFLICT 12).
        assert_eq!(projected_record(&alice("", "  "), None), None);
        // With a record, a blank profile still clears its two fields.
        let current = json!({"$type": "app.bsky.actor.profile", "displayName": "Alice", "pronouns": "she/her"});
        assert_eq!(
            projected_record(&alice("", ""), Some(&current)),
            Some(json!({"$type": "app.bsky.actor.profile", "pronouns": "she/her"}))
        );
    }
}
```

Append to `server/tests/xrpc.rs` (in the one-profile section):

```rust
use brolly_server::profile_sync::{Published, SyncError};

async fn user_of(h: &Harness, user_id: uuid::Uuid) -> db::User {
    db::find_by_id(&h.db.pool, user_id).await.unwrap().unwrap()
}

async fn publish(h: &Harness, user_id: uuid::Uuid) -> Result<Published, SyncError> {
    brolly_server::profile_sync::publish(&h.state, &user_of(h, user_id).await).await
}

/// The pending row: its `marked_at`, as text so equality is exact, and `heal`.
async fn pending_row(h: &Harness, user_id: uuid::Uuid) -> Option<(String, bool)> {
    sqlx::query_as(
        "SELECT marked_at::text, heal FROM atproto_profile_pending WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(&h.db.pool)
    .await
    .unwrap()
}

/// A heal row, as the migration leaves one.
async fn a_heal_row(h: &Harness, user_id: uuid::Uuid) {
    sqlx::query("INSERT INTO atproto_profile_pending (user_id, heal) VALUES ($1, true)")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
}

/// Run `hook` inside alice's next publish, after it read the WebID and
/// built the record, before the commit lands: the sequence's
/// `before_pod_write`, the old path's `after_build`.
fn during_the_next_publish<F, Fut>(h: &Harness, user_id: uuid::Uuid, hook: F)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    if h.state.one_write_path {
        brolly_server::record_write::seam::before_pod_write(user_id, 1, hook);
    } else {
        brolly_server::record_write::seam::after_build(user_id, 1, hook);
    }
}

/// Alice's profile record as she left it in a Bluesky app.
fn a_bluesky_profile() -> serde_json::Value {
    json!({
        "$type": PROFILE_NSID,
        "displayName": "From Bluesky",
        "description": "Bluesky bio",
        "pronouns": "she/her",
        "avatar": avatar(),
        "createdAt": CREATED_AT,
    })
}

#[tokio::test]
async fn publish_projects_the_webid_onto_the_record_and_keeps_its_other_fields() {
    // †, P2: rewrites the record, keeps its other fields, is on the
    // firehose, and never flows back into the WebID.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let full = "a long bio ".repeat(40).trim_end().to_string();
    set_webid(&h, user_id, "Alice", &full);

    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));

    let record = record_value(&h, PROFILE_NSID, "self").await;
    let mut expected = a_bluesky_profile();
    expected["displayName"] = json!("Alice");
    expected["description"] = json!(
        brolly_atproto::profile::project_field(&full, brolly_atproto::profile::Field::Description)
            .unwrap()
    );
    assert_eq!(record, expected);
    let last = commits(&h.db.pool).await.pop().unwrap();
    assert_eq!(last.ops.len(), 1);
    assert_eq!(last.ops[0].path, brolly_atproto::profile::SELF_PATH);
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Alice"]);
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), [full]);
}

#[tokio::test]
async fn a_blank_member_with_no_record_publishes_nothing() {
    // †, P2 step 4 amended (SPEC CONFLICT 12): no empty record, and the
    // row is cleared as for any unchanged publish.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id).await.unwrap();
    assert_eq!(publish(&h, user_id).await, Ok(Published::Unchanged));
    assert!(commits(&h.db.pool).await.is_empty(), "no commit");
    assert_eq!(pending_row(&h, user_id).await, None);
}

#[tokio::test]
async fn a_second_publish_answers_unchanged() {
    // †, "No loop".
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    let before = commits(&h.db.pool).await.len();
    assert_eq!(publish(&h, user_id).await, Ok(Published::Unchanged));
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing committed");
    assert!(!is_dirty(&h, user_id).await, "nothing marked");
}

#[tokio::test]
async fn a_member_with_no_repo_answers_no_repo_and_their_row_goes() {
    // †, P2 and P4.
    let h = harness_with_profile_sync().await;
    let user = db::create_user(&h.db.pool, "nora", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    brolly_server::provision::pod(&h.stores.pod(user.id).unwrap(), "nora", BASE).unwrap();
    brolly_atproto::profile_pending::mark(&h.db.pool, user.id).await.unwrap();
    assert_eq!(
        brolly_server::profile_sync::publish(&h.state, &user).await,
        Ok(Published::NoRepo)
    );
    assert_eq!(pending_row(&h, user.id).await, None);
}

#[tokio::test]
async fn a_member_at_quota_is_still_published() {
    // †, P2: the record copies what the pod already holds.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    // Through the admin call, which also sets `quota_set_at` (the
    // `users_quota_set_at_with_quota` CHECK), as `xrpc.rs:7516` does.
    db::set_quota(&h.db.pool, user_id, Some(1), None)
        .await
        .unwrap();
    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("over quota")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "at quota: {}", refused.text());
    set_webid(&h, user_id, "Alice", "Bio");
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert_eq!(record_value(&h, PROFILE_NSID, "self").await["displayName"], "Alice");
}

#[tokio::test]
async fn publish_defers_for_a_member_a_write_left_dirty_while_it_waited_for_the_lock() {
    // †, P2 step 1: the dirty row is read under the lock.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    let held = h.state.member_locks.lock(user_id).await;
    let (state, user) = (h.state.clone(), user_of(&h, user_id).await);
    let publishing =
        tokio::spawn(async move { brolly_server::profile_sync::publish(&state, &user).await });
    // Let it reach the lock, then leave a dirty row as a write holding it would.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id).await.unwrap();
    drop(held);
    assert_eq!(publishing.await.unwrap(), Ok(Published::Deferred));
    assert!(pending_row(&h, user_id).await.is_some(), "deferred: marked again");
    assert!(commits(&h.db.pool).await.is_empty(), "nothing written");
}

#[tokio::test]
async fn a_mark_made_during_a_publish_survives_its_clear() {
    // †, P4: the clear matches only the mark the publish saw.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id).await.unwrap();
    let pool = h.db.pool.clone();
    during_the_next_publish(&h, user_id, move || {
        let pool = pool.clone();
        async move {
            brolly_atproto::profile_pending::mark(&pool, user_id).await.unwrap();
        }
    });
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert!(pending_row(&h, user_id).await.is_some(), "the later mark survives");
    assert_eq!(publish(&h, user_id).await, Ok(Published::Unchanged));
    assert_eq!(pending_row(&h, user_id).await, None, "and the next publish clears it");
}

#[tokio::test]
async fn the_projected_write_never_reaches_the_webid() {
    // †, P2 and Decision D: a WebID edit landing between the publish's build
    // and its commit survives the publish's copy of the older value; were
    // the copy re-read into the WebID (land_profile), "Before" would replace
    // "After".
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Before");
    let stores = std::sync::Arc::clone(&h.stores);
    during_the_next_publish(&h, user_id, move || {
        let stores = std::sync::Arc::clone(&stores);
        async move {
            stores
                .pod(user_id)
                .unwrap()
                .write(|w| {
                    let existing = brolly_solid::profile::read(&*w, ALICE_WEBID, ALICE_PROFILE);
                    brolly_solid::profile::write(
                        w,
                        ALICE_WEBID,
                        ALICE_PROFILE,
                        &brolly_solid::profile::Profile {
                            bio: "After".into(),
                            ..existing
                        },
                    )
                })
                .unwrap();
        }
    });

    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["After"]);
    assert_eq!(record_value(&h, PROFILE_NSID, "self").await["description"], "Before");

    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert_eq!(record_value(&h, PROFILE_NSID, "self").await["description"], "After");
}

#[tokio::test]
async fn a_publish_that_does_not_succeed_marks_again() {
    // †, P2: a failure never leaves an edit unrecorded.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    refuse_inserts_into(&h, "atproto_dirty_repos").await;
    assert!(matches!(publish(&h, user_id).await, Err(SyncError::Failed(_))));
    allow_inserts_into(&h, "atproto_dirty_repos").await;
    assert!(pending_row(&h, user_id).await.is_some(), "marked, though no row was there");
}

#[tokio::test]
async fn a_callers_publish_never_clears_a_heal_row() {
    // †, P2: only the pass clears a heal row, after it has healed.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    a_heal_row(&h, user_id).await;
    set_webid(&h, user_id, "Alice", "Bio");
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert!(matches!(pending_row(&h, user_id).await, Some((_, true))));
}

#[tokio::test]
async fn the_sequence_never_defers_itself_after_a_head_moved_retry() {
    // P2 step 1 (sequence only, SPEC CONFLICT 7): the first attempt's own
    // dirty mark must not defer the retry.
    let h = harness_with_switches(true, true).await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    let (_, competitor) =
        a_commit_nobody_landed(&h, user_id, vec![planned_post(&tid(2), "the competitor")]).await;
    let moves = a_counter();
    {
        let (stores, moves) = (std::sync::Arc::clone(&h.stores), std::sync::Arc::clone(&moves));
        brolly_server::record_write::seam::before_pod_write(user_id, 1, move || {
            land_in_the_pod_only(&stores, user_id, &competitor);
            moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            async {}
        });
    }
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    assert_eq!(count(&moves), 1, "the head moved once");
    assert_eq!(record_value(&h, PROFILE_NSID, "self").await["displayName"], "Alice");
}
```

- [ ] **Step 2: Run them and watch them fail**

Run: `cargo test -p brolly-server --lib profile_sync > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head -3`
Expected: `exit=101`: `cannot find function projected_record`. (The integration tests fail to compile the same way, on `brolly_server::profile_sync::publish` and `seam::after_build`.)

- [ ] **Step 3: Implement**

**`server/src/record_write.rs`.**

1. `Author` gains a variant:

```rust
    /// One profile's projected write (part e, P2): the record Brolly
    /// builds from the WebID. Its `profile/self` is never re-read into the
    /// WebID (Decision D).
    Projection,
```

2. Above `Batch`:

```rust
/// What a batch writes: the request's planned writes, or (one profile,
/// part e, P2) a builder run under the lock on each attempt's snapshot.
pub(crate) enum Writes {
    Planned(Vec<PlannedWrite>),
    Built(xrpc::Build),
}

/// How a batch ended, when nothing refused it.
#[derive(Debug, Clone)]
pub(crate) enum Outcome {
    /// Boxed: a `Written` holds several `Cid`s (96 bytes each), and
    /// `clippy::large_enum_variant` refuses the unboxed enum.
    Written(Box<Written>),
    /// The builder answered "unchanged": no commit, no mark, nothing announced.
    Unchanged,
    /// The member was dirty before the first attempt; nothing was written.
    Deferred,
}

/// An ended batch and the pending mark its build saw (`None` for planned
/// writes, and for a member with no pending row).
#[derive(Debug, Clone)]
pub(crate) struct Ran {
    pub(crate) outcome: Outcome,
    pub(crate) seen: xrpc::Seen,
}
```

and `Batch.writes` becomes `pub(crate) writes: Writes,`.

3. `write` builds `writes: Writes::Planned(writes)` and answers:

```rust
    match run(state, user, batch).await.map_err(answer)?.outcome {
        Outcome::Written(written) => Ok(*written),
        // Only a built batch can be unchanged or deferred.
        Outcome::Unchanged | Outcome::Deferred => Err(answer(Refused::Internal(
            "a planned write built nothing".into(),
        ))),
    }
```

4. `run` returns `Result<Ran, Refused>`; nothing else in it changes (`settled` is generic). `attempts` takes `tell: tokio::sync::oneshot::Sender<Ran>` and returns `Result<Ran, Refused>`. Before its loop:

```rust
    // One profile (part e, P2 step 1): a projected write reads the dirty
    // row once, under the lock, before its first attempt. A HeadMoved
    // retry would otherwise see the mark its own first attempt made.
    if matches!(batch.writes, Writes::Built(_)) {
        match books::is_dirty(&state.pool, user.id).await {
            Ok(true) => {
                return Ok(Ran {
                    outcome: Outcome::Deferred,
                    seen: None,
                });
            }
            Ok(false) => {}
            Err(e) => {
                return Err(Refused::Internal(format!("the dirty row did not read: {e}")));
            }
        }
    }
```

In the loop, after the `swapCommit` check and before `prepare`:

```rust
        // One profile (P2 steps 2–4): built on this attempt's snapshot, so
        // a HeadMoved retry rebuilds from the new one. A retry that builds
        // `None` after an earlier attempt marked the member dirty answers
        // `Unchanged` and leaves that row for the pass (practically
        // unreachable: the competing writer would have to land exactly the
        // projection).
        let (writes, seen) = match &batch.writes {
            Writes::Planned(writes) => (writes.clone(), None),
            Writes::Built(build) => match build_in(state, user, &base, *build).await? {
                (seen, None) => {
                    return Ok(Ran {
                        outcome: Outcome::Unchanged,
                        seen,
                    });
                }
                (seen, Some(write)) => (vec![write], seen),
            },
        };
```

`prepare(state, user, &base, writes, batch.author)`; and after the pod write:

```rust
        let written = Written {
            applied,
            prev_cid: base.current.root.clone(),
        };
        let ran = Ran {
            outcome: Outcome::Written(Box::new(written.clone())),
            seen,
        };
        let _ = tell.send(ran.clone());
        // 8. Announce.
        announce(state, user, &base.current.rev, &written).await;
        return Ok(ran);
```

5. After `attempts`:

```rust
/// One profile's projected write on the sequence (part e, P2): the
/// sequence with a builder, as `Author::Projection`, so step 6 never
/// re-reads the record into the WebID.
pub(crate) async fn projected(
    state: &AppState,
    user: &User,
    build: xrpc::Build,
) -> Result<xrpc::Built, xrpc::BuiltError> {
    let batch = Batch {
        author: Author::Projection,
        writes: Writes::Built(build),
        swap_commit: None,
    };
    match run(state, user, batch).await {
        Ok(Ran { outcome: Outcome::Written(_), seen }) => Ok(xrpc::Built::Written(seen)),
        Ok(Ran { outcome: Outcome::Unchanged, seen }) => Ok(xrpc::Built::Unchanged(seen)),
        Ok(Ran { outcome: Outcome::Deferred, .. }) => Ok(xrpc::Built::Deferred),
        Err(Refused::NoRepo | Refused::NoKey) => Err(xrpc::BuiltError::NoRepo),
        Err(Refused::Repo(RepoError::InvalidRecord(why))) => Err(xrpc::BuiltError::Invalid(why)),
        Err(other) => Err(xrpc::BuiltError::Failed(format!("{other:?}"))),
    }
}

/// P2 steps 2–4 on the sequence: the pending mark, the WebID, and the
/// record at the snapshot's head, then the builder.
async fn build_in(
    state: &AppState,
    user: &User,
    base: &Snapshot,
    build: xrpc::Build,
) -> Result<(xrpc::Seen, Option<PlannedWrite>), Refused> {
    let root: Cid = base
        .current
        .root
        .parse()
        .map_err(|e| Refused::Internal(format!("the base root is not a CID: {e}")))?;
    let reading = xrpc::read_current(state, user, repo_blocks(state, user)?, root)
        .await
        .map_err(Refused::Internal)?;
    let write = reading.build(build).map_err(Refused::Repo)?;
    Ok((reading.seen, write))
}
```

6. In `pub mod seam`: move the bodies of `before_pod_write` and `run` into two private helpers, `fn arm<F, Fut>(map: &'static Mutex<BTreeMap<Uuid, (usize, Hook)>>, member: Uuid, times: usize, mut hook: F)` (same bounds) and `async fn fire(map: &'static Mutex<…>, member: Uuid)`, unchanged but for the map they name, so each seam is one line. Then add the old path's:

```rust
    static AFTER_BUILD: Mutex<BTreeMap<Uuid, (usize, Hook)>> = Mutex::new(BTreeMap::new());

    /// Run `hook` in each of `member`'s next `times` old-path projected
    /// writes, between the build and the commit (one profile, part e: the
    /// race the sequence's `before_pod_write` stands in for).
    pub fn after_build<F, Fut>(member: Uuid, times: usize, hook: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        arm(&AFTER_BUILD, member, times, hook);
    }

    /// The old path's seam. The map's lock is never held across the hook.
    pub(crate) async fn run_after_build(member: Uuid) {
        fire(&AFTER_BUILD, member).await;
    }
```

**`server/src/xrpc.rs`.**

1. `WriteError` gains `Unreadable(String)` ("what a projected write reads could not be read: the pending row, the WebID or the record"), answered

```rust
            WriteError::Unreadable(why) => {
                tracing::error!(%why, "a projected write could not read what it builds from");
                storage_unavailable()
            }
```

and gains:

```rust
    /// What `commit_built` makes of a refusal: no repo and no key are one
    /// outcome (P2); a record the gate refuses is permanent; the rest is
    /// transient.
    fn into_built(self) -> BuiltError {
        match self {
            WriteError::NoRepo | WriteError::NoKey => BuiltError::NoRepo,
            WriteError::Refused(brolly_atproto::repo::RepoError::InvalidRecord(why)) => {
                BuiltError::Invalid(why)
            }
            other => BuiltError::Failed(format!("{other:?}")),
        }
    }
```

2. After `settle`, a new section:

```rust
// --- one profile's projected write (stage 4c, part e, P2) ------------------------

/// What a projected write's builder is shown, under the member lock: the
/// WebID's profile, and the current `profile/self` record and its CID at
/// the commit's base.
pub(crate) struct Current<'a> {
    pub(crate) profile: &'a brolly_solid::profile::Profile,
    pub(crate) record: Option<&'a Value>,
    pub(crate) cid: Option<atrium_repo::Cid>,
}

/// Builds the write from what is current. `Ok(None)` is "unchanged"; an
/// error is the lexicon gate refusing the record (SPEC CONFLICT 1).
pub(crate) type Build = fn(
    Current<'_>,
) -> Result<
    Option<brolly_atproto::repo::PlannedWrite>,
    brolly_atproto::repo::RepoError,
>;

/// The pending row's `marked_at` as a projected write read it, before it
/// read the WebID (P4). `None`: there was no row.
pub(crate) type Seen = Option<time::OffsetDateTime>;

/// How a projected write ended, when nothing refused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Built {
    Unchanged(Seen),
    Written(Seen),
    /// The member is dirty: nothing was written (P3, "Why publish defers").
    Deferred,
}

/// Why a projected write did not land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BuiltError {
    /// No repo row, or no signing key.
    NoRepo,
    /// The record no longer validates: no retry fixes it.
    Invalid(String),
    /// Anything else; a retry may.
    Failed(String),
}

/// P2 steps 2 and 3: the pending mark, then the WebID, then the record and
/// its CID at `root`.
pub(crate) struct Reading {
    pub(crate) seen: Seen,
    profile: brolly_solid::profile::Profile,
    record: Option<(atrium_repo::Cid, Value)>,
}

impl Reading {
    /// P2 step 4.
    pub(crate) fn build(
        &self,
        build: Build,
    ) -> Result<Option<brolly_atproto::repo::PlannedWrite>, brolly_atproto::repo::RepoError> {
        build(Current {
            profile: &self.profile,
            record: self.record.as_ref().map(|(_, value)| value),
            cid: self.record.as_ref().map(|(cid, _)| *cid),
        })
    }
}

/// Read what a projected write builds from, in P2's order. Both write
/// paths call it under the member lock.
pub(crate) async fn read_current(
    state: &AppState,
    user: &User,
    blocks: PodBlocks,
    root: atrium_repo::Cid,
) -> Result<Reading, String> {
    let seen = brolly_atproto::profile_pending::marked_at(&state.pool, user.id)
        .await
        .map_err(|e| format!("the pending row did not read: {e}"))?;
    let id = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);
    let profile = state
        .stores
        .pod(user.id)
        .and_then(|pod| pod.read(|r| Ok(brolly_solid::profile::read(r, &id, &document))))
        .map_err(|e| format!("the WebID did not read: {e}"))?;
    let record = brolly_atproto::repo::get_record_entry(
        blocks,
        root,
        brolly_atproto::profile::COLLECTION,
        brolly_atproto::profile::RKEY,
    )
    .await
    .map_err(|e| format!("the profile record did not read: {e}"))?;
    Ok(Reading {
        seen,
        profile,
        record,
    })
}

/// What the old path writes: the request's writes, or a builder run on
/// each attempt's head.
enum Source {
    Planned(Vec<brolly_atproto::repo::PlannedWrite>),
    Built(Build),
}

/// How `perform_write` ended, when nothing refused it.
enum Performed {
    /// Boxed for `clippy::large_enum_variant`, as `record_write::Outcome`.
    Landed(Box<Landed>, Seen),
    Unchanged(Seen),
}

/// A projected write of `profile/self` (P2): one entry, both write paths.
/// It takes the member lock as `commit_write` does; under it the dirty row
/// is read once (after `relocate_first` on the old path), then on every
/// attempt the pending mark, the WebID and the record, then `build`. No
/// quota check: the record copies data the pod already holds. The copy's
/// canonical step is off, so the record is never re-read into the WebID.
pub(crate) async fn commit_built(
    state: &AppState,
    user: &User,
    build: Build,
) -> Result<Built, BuiltError> {
    if state.one_write_path {
        return crate::record_write::projected(state, user, build).await;
    }
    let serial = state.member_locks.lock(user.id).await;
    let (tell, mut committed) = tokio::sync::oneshot::channel::<Seen>();
    let (state, user) = (state.clone(), user.clone());
    let joined = crate::member_locks::finish_holding(serial, async move {
        if relocate_first(&state, &user).await.is_err() {
            return Err(BuiltError::Failed(
                "the pod could not be relocated first".into(),
            ));
        }
        match brolly_atproto::books::is_dirty(&state.pool, user.id).await {
            Ok(true) => return Ok(Built::Deferred),
            Ok(false) => {}
            Err(e) => return Err(BuiltError::Failed(format!("the dirty row did not read: {e}"))),
        }
        let (landed, seen) =
            match perform_write(&state, &user, &Source::Built(build), HeadSwap::Plain).await {
                Ok(Performed::Unchanged(seen)) => return Ok(Built::Unchanged(seen)),
                Ok(Performed::Landed(landed, seen)) => (*landed, seen),
                Err(e) => return Err(e.into_built()),
            };
        let _ = tell.send(seen);
        let in_order = announce(&state, &user, &landed).await;
        let copied = ingest_written(&state, &user, &landed, true).await;
        // As commit_write clears its row.
        if in_order
            && copied
            && let Err(e) = brolly_atproto::books::clear_dirty(&state.pool, user.id).await
        {
            tracing::warn!(error = %e, user = %user.id, "clearing a projected write's dirty mark failed; the recovery pass clears it");
        }
        Ok(Built::Written(seen))
    })
    .await;
    match joined {
        Ok(answer) => answer,
        Err(failure) => match committed.try_recv() {
            Ok(seen) => {
                tracing::error!(error = %failure, "a committed projected write's follow-through did not finish; the recovery pass repairs it");
                Ok(Built::Written(seen))
            }
            Err(_) => Err(BuiltError::Failed(format!(
                "the projected write's task did not finish: {failure}"
            ))),
        },
    }
}
```

3. `perform_write` takes `source: &Source` instead of `writes` and returns `Result<Performed, WriteError>`. After `let Some(blocks) = handle.blocks() …`:

```rust
        let (writes, seen) = match source {
            Source::Planned(writes) => (writes.clone(), None),
            // One profile (P2 steps 2–4), on this attempt's head: a retry
            // after a lost race rebuilds. A retry that builds `None` after an
            // earlier attempt marked the member dirty answers `Unchanged` and
            // leaves that row for the pass (practically unreachable under the
            // lock: the race lost is the compare-and-set, and the winner
            // would have to commit exactly the projection).
            Source::Built(build) => {
                let Some(reading_blocks) = handle.blocks() else {
                    return Err(WriteError::Storage);
                };
                let reading = read_current(state, user, reading_blocks, handle.root)
                    .await
                    .map_err(WriteError::Unreadable)?;
                match reading.build(*build).map_err(WriteError::Refused)? {
                    None => return Ok(Performed::Unchanged(reading.seen)),
                    Some(write) => {
                        #[cfg(feature = "test-hooks")]
                        crate::record_write::seam::run_after_build(user.id).await;
                        (vec![write], reading.seen)
                    }
                }
            }
        };
```

`repo::apply` takes `writes` (no clone); the advance's `Ok` returns `Ok(Performed::Landed(Box::new(Landed { … }), seen))`.

4. `ingest_written` gains `projection: bool` (doc: "`projection`: a projected write's copy (part e, P2): its record is put without the canonical step, so it never reaches the WebID"), and its record arm becomes:

```rust
                (_, Some(committed)) => {
                    let record = brolly_atproto::data_model::to_json(committed);
                    if projection {
                        ingest::write_resource(w, &record, &resource, &webid)?;
                    } else if state.profile_sync && op.path == brolly_atproto::profile::SELF_PATH {
                        ingest::ingest_profile(w, &record, &resource, &webid, &document)?;
                    } else {
                        ingest::ingest(w, &record, &resource, &webid, &document)?;
                    }
                }
```

5. `commit_write`'s task:

```rust
        let landed = match perform_write(&state, &user, &Source::Planned(writes), head).await {
            Ok(Performed::Landed(landed, _)) => *landed,
            // A planned write never builds "unchanged".
            Ok(Performed::Unchanged(_)) => {
                return Err(WriteError::Unreadable("a planned write built nothing".into())
                    .into_response());
            }
            Err(e) => return Err(e.into_response()),
        };
        let _ = tell.send(landed.clone());
        let in_order = announce(&state, &user, &landed).await;
        let copied = ingest_written(&state, &user, &landed, false).await;
```

**`server/src/member_locks.rs`**, the module doc's lines 7–8: "`xrpc::commit_write` — the only caller of `perform_write` — holds" becomes "`xrpc::commit_write` and `xrpc::commit_built` — the only callers of `perform_write` — hold".

**`server/src/profile_sync.rs`** (above the tests):

```rust
use brolly_atproto::profile::{self as bsky, Field, Projected};
use brolly_atproto::profile_pending;
use brolly_atproto::record::Validate;
use brolly_atproto::repo::{PlannedWrite, RecordSwap, RepoError};
use brolly_identity::db::User;
use brolly_solid::profile::Profile;
use serde_json::{Map, Value};

use crate::AppState;
use crate::xrpc::{self, Built, BuiltError, Current, Seen};

/// How a publish ended, when nothing refused it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Published {
    /// The record already said what the WebID says.
    Unchanged,
    Written,
    /// No repo row, or no signing key. The pending row is deleted.
    NoRepo,
    /// The member is dirty; the repair goes first. Marked again.
    Deferred,
}

/// Why a publish did not land. Marked again either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// The record no longer validates (`InvalidRecord`): no retry fixes it.
    Invalid(String),
    /// Anything else.
    Failed(String),
}

/// Publish `user`'s WebID name and bio to `profile/self` (P2), and keep
/// the pending books: an unchanged or written record clears the row if it
/// is still the mark this publish saw and not a heal row; no repo deletes
/// it; anything else marks the member again, so a failure never leaves an
/// edit unrecorded.
pub async fn publish(state: &AppState, user: &User) -> Result<Published, SyncError> {
    match xrpc::commit_built(state, user, build).await {
        Ok(Built::Unchanged(seen)) => {
            clear(state, user, seen).await;
            Ok(Published::Unchanged)
        }
        Ok(Built::Written(seen)) => {
            clear(state, user, seen).await;
            Ok(Published::Written)
        }
        Ok(Built::Deferred) => {
            mark_again(state, user).await;
            Ok(Published::Deferred)
        }
        Err(BuiltError::NoRepo) => {
            if let Err(e) = profile_pending::delete(&state.pool, user.id).await {
                tracing::warn!(error = %e, user = %user.id, username = %user.username, "a member with no repo kept their pending profile row");
            }
            Ok(Published::NoRepo)
        }
        Err(BuiltError::Invalid(why)) => {
            mark_again(state, user).await;
            Err(SyncError::Invalid(why))
        }
        Err(BuiltError::Failed(why)) => {
            mark_again(state, user).await;
            Err(SyncError::Failed(why))
        }
    }
}

/// A caller's clear. No row when the WebID was read: nothing to clear, and
/// a row made since must survive.
async fn clear(state: &AppState, user: &User, seen: Seen) {
    let Some(seen) = seen else {
        return;
    };
    if let Err(e) = profile_pending::clear_seen(&state.pool, user.id, seen).await {
        tracing::warn!(error = %e, user = %user.id, username = %user.username, "a published profile's pending row was not cleared; the pass will");
    }
}

async fn mark_again(state: &AppState, user: &User) {
    if let Err(e) = profile_pending::mark(&state.pool, user.id).await {
        tracing::error!(error = %e, user = %user.id, username = %user.username, "a profile that was not published could not be marked pending; it reaches Bluesky with the member's next edit");
    }
}

/// P2's builder: the current record (or a new one) with `displayName` and
/// `description` from the projection and every other field as it was,
/// written with the current CID as `swapRecord`; `None` when that is the
/// record already.
fn build(current: Current<'_>) -> Result<Option<PlannedWrite>, RepoError> {
    let Some(record) = projected_record(current.profile, current.record) else {
        return Ok(None);
    };
    let swap = match current.cid {
        Some(cid) => RecordSwap::MustBe(cid),
        None => RecordSwap::MustNotExist,
    };
    PlannedWrite::put(bsky::COLLECTION, bsky::RKEY, &record, swap, Validate::Optimistic).map(Some)
}

/// The record `profile` projects onto `record`, or `None` when they are
/// equal. A missing record (or one that isn't an object) starts from
/// `{"$type": "app.bsky.actor.profile"}`, except that a blank profile with
/// no record is unchanged: there is nothing to publish, and an empty
/// record would be noise on the firehose (the spec's P2 step 4, amended;
/// SPEC CONFLICT 12).
pub(crate) fn projected_record(profile: &Profile, record: Option<&Value>) -> Option<Value> {
    let projected = bsky::project(&profile.display_name, &profile.bio);
    if record.is_none() && projected == Projected::default() {
        return None;
    }
    let mut fields = match record {
        Some(Value::Object(fields)) => fields.clone(),
        _ => {
            let mut fresh = Map::new();
            fresh.insert("$type".into(), Value::String(bsky::COLLECTION.into()));
            fresh
        }
    };
    for (field, value) in [
        (Field::DisplayName, projected.display_name),
        (Field::Description, projected.description),
    ] {
        match value {
            Some(text) => {
                fields.insert(field.key().into(), Value::String(text));
            }
            None => {
                fields.remove(field.key());
            }
        }
    }
    let result = Value::Object(fields);
    (record != Some(&result)).then_some(result)
}
```

- [ ] **Step 4: Run them and watch them pass**

```bash
cargo test -p brolly-server --lib profile_sync > /tmp/t.log 2>&1; echo exit=$?
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast -- publish quota no_repo heal_row head_moved_retry blank_member reaches_the_webid > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```
Expected: `exit=0` everywhere; on the old path the HeadMoved test is pinned to the sequence and passes there too. Then the whole `xrpc` binary on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines. Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add server/src/xrpc.rs server/src/record_write.rs server/src/member_locks.rs server/src/profile_sync.rs server/tests/xrpc.rs
git commit -m "feat(server): publish builds the Bluesky profile from the WebID under the member lock (4c, part e, P2)

commit_built is commit_write's sibling for a record built from what is
current: the dirty row read once, then per attempt the pending mark, the
WebID and the record, on either write path, with no quota check. The
projected write never reaches the WebID (Author::Projection, and the old
path's copy skips its canonical step). publish keeps the pending books.
Nothing calls it in production yet.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

## Chunk 5: The callers (P2's callers)

Ends with: with the switch on, the dashboard save, `update_credentials`, and `PUT`/`PATCH /profile` each ensure a pending row before their pod write, compare the WebID's name and bio before and after, and on a change mark again and start `publish` in a detached task; an edit that changed nothing deletes only the row it created. The request answers as soon as the pod write stands. With the switch off, none of them touches the database.

### Task 5.1: The callers' helpers and the dashboard

**Files:**
- Modify: `server/src/profile_sync.rs` (after `publish`), `server/src/account.rs` (`ProfilePage` ~line 302, `Saved` ~320, `profile_form` ~326, `profile_submit` ~361), `server/templates/account/profile.html` (line 13)
- Test: `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing tests**

Append to `server/tests/xrpc.rs`:

```rust
/// The dashboard's profile form, posted as alice's browser posts it.
fn dashboard_request(cookie: &str, name: &str, bio: &str) -> Request<Body> {
    let form = form_urlencoded::Serializer::new(String::new())
        .append_pair("display_name", name)
        .append_pair("bio", bio)
        .finish();
    Request::builder()
        .method("POST")
        .uri("/account/profile")
        .header(header::HOST, BASE)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(form))
        .unwrap()
}

async fn dashboard_save(h: &Harness, cookie: &str, name: &str, bio: &str) -> Reply {
    let r = send(h, dashboard_request(cookie, name, bio)).await;
    assert!(r.status.is_redirection(), "{}: {}", r.status, r.text());
    r
}

/// Wait for the detached publish: the pending row goes when it lands.
async fn until_published(h: &Harness, user_id: uuid::Uuid) {
    for _ in 0..600 {
        if pending_row(h, user_id).await.is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("no publish cleared the pending row within fifteen seconds");
}

/// The record says `name` and `bio` over `a_bluesky_profile`'s other
/// fields, the last commit wrote it, and the WebID says exactly what the
/// writer left.
async fn assert_published(h: &Harness, user_id: uuid::Uuid, name: &str, bio: &str) {
    let mut expected = a_bluesky_profile();
    expected["displayName"] = json!(name);
    expected["description"] = json!(bio);
    assert_eq!(record_value(h, PROFILE_NSID, "self").await, expected);
    let last = commits(&h.db.pool).await.pop().unwrap();
    assert_eq!(last.ops.len(), 1);
    assert_eq!(last.ops[0].path, brolly_atproto::profile::SELF_PATH);
    assert_eq!(webid_values(h, user_id, FOAF_NAME), [name]);
    assert_eq!(webid_values(h, user_id, VCARD_NOTE), [bio]);
}

#[tokio::test]
async fn a_dashboard_save_reaches_bluesky() {
    // †, P2's callers.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let saved = dashboard_save(&h, &cookie, "Alice", "Dashboard bio").await;
    assert_eq!(saved.header("location"), Some("/account/profile?saved=true&bluesky=true"));
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "Dashboard bio").await;

    let page = send(
        &h,
        Request::builder()
            .uri("/account/profile?saved=true&bluesky=true")
            .header(header::HOST, BASE)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert!(page.text().contains("Saved. Bluesky will catch up within a minute."), "{}", page.text());
}

#[tokio::test]
async fn a_save_that_lands_during_a_publish_ends_up_on_bluesky() {
    // †, "The race": the save lands between the publish's read and its
    // commit. The publish commits the old value; its clear misses the
    // save's mark; the save's own publish then commits the save.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    set_webid(&h, user_id, "Alice", "Before the race");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id).await.unwrap();
    let (router, racing) = (h.router.clone(), cookie.clone());
    during_the_next_publish(&h, user_id, move || {
        let (router, cookie) = (router.clone(), racing.clone());
        async move {
            let r = router
                .oneshot(dashboard_request(&cookie, "Alice", "Saved mid-publish"))
                .await
                .unwrap();
            assert!(r.status().is_redirection());
        }
    });

    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    until_published(&h, user_id).await;

    assert_published(&h, user_id, "Alice", "Saved mid-publish").await;
}

#[tokio::test]
async fn a_member_with_no_repo_still_saves_their_profile() {
    // †, P2: unaffected; the publish answers NoRepo and the row goes.
    let h = harness_with_profile_sync().await;
    let user = db::create_user(&h.db.pool, "nora", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    brolly_server::provision::pod(&h.stores.pod(user.id).unwrap(), "nora", BASE).unwrap();
    let session = db::create_session(&h.db.pool, user.id, time::Duration::hours(1), None)
        .await
        .unwrap();
    dashboard_save(&h, &format!("{SESSION_COOKIE}={session}"), "Nora", "No repo yet").await;
    until_published(&h, user.id).await;
    let saved = brolly_solid::profile::read(
        &h.stores.pod(user.id).unwrap().read_store(),
        &brolly_identity::webid::webid("nora", BASE),
        &brolly_identity::webid::profile_document("nora", BASE),
    );
    assert_eq!((saved.display_name.as_str(), saved.bio.as_str()), ("Nora", "No repo yet"));
    assert!(commits(&h.db.pool).await.is_empty(), "no commit for a member with no repo");
}

#[tokio::test]
async fn a_dashboard_save_at_quota_still_reaches_bluesky() {
    // †, P2: no quota check on the projected write.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    // Through the admin call, which also sets `quota_set_at` (the
    // `users_quota_set_at_with_quota` CHECK), as `xrpc.rs:7516` does.
    db::set_quota(&h.db.pool, user_id, Some(1), None)
        .await
        .unwrap();
    dashboard_save(&h, &cookie, "Alice", "At quota").await;
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "At quota").await;
}

#[tokio::test]
async fn a_save_that_changes_nothing_deletes_only_the_row_it_made() {
    // †, Marks: a row it created goes; one that was there stays, as it was.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Bio");
    let saved = dashboard_save(&h, &cookie, "Alice", "Bio").await;
    assert_eq!(saved.header("location"), Some("/account/profile?saved=true"));
    assert_eq!(pending_row(&h, user_id).await, None);

    a_heal_row(&h, user_id).await;
    let before = pending_row(&h, user_id).await;
    dashboard_save(&h, &cookie, "Alice", "Bio").await;
    assert_eq!(pending_row(&h, user_id).await, before);
    assert!(commits(&h.db.pool).await.is_empty(), "nothing published");
}

#[tokio::test]
async fn with_the_switch_off_a_dashboard_save_publishes_nothing() {
    // P7: today's behaviour, exactly; the table isn't touched.
    let h = harness_without_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let saved = dashboard_save(&h, &cookie, "Alice", "Off").await;
    assert_eq!(saved.header("location"), Some("/account/profile?saved=true"));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(pending_row(&h, user_id).await, None);
    assert!(commits(&h.db.pool).await.is_empty());
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Off"]);
}
```

- [ ] **Step 2: Run them and watch them fail**

```bash
DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- dashboard_save save_that during_a_publish no_repo_still > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .* (ok|FAILED)" /tmp/t.log
```
Expected: `exit=101`; `a_dashboard_save_reaches_bluesky`, `a_save_that_lands_during_a_publish_ends_up_on_bluesky` and `a_dashboard_save_at_quota_still_reaches_bluesky` FAILED (a `location` of `?saved=true`, or the record still says `From Bluesky`). Three are regression guards and **pass already**: `with_the_switch_off_a_dashboard_save_publishes_nothing`, `a_save_that_changes_nothing_deletes_only_the_row_it_made` and `a_member_with_no_repo_still_saves_their_profile` (nothing makes a row yet, so nothing is left behind).

- [ ] **Step 3: Implement**

In `server/src/profile_sync.rs`, add `use brolly_identity::db::DbError;` and `use time::OffsetDateTime;` to the imports, and after `publish`:

```rust
/// What a caller found before its pod write (P2's callers, step 1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ensured {
    /// One profile is off: nothing was touched, and nothing will be.
    Off,
    /// This caller's insert made the row, at this `marked_at`.
    Created(OffsetDateTime),
    /// A row was there already: a heal row, an earlier failed publish, or
    /// another edit in flight. It is left for its owner or the pass.
    Existing,
}

/// Before a pod write that may change the WebID's name or bio: make sure a
/// pending row exists. An error refuses the edit with a 500 before anything
/// is written, as a failed dirty mark does.
pub async fn before_edit(state: &AppState, user: &User) -> Result<Ensured, DbError> {
    if !state.profile_sync {
        return Ok(Ensured::Off);
    }
    Ok(match profile_pending::ensure(&state.pool, user.id).await? {
        Some(at) => Ensured::Created(at),
        None => Ensured::Existing,
    })
}

/// Whether an edit changed what Bluesky shows of the WebID.
pub fn changed(before: &Profile, after: &Profile) -> bool {
    before.display_name != after.display_name || before.bio != after.bio
}

/// After the pod write stands (P2's callers, step 3). A change marks the
/// member again and starts `publish` in a detached task, so a client
/// disconnecting can't cancel it; `true` then. No change gives up the row
/// only if this caller made it. A failed mark is logged: the edit then
/// reaches Bluesky only if its own publish succeeds.
pub async fn after_edit(
    state: &AppState,
    user: &User,
    ensured: Ensured,
    before: &Profile,
    after: &Profile,
) -> bool {
    if ensured == Ensured::Off {
        return false;
    }
    if !changed(before, after) {
        abandon(state, user, ensured).await;
        return false;
    }
    if let Err(e) = profile_pending::mark(&state.pool, user.id).await {
        tracing::error!(error = %e, user = %user.id, username = %user.username, "marking a profile edit pending failed; it reaches Bluesky only if its own publish succeeds");
    }
    let (state, user) = (state.clone(), user.clone());
    tokio::spawn(async move {
        if let Err(e) = publish(&state, &user).await {
            tracing::warn!(error = ?e, user = %user.id, username = %user.username, "publishing a profile edit to Bluesky failed; the recovery pass retries it");
        }
    });
    true
}

/// An edit that changed nothing, or whose pod write failed: delete the row
/// only if this caller made it, and only as it made it.
pub async fn abandon(state: &AppState, user: &User, ensured: Ensured) {
    if let Ensured::Created(at) = ensured
        && let Err(e) = profile_pending::clear_seen(&state.pool, user.id, at).await
    {
        tracing::warn!(error = %e, user = %user.id, "an unchanged profile edit's pending row was not deleted; the pass publishes nothing and clears it");
    }
}
```

In `server/src/account.rs`:

```rust
#[derive(Deserialize, Default)]
pub struct Saved {
    #[serde(default)]
    saved: bool,
    /// The save changed what Bluesky shows, and is on its way there
    /// (stage 4c, part e).
    #[serde(default)]
    bluesky: bool,
}
```

`ProfilePage` gains `bluesky: bool` after `saved`, and `profile_form` passes `bluesky: query.bluesky,`. `profile_submit`, from `let id = …`:

```rust
    let id = webid::webid(&session.user.username, &state.base_domain);
    let document = webid::profile_document(&session.user.username, &state.base_domain);

    // One profile (stage 4c, part e, P2): a pending row before the pod
    // write, so a publish racing this save can't lose it.
    let ensured = match crate::profile_sync::before_edit(&state, &session.user).await {
        Ok(ensured) => ensured,
        Err(e) => {
            tracing::error!(error = %e, user = %session.user.id, "a profile edit's pending row could not be made; the edit is refused");
            return server_error();
        }
    };

    // Read before writing, in the same write, so this form edits only the two
    // fields it owns. `profile::write` replaces every predicate it manages, so
    // passing defaults for the flags would silently unlock a locked account
    // from a page that never mentions locking. What it reads back is what
    // the save left, for the comparison.
    let written = pod.write(|w| {
        let before = profile::read(&*w, &id, &document);
        profile::write(
            w,
            &id,
            &document,
            &Profile {
                display_name: form.display_name,
                bio: form.bio,
                ..before.clone()
            },
        )?;
        Ok((before, profile::read(&*w, &id, &document)))
    });
    match written {
        Ok((before, after)) => {
            let bluesky =
                crate::profile_sync::after_edit(&state, &session.user, ensured, &before, &after).await;
            Redirect::to(if bluesky {
                "/account/profile?saved=true&bluesky=true"
            } else {
                "/account/profile?saved=true"
            })
            .into_response()
        }
        Err(e) => {
            crate::profile_sync::abandon(&state, &session.user, ensured).await;
            tracing::error!(error = %e, "profile write failed");
            server_error()
        }
    }
```

`server/templates/account/profile.html`, line 13:

```html
      {% if bluesky %}<p class="notice" role="status">Saved. Bluesky will catch up within a minute.</p>{% else if saved %}<p class="notice" role="status">Profile saved.</p>{% endif %}
```

- [ ] **Step 4: Run them and watch them pass**

The Step 2 tests on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast -- dashboard_save save_that during_a_publish no_repo_still > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines. Then `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test dashboard > /tmp/d.log 2>&1; echo exit=$?` → `exit=0`; the whole `xrpc` binary on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines.

Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add server/src/profile_sync.rs server/src/account.rs server/templates/account/profile.html server/tests/xrpc.rs
git commit -m "feat(server): a dashboard profile save reaches Bluesky, switch on (4c, part e, P2)

The save ensures a pending row before its pod write, compares the WebID's
name and bio before and after, and on a change marks again and publishes
in a detached task. A save that changed nothing deletes only the row it
made. Off, the save is exactly what it was.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 5.2: `update_credentials`

**Files:**
- Modify: `server/src/mastodon_api.rs` (`update_credentials`, ~lines 1460–1495)
- Test: `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing tests**

Append to `server/tests/xrpc.rs`:

```rust
/// A Mastodon client's token for `user_id`.
async fn mastodon_token(h: &Harness, user_id: uuid::Uuid) -> String {
    let app = brolly_mastodon::oauth::register_app(
        &h.db.pool,
        "Phanpy",
        &["https://app.example/cb".into()],
        "read write follow",
        None,
    )
    .await
    .unwrap();
    brolly_mastodon::oauth::issue_token(&h.db.pool, &app.app.client_id, user_id, "read write follow")
        .await
        .unwrap()
}

async fn update_credentials(h: &Harness, token: &str, form: &str) -> Reply {
    let r = send(
        h,
        Request::builder()
            .method("PATCH")
            .uri("/api/v1/accounts/update_credentials")
            .header(header::HOST, BASE)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    r
}

#[tokio::test]
async fn update_credentials_reaches_bluesky() {
    // †, P2's callers.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let token = mastodon_token(&h, user_id).await;
    update_credentials(&h, &token, "display_name=Alice&note=From+Phanpy").await;
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "From Phanpy").await;
}

#[tokio::test]
async fn a_flag_only_update_credentials_publishes_nothing_and_leaves_a_heal_row() {
    // †, P2 and Marks.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let token = mastodon_token(&h, user_id).await;
    let before = commits(&h.db.pool).await.len();

    update_credentials(&h, &token, "locked=true").await;
    assert_eq!(pending_row(&h, user_id).await, None, "its own row went");

    a_heal_row(&h, user_id).await;
    let heal = pending_row(&h, user_id).await;
    update_credentials(&h, &token, "bot=true").await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(pending_row(&h, user_id).await, heal, "the heal row stays as it was");
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing published");
}
```

- [ ] **Step 2: Run them and watch them fail**

`DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- update_credentials > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .* (ok|FAILED)" /tmp/t.log`
Expected: `exit=101`; `update_credentials_reaches_bluesky` FAILED in `assert_published` (no row is ever made, so `until_published` returns at once, and the record still says `From Bluesky`); the flag-only test ok.

- [ ] **Step 3: Implement**

In `server/src/mastodon_api.rs`, `update_credentials`, from `let written = pod.write(…)` to the `author_for` line:

```rust
    // One profile (stage 4c, part e, P2): a pending row before the pod
    // write. A flag-only call changes nothing Bluesky shows and publishes
    // nothing.
    let ensured = match crate::profile_sync::before_edit(&state, &user).await {
        Ok(ensured) => ensured,
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "a profile edit's pending row could not be made; the edit is refused");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    };
    let written = pod.write(|w| {
        // Merge onto what is stored, so an absent field is untouched rather
        // than reset. The predecessor's version of this is where `locked` went
        // to die. Read in the same write, so nothing lands in between.
        let before = brolly_solid::profile::read(&*w, &id, &document);
        let mut profile = before.clone();
        if let Some(name) = update.display_name {
            profile.display_name = name;
        }
        if let Some(note) = update.note {
            profile.bio = note;
        }
        if let Some(locked) = update.locked {
            profile.locked = locked;
        }
        if let Some(bot) = update.bot {
            profile.bot = bot;
        }
        if let Some(discoverable) = update.discoverable {
            profile.discoverable = discoverable;
        }
        brolly_solid::profile::write(w, &id, &document, &profile)?;
        Ok((before, brolly_solid::profile::read(&*w, &id, &document)))
    });
    let (before, after) = match written {
        Ok(read) => read,
        Err(e) => {
            crate::profile_sync::abandon(&state, &user, ensured).await;
            tracing::error!(error = %e, "profile update failed");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Update failed");
        }
    };
    crate::profile_sync::after_edit(&state, &user, ensured, &before, &after).await;
```

- [ ] **Step 4: Run them and watch them pass**

The Step 2 tests on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast -- update_credentials > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines. Then `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test mastodon_profile_flags --test mastodon_api > /tmp/m.log 2>&1; echo exit=$?` → `exit=0`; the whole `xrpc` binary on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines.

Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add server/src/mastodon_api.rs server/tests/xrpc.rs
git commit -m "feat(server): update_credentials reaches Bluesky when the name or bio changes (4c, part e, P2)

A flag-only call, the common case for Mastodon clients, publishes nothing
and leaves an existing pending or heal row where it was.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 5.3: `PUT` and `PATCH /profile`

**Files:**
- Modify: `adapters/solid/src/profile.rs` (`put` ~lines 429–455, `patch` ~465–476), `server/src/profile.rs` (`put_document` ~lines 205–250, `patch_document` ~253–294)
- Test: `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing tests**

Append to `server/tests/xrpc.rs`:

```rust
#[tokio::test]
async fn a_solid_put_of_the_profile_reaches_bluesky() {
    // †, P2's callers.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    let body = "@prefix foaf: <http://xmlns.com/foaf/0.1/> .
@prefix vcard: <http://www.w3.org/2006/vcard/ns#> .
<#me> foaf:name \"Alice\" ; vcard:note \"From a Solid app\" .";
    let r = pod_request(&h, "PUT", "/profile", Some(&cookie), &[], Some(("text/turtle", body))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "From a Solid app").await;
}

#[tokio::test]
async fn a_solid_patch_of_the_profile_reaches_bluesky() {
    // †, P2's callers.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, a_bluesky_profile()).await;
    set_webid(&h, user_id, "Alice", "Bio");
    // The set above is unpublished; publish it so the PATCH is the change.
    assert_eq!(publish(&h, user_id).await, Ok(Published::Written));
    let patch = format!(
        "@prefix solid: <http://www.w3.org/ns/solid/terms#> .
@prefix vcard: <http://www.w3.org/2006/vcard/ns#> .
_:p a solid:InsertDeletePatch ;
  solid:deletes {{ <{ALICE_WEBID}> vcard:note \"Bio\" . }} ;
  solid:inserts {{ <{ALICE_WEBID}> vcard:note \"Patched\" . }} ."
    );
    let r = pod_request(&h, "PATCH", "/profile", Some(&cookie), &[], Some(("text/n3", patch.as_str()))).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());
    until_published(&h, user_id).await;
    assert_published(&h, user_id, "Alice", "Patched").await;
}

#[tokio::test]
async fn a_failed_solid_patch_abandons_only_its_own_row() {
    // †, Marks: a pod write that fails gives up the row it made, and leaves
    // one that was there as it was. Deleting an absent triple is the 409
    // every patch answers (`pod_http.rs`, the profile patch test).
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let absent = "@prefix solid: <http://www.w3.org/ns/solid/terms#> .
_:p a solid:InsertDeletePatch ;
  solid:deletes { <#me> <http://xmlns.com/foaf/0.1/nick> \"Never there\" . } .";
    let r = pod_request(&h, "PATCH", "/profile", Some(&cookie), &[], Some(("text/n3", absent))).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(pending_row(&h, user_id).await, None, "its own row went");

    a_heal_row(&h, user_id).await;
    let heal = pending_row(&h, user_id).await;
    let r = pod_request(&h, "PATCH", "/profile", Some(&cookie), &[], Some(("text/n3", absent))).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(pending_row(&h, user_id).await, heal, "the heal row stays as it was");
}
```

- [ ] **Step 2: Run them and watch them fail**

`DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- a_solid_p a_failed_solid_patch > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .* (ok|FAILED)" /tmp/t.log`
Expected: `exit=101`; `a_solid_put_of_the_profile_reaches_bluesky` and `a_solid_patch_of_the_profile_reaches_bluesky` FAILED on `assert_published` (the record still says `From Bluesky` / `Bio`). `a_failed_solid_patch_abandons_only_its_own_row` is a regression guard and **passes already** (nothing makes a row yet).

- [ ] **Step 3: Implement**

In `adapters/solid/src/profile.rs`, `put` and `patch` answer the WebID's profile as it was before and after their write, read inside it (SPEC CONFLICT 10), so the comparison can't straddle another writer. With the switch off the two reads are harmless: they are inside the same write, and the handlers drop them.

```rust
/// … (the existing doc) … Answers the profile before and after, read in the
/// same write, for one profile's comparison (stage 4c, part e, P2).
pub fn put(
    pod: &Pod,
    webid: &str,
    document: &str,
    body: &[u8],
    content_type: &str,
) -> Result<(Profile, Profile), LdpError> {
    // (the refusals, the parse and `unreserved` stay as they are)
    ldp::in_write(pod, move |w| {
        let before = read(&*w, webid, document);
        w.replace_graph(document, &kept)?;
        Ok((before, read(&*w, webid, document)))
    })
}

/// … (the existing doc) … Answers the profile before and after, as [`put`].
pub fn patch(
    pod: &Pod,
    webid: &str,
    document: &str,
    body: PatchBody<'_>,
) -> Result<(Profile, Profile), PatchError> {
    ldp::in_write(pod, |w| {
        let before = read(&*w, webid, document);
        let prepared = patch::prepare(body, document)?;
        let patched = prepared.solve(w, document)?;
        let kept = unreserved(patched, webid, document);
        w.replace_graph(document, &kept)?;
        Ok((before, read(&*w, webid, document)))
    })
}
```

Their only callers are `server/src/profile.rs:233` and `:280`. In that file both handlers bind `user` instead of `_user`. In `put_document`, replace the final `match graph::put(…)`:

```rust
    // One profile (stage 4c, part e, P2): a pending row before the write;
    // `graph::put` answers the profile before and after, read inside it.
    let ensured = match crate::profile_sync::before_edit(&state, &user).await {
        Ok(ensured) => ensured,
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "a profile edit's pending row could not be made; the edit is refused");
            return server_error();
        }
    };
    match graph::put(&pod, &id.webid, &id.document, &body, content_type) {
        Ok((before, after)) => {
            crate::profile_sync::after_edit(&state, &user, ensured, &before, &after).await;
            StatusCode::NO_CONTENT.into_response()
        }
        // The same table the pod's writes answer from. Only a syntax refusal
        // (`415`), `NotRdf` (`415`) and a store failure (`500`) can arise here;
        // the rest of the table is the write path's, and this is its
        // [`graph::put`] call.
        Err(e) => {
            crate::profile_sync::abandon(&state, &user, ensured).await;
            crate::pod::ldp_error(e, caller.authenticated, &apex)
        }
    }
```

In `patch_document`, the same shape around `graph::patch`:

```rust
    let ensured = match crate::profile_sync::before_edit(&state, &user).await {
        Ok(ensured) => ensured,
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "a profile edit's pending row could not be made; the edit is refused");
            return server_error();
        }
    };
    match graph::patch(&pod, &id.webid, &id.document, body) {
        Ok((before, after)) => {
            crate::profile_sync::after_edit(&state, &user, ensured, &before, &after).await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            crate::profile_sync::abandon(&state, &user, ensured).await;
            crate::pod::patch_error(e, caller.authenticated, &apex)
        }
    }
```

- [ ] **Step 4: Run them and watch them pass**

The Step 2 tests on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast -- a_solid_p a_failed_solid_patch > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines. Then `cargo test -p brolly-solid > /tmp/s.log 2>&1; echo exit=$?` and `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test pod_http > /tmp/p.log 2>&1; echo exit=$?` → `exit=0` both; the whole `xrpc` binary on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines.

Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add adapters/solid/src/profile.rs server/src/profile.rs server/tests/xrpc.rs
git commit -m "feat(server): a Solid PUT or PATCH of the profile reaches Bluesky (4c, part e, P2)

The profile document's own routes ensure a pending row, compare the WebID's
name and bio as read inside the adapter's write, and publish on a change. A changed PATCH
now also costs a repo commit and a firehose event, as a putRecord does.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

## Chunk 6: The heal, the pass, the whole suite (P4's pass, P6)

Ends with: the recovery pass, on its minute ticks and only with the switch on, takes up to 50 pending members (oldest first, active and not dirty), heals a heal row first, publishes, and acts on P4's table; the heal keeps data and logs its guesses. The whole suite passes in all four switch combinations, and `PROFILE_SYNC` is still `false`.

### Task 6.1: The one-time heal

**Files:**
- Modify: `adapters/atproto/src/profile.rs` (heal, and its tests), `adapters/atproto/src/ingest.rs` (`PROFILE_FIELDS` becomes `pub(crate)`), `server/src/profile_sync.rs` (`heal`)
- Test: `adapters/atproto/src/profile.rs` (`mod tests`), `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing tests**

Append inside `mod tests` in `adapters/atproto/src/profile.rs`:

```rust
    // --- the heal (P6) ---------------------------------------------------

    use brolly_domain::vocab;
    use brolly_store::resources::Pod;
    use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
    use serde_json::json;

    const WEBID: &str = "https://alice.brolly.test/profile#me";
    const PROFILE: &str = "https://alice.brolly.test/profile";

    fn pod() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root("https://alice.brolly.test/~/")).unwrap();
        (dir, pod)
    }

    fn with_notes(pod: &Pod, notes: &[&str]) {
        let quads: Vec<Quad> = notes
            .iter()
            .map(|note| {
                Quad::new(
                    NamedNode::new_unchecked(WEBID),
                    NamedNode::new_unchecked(vocab::VCARD_NOTE),
                    Literal::new_simple_literal(*note),
                    GraphName::NamedNode(NamedNode::new_unchecked(PROFILE)),
                )
            })
            .collect();
        pod.write(|w| w.insert(&quads)).unwrap();
    }

    /// The notes in index order: the first is what `profile::read` shows.
    fn notes(pod: &Pod) -> Vec<String> {
        crate::ingest::profile_literals(&pod.read_store(), WEBID, vocab::VCARD_NOTE, PROFILE)
            .unwrap()
            .iter()
            .map(|q| crate::ingest::lexical(q).to_string())
            .collect()
    }

    /// Heal, and answer what it did to the bio.
    fn heal_bio(pod: &Pod, record: Option<&serde_json::Value>) -> Healed {
        let healed = pod.write(|w| heal(w, record, WEBID, PROFILE)).unwrap();
        assert_eq!(healed.len(), 2, "one per mapped field");
        healed
            .into_iter()
            .find(|h| h.field == Field::Description)
            .unwrap()
    }

    fn record(bio: &str) -> serde_json::Value {
        json!({"$type": "app.bsky.actor.profile", "description": bio})
    }

    #[test]
    fn several_values_with_the_records_among_them_keep_only_that_one() {
        // yves, 2026-12-15.
        let (_dir, pod) = pod();
        with_notes(&pod, &["Test test test", "Just a test clown"]);
        let healed = heal_bio(&pod, Some(&record("Just a test clown")));
        assert_eq!(notes(&pod), ["Just a test clown"]);
        assert_eq!((healed.rule, healed.certain), (Rule::KeptMatching, false));
    }

    #[test]
    fn several_values_with_the_records_projection_among_them_keep_the_full_one() {
        let (_dir, pod) = pod();
        let full = "x".repeat(400);
        with_notes(&pod, &[&full, "Something else"]);
        let shortened = project_field(&full, Field::Description).unwrap();
        heal_bio(&pod, Some(&record(&shortened)));
        assert_eq!(notes(&pod), [full]);
    }

    #[test]
    fn several_values_none_the_records_keep_the_first_as_read_shows_today() {
        for bio in [Some(record("Neither")), None] {
            let (_dir, pod) = pod();
            with_notes(&pod, &["One", "Two"]);
            let first = notes(&pod).remove(0);
            let healed = heal_bio(&pod, bio.as_ref());
            assert_eq!(notes(&pod), [first]);
            assert_eq!((healed.rule, healed.certain), (Rule::KeptFirst, false));
        }
    }

    #[test]
    fn one_value_is_kept_and_certain_only_when_the_record_agrees() {
        let (_dir, pod) = pod();
        with_notes(&pod, &["Only"]);
        let healed = heal_bio(&pod, Some(&record("Only")));
        assert_eq!((healed.rule, healed.certain), (Rule::KeptOnly, true));
        let healed = heal_bio(&pod, Some(&record("Other")));
        assert_eq!((healed.rule, healed.certain), (Rule::KeptOnly, false));
        let healed = heal_bio(&pod, None);
        assert_eq!((healed.rule, healed.certain), (Rule::KeptOnly, false));
        assert_eq!(notes(&pod), ["Only"]);
    }

    #[test]
    fn no_value_and_a_record_value_asserts_it() {
        let (_dir, pod) = pod();
        let healed = heal_bio(&pod, Some(&record("  From the record  ")));
        assert_eq!(notes(&pod), ["From the record"]);
        assert_eq!((healed.rule, healed.certain), (Rule::AssertedIncoming, false));
    }

    #[test]
    fn no_value_and_no_record_value_is_nothing_and_certain() {
        let (_dir, pod) = pod();
        let healed = heal_bio(&pod, Some(&json!({"$type": "app.bsky.actor.profile"})));
        assert!(notes(&pod).is_empty());
        assert_eq!((healed.rule, healed.certain), (Rule::Nothing, true));
    }
```

Append to `server/tests/xrpc.rs`:

```rust
/// Add a value beside alice's WebID values for `predicate`, as the old
/// insert-only canonical step left them.
fn add_webid_value(h: &Harness, user_id: uuid::Uuid, predicate: &str, value: &str) {
    use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| {
            w.insert(&[Quad::new(
                NamedNode::new_unchecked(ALICE_WEBID),
                NamedNode::new_unchecked(predicate),
                Literal::new_simple_literal(value),
                GraphName::NamedNode(NamedNode::new_unchecked(ALICE_PROFILE)),
            )])
        })
        .unwrap();
}

#[tokio::test]
async fn the_heal_collapses_yves_duplicate_to_what_bluesky_shows() {
    // †, P6: "Just a test clown" is kept, and the record already says it.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Yves", "Just a test clown")).await;
    add_webid_value(&h, user_id, VCARD_NOTE, "Test test test");
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE).len(), 2);
    let before = commits(&h.db.pool).await.len();

    brolly_server::profile_sync::heal(&h.state, &user_of(&h, user_id).await)
        .await
        .unwrap();

    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Just a test clown"]);
    assert_eq!(webid_values(&h, user_id, FOAF_NAME), ["Yves"]);
    assert_eq!(publish(&h, user_id).await, Ok(Published::Unchanged));
    assert_eq!(commits(&h.db.pool).await.len(), before, "nothing to publish");
}
```

- [ ] **Step 2: Run them and watch them fail**

`cargo test -p brolly-atproto --lib profile:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head -3`
Expected: `exit=101`: `cannot find function heal`, `Rule`, `Healed`.

- [ ] **Step 3: Implement**

In `adapters/atproto/src/ingest.rs`, `const PROFILE_FIELDS` becomes `pub(crate) const PROFILE_FIELDS`.

In `adapters/atproto/src/profile.rs`, add to the imports:

```rust
use brolly_store::StoreError;
use brolly_store::resources::PodWrite;
use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
use serde_json::Value;

use crate::ingest::{PROFILE_FIELDS, lexical, profile_literals};
```

and above the tests:

```rust
/// Which of P6's rows a field's heal took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Several values, the record's (or what projects to it) among them:
    /// only that one is kept.
    KeptMatching,
    /// Several values, none the record's: the first, as `profile::read`
    /// shows today, so the member sees no change.
    KeptFirst,
    /// One value: kept.
    KeptOnly,
    /// No value, and the record has one: it is asserted.
    AssertedIncoming,
    /// No value either side.
    Nothing,
}

/// One field's heal, and whether its rule was certain or a guess (P6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Healed {
    pub field: Field,
    pub rule: Rule,
    pub certain: bool,
}

/// The one-time heal (one-profile spec, P6), for a member whose WebID may
/// have drifted under the old insert-only canonical step. `record` is the
/// member's current `profile/self`, if any. Keeps data, and says where it
/// guessed: see [`Rule`]. Inside the caller's write.
pub fn heal(
    w: &mut PodWrite<'_>,
    record: Option<&Value>,
    webid: &str,
    document: &str,
) -> Result<Vec<Healed>, StoreError> {
    let mut healed = Vec::with_capacity(PROFILE_FIELDS.len());
    for (field, predicate) in PROFILE_FIELDS {
        let incoming = record
            .and_then(|record| record.get(field.key()))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let agrees = |quad: &Quad| {
            !incoming.is_empty()
                && (lexical(quad).trim() == incoming
                    || is_projection_of(incoming, lexical(quad), field))
        };
        let values = profile_literals(&*w, webid, predicate, document)?;
        let (rule, certain) = match values.len() {
            0 if incoming.is_empty() => (Rule::Nothing, true),
            0 => {
                w.insert(&[Quad::new(
                    NamedNode::new_unchecked(webid),
                    NamedNode::new_unchecked(predicate),
                    Literal::new_simple_literal(incoming),
                    GraphName::NamedNode(NamedNode::new_unchecked(document)),
                )])?;
                (Rule::AssertedIncoming, false)
            }
            1 => (Rule::KeptOnly, values.first().is_some_and(agrees)),
            _ => {
                let (keep, rule) = match values.iter().position(agrees) {
                    Some(at) => (at, Rule::KeptMatching),
                    None => (0, Rule::KeptFirst),
                };
                let dropped: Vec<Quad> = values
                    .iter()
                    .enumerate()
                    .filter(|(at, _)| *at != keep)
                    .map(|(_, quad)| quad.clone())
                    .collect();
                w.remove_quads(&dropped)?;
                (rule, false)
            }
        };
        healed.push(Healed {
            field,
            rule,
            certain,
        });
    }
    Ok(healed)
}
```

In `server/src/profile_sync.rs` (add `use brolly_atproto::ingest;` and `use brolly_identity::{routing, webid};`):

```rust
/// The one-time heal for a migrated member (P6), under their lock, as its
/// own pod write, against the record their pod holds (the pass skips dirty
/// members, so the pod is level with the repo). Every guess is logged,
/// naming the member, the field and the rule. The lock is released before
/// `publish` takes it again.
pub async fn heal(state: &AppState, user: &User) -> Result<Vec<bsky::Healed>, String> {
    let _held = state.member_locks.lock(user.id).await;
    let pod = state.stores.pod(user.id).map_err(|e| e.to_string())?;
    let root = routing::storage_root(&user.username, &state.base_domain);
    let id = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);
    let resource = ingest::resource_iri(&root, bsky::COLLECTION, bsky::RKEY);
    let healed = pod
        .write(|w| {
            let record = ingest::read(&*w, &resource);
            bsky::heal(w, record.as_ref(), &id, &document)
        })
        .map_err(|e| e.to_string())?;
    for guess in healed.iter().filter(|healed| !healed.certain) {
        tracing::info!(
            user = %user.id,
            username = %user.username,
            field = guess.field.key(),
            rule = ?guess.rule,
            "the one-time profile heal had to guess"
        );
    }
    Ok(healed)
}
```

- [ ] **Step 4: Run them and watch them pass**

`cargo test -p brolly-atproto --lib profile:: > /tmp/t.log 2>&1; echo exit=$?` → `exit=0`; then on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast -- the_heal_collapses > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines. Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add adapters/atproto/src/profile.rs adapters/atproto/src/ingest.rs server/src/profile_sync.rs server/tests/xrpc.rs
git commit -m "feat(atproto): the one-time profile heal keeps data and names its guesses (4c, part e, P6)

A WebID with several names or bios keeps the record's (or the one it
projects from), else the first, as the dashboard shows today; an empty one
takes the record's value. Each guess is logged, naming the member.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 6.2: The pass's pending step

**Files:**
- Modify: `server/src/recovery.rs` (consts ~line 92, `PassReport` ~127, `pass` ~170, `spawn`'s log line ~410; new functions and a `mod tests` at the end), `server/src/profile_sync.rs` (`publish_by`, `By`)
- Test: `server/src/recovery.rs` (`mod tests`), `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing tests**

At the end of `server/src/recovery.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pending_step_acts_on_p4s_table() {
        let cases = [
            (Turn::Published(Published::Unchanged), Then::Done),
            (Turn::Published(Published::Written), Then::Done),
            (Turn::Published(Published::NoRepo), Then::Done),
            (Turn::Skipped, Then::Done),
            (Turn::Refused("the record no longer validates".into()), Then::Delete),
            (Turn::Published(Published::Deferred), Then::Requeue),
            (Turn::HealFailed("the pod did not open".into()), Then::Requeue),
            (Turn::Failed("the key store is down".into()), Then::Requeue),
        ];
        for (turn, then) in cases {
            assert_eq!(settle_pending(&turn), then, "{turn:?}");
        }
    }
}
```

Append to `server/tests/xrpc.rs`:

```rust
#[tokio::test]
async fn the_pass_publishes_a_pending_member_and_clears_their_row() {
    // †, P4.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Pending");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id).await.unwrap();
    let report = recovery::pass(&h.state).await;
    assert_eq!((report.profiles, report.profiles_published), (1, 1));
    assert_eq!(pending_row(&h, user_id).await, None);
    assert_eq!(record_value(&h, PROFILE_NSID, "self").await["description"], "Pending");
}

#[tokio::test]
async fn the_pass_heals_a_heal_row_before_publishing_and_clears_it() {
    // †, P4 step 1 and P6: yves, end to end.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Yves", "Just a test clown")).await;
    add_webid_value(&h, user_id, VCARD_NOTE, "Test test test");
    a_heal_row(&h, user_id).await;
    let report = recovery::pass(&h.state).await;
    assert_eq!((report.profiles, report.profiles_unchanged), (1, 1));
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE), ["Just a test clown"]);
    assert_eq!(pending_row(&h, user_id).await, None, "the pass clears a heal row");
}

#[tokio::test]
async fn a_row_added_later_by_a_failed_publish_does_not_heal() {
    // †, P6: only the migration's rows heal.
    let h = harness_with_profile_sync().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    put_profile(&h, &cookie, profile_of("Yves", "Just a test clown")).await;
    add_webid_value(&h, user_id, VCARD_NOTE, "Test test test");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id).await.unwrap();
    recovery::pass(&h.state).await;
    assert_eq!(webid_values(&h, user_id, VCARD_NOTE).len(), 2, "not healed");
    assert_eq!(pending_row(&h, user_id).await, None, "but published");
}

#[tokio::test]
async fn a_publish_the_write_path_refuses_stays_pending_and_the_next_tick_publishes_it() {
    // †, Pending.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    set_webid(&h, user_id, "Alice", "Second try");
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id).await.unwrap();
    refuse_inserts_into(&h, "atproto_dirty_repos").await;
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.profiles_requeued, 1);
    assert!(pending_row(&h, user_id).await.is_some());
    allow_inserts_into(&h, "atproto_dirty_repos").await;
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.profiles_published, 1);
    assert_eq!(pending_row(&h, user_id).await, None);
    assert_eq!(record_value(&h, PROFILE_NSID, "self").await["description"], "Second try");
}

/// `username`'s WebID name and bio, as `set_webid` sets alice's.
fn set_webid_of(h: &Harness, user_id: uuid::Uuid, username: &str, name: &str, bio: &str) {
    let id = brolly_identity::webid::webid(username, BASE);
    let document = brolly_identity::webid::profile_document(username, BASE);
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| {
            let existing = brolly_solid::profile::read(&*w, &id, &document);
            brolly_solid::profile::write(
                w,
                &id,
                &document,
                &brolly_solid::profile::Profile {
                    display_name: name.into(),
                    bio: bio.into(),
                    ..existing
                },
            )
        })
        .unwrap();
}

#[tokio::test]
async fn the_pass_clears_a_blank_members_heal_row_without_a_commit() {
    // †, P2 step 4 amended (SPEC CONFLICT 12): a migrated member with a
    // blank profile and no record gets no empty record.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    a_heal_row(&h, user_id).await;
    let report = recovery::pass(&h.state).await;
    assert_eq!((report.profiles, report.profiles_unchanged), (1, 1));
    assert!(commits(&h.db.pool).await.is_empty(), "no commit");
    assert_eq!(pending_row(&h, user_id).await, None);
}

#[tokio::test]
async fn a_failing_member_does_not_starve_the_queue() {
    // †, Pending: requeued behind the rest, who publish.
    let h = harness_with_profile_sync().await;
    let (alice, _) = a_member(&h, "alice").await;
    let (bob, _) = a_member(&h, "bob").await;
    let (carol, _) = a_member(&h, "carol").await;
    // Something to publish, so a blank profile's "unchanged" doesn't hide
    // whether they were reached (SPEC CONFLICT 12).
    for (member, username) in [(alice, "alice"), (bob, "bob"), (carol, "carol")] {
        set_webid_of(&h, member, username, username, "A bio");
    }
    sqlx::query("UPDATE user_keys SET private_key = '\\x00'::bytea WHERE user_id = $1 AND purpose = 'atproto_signing'")
        .bind(alice)
        .execute(&h.db.pool)
        .await
        .unwrap();
    for member in [alice, bob, carol] {
        brolly_atproto::profile_pending::mark(&h.db.pool, member).await.unwrap();
    }
    let last_mark = brolly_atproto::profile_pending::marked_at(&h.db.pool, carol)
        .await
        .unwrap()
        .unwrap();

    let report = recovery::pass(&h.state).await;

    assert_eq!((report.profiles, report.profiles_published, report.profiles_requeued), (3, 2, 1));
    assert_eq!(pending_row(&h, bob).await, None);
    assert_eq!(pending_row(&h, carol).await, None);
    let requeued = brolly_atproto::profile_pending::marked_at(&h.db.pool, alice)
        .await
        .unwrap()
        .unwrap();
    assert!(requeued > last_mark, "alice went to the back of the queue");
}

#[tokio::test]
async fn the_pass_leaves_an_inactive_member_pending() {
    // †, P4: skipped, not cleared.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id).await.unwrap();
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let report = recovery::pass(&h.state).await;
    assert_eq!(report.profiles, 0);
    assert!(pending_row(&h, user_id).await.is_some());
}

#[tokio::test]
async fn the_startup_run_and_a_switched_off_pass_publish_nothing() {
    // P4: minute ticks only; P7: off is today's behaviour.
    let h = harness_with_profile_sync().await;
    let (user_id, _) = a_member(&h, "alice").await;
    brolly_atproto::profile_pending::mark(&h.db.pool, user_id).await.unwrap();
    assert_eq!(recovery::startup_run(&h.state).await, PassReport::default());
    assert!(pending_row(&h, user_id).await.is_some());

    let off = harness_without_profile_sync().await;
    let (off_user, _) = a_member(&off, "alice").await;
    brolly_atproto::profile_pending::mark(&off.db.pool, off_user).await.unwrap();
    assert_eq!(recovery::pass(&off.state).await, PassReport::default());
    assert!(pending_row(&off, off_user).await.is_some());
}
```

With `set_webid_of` in place, `set_webid`'s body becomes `set_webid_of(h, user_id, "alice", name, bio);`.

- [ ] **Step 2: Run them and watch them fail**

`cargo test -p brolly-server --lib recovery > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head -3`
Expected: `exit=101`: `cannot find type Turn`, `Then`, `settle_pending` (and the integration tests: no field `profiles` on `PassReport`).

- [ ] **Step 3: Implement**

In `server/src/profile_sync.rs`, `publish` becomes the caller's form of `publish_by`:

```rust
/// Who is publishing: a caller after an edit, or the recovery pass after it
/// has healed (SPEC CONFLICT 3). Only the pass clears a heal row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum By {
    Caller,
    Pass,
}

pub async fn publish(state: &AppState, user: &User) -> Result<Published, SyncError> {
    publish_by(state, user, By::Caller).await
}

/// [`publish`], clearing as `by` may.
pub(crate) async fn publish_by(state: &AppState, user: &User, by: By) -> Result<Published, SyncError> {
    // (publish's former body, with each `clear(state, user, seen)` now
    // `clear(state, user, seen, by)`)
}

async fn clear(state: &AppState, user: &User, seen: Seen, by: By) {
    let Some(seen) = seen else {
        return;
    };
    let cleared = match by {
        By::Caller => profile_pending::clear_seen(&state.pool, user.id, seen).await,
        By::Pass => profile_pending::clear_healed(&state.pool, user.id, seen).await,
    };
    if let Err(e) = cleared {
        tracing::warn!(error = %e, user = %user.id, username = %user.username, "a published profile's pending row was not cleared; the pass will");
    }
}
```

(move `publish`'s doc comment onto `publish_by` and keep a one-line doc on `publish`: "Publish after a caller's edit: never clears a heal row.").

In `server/src/recovery.rs`, add imports `use brolly_atproto::profile_pending::{self, Due};` and `use crate::profile_sync::{self, By, Published, SyncError};`, then after `RELOCATIONS_IN_FLIGHT`:

```rust
/// Pending profiles published per tick, oldest mark first (one profile,
/// part e, P4).
pub const PROFILES_PER_TICK: i64 = 50;
```

`PassReport` gains, after `relocations_deferred`:

```rust
    /// Pending profiles taken this tick (part e, P4).
    pub profiles: usize,
    /// Of those, published with a new record.
    pub profiles_published: usize,
    /// Already up to date, or a member with no repo: cleared all the same.
    pub profiles_unchanged: usize,
    /// Refused for good (the record no longer validates): cleared and logged.
    pub profiles_refused: usize,
    /// Deferred, failed, timed out or not healed: back of the queue.
    pub profiles_requeued: usize,
```

`pass`:

```rust
pub async fn pass(state: &AppState) -> PassReport {
    let (mut report, handled) = repair_dirty(state).await;
    relocate_some(state, &handled, &mut report).await;
    // One profile (part e, P4): on minute ticks only, after the repairs it
    // must not overtake.
    if state.profile_sync {
        publish_pending(state, &mut report).await;
    }
    report
}
```

`spawn`'s `tracing::info!` gains `profiles = report.profiles, profiles_published = report.profiles_published, profiles_unchanged = report.profiles_unchanged, profiles_refused = report.profiles_refused, profiles_requeued = report.profiles_requeued,` before `elapsed_ms`.

Before the test module:

```rust
/// One pending member's turn, before the pass acts on it.
#[derive(Debug)]
enum Turn {
    /// Deleted or no longer active since `due` read them: the row is left.
    Skipped,
    Published(Published),
    /// The heal failed: `publish` was not run.
    HealFailed(String),
    /// `publish` was refused for good.
    Refused(String),
    /// `publish` failed, or the turn timed out.
    Failed(String),
}

/// What the pass does with the row after a turn (P4's table).
#[derive(Debug, PartialEq, Eq)]
enum Then {
    /// `publish` kept the books already (cleared, deleted), or the member
    /// was skipped.
    Done,
    /// Delete it whatever it says: `publish` re-marked it, and no retry
    /// fixes the refusal (SPEC CONFLICT 9).
    Delete,
    /// Back of the queue, so failing members can't starve the rest.
    Requeue,
}

impl Turn {
    /// Why, for the log. (Read here, not only through `Debug`, which
    /// dead-code analysis ignores.)
    fn reason(&self) -> &str {
        match self {
            Turn::Skipped | Turn::Published(_) => "",
            Turn::HealFailed(why) | Turn::Refused(why) | Turn::Failed(why) => why,
        }
    }
}

fn settle_pending(turn: &Turn) -> Then {
    match turn {
        Turn::Skipped
        | Turn::Published(Published::Unchanged | Published::Written | Published::NoRepo) => {
            Then::Done
        }
        Turn::Refused(_) => Then::Delete,
        Turn::Published(Published::Deferred) | Turn::HealFailed(_) | Turn::Failed(_) => {
            Then::Requeue
        }
    }
}

/// The pending step (part e, P4): up to [`PROFILES_PER_TICK`] members,
/// oldest mark first, each under [`REPAIR_TIMEOUT`].
async fn publish_pending(state: &AppState, report: &mut PassReport) {
    let due = match profile_pending::due(&state.pool, PROFILES_PER_TICK).await {
        Ok(due) => due,
        Err(e) => {
            tracing::error!(error = %e, "the recovery pass cannot read the pending profiles");
            return;
        }
    };
    report.profiles = due.len();
    for member in due {
        let turn = match tokio::time::timeout(REPAIR_TIMEOUT, pending_turn(state, &member)).await {
            Ok(turn) => turn,
            Err(_) => Turn::Failed(format!(
                "the turn did not finish within {} s",
                REPAIR_TIMEOUT.as_secs()
            )),
        };
        match &turn {
            Turn::Skipped => {}
            Turn::Published(Published::Written) => report.profiles_published += 1,
            Turn::Published(Published::Unchanged | Published::NoRepo) => {
                report.profiles_unchanged += 1;
            }
            Turn::Refused(_) => report.profiles_refused += 1,
            Turn::Published(Published::Deferred) | Turn::HealFailed(_) | Turn::Failed(_) => {
                report.profiles_requeued += 1;
            }
        }
        match settle_pending(&turn) {
            Then::Done => {}
            Then::Delete => {
                tracing::error!(
                    user = %member.user_id,
                    reason = turn.reason(),
                    "the member's Bluesky profile no longer validates and is out of date until the record is fixed; their pending row is cleared"
                );
                if let Err(e) = profile_pending::delete(&state.pool, member.user_id).await {
                    tracing::warn!(user = %member.user_id, error = %e, "a refused member's pending row was not deleted; the next pass refuses it again");
                }
            }
            Then::Requeue => {
                tracing::warn!(
                    user = %member.user_id,
                    heal = member.heal,
                    reason = turn.reason(),
                    "a pending profile was not published; it goes to the back of the queue"
                );
                if let Err(e) = profile_pending::requeue(&state.pool, member.user_id).await {
                    tracing::warn!(user = %member.user_id, error = %e, "a pending profile could not be requeued; it keeps its place");
                }
            }
        }
    }
}

/// One member: heal a heal row first (a failed heal skips the publish, so a
/// heal row is never cleared unhealed), then publish as the pass.
async fn pending_turn(state: &AppState, member: &Due) -> Turn {
    let user = match db::find_by_id(&state.pool, member.user_id).await {
        Ok(Some(user)) if user.is_active() => user,
        Ok(_) => return Turn::Skipped,
        Err(e) => return Turn::Failed(format!("the member did not load: {e}")),
    };
    if member.heal
        && let Err(e) = profile_sync::heal(state, &user).await
    {
        return Turn::HealFailed(e);
    }
    match profile_sync::publish_by(state, &user, By::Pass).await {
        Ok(published) => Turn::Published(published),
        Err(SyncError::Invalid(why)) => Turn::Refused(why),
        Err(SyncError::Failed(why)) => Turn::Failed(why),
    }
}
```

- [ ] **Step 4: Run them and watch them pass**

```bash
cargo test -p brolly-server --lib recovery > /tmp/t.log 2>&1; echo exit=$?
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast -- the_pass_ pending failing_member startup_run does_not_heal > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```
Expected: `exit=0` everywhere. Then the whole `xrpc` binary on both paths:

```bash
for path in 0 1; do BROLLY_TEST_ONE_WRITE_PATH=$path DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/x$path.log 2>&1; echo path=$path exit=$?; grep -E "^test .* FAILED" /tmp/x$path.log; done
```

Expected: `path=0 exit=0` and `path=1 exit=0`, no `FAILED` lines.

Then clippy and the full suite.

- [ ] **Step 5: Commit**

```bash
git add server/src/recovery.rs server/src/profile_sync.rs server/tests/xrpc.rs
git commit -m "feat(server): the recovery pass publishes pending profiles, healing first (4c, part e, P4)

On minute ticks, with one profile on: up to 50 pending members, oldest
first, active and not dirty. A heal row is healed before its publish and
cleared only after; a refusal no retry fixes is cleared and logged; the
rest go to the back of the queue.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

### Task 6.3: The whole suite, both switches, both paths

**Files:**
- Modify: only what triage below names.

- [ ] **Step 1: Run the suite in all four combinations**, one at a time (each takes 10–15 minutes; run in the background):

```bash
for owp in 0 1; do for ps in 0 1; do
  rm -rf target/debug/incremental
  BROLLY_TEST_ONE_WRITE_PATH=$owp BROLLY_TEST_PROFILE_SYNC=$ps DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock CARGO_INCREMENTAL=0 \
    cargo test --workspace --no-fail-fast -j 2 > /tmp/full-$owp-$ps.log 2>&1
  echo owp=$owp ps=$ps exit=$?; grep -E "^test .* FAILED" /tmp/full-$owp-$ps.log | sort -u
done; done
```

Expected: `exit=0` four times. `ps=0` is the deployed configuration and must be clean with no change at all.

- [ ] **Step 2: Triage.**

**Any failure with `ps=0` is a regression from this part.** Re-run it alone first (the two known flakes: `PoolTimedOut`, `blob_bytes_count_towards_the_pod_quota`). If it is real, fix it in the task that caused it, with a test. Never pin it: `ps=0` is what deploys.

**A `ps=1` failure** (again re-run alone first) is one of two things:

1. **The switch-on behaviour is wrong.** A bug in this part: fix it in the module the task named, with a test. Not by pinning.
2. **The test asserts today's switch-off behaviour** (the old insert-only canonical step, or a count of commits or events that a detached publish now adds to). Pin that test off, by its harness:

   In `server/tests/xrpc.rs`, replace the test's harness call:

   | The test calls | Pinned off |
   |---|---|
   | `harness()` | `harness_with_switches(brolly_test_support::one_write_path(), false)` |
   | `harness_with_one_write_path()` | `harness_with_switches(true, false)` |
   | `harness_with_old_path()` | `harness_with_switches(false, false)` |
   | `harness_with_cutover(ms)` | `harness_built(None, Some(ms), brolly_test_support::one_write_path(), false)` |
   | `harness_with(appview)` | `harness_built(appview, None, brolly_test_support::one_write_path(), false)` |

   In any other file, give the file's shared harness function a `profile_sync: bool` parameter (its `AppState` literal takes `profile_sync,` instead of `brolly_test_support::profile_sync()`), keep a zero-argument wrapper that passes `brolly_test_support::profile_sync()` for every other test, and call the parameterised one with `false` from the failing test only. Don't pin whole files, and don't edit each test's literal.

   Each pinned test gets the comment `// Pinned off: asserts the switch-off behaviour (stage 4c, part e).`

- [ ] **Step 3: Confirm the switch is still off.**

```bash
grep -n "pub const PROFILE_SYNC" server/src/profile_sync.rs
```
Expected: `pub const PROFILE_SYNC: bool = false;`.

- [ ] **Step 4: Commit** (only if Step 2 changed anything)

```bash
git add <the files Step 2 changed>
git commit -m "test(server): the whole suite passes with one profile on, on both write paths (4c, part e, Rollout 1)

Tests that assert the switch-off behaviour are pinned off; the rest run
either way.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
```

Then stop: the controller deploys to test.brolly.cc, runs the relocation check and the live checks (Rollout 2, `yves` first), and pushes after the operator approves. Never `git push`.
