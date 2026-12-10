# Stage 4c (a): One Write Path, Steps 1–4 — Implementation Plan

<!-- doc-paths: skip -->
<!-- The plan names files it creates (the head, books, layout and relocation
     modules, the reserved-space guard, the recovery pass, the record-write
     sequence, the migrations), so not every path it cites resolves until it
     lands. -->

> **For agentic workers:** REQUIRED: Use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Bring the repo and the pod into one write: the repo head lives in the pod, every commit's announcement is accounted for and repaired, records live under `/~/at/{NSID}/{rkey}` behind a store-level guard, every pod is relocated once, and XRPC writes can run through one sequence that commits records and head in one `Pod::write` (dormant behind `ONE_WRITE_PATH = false`).

**Architecture:** Rollout steps 1–4 of the spec, one chunk each. Chunk 1 adds the pod head (`brolly_atproto::head`) and the current-head rule, and makes the old path's pod copy one write. Chunk 2 adds `#sync` as a logged kind, `atproto_dirty_repos`, `announced_rev`, `announce_in`, and the recovery pass (`server/src/recovery.rs`) with catch-up. Chunk 3 adds the store's `ReservedSpace` guard, the ATProto layout under `/~/at/`, and the one-time relocation, then switches every deployed pod over in one commit. Chunk 4 adds `server/src/record_write.rs`, the sequence, and routes XRPC through it when the switch is on. Solid writes to records (steps 5–8) are plan (b).

**Tech Stack:** Rust 2024, axum 0.8, oxigraph 0.5 / oxrdf 0.3, atrium-repo 0.1.8, sqlx 0.8 (Postgres), tokio, moka. No new dependencies.

**Spec:** `docs/specs/2026-12-09-atproto-one-write-path.md` — H0–H10, Testing, Rollout and Decisions A–L are settled; this plan follows them. Read H1, H4, H9 and H10 before Chunk 1; H0 and H2 before Chunk 3; H3 before Chunk 4. ADR 0022 is the principle. Stage 4b (`docs/plans/2026-12-01-atproto-records-as-resources.md`) is done and is the shape this plan follows.

---

## SPEC CONFLICT notes (read before starting)

None of these changes the design. Each records where the code makes the spec's literal instruction need a concrete resolution.

1. **H1's "the pod head lives outside the storage root, written with `replace_graph`".** `PodWrite::replace_graph` refuses graphs under the storage root and the metadata graph (`StoreError::UnderRoot`); `urn:brolly:atproto:repo` is neither, so it is accepted. **Resolution:** the head graph is exactly `urn:brolly:atproto:repo`; `head::write` uses `replace_graph`, and the layout mark is a triple in that same graph, so `head::write` re-asserts a mark it read (it never drops one). Task 1.1.
2. **H9's "readers use the current head" needs a pod open.** `open_repo` today reads Postgres only. **Resolution:** `open_repo` gains a `HeadSource` argument. `repo.*` readers and the write path pass `HeadSource::Current`; `sync.*` readers, `getLatestCommit`, `getRepoStatus` and `listRepos` pass (or keep) `HeadSource::Mirror` (spec H9 as revised). Task 1.2.
3. **The old path's base under `HeadSource::Current` vs `state::advance`'s compare-and-set.** `advance` compares against the mirror's `root_cid`. Before the flip the pod head is only ever written by the old path's own pod copy, after `advance`, so it is never ahead of the mirror and the two agree. After a revert (spec Rollout 1, Q6) a pod head ahead of the mirror gives 409s until the pass repairs the mirror, which the spec accepts. **Resolution:** no extra code; Task 1.2 adds a test that pins the 409.
4. **`SyncEvent` has no commit CID.** Stage 1 defined the frame without a row, and `sync_frame` takes the CAR as an argument. The `#sync` frame's `blocks` is a CAR holding the commit block, so the server must know the commit's CID. **Resolution:** `SyncEvent` gains `commit_cid: String`, and the migration stores it in `commit_cid` (the spec's relaxed check allows it). Task 2.1.
5. **`announced_rev` backfill needs each repo's DID; `atproto_repos` is keyed by `user_id`, and the base domain is not in the database.** **Resolution:** the backfill matches firehose rows by `users.did_plc` when set and otherwise by `did LIKE 'did:web:' || username || '.%'`; a repo with no match backfills to its own `rev`. Task 2.1.
6. **The recovery pass and `brolly-admin` resync share one rebuild.** Resync refuses inactive members (`ResyncError::Inactive`), and the spec says the pass, catch-up and relocation must not. **Resolution:** `resync::rebuild(pool, stores, user, base_domain, head)` does the work with no activity check; `resync::resync` is the admin-facing wrapper that keeps the refusal and calls `rebuild` with the current head. Tasks 1.3 and 2.4.
7. **"Every commit deployable" vs H0's layout move.** If `resource_iri` moves to `/~/at/` before pods are relocated, a deployed pod's records are briefly invisible over Solid; if the guard is installed before the layout moves, it guards nothing. **Resolution:** Chunk 3 lands the guard (installed nowhere), the layout module and the relocation as dormant library code first (Tasks 3.1–3.3), then one switch-over commit (Task 3.4) moves `resource_iri`, installs the guard, records the cutover, and turns on relocation in the pass, in the old path and in genesis.
8. **Testing a dormant sequence.** `ONE_WRITE_PATH` is a `const`, and a const can't be flipped per test. **Resolution:** `AppState.one_write_path: bool`, set from `record_write::ONE_WRITE_PATH` in `main.rs` and `false` in the test harness's default; `harness_with_one_write_path()` builds one with `true`. The const stays the single place production flips (Decision G). Task 4.1.
9. **Reading the pod head needs one snapshot.** `Pod::read_store()` takes a fresh Oxigraph snapshot per pattern call, and `head::read` makes one call per field, so a concurrent `replace_graph` can pair one commit's root with the next commit's rev (found in Task 1.2's review). **Resolution:** production code reads the head (and `head::relocated`) through one snapshot: `pod.read(|r| head::read(r))`, or `pod.read(|r| Ok((head::read(r)?, head::relocated(r)?)))`, or a `PodWrite` inside `Pod::write`; never `head::read(&pod.read_store())`. Where the code blocks below write `pod.read_store()` for a head read outside tests, use `pod.read` instead. Tests may keep `read_store()`.
10. **The books refuse stale events and lock the repo row first** (Task 2.2's review). `books::announce_in`, `books::sync_in` and `books::clear_dirty_in` return `Result<_, books::Error>` where `books::Error { NoRepo, Stale { .. }, BaseMismatch { .. }, Db(DbError) }` (with `From<DbError>`), not `DbError`. `NoRepo` is a member with no repo row (deleted); `Stale` is a refused rewind or fork: the books append nothing when the event's rev is at or below `announced_rev`, below the mirror's `rev`, or equal to it with another root. The books lock in one order (the `users` row FOR KEY SHARE, then the `atproto_repos` row, then the dirty row, then the log's append lock), `clear_dirty_in` included, so every order is deadlock-free against member deletion; clearing *before* the announcement is preferred, so the log append stays the transaction's last statement. Where code below maps these calls' errors, map `books::Error` (a `Stale` from the pass means another actor already announced: not a failure to retry, log it and clear); where it calls `clear_dirty_in` after the announcement, move it before.

## Choices this plan pins (the spec left them to the implementer)

| Question | Answer |
|---|---|
| The pod head's module and vocabulary | `adapters/atproto/src/head.rs`. `pub const GRAPH: &str = "urn:brolly:atproto:repo"`; predicates `https://brolly.id/ns#root`, `#rev`, `#layout` (consts `ROOT`, `REV`, `LAYOUT`); subject is the graph IRI itself; values are plain `xsd:string` literals; the layout value is `"at"`. |
| The pod head's types | `pub struct PodHead { pub root: String, pub rev: Tid, pub relocated: bool }`. `pub fn read(r: &impl PodRead) -> Result<Option<PodHead>, StoreError>` (absent when no `brolly:root`; a malformed rev is `StoreError::Invalid`). `pub fn write(w: &mut PodWrite<'_>, root: &str, rev: &Tid) -> Result<(), StoreError>` replaces root and rev and keeps a present mark. `pub fn mark_relocated(w: &mut PodWrite<'_>) -> Result<(), StoreError>`. |
| The current-head rule | `head::current(pod: Option<&PodHead>, mirror: &state::RepoState) -> Current` where `pub struct Current { pub root: String, pub rev: Tid, pub pod_behind: bool }`. The higher rev wins; an absent pod head is behind; equal revs are not behind and take the mirror's root (they are the same commit). |
| `open_repo`'s head | `enum HeadSource { Current, Mirror }` in `server/src/xrpc.rs`; `open_repo(state, user, source)`. `RepoHandle` gains `pod_behind: bool`. |
| Old path's pod copy | `ingest_written(state, user, landed) -> CopyOutcome` where `pub(crate) struct CopyOutcome { pub records: bool, pub head: bool }`. One `ingest::in_one_write` over every op; inside it, the head is written only when `head::read` equals the commit's base (`landed.prev_cid`, `landed.prev_rev`); `Landed` gains `prev_rev: Tid` (in Task 1.3, where it is first read). A copy is all-or-nothing per commit: an op that can't be copied aborts the copy rather than being skipped. |
| Genesis's pod head | `provision.rs`, right after `state::create`: `stores.pod(user_id)?.write(\|w\| head::write(w, &root, &genesis_rev))`; a failure is logged, never fatal (an absent pod head is "behind" and the pass repairs it). From Task 3.4 the same write also calls `head::mark_relocated` and then sets `relocated_at`. |
| The books' migration | `migrations/20261209000001_atproto_books.sql`: `#sync` kind and checks; `atproto_dirty_repos`; `atproto_repos.announced_rev TEXT COLLATE "C" NOT NULL` (backfilled), `relocated_at TIMESTAMPTZ`, `relocation_attempted_at TIMESTAMPTZ`; dirty rows where `announced_rev < rev`. |
| The books' module | `adapters/atproto/src/books.rs`: `mark_dirty(pool, user_id)`, `clear_dirty(pool, user_id)`, `clear_dirty_in(tx, user_id)`, `dirty(pool, limit) -> Vec<Uuid>` (oldest `marked_at` first), `pub enum Announced { Commit(CommitEvent), Sync(SyncEvent) }`, `announce_in(tx, user_id, base_rev: &Tid, commit: &NewCommit<'_>) -> Result<Announced, DbError>`, `sync_in(tx, user_id, did, head_root, head_rev) -> Result<SyncEvent, DbError>`. `announce_in` and `sync_in` both upsert the mirror forward-only and set `announced_rev`. |
| `RepoState` | gains `announced_rev: Tid` (Task 2.2); `state::create` sets the column to the genesis rev from Task 2.1, because the migration makes it `NOT NULL`. |
| `record_in` | `firehose::record_in(tx: &mut sqlx::Transaction<'_, Postgres>, commit) -> Result<CommitEvent, DbError>`; `record` becomes the wrapper that opens a transaction. `firehose::record_sync_in(tx, did, commit_cid, rev) -> Result<SyncEvent, DbError>`. Both `pg_notify` inside the transaction, as `record` does today. |
| The pass | `server/src/recovery.rs`: `pub async fn pass(state: &AppState) -> PassReport`, `pub fn spawn(state: AppState)` (first run immediately, then every 60 s, `tokio::time::interval` with `MissedTickBehavior::Delay`). Spawned in `main.rs` after `TcpListener::bind` and before `axum::serve`. Per tick: up to 100 dirty members, then (from Task 3.4) up to 20 unrelocated ones. |
| Catch-up | Before Task 3.4: `resync::rebuild` against the mirror's head (old location). From Task 3.4: the pass relocates an unrelocated pod instead, and catches up a relocated one at `/~/at/` with `resync::rebuild`. |
| The guard | `store/src/reserved.rs`: `pub enum Class { Open, Collection, Reserved, Malformed }`, `pub trait ReservedSpace: Send + Sync { fn classify(&self, root: &str, resource: &str) -> Class; }`. `StoreManager::with_reserved(self, Arc<dyn ReservedSpace>) -> Self`; each `Pod` holds `Option<Arc<dyn ReservedSpace>>`; `Pod::classify(&self, resource) -> Result<Class, StoreError>` (`Open` when no guard). New `StoreError` variants: `Reserved`, `Malformed(String)`, `NoGuard`. `PodWrite::put_record(resource, &[Quad])`, `PodWrite::remove_record(resource)`. Crate-private `put_unguarded`/`append_unguarded` for `upgrade.rs`. |
| The layout | `adapters/atproto/src/layout.rs`: `pub const AT: &str = "at/"`, `pub fn at_container(root) -> String`, `pub fn collection_container(root, nsid) -> String`, `pub struct AtLayout;` implementing `ReservedSpace`, `pub fn at_acl(at_container, webid) -> Vec<Quad>` (owner RWC + public Read, `accessTo` only). |
| Relocation | `adapters/atproto/src/relocate.rs`: `pub fn relocate(pod: &Pod, root: &str, webid: &str, records: &[RepoRecord], head: &Current, cutover_ms: i64) -> Result<Relocated, RelocateError>` (synchronous, chunks of 500, stops before the mark on any failure, `Relocated::AlreadyMarked` when the mark is present) and `pub async fn run(pool, stores, user, base_domain, cutover_ms) -> Result<Relocated, RelocateError>` (sets `relocation_attempted_at`, walks the MST, `spawn_blocking`s `relocate`, sets `relocated_at`). The caller holds the member lock. |
| The cutover | `atproto_layout (singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton), cutover_ms BIGINT NOT NULL)`, created by `migrations/20261209000002_atproto_layout.sql` empty; `layout::cutover(pool, now_ms) -> Result<i64, DbError>` inserts `now_ms` if absent and returns the stored value; called once in `main.rs` before serving, from the app host's clock; held in `AppState.layout_cutover_ms: i64`. Comparisons keep a resource when `modified` is within 60 000 ms of it. |
| The sequence | `server/src/record_write.rs`: `pub const ONE_WRITE_PATH: bool = false;`. The core is `run(state, user, Batch) -> Result<Written, Refused>` with typed refusals, so plan (b) can add a Solid entry that maps `Refused` to LDP statuses. The XRPC entry is `pub async fn write(state: &AppState, user: &User, writes: Vec<PlannedWrite>, swap_commit: Option<String>) -> Result<Written, Response>`, with `pub struct Written { pub applied: Applied, pub prev_cid: String }`. `commit_write` returns `Applied` on both paths and `write_response` takes `&Applied`. `xrpc::commit_write` calls `write` when `state.one_write_path`. |
| The dirty mark on the old path | Inside `perform_write`, just before `state::advance`, so writes the gate or `repo::apply` refuses leave no row. A write refused after the mark (lost races, a failed advance) leaves its row for the pass. |
| Forcing `HeadMoved` in tests | `record_write::seam::before_pod_write(member, times, hook)`, behind a `test-hooks` feature that only `brolly-server`'s dev-dependency on itself enables (as `brolly-store` does with `test-fixtures`). Not in release builds. |
| Running the suite on the new path | `BROLLY_TEST_ONE_WRITE_PATH=1` makes every test harness's `AppState` use the sequence (`brolly_test_support::one_write_path()`). |

## House rules that bite here

- Library crates deny `unwrap`/`expect`/`panic`/`println!` by workspace clippy lints. Integration test files carry `#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]` at the top; a library crate's in-file `mod tests` is covered by the crate-level `#![cfg_attr(test, allow(…))]` already in each `lib.rs` — do not add a second attribute. `server/src/bin/admin.rs` alone allows `print_stdout`/`print_stderr`.
- Trunk-based: commit straight to `main`, **push after every commit** (`git push`), every commit green and deployable. No branches, no PRs.
- Pre-commit (lefthook) runs `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `./tools/check-doc-paths.sh`. Run them yourself before `git commit`:
  `cargo fmt --all && cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings > /tmp/clippy.log 2>&1; echo clippy=$?; ./tools/check-doc-paths.sh; echo docpaths=$?`
- **Database tests need OrbStack's socket.** Prefix every `cargo test` that touches Postgres (anything in `server/tests/`, and the atproto crate's database tests) with `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock`. Run the full suite with `--no-fail-fast`. Known flakes, not regressions: `connect to test postgres: PoolTimedOut` in a random test, and `store/tests/blobs.rs::blob_bytes_count_towards_the_pod_quota`. Re-run the single test before treating either as real.
- Gate shell chains on cargo's own exit status: `cargo test … > /tmp/x.log 2>&1; echo exit=$?`, never `cargo test … | grep …` as a pass/fail signal.
- The full suite, used at the end of every task: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test --workspace --no-fail-fast > /tmp/full.log 2>&1; echo exit=$?; grep -E "^test .* FAILED" /tmp/full.log | sort -u` — expect `exit=0` and no `FAILED` lines (flakes aside, each re-run alone). It takes 10–15 minutes; run it in the background.
- Migrations are forward-only and run at startup (`sqlx::migrate!`); a migration that fails stops the server, so test each against a database that holds rows (the integration harness migrates a fresh database; Task 2.1 adds a migration test that seeds rows first).
- Stage only the files each task names. Never `git add -A` / `git add .`.
- Commit messages: a conventional prefix, a body that says why, and the trailer `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Never kill processes you did not start (in particular, never touch the user's browser).

**Message shapes (used throughout):**

| Where | Status / error | Message |
|---|---|---|
| Dirty mark fails | 503 `InternalServerError` (XRPC) | `the write could not be recorded; try again` |
| Relocation fails | 503 | `this repository is being moved; try again shortly` |
| Solid write to a `Reserved` path, switch off | 409 | `records under /~/at/ are written over XRPC for now` |
| `Malformed` path under `/~/at/` | 422 | `{path} is not a place in the ATProto namespace: /~/at/ holds collections named by NSIDs, and records named by record keys` |
| `HeadMoved` three times | 409 `ConcurrentWrite` | (unchanged) |

---

## Chunk 1: The head in the pod (Rollout 1; H1, H9)

Ends with: every pod write that the old path makes for a commit is one `Pod::write`, holding the ops' records and (only from the commit's base) the pod head `urn:brolly:atproto:repo`; genesis and resync write the pod head; `repo.*` readers and every write's base use the current head (the higher of the pod head and the mirror), and `sync.*` readers stay on the mirror. No layout mark is written anywhere yet. Nothing about where records live changes.

> **Note for the plan owner:**
> 1. **`Landed.prev_rev` lands in Task 1.3, not 1.2.** Nothing reads it until the pod copy compares against the base, and an unread field in a private struct is `dead_code`, which `clippy -D warnings` refuses. Task 1.2 only adds `HeadSource` and `RepoHandle.pod_behind` (which `perform_write` reads, in a `debug!` line).
> 2. **`resync::rebuild`'s `pool` is unused in Chunk 1.** The head is passed in, so nothing in the rebuild reads Postgres. The parameter is kept, as `_pool`, to match the pinned signature that Chunks 2 and 3 call. Drop it if no later task needs it.
> 3. **Deployed pods have no pod head until Chunk 2's pass or a resync.** The old path writes the head only when the pod head equals the commit's base (H4). An absent head never equals the base, so a pod from before this chunk stays headless through any number of writes. That's harmless: an absent head is "behind", so `current` answers the mirror everywhere. `brolly-admin atproto resync` (server stopped) writes it. Chunk 2's catch-up writes it for dirty members.
> 4. **The old path's pod copy becomes all-or-nothing per commit** (Rollout 1: "one `Pod::write` for all of a commit's ops plus the head"). Today one op's failure is logged and the batch's other ops still land. From Task 1.3, one failure leaves every op of that commit out of the pod (logged), and resync or catch-up repairs it. A create or update with no committed record, and a path that isn't `collection/rkey`, can't happen (the `PlannedWrite` constructors rule them out). They abort the copy rather than being skipped, so the head never claims an op that didn't land.
> 5. **A pod that can't be opened, or a pod head that doesn't parse, is a 500 on `repo.*` readers and on writes.** It doesn't fall back to the mirror. A write must not base itself on a head it couldn't read, and the readers share `open_repo`. `describeRepo` used to turn *any* `open_repo` failure into an empty description. It now does that only for a 404 (no repo yet) and passes other failures through.
> 6. **`head::LAYOUT` is the IRI `vocab::BROLLY_LAYOUT`**, which the store upgrade also uses for its own mark. The two don't collide: the upgrade reads only subject and graph `urn:brolly:resources`, and the head's subject and graph are `urn:brolly:atproto:repo`. An unrecognised layout value in the head graph is `StoreError::Invalid`, the same "a newer server wrote this" rule `upgrade.rs` applies.
> 7. **`head.rs`'s unit tests build `state::RepoState { root_cid, rev }` literally.** Task 2.2 adds `announced_rev` to `RepoState` and must add it to the `mirror` helper in `adapters/atproto/src/head.rs`'s `mod tests`. Nothing else in this chunk constructs a `RepoState`.
> 8. **`server/src/bin/admin.rs` doesn't change.** `resync::resync` keeps its signature and its refusal, and the CLI's output format is the same. A failed head write shows up as one more failure line, naming `urn:brolly:atproto:repo`.
> 9. **`rebuild` runs `reconcile` in `spawn_blocking` from the start** (H4's Cost), so Chunk 2's pass can call it from the runtime as it is.

### Task 1.1: The pod head (`brolly_atproto::head`)

**Files:**
- Create: `adapters/atproto/src/head.rs`
- Modify: `adapters/atproto/src/lib.rs` (`pub mod head;`)

- [ ] **Step 1: Write the failing unit tests**

Add `pub mod head;` to `adapters/atproto/src/lib.rs`, between `pub mod firehose;` and `pub mod identity;`.

Create `adapters/atproto/src/head.rs` holding only this test module for now:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use brolly_store::StoreManager;
    use brolly_store::resources::{Content, Pod};

    const STORAGE: &str = "https://alice.brolly.test/~/";
    const A: &str = "3kaaaaaaaaaaa";
    const B: &str = "3kbbbbbbbbbbb";
    const C: &str = "3kccccccccccc";

    /// A pod with a storage root, so "outside the root" means something.
    fn pod() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(STORAGE)).unwrap();
        (dir, pod)
    }

    fn tid(text: &str) -> Tid {
        Tid::new(text.to_string()).unwrap()
    }

    fn mirror(root: &str, rev: &str) -> RepoState {
        RepoState {
            root_cid: root.to_string(),
            rev: tid(rev),
        }
    }

    fn pod_head(root: &str, rev: &str) -> PodHead {
        PodHead {
            root: root.to_string(),
            rev: tid(rev),
            relocated: false,
        }
    }

    /// How many statements the head graph holds.
    fn statements(pod: &Pod) -> usize {
        pod.read_store()
            .quads_for_pattern(
                None,
                None,
                None,
                Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(GRAPH))),
            )
            .count()
    }

    #[test]
    fn a_pod_with_no_head_reads_none() {
        let (_dir, pod) = pod();
        assert_eq!(read(&pod.read_store()).unwrap(), None);
    }

    #[test]
    fn the_head_round_trips_and_a_second_write_replaces_it() {
        let (_dir, pod) = pod();
        pod.write(|w| write(w, "bafyone", &tid(A))).unwrap();
        assert_eq!(
            read(&pod.read_store()).unwrap(),
            Some(pod_head("bafyone", A))
        );
        pod.write(|w| write(w, "bafytwo", &tid(B))).unwrap();
        assert_eq!(
            read(&pod.read_store()).unwrap(),
            Some(pod_head("bafytwo", B))
        );
        assert_eq!(statements(&pod), 2, "one root and one rev: replaced, not added to");
    }

    #[test]
    fn the_head_commits_in_the_same_write_as_a_record_or_not_at_all() {
        // H1: the head lives in the pod so that it commits atomically with
        // the record resources (Decision A).
        let (_dir, pod) = pod();
        let doc = format!("{STORAGE}doc");
        pod.write(|w| {
            w.put(&doc, Content::Rdf(&[]))?;
            write(w, "bafyone", &tid(A))
        })
        .unwrap();
        assert!(pod.read_store().meta(&doc).unwrap().is_some());
        assert_eq!(
            read(&pod.read_store()).unwrap().map(|head| head.root),
            Some("bafyone".to_string())
        );

        let other = format!("{STORAGE}other");
        let refused = crate::ingest::in_one_write(&pod, |w| {
            w.put(&other, Content::Rdf(&[]))?;
            write(w, "bafytwo", &tid(B))?;
            Err::<(), _>(crate::ingest::IngestError::NoType)
        });
        assert!(refused.is_err());
        assert_eq!(
            read(&pod.read_store()).unwrap().map(|head| head.root),
            Some("bafyone".to_string()),
            "a refused write moves no head"
        );
        assert_eq!(pod.read_store().meta(&other).unwrap(), None);
    }

    #[test]
    fn moving_the_head_keeps_the_layout_mark() {
        // Only a complete relocation writes the mark (H10); nothing that
        // moves the head may drop it.
        let (_dir, pod) = pod();
        pod.write(|w| write(w, "bafyone", &tid(A))).unwrap();
        pod.write(mark_relocated).unwrap();
        pod.write(|w| write(w, "bafytwo", &tid(B))).unwrap();
        assert_eq!(
            read(&pod.read_store()).unwrap(),
            Some(PodHead {
                relocated: true,
                ..pod_head("bafytwo", B)
            })
        );
        pod.write(mark_relocated).unwrap();
        assert_eq!(statements(&pod), 3, "marking twice is one mark");
    }

    #[test]
    fn a_head_that_does_not_parse_is_invalid_not_absent() {
        // Absent means "behind every mirror", which a reader then acts on.
        // A broken head must not read as that.
        for (rev, layout) in [
            (Some("not-a-tid"), None),
            (None, None),
            (Some(A), Some("elsewhere")),
        ] {
            let (_dir, pod) = pod();
            let mut quads = vec![statement(ROOT, "bafyone")];
            if let Some(rev) = rev {
                quads.push(statement(REV, rev));
            }
            if let Some(layout) = layout {
                quads.push(statement(LAYOUT, layout));
            }
            pod.write(|w| w.replace_graph(GRAPH, &quads)).unwrap();
            assert!(
                matches!(read(&pod.read_store()), Err(StoreError::Invalid(_))),
                "{rev:?} {layout:?}"
            );
        }
    }

    #[test]
    fn the_current_head_is_the_higher_rev_and_an_absent_pod_head_is_behind() {
        let at_b = mirror("bafymirror", B);
        assert_eq!(
            current(Some(&pod_head("bafypod", C)), &at_b),
            Current {
                root: "bafypod".into(),
                rev: tid(C),
                pod_behind: false,
            },
            "the pod ahead"
        );
        assert_eq!(
            current(Some(&pod_head("bafypod", A)), &at_b),
            Current {
                root: "bafymirror".into(),
                rev: tid(B),
                pod_behind: true,
            },
            "the mirror ahead"
        );
        assert_eq!(
            current(None, &at_b),
            Current {
                root: "bafymirror".into(),
                rev: tid(B),
                pod_behind: true,
            },
            "no pod head"
        );
        assert_eq!(
            current(Some(&pod_head("bafymirror", B)), &at_b),
            Current {
                root: "bafymirror".into(),
                rev: tid(B),
                pod_behind: false,
            },
            "equal revs: one commit, not behind"
        );
    }
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p brolly-atproto --lib head:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | sort -u | head`
Expected: `exit=101`, with compile errors such as `cannot find type \`PodHead\` in this scope`, `cannot find function \`read\``, and `cannot find value \`GRAPH\``.

- [ ] **Step 3: Implement**

Put this above the `mod tests` block in `adapters/atproto/src/head.rs`:

```rust
//! The repo head, in the pod (stage 4c, H1).
//!
//! A member's repo head (the root CID and rev of their latest signed commit)
//! is protocol state outside the storage root: the named graph [`GRAPH`],
//! written with `PodWrite::replace_graph`, so it commits in the same
//! Oxigraph transaction as the record resources it describes. Only there can
//! the head commit atomically with the records (Decision A).
//!
//! ```text
//! <urn:brolly:atproto:repo> brolly:root "bafyrei…" ;
//!                           brolly:rev "3mx7jkbynlu22" ;
//!                           brolly:layout "at" .
//! ```
//!
//! `brolly:layout "at"` records that H10's relocation has run for this pod.
//! Only a complete relocation writes it ([`mark_relocated`]), and [`write`]
//! keeps a mark it finds, so moving the head never drops it.
//!
//! `atproto_repos` (`crate::state`) stays as the **mirror**: an index,
//! rebuildable. [`current`] is the rule every reader and writer applies to
//! the two (H1, H9).

use atrium_api::types::string::Tid;
use brolly_domain::vocab;
use brolly_store::StoreError;
use brolly_store::resources::{PodRead, PodWrite};
use oxigraph::model::{
    GraphNameRef, Literal, NamedNode, NamedNodeRef, NamedOrBlankNodeRef, Quad, Term,
};

use crate::state::RepoState;

/// The graph holding the pod head; also the subject of its statements. Not
/// an `https` IRI, so no LDP path names it, and outside every storage root,
/// so `replace_graph` accepts it. It is in the export, which writes every
/// graph (`server/src/account.rs`).
pub const GRAPH: &str = "urn:brolly:atproto:repo";
/// The head commit's CID.
pub const ROOT: &str = "https://brolly.id/ns#root";
/// The head commit's rev, a TID.
pub const REV: &str = "https://brolly.id/ns#rev";
/// The ATProto layout mark. The same IRI the store's upgrade uses for its
/// own mark, which lives on another subject in another graph
/// (`urn:brolly:resources`), so the two never meet.
pub const LAYOUT: &str = vocab::BROLLY_LAYOUT;
/// The one layout value: records live under `/~/at/` (H0, H10).
pub const LAYOUT_AT: &str = "at";

/// The head as the pod holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodHead {
    pub root: String,
    pub rev: Tid,
    /// `brolly:layout "at"` is present: H10's relocation has completed.
    pub relocated: bool,
}

/// The current head (H1): whichever of the pod head and the mirror has the
/// higher rev. `pod_behind` is true when the pod head is absent or older
/// than the mirror, which only an old-path pod copy that failed (or a pod
/// from before this part) leaves, and catch-up repairs (H10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Current {
    pub root: String,
    pub rev: Tid,
    pub pod_behind: bool,
}

/// One statement in the head graph, about the graph itself, with a plain
/// string value.
fn statement(predicate: &str, value: &str) -> Quad {
    let graph = NamedNode::new_unchecked(GRAPH);
    Quad::new(
        graph.clone(),
        NamedNode::new_unchecked(predicate),
        Literal::new_simple_literal(value),
        graph,
    )
}

/// The value of `predicate` in the head graph, if it has one.
fn value(r: &impl PodRead, predicate: &str) -> Result<Option<String>, StoreError> {
    let graph = NamedNodeRef::new_unchecked(GRAPH);
    let first = r
        .quads_for_pattern(
            Some(NamedOrBlankNodeRef::NamedNode(graph)),
            Some(NamedNodeRef::new_unchecked(predicate)),
            None,
            Some(GraphNameRef::NamedNode(graph)),
        )
        .next()
        .transpose()?;
    match first.map(|quad| quad.object) {
        None => Ok(None),
        Some(Term::Literal(literal)) => Ok(Some(literal.value().to_string())),
        Some(other) => Err(StoreError::Invalid(format!(
            "the pod head's <{predicate}> is {other}, not a literal"
        ))),
    }
}

/// Whether the layout mark is present. A value this server doesn't know is
/// an error, not "unrelocated": a newer server wrote it.
fn relocated(r: &impl PodRead) -> Result<bool, StoreError> {
    match value(r, LAYOUT)?.as_deref() {
        None => Ok(false),
        Some(LAYOUT_AT) => Ok(true),
        Some(other) => Err(StoreError::Invalid(format!(
            "the pod's ATProto layout is {other:?}, which this server doesn't know"
        ))),
    }
}

/// The pod head, or `None` when the pod has none (no `brolly:root`). A head
/// with a root and no rev, a rev that isn't a TID, or an unknown layout is
/// `StoreError::Invalid`: "absent" means "behind every mirror", and a broken
/// head must not read as that.
pub fn read(r: &impl PodRead) -> Result<Option<PodHead>, StoreError> {
    let Some(root) = value(r, ROOT)? else {
        return Ok(None);
    };
    let Some(rev) = value(r, REV)? else {
        return Err(StoreError::Invalid(format!(
            "the pod head names root {root} and no rev"
        )));
    };
    let rev = Tid::new(rev.clone()).map_err(|e| {
        StoreError::Invalid(format!("the pod head's rev {rev} is not a TID: {e}"))
    })?;
    Ok(Some(PodHead {
        root,
        rev,
        relocated: relocated(r)?,
    }))
}

/// Move the pod head to `root` at `rev`, inside the caller's write. Replaces
/// the root and the rev, and keeps a layout mark it finds (it never adds
/// one: only [`mark_relocated`] does).
pub fn write(w: &mut PodWrite<'_>, root: &str, rev: &Tid) -> Result<(), StoreError> {
    let mut quads = vec![statement(ROOT, root), statement(REV, rev.as_str())];
    if relocated(&*w)? {
        quads.push(statement(LAYOUT, LAYOUT_AT));
    }
    w.replace_graph(GRAPH, &quads)
}

/// Write the layout mark (H10 step 4). Idempotent: a graph holds a statement
/// once.
pub fn mark_relocated(w: &mut PodWrite<'_>) -> Result<(), StoreError> {
    w.insert(&[statement(LAYOUT, LAYOUT_AT)])
}

/// The current-head rule (H1): the higher rev wins; an absent pod head is
/// behind; equal revs are the same commit, so they take the mirror's root
/// and are not behind. TIDs order as their text does (`crate::tid`).
pub fn current(pod: Option<&PodHead>, mirror: &RepoState) -> Current {
    match pod {
        Some(head) if head.rev.as_str() > mirror.rev.as_str() => Current {
            root: head.root.clone(),
            rev: head.rev.clone(),
            pod_behind: false,
        },
        Some(head) if head.rev == mirror.rev => Current {
            root: mirror.root_cid.clone(),
            rev: mirror.rev.clone(),
            pod_behind: false,
        },
        _ => Current {
            root: mirror.root_cid.clone(),
            rev: mirror.rev.clone(),
            pod_behind: true,
        },
    }
}
```

- [ ] **Step 4: Run them to verify they pass**

Run: `cargo test -p brolly-atproto --lib head:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |test result" /tmp/t.log`
Expected: `exit=0`, all six `head::tests::…` tests `ok`.

Run: `cargo test -p brolly-atproto --lib > /tmp/t.log 2>&1; echo exit=$?; grep -E "test result" /tmp/t.log`
Expected: `exit=0`.

- [ ] **Step 5: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Nothing calls `head` yet, so the suite is unchanged. Then:

```bash
git add adapters/atproto/src/head.rs adapters/atproto/src/lib.rs
git commit -m "feat(atproto): the repo head in the pod (stage 4c, H1)

The head is about to commit in the same Oxigraph transaction as the
records it describes, so it needs a home in the pod: the graph
urn:brolly:atproto:repo, outside every storage root, holding brolly:root,
brolly:rev and (after a complete relocation) brolly:layout \"at\".
head::write replaces root and rev and keeps a mark it finds;
mark_relocated is the only thing that adds one. head::current is the rule
readers and writers will apply: the higher rev of the pod head and the
atproto_repos mirror, with an absent pod head counted as behind. Nothing
calls it yet.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

### Task 1.2: Readers and writes open the current head (H9)

**Files:**
- Modify: `server/src/xrpc.rs` (`HeadSource`, `RepoHandle.pod_behind`, `open_repo`, its eight callers, `describe_repo`'s error arm)
- Test: `server/tests/xrpc.rs`

Callers of `open_repo` (verified, `server/src/xrpc.rs`): `get_record` (~668), `get_repo` (~869), `list_records` (~929), `describe_repo` (~1001), `get_blocks` (~1060), `sync_get_record` (~1113), `get_latest_commit` (~1157), `perform_write` (~1341). `get_repo_status` and `list_repos` never call it: they read `state::load` and `atproto_repos` directly, so they are already on the mirror and stay unchanged (H9). Until Task 1.3 nothing writes a pod head outside these tests, so every other test still reads the mirror (an absent pod head is behind).

- [ ] **Step 1: Write the failing integration tests**

Append to `server/tests/xrpc.rs`:

```rust
// --- stage 4c, H1 and H9: the head in the pod ---------------------------------

/// A member's pod head, read as the readers read it.
fn pod_head(h: &Harness, user_id: uuid::Uuid) -> Option<brolly_atproto::head::PodHead> {
    let pod = h.stores.pod(user_id).unwrap();
    brolly_atproto::head::read(&pod.read_store()).unwrap()
}

/// A member's mirror row.
async fn mirror(h: &Harness, user_id: uuid::Uuid) -> brolly_atproto::state::RepoState {
    brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap()
}

/// Commit `writes` on the current head and move **only the pod head** to
/// the commit: no mirror, no firehose, no record resources. That's what a
/// write leaves when its pod write committed and its announcement (which
/// upserts the mirror) didn't (stage 4c, H4), the state a revert of the
/// switch can meet (Rollout 1). Returns the commit's CID and rev.
async fn a_commit_in_the_pod_only(
    h: &Harness,
    user_id: uuid::Uuid,
    writes: Vec<brolly_atproto::repo::PlannedWrite>,
) -> (String, brolly_atproto::tid::Tid) {
    let base = brolly_atproto::head::current(
        pod_head(h, user_id).as_ref(),
        &mirror(h, user_id).await,
    );
    let (private, _) = db::load_key(&h.db.pool, user_id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .unwrap()
        .unwrap();
    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let applied =
        brolly_atproto::repo::apply(blocks, base.root.parse().unwrap(), &key, writes, &base.rev)
            .await
            .unwrap();
    let commit = applied.commit.to_string();
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| brolly_atproto::head::write(w, &commit, &applied.rev))
        .unwrap();
    (commit, applied.rev)
}

/// A create of a `com.example.thing` record at `rkey`.
fn a_thing(rkey: &str) -> brolly_atproto::repo::PlannedWrite {
    brolly_atproto::repo::PlannedWrite::create(
        "com.example.thing",
        Some(rkey),
        &json!({"$type": "com.example.thing", "x": 1}),
        brolly_atproto::record::Validate::Optimistic,
    )
    .unwrap()
}

/// The roots a CAR's header names, after an independent reader accepts it.
fn car_roots(r: &Reply) -> Vec<String> {
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    let (_, header) = rs_car_sync::car_read_all(&mut std::io::Cursor::new(&r.body), true)
        .expect("an independent reader must accept the CAR");
    header.roots.iter().map(ToString::to_string).collect()
}

#[tokio::test]
async fn repo_readers_follow_a_pod_head_ahead_of_the_mirror_and_sync_readers_do_not() {
    // Stage 4c, H9. A client reading back its own write must not see the
    // mirror's lag. Relays and AppViews read the mirror, which names a valid
    // signed commit, just an older one, and never open the pod.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    write_post(&h, &cookie, POST, FIVE[0], "in the mirror").await;
    let behind = mirror(&h, user_id).await;
    let (ahead, _) = a_commit_in_the_pod_only(&h, user_id, vec![a_thing(FIVE[1])]).await;
    assert_ne!(ahead, behind.root_cid);

    // repo.*: the current head, which is the pod's.
    let r = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=com.example.thing&rkey={}",
            FIVE[1]
        ),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "getRecord: {}", r.text());
    assert_eq!(r.json()["value"]["x"], 1);
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.repo.listRecords?repo=alice.{BASE}&collection=com.example.thing"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "listRecords: {}", r.text());
    assert_eq!(rkeys_of(&r.json()), vec![FIVE[1].to_string()]);
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.repo.describeRepo?repo=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "describeRepo: {}", r.text());
    assert_eq!(r.json()["collections"], json!([POST, "com.example.thing"]));

    // sync.* and the head readers: the mirror.
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getLatestCommit?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(r.json()["cid"], behind.root_cid.as_str());
    assert_eq!(r.json()["rev"], behind.rev.as_str());
    let r = get(
        &h,
        &format!("/xrpc/com.atproto.sync.getRepoStatus?did=alice.{BASE}"),
    )
    .await;
    assert_eq!(r.json()["rev"], behind.rev.as_str(), "{}", r.text());
    for uri in [
        format!("/xrpc/com.atproto.sync.getRepo?did=alice.{BASE}"),
        format!(
            "/xrpc/com.atproto.sync.getRecord?did=alice.{BASE}&collection=com.example.thing&rkey={}",
            FIVE[1]
        ),
        format!(
            "/xrpc/com.atproto.sync.getBlocks?did=alice.{BASE}&cids={}",
            behind.root_cid
        ),
    ] {
        let r = get(&h, &uri).await;
        assert_eq!(car_roots(&r), vec![behind.root_cid.clone()], "{uri}");
    }
}

#[tokio::test]
async fn a_pod_head_ahead_of_the_mirror_refuses_old_path_writes_until_the_mirror_catches_up() {
    // Stage 4c, Rollout 1 (SPEC CONFLICT 3). The old path bases its write on
    // the current head, so it can never fork the repo from a pod head that
    // is ahead. Its compare-and-set against the lagging mirror answers 409
    // until the mirror is repaired.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    write_post(&h, &cookie, POST, FIVE[0], "first").await;
    let behind = mirror(&h, user_id).await;
    let (ahead, ahead_rev) = a_commit_in_the_pod_only(&h, user_id, vec![a_thing(FIVE[1])]).await;
    let announced = commits(&h.db.pool).await.len();

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": FIVE[2], "record": post("refused")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(r.json()["error"], "ConcurrentWrite");
    assert_eq!(mirror(&h, user_id).await, behind, "the mirror did not move");
    assert_eq!(commits(&h.db.pool).await.len(), announced, "nothing announced");
    assert_eq!(
        pod_head(&h, user_id).map(|head| head.root),
        Some(ahead.clone())
    );

    // The pass's repair, by hand: the mirror moves forward to the pod head.
    brolly_atproto::state::advance(&h.db.pool, user_id, &behind.root_cid, &ahead, &ahead_rev)
        .await
        .unwrap();
    write_post(&h, &cookie, POST, FIVE[2], "lands").await;
    let events = commits(&h.db.pool).await;
    let last = events.last().unwrap();
    assert_eq!(
        last.prev_cid.as_deref(),
        Some(ahead.as_str()),
        "built on the pod head, not a fork from the mirror"
    );
    assert_eq!(last.since_rev.as_ref(), Some(&ahead_rev));
    assert_eq!(record_value(&h, "com.example.thing", FIVE[1]).await["x"], 1);
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc pod_head_ahead > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |panicked|left:|right:" /tmp/t.log | head -20`
Expected: `exit=101`, with both tests failing:
- `repo_readers_follow_…`: `getRecord: {"error":"RecordNotFound","message":"no such record"}`. `left: 404`, `right: 200`, because the reader opened the mirror.
- `a_pod_head_ahead_…`: `left: 200`, `right: 409`. The write was based on the mirror and forked the repo from the pod head.

- [ ] **Step 3: Implement**

In `server/src/xrpc.rs`:

1. Change the import `use brolly_atproto::{ingest, legacy, repo, service_auth, state};` to:

```rust
use brolly_atproto::{head, ingest, legacy, repo, service_auth, state};
```

2. Replace `struct RepoHandle { … }` (~571) with:

```rust
/// A member's repo, its blocks, and its signing key.
struct RepoHandle {
    user: User,
    blocks_for: std::sync::Arc<brolly_store::StoreManager>,
    /// The head this handle was opened at: the current head or the mirror,
    /// as the caller asked (stage 4c, H9).
    root: atrium_repo::Cid,
    /// That head's rev: the floor the new commit's rev must clear, and half
    /// of what the compare-and-set checks (1, C).
    rev: Tid,
    /// The pod head is absent or older than the mirror (stage 4c, H1). Only
    /// a handle opened at [`HeadSource::Current`] reads the pod, so a mirror
    /// handle always says `false`.
    pod_behind: bool,
}
```

3. Replace `async fn open_repo(state: &AppState, user: User) -> Result<RepoHandle, Response> { … }` (~607) with:

```rust
/// Which head a reader or a writer opens the repo at (stage 4c, H9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadSource {
    /// The current head: whichever of the pod head and the mirror has the
    /// higher rev (H1). Used by the `repo.*` readers, so a client reads back
    /// its own write, and by every write's base, so no write can fork the
    /// repo from a pod head that is ahead (Rollout 1).
    Current,
    /// The mirror alone, `atproto_repos`. Used by the `sync.*` readers that
    /// relays and AppViews hit, which then never open the member's pod. It
    /// lags the pod only inside H4's window, and what it names is a valid
    /// signed commit whose blocks exist, so a lagging answer is old, never
    /// wrong.
    Mirror,
}

/// Open a member's repo at the head `source` names. No repo is a 404. A pod
/// that can't be opened, or a pod head that doesn't parse, is a 500 rather
/// than a fallback to the mirror: a write must never base itself on a head
/// it couldn't read.
async fn open_repo(
    state: &AppState,
    user: User,
    source: HeadSource,
) -> Result<RepoHandle, Response> {
    let Ok(Some(mirror)) = state::load(&state.pool, user.id).await else {
        return Err(not_found("this repository does not exist"));
    };
    let at = match source {
        HeadSource::Mirror => head::Current {
            root: mirror.root_cid,
            rev: mirror.rev,
            pod_behind: false,
        },
        HeadSource::Current => {
            let pod_head = state
                .stores
                .pod(user.id)
                .and_then(|pod| head::read(&pod.read_store()));
            match pod_head {
                Ok(pod_head) => head::current(pod_head.as_ref(), &mirror),
                Err(e) => {
                    tracing::error!(error = %e, user = %user.id, "the pod head could not be read");
                    return Err(storage_unavailable());
                }
            }
        }
    };
    let Ok(root) = at.root.parse() else {
        return Err(xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the stored repo root is unreadable",
        ));
    };
    Ok(RepoHandle {
        user,
        blocks_for: std::sync::Arc::clone(&state.stores),
        root,
        rev: at.rev,
        pod_behind: at.pod_behind,
    })
}
```

4. Pass the source at every caller:
   - `get_record`, `list_records`: `open_repo(&state, user, HeadSource::Current)`.
   - `describe_repo`: `match open_repo(&state, user, HeadSource::Current).await {`.
   - `get_repo`, `get_blocks`, `sync_get_record`, `get_latest_commit`: `open_repo(&state, user, HeadSource::Mirror)`.
   - `perform_write`: `open_repo(state, user.clone(), HeadSource::Current)`.

5. In `describe_repo`, replace the last arm of the `collections` match:

```rust
        // A member with no repo yet: the honest description is the empty one,
        // not a 404 — the member resolves, and their repo simply holds nothing.
        Err(_) => Vec::new(),
```

with:

```rust
        // A member with no repo yet: the honest description is the empty one,
        // not a 404 — the member resolves, and their repo simply holds nothing.
        Err(response) if response.status() == StatusCode::NOT_FOUND => Vec::new(),
        // The pod head could not be read (stage 4c, H9): a fault to surface,
        // not an empty repo to describe.
        Err(response) => return response,
```

6. In `get_latest_commit`, change the doc comment's second line from `/// and rev, straight off the state row — the table's whole job.` to:

```rust
/// and rev, off the mirror (stage 4c, H9): relays poll it, and it never
/// opens the pod.
```

7. In `perform_write`, directly after the `let handle = match open_repo(…) { … };` statement, add:

```rust
        if handle.pod_behind {
            tracing::debug!(
                user = %user.id,
                "the pod head is behind its mirror (or absent); catch-up brings it up"
            );
        }
```

- [ ] **Step 4: Run them to verify they pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t.log`
Expected: `exit=0`, no `FAILED`.

- [ ] **Step 5: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Then:

```bash
git add server/src/xrpc.rs server/tests/xrpc.rs
git commit -m "feat(xrpc): repo readers and writes open the current head (stage 4c, H9)

open_repo takes a HeadSource. repo.getRecord, listRecords, describeRepo
and every write's base use the current head, the higher rev of the pod
head and the atproto_repos mirror: a client reading back its own write
must not see the mirror's lag, and a write based on the mirror could fork
the repo from a pod head that is ahead (Rollout 1). sync.getRepo,
getBlocks, getRecord and getLatestCommit stay on the mirror, as
getRepoStatus and listRepos already are, so relays never open a pod. With
a pod head ahead, the old path's compare-and-set answers 409 until the
mirror is repaired, the cost of a revert the spec accepts.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

### Task 1.3: The old path, genesis and resync write the pod head (Rollout 1; H4, H10)

**Files:**
- Modify: `server/src/xrpc.rs` (`Landed.prev_rev`, `CopyOutcome`, `ingest_written`, `perform_write`'s `Landed`, `commit_write`)
- Modify: `server/src/provision.rs` (`atproto_identity`: the genesis pod head)
- Modify: `adapters/atproto/src/resync.rs` (`reconcile_at`, `rebuild`, `resync`, tests)
- Test: `server/tests/xrpc.rs` (`a_member` writes the genesis pod head; new tests; the resync removal test asserts the head)

`server/src/bin/admin.rs` is unchanged: `resync::resync(pool, stores, user, base_domain)` keeps its signature and its inactive refusal.

- [ ] **Step 1: Write the failing unit tests**

In `adapters/atproto/src/resync.rs`, replace `mod tests` with:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use atrium_api::types::string::Tid;
    use serde_json::json;

    const ROOT: &str = "https://alice.brolly.test/~/";
    const WEBID: &str = "https://alice.brolly.test/profile#me";

    fn pod() -> (tempfile::TempDir, std::sync::Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        (dir, pod)
    }

    fn post(text: &str) -> Value {
        json!({"$type": "app.bsky.feed.post", "text": text})
    }

    /// A head to resync to, at `rev`.
    fn at(rev: &str) -> Current {
        Current {
            root: format!("bafyroot{rev}"),
            rev: Tid::new(rev.to_string()).unwrap(),
            pod_behind: true,
        }
    }

    #[test]
    fn a_record_that_cannot_be_read_is_reported_kept_the_rest_resynced_and_no_head_written() {
        let (_dir, pod) = pod();
        let unreadable = ingest::resource_iri(ROOT, "app.bsky.feed.post", "3kaaa");
        ingest::in_one_write(&pod, |w| {
            ingest::write_resource(w, &post("there"), &unreadable, WEBID)
        })
        .unwrap();

        let records = [
            RepoRecord {
                collection: "app.bsky.feed.post".into(),
                rkey: "3kaaa".into(),
                value: Err("the block is missing".into()),
            },
            RepoRecord {
                collection: "app.bsky.feed.post".into(),
                rkey: "3kbbb".into(),
                value: Ok(post("written")),
            },
        ];
        let report = reconcile_at(&pod, ROOT, WEBID, &records, &at("3kbbbbbbbbbbb"));
        assert_eq!((report.written, report.removed), (1, 0), "{report:?}");
        assert_eq!(
            report.failed,
            vec![(unreadable.clone(), "the block is missing".to_string())]
        );
        assert_eq!(
            ingest::read(&pod.read_store(), &unreadable),
            Some(post("there")),
            "a record the repo holds but could not be read is never removed"
        );
        assert_eq!(
            head::read(&pod.read_store()).unwrap(),
            None,
            "a head written after a failure would claim a record that never landed (H10)"
        );
    }

    #[test]
    fn a_clean_resync_writes_the_head_never_moves_one_back_and_adds_no_mark() {
        let (_dir, pod) = pod();
        let records = [RepoRecord {
            collection: "app.bsky.feed.post".into(),
            rkey: "3kbbb".into(),
            value: Ok(post("written")),
        }];
        let report = reconcile_at(&pod, ROOT, WEBID, &records, &at("3kbbbbbbbbbbb"));
        assert!(report.failed.is_empty(), "{report:?}");
        let written = head::read(&pod.read_store()).unwrap().unwrap();
        assert_eq!(
            (written.root.as_str(), written.rev.as_str(), written.relocated),
            ("bafyroot3kbbbbbbbbbbb", "3kbbbbbbbbbbb", false),
            "the head, and never the layout mark (H10)"
        );

        // A head already past the one handed in stays.
        let report = reconcile_at(&pod, ROOT, WEBID, &records, &at("3kaaaaaaaaaaa"));
        assert_eq!(report.unchanged, 1, "{report:?}");
        assert_eq!(
            head::read(&pod.read_store()).unwrap().unwrap().rev.as_str(),
            "3kbbbbbbbbbbb"
        );

        // A mark already there is kept.
        pod.write(head::mark_relocated).unwrap();
        reconcile_at(&pod, ROOT, WEBID, &records, &at("3kccccccccccc"));
        let marked = head::read(&pod.read_store()).unwrap().unwrap();
        assert_eq!(marked.rev.as_str(), "3kccccccccccc");
        assert!(marked.relocated);
    }
}
```

- [ ] **Step 2: Write the failing integration tests**

In `server/tests/xrpc.rs`'s `a_member`, directly after the `brolly_atproto::state::create(…).await.unwrap();` statement, add:

```rust
    // And the pod head at genesis, as `provision::atproto_identity` writes it
    // (stage 4c, H1).
    pod.write(|w| brolly_atproto::head::write(w, &root.to_string(), &genesis_rev))
        .unwrap();
```

At the end of `a_resync_removes_a_record_resource_the_repo_no_longer_holds`, after the `kept` assertion, add:

```rust
    // Stage 4c, H10: a resync that reported no failure moves the pod head to
    // the current head (here the mirror, which the repo-only delete moved).
    assert_pod_head_at_the_mirror(&h, user_id, "resync").await;
```

Append to the stage 4c section at the end of `server/tests/xrpc.rs`:

```rust
/// The pod head names exactly the mirror's commit, and carries no layout
/// mark (stage 4c, Rollout 1: none is written before Rollout 3).
async fn assert_pod_head_at_the_mirror(h: &Harness, user_id: uuid::Uuid, after: &str) {
    let mirror = mirror(h, user_id).await;
    let head = pod_head(h, user_id).unwrap_or_else(|| panic!("{after}: no pod head"));
    assert_eq!(
        (head.root.as_str(), head.rev.as_str()),
        (mirror.root_cid.as_str(), mirror.rev.as_str()),
        "{after}"
    );
    assert!(!head.relocated, "{after}: no layout mark before Rollout 3");
}

#[tokio::test]
async fn every_xrpc_write_moves_the_pod_head_with_the_mirror() {
    // Stage 4c, Rollout 1: the old path's pod copy is one write, holding the
    // ops' records and the head together, from the commit's base.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    assert_pod_head_at_the_mirror(&h, user_id, "genesis").await;

    create(&h, &cookie, POST, FIVE[0], post("one")).await;
    assert_pod_head_at_the_mirror(&h, user_id, "createRecord").await;

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": POST, "rkey": FIVE[0], "record": post("two")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_pod_head_at_the_mirror(&h, user_id, "putRecord").await;

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.applyWrites",
        json!({"writes": [
            {"$type": "com.atproto.repo.applyWrites#create",
             "collection": POST, "rkey": FIVE[1], "value": post("three")},
            {"$type": "com.atproto.repo.applyWrites#delete",
             "collection": POST, "rkey": FIVE[0]},
        ]}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_pod_head_at_the_mirror(&h, user_id, "applyWrites").await;
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, FIVE[0])),
        None
    );
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, FIVE[1])).unwrap()["text"],
        "three"
    );

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": POST, "rkey": FIVE[1]}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_pod_head_at_the_mirror(&h, user_id, "deleteRecord").await;
}

#[tokio::test]
async fn a_pod_head_not_at_the_commits_base_stays_put_and_the_records_still_land() {
    // Stage 4c, H4's old path: the head moves only from the commit's base.
    // A pod head that is absent (a pod from before this part) or behind (an
    // earlier pod copy failed) is left for catch-up, and the records land
    // anyway.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let pod = h.stores.pod(user_id).unwrap();

    // Absent.
    pod.write(|w| w.clear_graph(brolly_atproto::head::GRAPH))
        .unwrap();
    create(&h, &cookie, POST, FIVE[0], post("no head")).await;
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, FIVE[0])).unwrap()["text"],
        "no head"
    );
    assert_eq!(
        pod_head(&h, user_id),
        None,
        "a write never invents a head it has no base for"
    );

    // Behind: the head at one commit, the mirror moved past it.
    let at = mirror(&h, user_id).await;
    pod.write(|w| brolly_atproto::head::write(w, &at.root_cid, &at.rev))
        .unwrap();
    delete_from_the_repo_only(&h, user_id, POST, FIVE[0]).await;
    create(&h, &cookie, POST, FIVE[1], post("behind")).await;
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, FIVE[1])).unwrap()["text"],
        "behind"
    );
    let head = pod_head(&h, user_id).unwrap();
    assert_eq!(
        (head.root, head.rev),
        (at.root_cid, at.rev),
        "a head behind the write's base stays where it was"
    );
}

#[tokio::test]
async fn a_new_member_starts_with_a_pod_head_at_genesis() {
    // Stage 4c: genesis writes the pod head beside the mirror row.
    let h = harness().await;
    a_registered_member(&h, "alice").await;
    let user = db::find_by_username(&h.db.pool, "alice")
        .await
        .unwrap()
        .unwrap();
    assert_pod_head_at_the_mirror(&h, user.id, "registration").await;
}
```

- [ ] **Step 3: Run them to verify they fail**

Run: `cargo test -p brolly-atproto --lib resync:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | sort -u | head`
Expected: `exit=101`, with compile errors `cannot find function \`reconcile_at\`` and `cannot find type \`Current\`` (and `head` unresolved).

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- pod_head a_resync_removes > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^test |panicked" /tmp/t2.log | head -20`
Expected: `exit=101`:
- `every_xrpc_write_moves_the_pod_head_with_the_mirror` fails at `createRecord`: the pod head is still at genesis.
- `a_new_member_starts_with_a_pod_head_at_genesis` fails with `registration: no pod head`.
- `a_resync_removes_a_record_resource_the_repo_no_longer_holds` fails at `resync`: the head is still at genesis.
- `a_pod_head_not_at_the_commits_base_stays_put_and_the_records_still_land` **passes**, because nothing writes a head yet. It guards against the implementation writing the head unconditionally.
- Task 1.2's two `pod_head_ahead` tests still pass.

- [ ] **Step 4: Implement the old path's pod copy**

In `server/src/xrpc.rs`:

1. Replace `struct Landed { … }` (~1320) with:

```rust
/// A write as it landed: the applied batch and the head it replaced, which
/// is everything the announcement, the pod copy and the response need.
#[derive(Clone)]
struct Landed {
    applied: brolly_atproto::repo::Applied,
    /// The commit CID the head held before this write moved it.
    prev_cid: String,
    /// That head's rev. With `prev_cid`, the commit's base: the pod copy
    /// moves the pod head only from exactly this base (stage 4c, H4).
    prev_rev: Tid,
}
```

2. In `perform_write`, replace the `Ok(_) => { return Ok(Landed { … }); }` arm of the `state::advance` match with:

```rust
            Ok(_) => {
                return Ok(Landed {
                    applied,
                    prev_cid: handle.root.to_string(),
                    prev_rev: handle.rev.clone(),
                });
            }
```

3. Replace `async fn ingest_written(…) { … }` (~1499, with its doc comment) with:

```rust
/// What the old path's pod copy did (stage 4c, H4): whether the commit's
/// records landed, and whether the pod head moved with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopyOutcome {
    pub records: bool,
    pub head: bool,
}

/// And into the pod: each op is its resource, `/~/{collection}/{rkey}`
/// (stage 4b, H1–H3), all of them in **one** `Pod::write` (stage 4c,
/// Rollout 1), so the pod head can never claim ops that didn't land.
///
/// A create or update puts the committed record (stage 4a, H1) as the
/// resource, with the collection's ACL if its container is new, and the
/// canonical triples in the profile document. A delete removes the
/// resource, its own `.acl`/`.meta` and its containment. A resource the
/// member already deleted over Solid is no error.
///
/// The pod head moves to the commit only when it is at the commit's base
/// (`landed.prev_cid`, `landed.prev_rev`) (H4). An absent or older head
/// means the pod is already behind: the records still land, the head stays,
/// and catch-up brings it up (H10). Best effort until the one write path:
/// the repo is what the network syncs, so a failure is logged and leaves
/// the pod behind, which resync repairs.
async fn ingest_written(state: &AppState, user: &User, landed: &Landed) -> CopyOutcome {
    let lost = CopyOutcome {
        records: false,
        head: false,
    };
    let Ok(pod) = state.stores.pod(user.id) else {
        tracing::error!(user = %user.id, "the pod is unavailable after a repo write");
        return lost;
    };
    let root = brolly_identity::routing::storage_root(&user.username, &state.base_domain);
    let webid = webid::webid(&user.username, &state.base_domain);
    let document = webid::profile_document(&user.username, &state.base_domain);
    let applied = &landed.applied;
    let commit = applied.commit.to_string();
    let copied = ingest::in_one_write(&pod, |w| {
        for op in &applied.ops {
            let Some((collection, rkey)) = op.path.split_once('/') else {
                return Err(ingest::IngestError::NotARecordResource(op.path.clone()));
            };
            let resource = ingest::resource_iri(&root, collection, rkey);
            match (op.action, op.record.as_ref()) {
                (brolly_atproto::firehose::Action::Delete, _) => {
                    ingest::remove_resource(w, &root, &resource)?;
                }
                (_, Some(committed)) => {
                    let record = brolly_atproto::data_model::to_json(committed);
                    ingest::ingest(w, &record, &resource, &webid, &document)?;
                }
                // Unreachable through the `PlannedWrite` constructors; refused
                // rather than skipped, so the head never claims it.
                (_, None) => {
                    return Err(ingest::IngestError::Store(brolly_store::StoreError::Invalid(
                        format!("{resource}: a create or update landed without its record"),
                    )));
                }
            }
        }
        let at_base = head::read(&*w)?.is_some_and(|pod_head| {
            pod_head.root == landed.prev_cid && pod_head.rev == landed.prev_rev
        });
        if at_base {
            head::write(w, &commit, &applied.rev)?;
        }
        Ok(at_base)
    });
    match copied {
        Ok(head) => CopyOutcome {
            records: true,
            head,
        },
        Err(e) => {
            tracing::error!(
                error = %e,
                user = %user.id,
                rev = applied.rev.as_str(),
                "the pod copy did not follow a repo write: its records and head are behind the repo"
            );
            lost
        }
    }
}
```

4. In `commit_write`'s task, replace `ingest_written(&state, &user, &landed.applied.ops).await;` with:

```rust
        let copied = ingest_written(&state, &user, &landed).await;
        if copied.records && !copied.head {
            tracing::debug!(
                user = %user.id,
                "the pod head was not at this commit's base; it stays behind its mirror until catch-up"
            );
        }
```

- [ ] **Step 5: Implement the genesis pod head**

In `server/src/provision.rs`'s `atproto_identity`, change `use brolly_atproto::{blocks::PodBlocks, identity, keys, plc, repo, state};` to:

```rust
    use brolly_atproto::{blocks::PodBlocks, head, identity, keys, plc, repo, state};
```

and directly after `state::create(pool, user_id, &root.to_string(), &genesis_rev).await?;` add:

```rust
    // The pod head at genesis (stage 4c, H1). Never fatal: an absent pod
    // head counts as behind its mirror, so every reader and writer uses the
    // mirror until catch-up writes it. No layout mark before Rollout 3 (H10).
    let pod_head = stores
        .pod(user_id)
        .and_then(|pod| pod.write(|w| head::write(w, &root.to_string(), &genesis_rev)));
    if let Err(e) = pod_head {
        tracing::error!(
            error = %e,
            user = %user_id,
            "the genesis pod head was not written; it stays behind its mirror until caught up"
        );
    }
```

- [ ] **Step 6: Implement resync's head**

In `adapters/atproto/src/resync.rs`:

1. Add `use crate::head::{self, Current};` after `use crate::blocks::PodBlocks;`.

2. In the module doc, after the paragraph ending `…never touches anything a record write did not make (Decision I).`, add:

```rust
//!
//! It also moves the pod head (stage 4c, H10): to the head it rebuilt
//! from, and only when every record landed. It never writes the layout
//! mark, and never moves a pod head backwards.
```

3. Insert after `reconcile` (before `is_record_resource`):

```rust
/// [`reconcile`], then move the pod head to `at`, but only when nothing
/// failed (stage 4c, H10). `reconcile` carries on past a failed write, so a
/// head written regardless could claim records that never landed.
///
/// Never the layout mark: [`head::write`] keeps one it finds and adds none.
/// Never backwards: a pod head already past `at` stays (callers pass the
/// current head, so this is a guard, not a path). A head that can't be
/// written is one more entry in [`Report::failed`], named by [`head::GRAPH`].
pub fn reconcile_at(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    at: &Current,
) -> Report {
    let mut report = reconcile(pod, root, webid, records);
    if !report.failed.is_empty() {
        return report;
    }
    let moved = pod.write(|w| {
        let ahead = head::read(&*w)?
            .is_some_and(|pod_head| pod_head.rev.as_str() > at.rev.as_str());
        if !ahead {
            head::write(w, &at.root, &at.rev)?;
        }
        Ok(())
    });
    if let Err(e) = moved {
        report.failed.push((head::GRAPH.to_string(), e.to_string()));
    }
    report
}
```

4. Replace `pub async fn resync(…) { … }` with:

```rust
/// Rebuild one member's record resources from their repo at `head`, then
/// write the pod head ([`reconcile_at`]). No activity check: the recovery
/// pass, catch-up and relocation rebuild every pod, active or not (stage
/// 4c, H4, H10). The pod work runs on a blocking thread, so a large pod
/// doesn't hold a runtime worker.
pub async fn rebuild(
    _pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
    head: &Current,
) -> Result<Report, ResyncError> {
    let root: Cid = head
        .root
        .parse()
        .map_err(|e| RepoError::Repo(format!("the head's root is not a CID: {e}")))?;
    let mut blocks = PodBlocks::new(stores.repo_blocks(user.id)?);
    let records = records(&mut blocks, root).await?;
    let pod = stores.pod(user.id)?;
    let storage = routing::storage_root(&user.username, base_domain);
    let webid = webid::webid(&user.username, base_domain);
    let at = head.clone();
    tokio::task::spawn_blocking(move || reconcile_at(&pod, &storage, &webid, &records, &at))
        .await
        .map_err(|e| {
            ResyncError::Store(StoreError::Backend(format!(
                "the resync's pod work did not finish: {e}"
            )))
        })
}

/// Resync one member: their repo's records into their pod, at the current
/// head (stage 4c, H10), never the mirror alone, so it can't move a pod
/// head backwards. Refuses a member who is not active, whose pod already
/// answers 404 (`server/src/pod.rs`).
pub async fn resync(
    pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
) -> Result<Report, ResyncError> {
    if !user.is_active() {
        return Err(ResyncError::Inactive(user.username.clone()));
    }
    let mirror = state::load(pool, user.id)
        .await
        .map_err(ResyncError::Db)?
        .ok_or_else(|| ResyncError::NoRepo(user.username.clone()))?;
    let pod_head = head::read(&stores.pod(user.id)?.read_store())?;
    let current = head::current(pod_head.as_ref(), &mirror);
    rebuild(pool, stores, user, base_domain, &current).await
}
```

- [ ] **Step 7: Run them to verify they pass**

Run: `cargo test -p brolly-atproto --lib > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .*FAILED|test result" /tmp/t.log`
Expected: `exit=0`.

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t2.log`
Expected: `exit=0`, no `FAILED`. The admin resync test (`run_admin … atproto resync alice`) prints the same lines as before: its member has no pod head, and resync writes one without changing the report.

- [ ] **Step 8: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Then:

```bash
git add server/src/xrpc.rs server/src/provision.rs adapters/atproto/src/resync.rs server/tests/xrpc.rs
git commit -m "feat(atproto): the old path, genesis and resync write the pod head (stage 4c, Rollout 1)

The pod head has to stay true before the one write path can rely on it.
ingest_written is now one Pod::write for all of a commit's ops plus the
head, so the head can never claim ops that didn't land, and it moves the
head only when the pod head is at the commit's base (Landed gains
prev_rev). An absent or older head means the pod is already behind: the
records land, the head stays, and catch-up repairs it. Genesis writes the
pod head after the mirror row (a failure is logged). Resync rebuilds at
the current head through resync::rebuild, which has no activity check so
the recovery pass can share it, and writes the head only when reconcile
reported no failure. No layout mark is written anywhere yet.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

---

## Chunk 2: The books (Rollout 2; H4)

Ends with: `#sync` a logged kind that the stream frames with its commit block; every repo carrying `announced_rev` (backfilled, `NOT NULL`) and the relocation columns (unwritten until Chunk 3); `atproto_dirty_repos` holding every member whose last write may have left an announcement or a pod copy undone; the old path marking dirty before its compare-and-set, announcing through `books::announce_in` (`#commit` on the announced history, `#sync` past a lost one) and clearing its row only when everything landed in order; and `server/src/recovery.rs` running once at startup and every minute, catching a pod up to its mirror (old location) and repairing a lost announcement with one `#sync`. Nothing about where records live changes.

> **Note for the plan owner** (where this chunk departs from the skeleton or the brief, and why):
>
> 1. **`state::create` sets `announced_rev` in Task 2.1, not 2.2.** The migration makes the column `NOT NULL` with no default, so the genesis insert must name it in the same commit or every member registration (and every test that builds a repo) fails. `RepoState.announced_rev` and `state::load` still land in Task 2.2.
> 2. **The dirty mark goes inside `perform_write`, immediately before `state::advance`, not at the top of `commit_write`.** That is still "before it commits" (H4's old path), and it keeps writes the gate or `repo::apply` refuses (400s, `InvalidSwap`) from leaving rows behind. A write refused *after* the mark (a 409 after three lost races, a failed `advance`) leaves its row; the pass deletes it on the next tick (H4's "Otherwise"). The 503 message is the skeleton's.
> 3. **Catch-up lands in Task 2.4** (the pass), so SPEC CONFLICT 6's "Tasks 1.3 and 2.3" should read "Tasks 1.3 and 2.4".
> 4. **Chunk 1's literal of `state::RepoState`.** Task 2.2 adds a field, so the `mirror(root, rev)` helper in `head.rs`'s `mod tests` gains `announced_rev: tid(rev)` (Task 2.2 Step 4, and `head.rs` is staged in that commit).
> 5. **The xrpc harness's `a_member` must write the pod head**, as genesis does from Chunk 1, or every old-path write in these tests copies with `CopyOutcome.head == false` and keeps its dirty row. Task 2.3 Step 0 adds it only if Chunk 1 did not. If Chunk 1 has a test that relies on `a_member` leaving the pod head absent, that test should clear the head itself (`pod.write(|w| w.replace_graph(head::GRAPH, &[]))`, the helper Task 2.3 adds).
> 6. **`resync::rebuild` runs its pod work on the pass's runtime thread** unless Chunk 1 put it in `spawn_blocking`. H4's Cost asks for `spawn_blocking`; the pass is a background task, so this is a latency cost on one worker, not a correctness one. If Chunk 1's `rebuild` is synchronous inside, wrap its `reconcile` in `tokio::task::spawn_blocking` there (it owns `Arc<Pod>`), not here.
> 7. **Every existing pod has no pod head when this chunk deploys** (genesis wrote none before Chunk 1, and Chunk 1's copy writes the head only from its base). So each existing member's first write after deploy keeps its row, and the next pass runs one full `rebuild` for them, writing the head; their later writes are clean. Dormant members get their head at relocation (Chunk 3). This is the spec's "or the pod predates the pod head", stated here so the first day's log volume is expected.
> 8. **`announce_in`/`sync_in` "upsert" the mirror as an `UPDATE` of the row they locked `FOR UPDATE`.** The row always exists (genesis inserts it); a missing row is `RowNotFound`, an error, and the caller leaves the dirty row.
> 9. **Failure injection uses a trigger,** created and dropped by the test with `sqlx::raw_sql`: `BEFORE INSERT … RAISE EXCEPTION` on `atproto_firehose` (the announcement fails after the commit) or on `atproto_dirty_repos` (the mark fails). Each test has its own database, so nothing leaks. The test Postgres is 11 (`postgres:11-alpine`), so the SQL avoids `CREATE OR REPLACE TRIGGER` and uses `EXECUTE PROCEDURE`. A real pod-copy failure is injected by taking the pod's storage root away (its `pim:Storage` quad, removed and restored through the test-only `Pod::raw_store`, without naming the metadata graph): every `PodWrite::put` then fails with `StoreError::NoRoot`, while the head graph and the repo still read. The review's suggestion (a plain document at `/~/app.bsky.feed.post` blocking the collection) does not fail at the store: `contain` creates `/~/app.bsky.feed.post/`, a different IRI, beside it.
> 10. **`PassReport.gone`** counts a member deleted between `books::dirty` and their repair (their row cascaded); they are not counted as `cleared`. Chunk 3 adds `relocated` and `relocations_failed`; every test here compares with `..PassReport::default()`.

### Task 2.1: `#sync` is a logged kind; the books' columns (H4, H1)

**Files:**
- Create: `migrations/20261209000001_atproto_books.sql`
- Create: `adapters/atproto/tests/books_migration.rs`
- Modify: `adapters/atproto/src/firehose.rs` (module doc, `SyncEvent.commit_cid`, `Event::Sync`, `record_in`, `record` as its wrapper, `record_sync_in`, `since`'s `sync` arm, `sync_frame`'s doc, the unit test's `SyncEvent`)
- Modify: `adapters/atproto/src/state.rs` (`create` sets `announced_rev`)
- Modify: `adapters/atproto/src/repo.rs` (`commit_car`, unit test)
- Modify: `adapters/atproto/tests/firehose.rs` (a `#sync` round trip; a rolled-back transaction logs nothing)
- Modify: `server/src/xrpc.rs` (`frame_event`'s `#sync` arm, `frame_sync`)
- Test: `server/tests/xrpc.rs` (`AFrame::Sync`; a logged `#sync` over a real socket)

- [ ] **Step 1: Write the failing migration test**

Create `adapters/atproto/tests/books_migration.rs`:

```rust
//! The books migration, against seeded rows (stage 4c, H1, H4).
//!
//! Its job: take the repos and the log as the old binary left them, give
//! every repo an `announced_rev` (its latest `#commit` in the log, or its
//! own rev where the log has none), mark dirty every repo whose last
//! announcement is behind its head, and widen the log to `#sync`. So the
//! test builds the old shape for real: everything before this migration,
//! then rows the old binary could have written, then the full migrator, as
//! a deploy runs it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use brolly_identity::db::{self, MIGRATOR};
use sqlx::PgPool;
use uuid::Uuid;

/// Everything before the books. The full migrator then applies the rest.
async fn pre_change_schema() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    let before = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version < 20261209000001)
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

const R1: &str = "3kaaaaaaaaaab";
const R2: &str = "3kaaaaaaaaaac";
const R3: &str = "3kaaaaaaaaaad";
const R9: &str = "3kaaaaaaaaaaj";

/// A member and their repo's head, as the old binary wrote them.
async fn a_repo(pool: &PgPool, username: &str, did_plc: Option<&str>, rev: &str) -> Uuid {
    let id = db::create_user(pool, username, None, "correct-horse-battery", "member")
        .await
        .unwrap()
        .id;
    sqlx::query("UPDATE users SET did_plc = $1 WHERE id = $2")
        .bind(did_plc)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO atproto_repos (user_id, root_cid, rev) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(format!("bafyreiroot{username}"))
        .bind(rev)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn a_commit_row(pool: &PgPool, did: &str, rev: &str) {
    sqlx::query(
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev)
         VALUES ('commit', $1, $2, $3)",
    )
    .bind(did)
    .bind(format!("bafyreicommit{rev}"))
    .bind(rev)
    .execute(pool)
    .await
    .unwrap();
}

async fn books_of(pool: &PgPool, user: Uuid) -> (String, String, bool) {
    let (rev, announced): (String, String) =
        sqlx::query_as("SELECT rev, announced_rev FROM atproto_repos WHERE user_id = $1")
            .bind(user)
            .fetch_one(pool)
            .await
            .unwrap();
    let (dirty,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM atproto_dirty_repos WHERE user_id = $1)",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap();
    (rev, announced, dirty)
}

#[tokio::test]
async fn every_repo_gets_what_was_announced_and_a_gap_is_marked_dirty() {
    let (_db, pool) = pre_change_schema().await;

    // alice, did:plc, every commit announced.
    let alice_did = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";
    let alice = a_repo(&pool, "alice", Some(alice_did), R2).await;
    a_commit_row(&pool, alice_did, R1).await;
    a_commit_row(&pool, alice_did, R2).await;

    // bob, did:web, whose last announcement failed: the head is at R3, the
    // log's last commit for him at R1. An identity row after it is not an
    // announcement, and bobby's later commit is not bob's: the backfill
    // matches `did:web:{username}.` with the dot.
    let bob = a_repo(&pool, "bob", None, R3).await;
    a_commit_row(&pool, "did:web:bob.brolly.test", R1).await;
    sqlx::query("INSERT INTO atproto_firehose (kind, did) VALUES ('identity', $1)")
        .bind("did:web:bob.brolly.test")
        .execute(&pool)
        .await
        .unwrap();
    a_commit_row(&pool, "did:web:bobby.brolly.test", R9).await;

    // carol, never announced anything: her genesis is her starting value.
    let carol = a_repo(&pool, "carol", None, R1).await;

    MIGRATOR.run(&pool).await.expect("the books migration applies");

    assert_eq!(books_of(&pool, alice).await, (R2.into(), R2.into(), false));
    assert_eq!(
        books_of(&pool, bob).await,
        (R3.into(), R1.into(), true),
        "a trailing gap from before this part is the pass's to announce"
    );
    assert_eq!(books_of(&pool, carol).await, (R1.into(), R1.into(), false));

    // The relocation columns exist and say "not yet".
    let (unrelocated,): (i64,) = sqlx::query_as(
        "SELECT count(*) FROM atproto_repos
          WHERE relocated_at IS NULL AND relocation_attempted_at IS NULL",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(unrelocated, 3);
}

#[tokio::test]
async fn the_log_takes_sync_rows_and_only_well_formed_ones() {
    let (_db, pool) = pre_change_schema().await;
    MIGRATOR.run(&pool).await.unwrap();
    let did = "did:plc:aaaaaaaaaaaaaaaaaaaaaaaa";

    // A sync names the commit it lands on and that commit's rev.
    sqlx::query("INSERT INTO atproto_firehose (kind, did, commit_cid, rev) VALUES ('sync', $1, 'bafyreicommit', $2)")
        .bind(did)
        .bind(R1)
        .execute(&pool)
        .await
        .expect("a sync row");
    // Without its commit, or carrying a commit's pointers, it is refused.
    for refused in [
        "INSERT INTO atproto_firehose (kind, did, rev) VALUES ('sync', $1, '3kaaaaaaaaaab')",
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev, since_rev)
         VALUES ('sync', $1, 'bafyreicommit', '3kaaaaaaaaaac', '3kaaaaaaaaaab')",
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev) VALUES ('reset', $1, 'bafyreicommit', '3kaaaaaaaaaab')",
    ] {
        assert!(
            sqlx::query(refused).bind(did).execute(&pool).await.is_err(),
            "{refused}"
        );
    }

    // announced_rev is NOT NULL: an insert that forgets it is refused, and
    // genesis names it.
    let user = db::create_user(&pool, "dave", None, "correct-horse-battery", "member")
        .await
        .unwrap()
        .id;
    assert!(
        sqlx::query("INSERT INTO atproto_repos (user_id, root_cid, rev) VALUES ($1, 'bafyreiroot', $2)")
            .bind(user)
            .bind(R1)
            .execute(&pool)
            .await
            .is_err()
    );
    let genesis = atrium_api::types::string::Tid::new(R1.into()).unwrap();
    brolly_atproto::state::create(&pool, user, "bafyreiroot", &genesis)
        .await
        .unwrap();
    assert_eq!(books_of(&pool, user).await, (R1.into(), R1.into(), false));
}
```

- [ ] **Step 2: Write the failing firehose tests**

In `adapters/atproto/tests/firehose.rs`, after `an_unknown_status_is_refused_at_the_write`, add:

```rust
#[tokio::test]
async fn a_sync_event_round_trips_the_log() {
    // Stage 4c, H4: `#sync` is a logged kind. What the books append is what
    // `since` reads, and its frame decodes as atrium's own type.
    let (_db, pool) = fresh().await;
    let rev = Revs::new().next();
    let commit_cid = a_cid("commit1");
    let mut tx = pool.begin().await.unwrap();
    let logged = firehose::record_sync_in(&mut tx, DID, &commit_cid, &rev)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let read = firehose::since(&pool, None, 10).await.unwrap();
    let event = match read.as_slice() {
        [firehose::Event::Sync(event)] => event,
        other => panic!("expected one sync event, got {other:?}"),
    };
    assert_eq!(event, &logged);
    assert_eq!(event.commit_cid, commit_cid);
    assert_eq!(event.rev, rev.as_str());

    let decoded: subscribe_repos::Sync =
        decode_as(&firehose::sync_frame(event, b"blocks").unwrap(), "#sync");
    assert_eq!(decoded.seq, logged.seq);
    assert_eq!(decoded.did.as_str(), DID);
    assert_eq!(decoded.rev, rev.as_str());
}

#[tokio::test]
async fn events_recorded_in_a_rolled_back_transaction_are_not_logged() {
    // `record_in` and `record_sync_in` append inside the caller's
    // transaction, so an announcement that rolls back claims nothing — the
    // property the books stand on (stage 4c, H4).
    let (_db, pool) = fresh().await;
    let rev = Revs::new().next();
    let mut tx = pool.begin().await.unwrap();
    firehose::record_in(
        &mut tx,
        &NewCommit {
            did: DID,
            commit_cid: &a_cid("commit1"),
            prev_cid: None,
            rev: &rev,
            since_rev: None,
            prev_data: None,
            ops: vec![an_op(1)],
        },
    )
    .await
    .unwrap();
    firehose::record_sync_in(&mut tx, DID, &a_cid("commit1"), &rev)
        .await
        .unwrap();
    drop(tx);

    assert!(firehose::since(&pool, None, 10).await.unwrap().is_empty());
    let (ops,): (i64,) = sqlx::query_as("SELECT count(*) FROM atproto_firehose_ops")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(ops, 0);
}
```

In `adapters/atproto/src/firehose.rs`'s `mod tests`, in `a_sync_frame_decodes_as_atriums_own_sync_type`, add `commit_cid: a_cid("commit"),` after the `did` field of the `SyncEvent` literal, and replace its first comment with `// The reset a write or the recovery pass logs (stage 4c, H4).`

In `adapters/atproto/src/repo.rs`'s `mod tests`, after `a_repo_is_created_and_its_root_is_stable`, add:

```rust
    #[tokio::test]
    async fn a_commit_car_holds_the_commit_block_alone() {
        // Stage 4c, H4: a `#sync` frame's blocks. An independent reader finds
        // one root and one block, both the commit.
        use sha2::Digest as _;
        let (_dir, manager, user) = fixture();
        let key = SigningKey::generate();
        let (root, _rev) = create(blocks(&manager, user), DID, &key).await.unwrap();

        let car = commit_car(&mut blocks(&manager, user), root).await.unwrap();
        let (found, header) = rs_car_sync::car_read_all(&mut std::io::Cursor::new(&car), true)
            .expect("an independent reader accepts it");
        assert_eq!(
            header.roots.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec![root.to_string()]
        );
        assert_eq!(
            found.iter().map(|(cid, _)| cid.to_string()).collect::<Vec<_>>(),
            vec![root.to_string()]
        );

        let digest = sha2::Sha256::digest(b"a commit nobody wrote");
        let missing = Cid::new_v1(
            atrium_repo::blockstore::DAG_CBOR,
            atrium_repo::Multihash::wrap(atrium_repo::blockstore::SHA2_256, &digest).unwrap(),
        );
        assert!(
            commit_car(&mut blocks(&manager, user), missing).await.is_err(),
            "a reset to a commit nobody can read is no reset"
        );
    }
```

- [ ] **Step 3: Write the failing stream test**

In `server/tests/xrpc.rs`, add a variant to `enum AFrame` after `Account(…)`:

```rust
    Sync(atrium_api::com::atproto::sync::subscribe_repos::Sync),
```

and an arm to `the_next_frame`'s match, after the `#account` arm:

```rust
        (1, Some("#sync")) => AFrame::Sync(decode(&mut reader)),
```

After `a_relay_receives_backfill_from_its_cursor`, add:

```rust
#[tokio::test]
async fn a_logged_sync_is_framed_with_its_commit_block() {
    // Stage 4c, H4: a `#sync` frame's blocks are a CAR holding the one
    // commit block it lands on, read from the member's blocks when the frame
    // is built — the log holds the pointer, never the block (D5).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("before the reset")).await;

    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let did = format!("did:web:alice.{BASE}");
    let mut tx = h.db.pool.begin().await.unwrap();
    let logged =
        brolly_atproto::firehose::record_sync_in(&mut tx, &did, &mirror.root_cid, &mirror.rev)
            .await
            .unwrap();
    tx.commit().await.unwrap();

    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=0"
    ))
    .await
    .unwrap();

    // The write's own #commit, then the #sync, in log order.
    assert!(matches!(the_next_frame(&mut socket).await, AFrame::Commit(_)));
    let AFrame::Sync(sync) = the_next_frame(&mut socket).await else {
        panic!("expected the #sync frame");
    };
    assert_eq!(sync.seq, logged.seq);
    assert_eq!(sync.did.as_str(), did);
    assert_eq!(sync.rev, mirror.rev.as_str());
    let (blocks, header) =
        rs_car_sync::car_read_all(&mut std::io::Cursor::new(&sync.blocks), true)
            .expect("an independent reader accepts the sync's CAR");
    assert_eq!(
        header.roots.iter().map(ToString::to_string).collect::<Vec<_>>(),
        vec![mirror.root_cid.clone()]
    );
    assert_eq!(
        blocks.iter().map(|(cid, _)| cid.to_string()).collect::<Vec<_>>(),
        vec![mirror.root_cid.clone()],
        "the commit block, and nothing else"
    );
}
```

- [ ] **Step 4: Run them to verify they fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto --test books_migration > /tmp/t1.log 2>&1; echo exit=$?; grep -E "^test |panicked" /tmp/t1.log | head`
Expected: `exit=101`; both tests fail at `MIGRATOR.run` or the first `announced_rev` read (`column "announced_rev" does not exist`).

Run: `cargo test -p brolly-atproto --lib a_commit_car > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t2.log | head -3`
Expected: `exit=101`, `cannot find function \`commit_car\``.

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc a_logged_sync > /tmp/t3.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t3.log | head -3`
Expected: `exit=101`, `cannot find function \`record_sync_in\``.

- [ ] **Step 5: The migration**

Create `migrations/20261209000001_atproto_books.sql`:

```sql
-- The books (stage 4c, H1, H4): what the firehose has announced for each
-- repo, and which members may have an announcement or a pod copy undone.
--
-- `#sync` becomes a logged kind. Stage 1 defined its frame with no row and
-- no emitter (1, E). From here a `#sync` is appended whenever commits landed
-- that no `#commit` announced — by a write whose base is past what was
-- announced, or by the recovery pass — always at the current head, so it
-- cannot rewind a consumer (Decision I). A sync row names the commit it
-- lands on and that commit's rev; the frame's blocks are that commit's block,
-- read from the member's blocks when the frame is built (D5). It carries
-- none of a commit's pointers to its predecessor, which
-- atproto_firehose_only_commits_carry_commit_pointers_check already says.
ALTER TABLE atproto_firehose
    DROP CONSTRAINT atproto_firehose_kind_values_check;
ALTER TABLE atproto_firehose
    ADD CONSTRAINT atproto_firehose_kind_values_check
        CHECK (kind IN ('commit', 'identity', 'account', 'sync'));

ALTER TABLE atproto_firehose
    DROP CONSTRAINT atproto_firehose_commit_is_a_commit_check;
ALTER TABLE atproto_firehose
    ADD CONSTRAINT atproto_firehose_commit_is_a_commit_check
        CHECK ((kind IN ('commit', 'sync')) = (commit_cid IS NOT NULL AND rev IS NOT NULL));

-- One row per member whose last write may have left something undone. A
-- write inserts it before it commits and deletes it only when its
-- announcement and its pod copy both landed in order; the recovery pass
-- resolves every other row. It goes with the member.
CREATE TABLE atproto_dirty_repos (
    user_id   UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    -- The first mark since the row was last cleared: the pass takes the
    -- oldest first.
    marked_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Three columns on the mirror that are not the head (H1):
--
--   announced_rev            the rev of the last #commit or #sync the log
--                            holds for this repo. Only the transaction that
--                            appends that event moves it, so it can't claim
--                            an announcement that rolled back (Decision L).
--                            "Is anything unannounced" is `head rev >
--                            announced_rev`, never a comparison against
--                            `rev`, which the old path moves before it
--                            announces. TIDs, so COLLATE "C", as `rev`.
--   relocated_at             set once the relocation has written the layout
--                            mark into the pod (Rollout 3);
--   relocation_attempted_at  set on every attempt, so pods that keep failing
--                            can't starve the rest.
ALTER TABLE atproto_repos
    ADD COLUMN announced_rev TEXT COLLATE "C",
    ADD COLUMN relocated_at TIMESTAMPTZ,
    ADD COLUMN relocation_attempted_at TIMESTAMPTZ;

-- The backfill: each repo's latest #commit in the log, or its own rev where
-- the log has none (genesis is announced by no event). The log is keyed by
-- DID and the mirror by member, and the base domain is not in the database,
-- so a did:plc member is matched exactly and a did:web member by
-- `did:web:{username}.` — usernames are [a-z0-9-], so LIKE has no wildcard
-- to trip on, and the trailing dot keeps `bob` from matching `bobby`.
UPDATE atproto_repos r
SET announced_rev = COALESCE(
    (SELECT f.rev
       FROM atproto_firehose f
       JOIN users u ON u.id = r.user_id
      WHERE f.kind = 'commit'
        AND CASE WHEN u.did_plc IS NOT NULL THEN f.did = u.did_plc
                 ELSE f.did LIKE 'did:web:' || u.username || '.%' END
      ORDER BY f.seq DESC
      LIMIT 1),
    r.rev);

ALTER TABLE atproto_repos ALTER COLUMN announced_rev SET NOT NULL;

-- A trailing gap from before this part — a head whose last announcement
-- failed — is the pass's to announce, with one #sync at the head. Interior
-- gaps are already visible to consumers through each event's `since`.
INSERT INTO atproto_dirty_repos (user_id)
SELECT user_id FROM atproto_repos WHERE announced_rev < rev;
```

- [ ] **Step 6: Genesis names `announced_rev`**

In `adapters/atproto/src/state.rs`, replace `create`'s doc comment and its query:

```rust
/// Record a newly created repo, at its genesis commit's own rev (1, A), with
/// `announced_rev` at the same rev: no event announces genesis, and a new
/// repo's first `#commit` names it as `since` (stage 4c, H1).
///
/// Fails if one already exists, rather than overwriting — a second genesis
/// commit would orphan every existing block.
pub async fn create(
    pool: &PgPool,
    user_id: Uuid,
    root_cid: &str,
    rev: &Tid,
) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO atproto_repos (user_id, root_cid, rev, announced_rev) VALUES ($1, $2, $3, $3)",
    )
    .bind(user_id)
    .bind(root_cid)
    .bind(rev.as_str())
    .execute(pool)
    .await?;
    Ok(())
}
```

- [ ] **Step 7: The log's fourth kind**

In `adapters/atproto/src/firehose.rs`:

Change the import `use sqlx::PgPool;` to `use sqlx::{PgPool, Postgres, Transaction};`.

Replace the module doc's paragraph that begins `//! The log holds **three kinds on one sequence**` (through `(1, E).` before the blank `//!` line) with:

```rust
//! The log holds **four kinds on one sequence** (1, E; stage 4c, H4):
//! `#commit` for repo writes, `#identity` when a member's identity changes —
//! a PLC operation landing, which today is the genesis and will be rotations
//! and renames when those surfaces exist — `#account` on hosting-status
//! transitions, and `#sync` when commits landed that no `#commit` announced:
//! the Sync spec's reset, appended at the current head by the write that
//! finds the announced history behind its base, or by the recovery pass, so
//! nothing is skipped silently. One sequence, not one per kind, because a
//! consumer subscribes to the instance, not to a kind: its cursor has to
//! order a commit against a takedown. `#info` is advice about one
//! connection's cursor, synthesized per connection and never logged: logging
//! it would replay advice at whoever reconnects (1, E).
```

Replace `SyncEvent` (its doc comment and struct) with:

```rust
/// A `#sync` event: a reset, asserted rather than diffed (1, E; stage 4c, H4).
///
/// Logged when commits landed that no `#commit` announced, at the *current*
/// head, so it can't rewind a consumer that has seen a later `#commit`
/// (Decision I). It tells a consumer to re-fetch the repo from that commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncEvent {
    /// The cursor (1, E).
    pub seq: i64,
    pub did: String,
    /// The commit the reset lands on. The frame's `blocks` are a CAR holding
    /// this one block, read from the member's blocks when the frame is built
    /// (D5).
    pub commit_cid: String,
    /// The revision of that commit. A string on the wire — the lexicon types
    /// `#sync`'s rev as one, unlike `#commit`'s TID (1, E).
    pub rev: String,
    /// When the event was logged — `time` on the wire (1, D).
    pub time: OffsetDateTime,
}
```

In `enum Event`, add `Sync(SyncEvent),` after `Account(AccountEvent),`, change its doc's "all three kinds" to "all four kinds", and add to `Event::seq`'s match:

```rust
            Event::Sync(event) => event.seq,
```

Replace `record` (doc comment and body) with:

```rust
/// Record a commit inside the caller's transaction and return the event,
/// cursor included (stage 4c, H4).
///
/// The event row, its op rows and the notify all ride `tx`: a commit whose
/// ops were half-logged is not a commit a consumer can invert (1, B), and the
/// books append the event and move `announced_rev` in one commit, so an
/// announcement that rolled back claims nothing.
pub async fn record_in(
    tx: &mut Transaction<'_, Postgres>,
    commit: &NewCommit<'_>,
) -> Result<CommitEvent, DbError> {
    let (seq, time): (i64, OffsetDateTime) = sqlx::query_as(
        "INSERT INTO atproto_firehose
           (kind, did, commit_cid, prev_cid, rev, since_rev, prev_data)
         VALUES ('commit', $1, $2, $3, $4, $5, $6) RETURNING seq, created_at",
    )
    .bind(commit.did)
    .bind(commit.commit_cid)
    .bind(commit.prev_cid)
    .bind(commit.rev.as_str())
    .bind(commit.since_rev.map(|rev| rev.as_str()))
    .bind(commit.prev_data)
    .fetch_one(&mut **tx)
    .await?;

    for (position, op) in commit.ops.iter().enumerate() {
        sqlx::query(
            "INSERT INTO atproto_firehose_ops
               (seq, position, action, path, record_cid, prev_cid)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(seq)
        .bind(position as i32)
        .bind(op.action.as_str())
        .bind(&op.path)
        .bind(&op.record_cid)
        .bind(&op.prev_cid)
        .execute(&mut **tx)
        .await?;
    }

    // The signal rides the write's transaction (1, G): a rolled-back write
    // notifies no one. The row above is the truth; this is the poke.
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(NOTIFY_CHANNEL)
        .bind(seq.to_string())
        .execute(&mut **tx)
        .await?;

    Ok(CommitEvent {
        seq,
        did: commit.did.to_string(),
        commit_cid: commit.commit_cid.to_string(),
        prev_cid: commit.prev_cid.map(str::to_string),
        rev: commit.rev.clone(),
        since_rev: commit.since_rev.cloned(),
        prev_data: commit.prev_data.map(str::to_string),
        time,
        ops: commit
            .ops
            .iter()
            .map(|op| Op {
                action: op.action,
                path: op.path.clone(),
                record_cid: op.record_cid.clone(),
                prev_cid: op.prev_cid.clone(),
            })
            .collect(),
    })
}

/// Record a commit in a transaction of its own — [`record_in`] for callers
/// that keep no books.
pub async fn record(pool: &PgPool, commit: &NewCommit<'_>) -> Result<CommitEvent, DbError> {
    let mut tx = pool.begin().await?;
    let event = record_in(&mut tx, commit).await?;
    tx.commit().await?;
    Ok(event)
}

/// Record a `#sync` at `commit_cid`/`rev` inside the caller's transaction
/// (stage 4c, H4): the books append it and move `announced_rev` in one
/// commit, and the notify rides the same transaction (1, G).
pub async fn record_sync_in(
    tx: &mut Transaction<'_, Postgres>,
    did: &str,
    commit_cid: &str,
    rev: &Tid,
) -> Result<SyncEvent, DbError> {
    let (seq, time): (i64, OffsetDateTime) = sqlx::query_as(
        "INSERT INTO atproto_firehose (kind, did, commit_cid, rev)
         VALUES ('sync', $1, $2, $3) RETURNING seq, created_at",
    )
    .bind(did)
    .bind(commit_cid)
    .bind(rev.as_str())
    .fetch_one(&mut **tx)
    .await?;

    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(NOTIFY_CHANNEL)
        .bind(seq.to_string())
        .execute(&mut **tx)
        .await?;

    Ok(SyncEvent {
        seq,
        did: did.to_string(),
        commit_cid: commit_cid.to_string(),
        rev: rev.as_str().to_string(),
        time,
    })
}
```

In `EventRow`, change the `kind` field's comment to `/// \`commit\`, \`identity\`, \`account\` or \`sync\` — what the rest of the row means.`. In `since`, add after the `"account" => …` arm:

```rust
            "sync" => Event::Sync(SyncEvent {
                seq: row.seq,
                did: row.did,
                commit_cid: row
                    .commit_cid
                    .ok_or_else(|| decode_fault("a sync row with no commit CID"))?,
                rev: row
                    .rev
                    .ok_or_else(|| decode_fault("a sync row with no rev"))?,
                time: row.created_at,
            }),
```

Replace `sync_frame`'s doc comment with:

```rust
/// A `#sync` message, in the shape `subscribeRepos` defines (1, E; stage 4c,
/// H4).
///
/// The `blocks` carry only the commit object the reset lands on (built by
/// [`crate::repo::commit_car`] when the frame is built) — the contents are
/// not the event's to carry; a consumer re-synchronizes by fetching the full
/// CAR.
```

- [ ] **Step 8: The commit's CAR**

In `adapters/atproto/src/repo.rs`, after `blocks_car`, add:

```rust
/// A CARv1 holding the signed commit block alone, rooted at it: a `#sync`
/// frame's `blocks` (stage 4c, H4). The reset names a commit, and the
/// consumer fetches the rest. Unlike [`blocks_car`], a missing block is an
/// error: a reset to a commit nobody can read is no reset.
pub async fn commit_car(blocks: &mut PodBlocks, commit: Cid) -> Result<Vec<u8>, RepoError> {
    use atrium_repo::blockstore::CarStore;

    let bytes = blocks.read_block(commit).await?;
    let buffer = SharedBuffer::default();
    let mut car = CarStore::create_with_roots(buffer.clone(), [commit])
        .await
        .map_err(|e| RepoError::Repo(e.to_string()))?;
    car.write_block(
        atrium_repo::blockstore::DAG_CBOR,
        atrium_repo::blockstore::SHA2_256,
        &bytes,
    )
    .await?;
    Ok(buffer.take())
}
```

- [ ] **Step 9: The stream frames `#sync`**

In `server/src/xrpc.rs`, after `frame_commit`, add:

```rust
/// A `#sync` event as a wire frame (stage 4c, H4): its `blocks` are a CAR
/// holding the one commit block the reset lands on, read from the member's
/// blocks when the frame is built — the log holds the pointer, never the
/// block (D5). `None` is a skip for the same reasons as [`frame_commit`]'s:
/// a member who can't be resolved, or whose commit block can't be read, has
/// no frame a consumer could act on.
async fn frame_sync(state: &AppState, event: &firehose::SyncEvent) -> Option<Vec<u8>> {
    let Some(user) = resolve_repo(state, &event.did).await else {
        tracing::error!(
            did = %event.did,
            seq = event.seq,
            "the member behind a logged sync cannot be resolved; skipping its event"
        );
        return None;
    };
    let Ok(blobs) = state.stores.repo_blocks(user.id) else {
        tracing::error!(
            did = %event.did,
            seq = event.seq,
            "the member's repo blocks cannot be opened; skipping its event"
        );
        return None;
    };
    let Ok(commit) = event.commit_cid.parse::<atrium_repo::Cid>() else {
        tracing::error!(
            did = %event.did,
            seq = event.seq,
            commit = %event.commit_cid,
            "a logged sync's commit CID does not parse; skipping its event"
        );
        return None;
    };
    let mut blocks = PodBlocks::new(blobs);
    let car = match repo::commit_car(&mut blocks, commit).await {
        Ok(car) => car,
        Err(e) => {
            tracing::error!(
                did = %event.did,
                seq = event.seq,
                error = %e,
                "the commit block of a logged sync cannot be read; skipping its event"
            );
            return None;
        }
    };
    match firehose::sync_frame(event, &car) {
        Ok(frame) => Some(frame),
        Err(e) => {
            tracing::error!(
                did = %event.did,
                seq = event.seq,
                error = %e,
                "framing a logged sync failed; skipping its event"
            );
            None
        }
    }
}
```

In `frame_event`, add after the `Account` arm:

```rust
        firehose::Event::Sync(sync) => frame_sync(state, sync).await,
```

and change its doc's first paragraph to: `` `#commit` and `#sync` are the kinds that need the member — their blocks are read at emission time from the member's storage (D5) — so each has its own path with its own failure handling. ``

- [ ] **Step 10: Run them to verify they pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto > /tmp/t1.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t1.log`
Expected: `exit=0` (the migration tests, the firehose tests, `a_commit_car…`, and the earlier migration tests, which now run this migration over their seeded rows too).

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc > /tmp/t3.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t3.log`
Expected: `exit=0`.

- [ ] **Step 11: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Then:

```bash
git add migrations/20261209000001_atproto_books.sql adapters/atproto/tests/books_migration.rs \
  adapters/atproto/src/firehose.rs adapters/atproto/src/state.rs adapters/atproto/src/repo.rs \
  adapters/atproto/tests/firehose.rs server/src/xrpc.rs server/tests/xrpc.rs
git commit -m "feat(atproto): #sync is a logged kind, and the books' columns (H4)

A commit whose announcement is lost must be repaired with a #sync at the
current head, so #sync becomes a row: the kind check takes it, and a sync
row names its commit and rev. The stream frames it with a CAR holding that
commit block alone. record_in appends inside a caller's transaction, so
the books can append and record what was announced in one commit; record
is its wrapper.

The migration adds atproto_dirty_repos and, on the mirror,
announced_rev (backfilled from each repo's latest #commit, matched by
did:plc or did:web:{username}., else its own rev), relocated_at and
relocation_attempted_at, and marks dirty every repo whose last
announcement is behind its head. Genesis names announced_rev.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

### Task 2.2: The books module (H4)

**Files:**
- Create: `adapters/atproto/src/books.rs`
- Create: `adapters/atproto/tests/books.rs`
- Modify: `adapters/atproto/src/lib.rs` (`pub mod books;`)
- Modify: `adapters/atproto/src/state.rs` (`RepoState.announced_rev`, `load`)
- Modify: `adapters/atproto/tests/repo_state.rs` (genesis sets `announced_rev`)
- Modify: `adapters/atproto/src/head.rs` (its tests' `mirror` helper gains `announced_rev`)

- [ ] **Step 1: Write the failing tests**

Create `adapters/atproto/tests/books.rs`:

```rust
//! The books against a real Postgres (stage 4c, H4).
//!
//! What matters: an announcement and the `announced_rev` that records it
//! commit together or not at all; a commit on the announced history is a
//! `#commit` and one past a lost announcement a `#sync`; the mirror only
//! moves forward; the dirty marks queue oldest first and go with the member.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use atrium_api::types::string::Tid;
use brolly_atproto::books::{self, Announced};
use brolly_atproto::firehose::{self, Action, NewCommit, NewOp, SyncEvent};
use brolly_atproto::state;
use brolly_identity::db::{self, MIGRATOR};
use sqlx::PgPool;
use uuid::Uuid;

const DID: &str = "did:web:alice.brolly.test";

async fn fresh() -> (brolly_test_support::TestDb, PgPool) {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");
    let pool = db.pool.clone();
    (db, pool)
}

async fn a_user(pool: &PgPool, username: &str) -> Uuid {
    db::create_user(pool, username, None, "correct-horse-battery", "member")
        .await
        .expect("create user")
        .id
}

/// A real CID, deterministic in the seed.
fn a_cid(seed: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(seed.as_bytes());
    let mh = atrium_repo::Multihash::wrap(atrium_repo::blockstore::SHA2_256, &digest)
        .expect("a digest always wraps");
    atrium_repo::Cid::new_v1(atrium_repo::blockstore::DAG_CBOR, mh).to_string()
}

/// A signed commit, as far as the books care.
struct Commit {
    cid: String,
    prev: String,
    prev_data: String,
    record: String,
    rev: Tid,
    since: Tid,
}

impl Commit {
    /// The `n`th commit, based on `since`.
    fn after(n: u32, since: &Tid) -> Self {
        Commit {
            cid: a_cid(&format!("commit{n}")),
            prev: a_cid(&format!("commit{}", n - 1)),
            prev_data: a_cid(&format!("data{}", n - 1)),
            record: a_cid(&format!("record{n}")),
            rev: brolly_atproto::tid::mint_after(since),
            since: since.clone(),
        }
    }

    /// What `xrpc::announce` hands the books.
    fn new_commit(&self) -> NewCommit<'_> {
        NewCommit {
            did: DID,
            commit_cid: &self.cid,
            prev_cid: Some(&self.prev),
            rev: &self.rev,
            since_rev: Some(&self.since),
            prev_data: Some(&self.prev_data),
            ops: vec![NewOp {
                action: Action::Create,
                path: format!("app.bsky.feed.post/{}", self.rev.as_str()),
                record_cid: Some(self.record.clone()),
                prev_cid: None,
            }],
        }
    }
}

/// Alice's repo at genesis, as `state::create` leaves it.
async fn a_repo(pool: &PgPool) -> (Uuid, Tid) {
    let user = a_user(pool, "alice").await;
    let genesis = Tid::new("3kaaaaaaaaaaa".into()).unwrap();
    state::create(pool, user, &a_cid("commit0"), &genesis)
        .await
        .unwrap();
    (user, genesis)
}

/// The old path's compare-and-set, which moves the mirror before it
/// announces.
async fn advance(pool: &PgPool, user: Uuid, from: &str, to: &Commit) {
    state::advance(pool, user, from, &to.cid, &to.rev)
        .await
        .unwrap();
}

async fn announce(pool: &PgPool, user: Uuid, base: &Tid, commit: &Commit) -> Announced {
    let mut tx = pool.begin().await.unwrap();
    let announced = books::announce_in(&mut tx, user, base, &commit.new_commit())
        .await
        .unwrap();
    tx.commit().await.unwrap();
    announced
}

async fn sync(pool: &PgPool, user: Uuid, root: &str, rev: &Tid) -> SyncEvent {
    let mut tx = pool.begin().await.unwrap();
    let event = books::sync_in(&mut tx, user, DID, root, rev).await.unwrap();
    tx.commit().await.unwrap();
    event
}

#[tokio::test]
async fn a_commit_on_the_announced_history_is_its_own_commit() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    advance(&pool, user, &a_cid("commit0"), &c1).await;

    let Announced::Commit(event) = announce(&pool, user, &genesis, &c1).await else {
        panic!("announced_rev equals the base: a #commit");
    };
    assert_eq!(event.rev, c1.rev);
    assert_eq!(event.ops.len(), 1);

    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (c1.cid.clone(), c1.rev.clone(), c1.rev.clone())
    );
    assert!(matches!(
        firehose::since(&pool, None, 10).await.unwrap().as_slice(),
        [firehose::Event::Commit(_)]
    ));
}

#[tokio::test]
async fn a_commit_past_a_lost_announcement_is_a_sync_at_its_own_head() {
    // W0 committed and its announcement was lost; W1, based on W0, must not
    // paper over it with a #commit whose `since` a consumer never saw.
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    advance(&pool, user, &a_cid("commit0"), &c1).await;
    let c2 = Commit::after(2, &c1.rev);
    advance(&pool, user, &c1.cid, &c2).await;

    let Announced::Sync(event) = announce(&pool, user, &c1.rev, &c2).await else {
        panic!("announced_rev is behind the base: a #sync");
    };
    assert_eq!(
        (event.did.as_str(), event.commit_cid.as_str(), event.rev.as_str()),
        (DID, c2.cid.as_str(), c2.rev.as_str())
    );
    assert_eq!(
        state::load(&pool, user).await.unwrap().unwrap().announced_rev,
        c2.rev
    );
    let (commits, ops): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM atproto_firehose WHERE kind = 'commit'),
                (SELECT count(*) FROM atproto_firehose_ops)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((commits, ops), (0, 0), "nothing announced as a diff");
}

#[tokio::test]
async fn the_mirror_moves_forward_only() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;

    // The new path announces before anything moved the mirror: it moves.
    let c1 = Commit::after(1, &genesis);
    assert!(matches!(
        announce(&pool, user, &genesis, &c1).await,
        Announced::Commit(_)
    ));
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!((mirror.root_cid, mirror.rev), (c1.cid.clone(), c1.rev.clone()));

    // A pod head ahead of the mirror (a revert, Rollout 1): the pass's
    // #sync at that head moves the mirror up to it.
    let c2 = Commit::after(2, &c1.rev);
    sync(&pool, user, &c2.cid, &c2.rev).await;
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev.clone(), mirror.announced_rev),
        (c2.cid.clone(), c2.rev.clone(), c2.rev.clone())
    );

    // The guard, not a path anything takes (every caller syncs at the
    // current head): an older head never moves the mirror or what was
    // announced backwards.
    sync(&pool, user, &c1.cid, &c1.rev).await;
    let mirror = state::load(&pool, user).await.unwrap().unwrap();
    assert_eq!(
        (mirror.root_cid, mirror.rev, mirror.announced_rev),
        (c2.cid.clone(), c2.rev.clone(), c2.rev.clone())
    );
}

#[tokio::test]
async fn an_announcement_that_rolls_back_claims_nothing() {
    let (_db, pool) = fresh().await;
    let (user, genesis) = a_repo(&pool).await;
    let c1 = Commit::after(1, &genesis);
    advance(&pool, user, &a_cid("commit0"), &c1).await;

    let mut tx = pool.begin().await.unwrap();
    books::announce_in(&mut tx, user, &genesis, &c1.new_commit())
        .await
        .unwrap();
    drop(tx);

    assert_eq!(
        state::load(&pool, user).await.unwrap().unwrap().announced_rev,
        genesis
    );
    assert!(firehose::since(&pool, None, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn announcing_for_a_member_with_no_repo_is_an_error() {
    let (_db, pool) = fresh().await;
    let user = a_user(&pool, "alice").await;
    let genesis = Tid::new("3kaaaaaaaaaaa".into()).unwrap();
    let c1 = Commit::after(1, &genesis);
    let mut tx = pool.begin().await.unwrap();
    assert!(
        books::announce_in(&mut tx, user, &genesis, &c1.new_commit())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn the_dirty_marks_queue_oldest_first_and_clear() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    let bob = a_user(&pool, "bob").await;

    books::mark_dirty(&pool, bob).await.unwrap();
    books::mark_dirty(&pool, alice).await.unwrap();
    // Pin the order rather than race the clock: alice's mark is older.
    sqlx::query(
        "UPDATE atproto_dirty_repos SET marked_at = marked_at - interval '1 minute'
          WHERE user_id = $1",
    )
    .bind(alice)
    .execute(&pool)
    .await
    .unwrap();
    let marked_at = |user: Uuid| {
        let pool = pool.clone();
        async move {
            let (at,): (time::OffsetDateTime,) =
                sqlx::query_as("SELECT marked_at FROM atproto_dirty_repos WHERE user_id = $1")
                    .bind(user)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            at
        }
    };
    let first = marked_at(alice).await;

    // Marking again is idempotent and keeps the first mark.
    books::mark_dirty(&pool, alice).await.unwrap();
    assert_eq!(marked_at(alice).await, first);

    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![alice, bob]);
    assert_eq!(books::dirty(&pool, 1).await.unwrap(), vec![alice]);

    books::clear_dirty(&pool, alice).await.unwrap();
    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![bob]);

    // In a transaction: gone only if it commits.
    let mut tx = pool.begin().await.unwrap();
    books::clear_dirty_in(&mut tx, bob).await.unwrap();
    drop(tx);
    assert_eq!(books::dirty(&pool, 10).await.unwrap(), vec![bob]);
    let mut tx = pool.begin().await.unwrap();
    books::clear_dirty_in(&mut tx, bob).await.unwrap();
    tx.commit().await.unwrap();
    assert!(books::dirty(&pool, 10).await.unwrap().is_empty());

    // Clearing what is not marked is no error.
    books::clear_dirty(&pool, bob).await.unwrap();
}

#[tokio::test]
async fn a_deleted_members_mark_goes_with_them() {
    let (_db, pool) = fresh().await;
    let alice = a_user(&pool, "alice").await;
    books::mark_dirty(&pool, alice).await.unwrap();
    sqlx::query("DELETE FROM users WHERE id = $1")
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    assert!(books::dirty(&pool, 10).await.unwrap().is_empty());
}
```

`time` is already a dependency of `brolly-atproto`, so the test can name `time::OffsetDateTime`.

In `adapters/atproto/tests/repo_state.rs`, in `a_repo_records_where_it_points`, after the `loaded.rev` assertion, add:

```rust
    assert_eq!(
        loaded.announced_rev, rev,
        "no event announces genesis; a new repo's first #commit names it as since (stage 4c, H1)"
    );
```

- [ ] **Step 2: Run them to verify they fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto --test books --test repo_state > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head -3`
Expected: `exit=101`, `unresolved import \`brolly_atproto::books\`` and `no field \`announced_rev\``.

- [ ] **Step 3: Implement the books**

Create `adapters/atproto/src/books.rs`:

```rust
//! The books (stage 4c, H4): what the firehose has announced, and which
//! members may have a commit unannounced or a pod copy missing.
//!
//! Two records, both beside the mirror in Postgres:
//!
//! - **`atproto_repos.announced_rev`**, the rev of the last `#commit` or
//!   `#sync` the log holds for the repo. Only the transaction that appends
//!   that event moves it ([`announce_in`], [`sync_in`]), so it can't claim an
//!   announcement that rolled back (Decision L). Genesis and the migration
//!   set its starting value.
//! - **`atproto_dirty_repos`**, one row per member whose last write may have
//!   left something undone. A write marks it before it commits and clears it
//!   only when everything landed in order; the recovery pass resolves the
//!   rest.
//!
//! "Is anything unannounced" is `current head rev > announced_rev`, never a
//! comparison against the mirror's own `rev`, which the old path moves
//! before it announces.

use atrium_api::types::string::Tid;
use brolly_identity::db::DbError;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::firehose::{self, CommitEvent, Event, NewCommit, SyncEvent};

/// How a commit was announced (H4).
#[derive(Debug, Clone, PartialEq)]
pub enum Announced {
    /// The commit followed the announced history: its own `#commit`.
    Commit(CommitEvent),
    /// An earlier commit was never announced: one `#sync` at this commit
    /// instead, so nothing is skipped silently (Decision I).
    Sync(SyncEvent),
}

impl Announced {
    /// The event, for the in-process broadcast.
    pub fn into_event(self) -> Event {
        match self {
            Announced::Commit(event) => Event::Commit(event),
            Announced::Sync(event) => Event::Sync(event),
        }
    }
}

/// Mark `user_id` dirty, before a write commits. Idempotent: a member
/// already marked keeps their first mark, so the pass takes them in order.
pub async fn mark_dirty(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "INSERT INTO atproto_dirty_repos (user_id) VALUES ($1) ON CONFLICT (user_id) DO NOTHING",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Clear `user_id`'s mark. Clearing what is not marked is no error.
pub async fn clear_dirty(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query("DELETE FROM atproto_dirty_repos WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// [`clear_dirty`], inside the caller's transaction: the pass clears a row
/// in the same commit as the `#sync` that repairs it.
pub async fn clear_dirty_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
) -> Result<(), DbError> {
    sqlx::query("DELETE FROM atproto_dirty_repos WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Up to `limit` dirty members, oldest mark first.
pub async fn dirty(pool: &PgPool, limit: i64) -> Result<Vec<Uuid>, DbError> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT user_id FROM atproto_dirty_repos ORDER BY marked_at, user_id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Announce a commit inside the caller's transaction (H4 steps 1–3).
///
/// Reads the mirror row `FOR UPDATE`; if `announced_rev` equals the commit's
/// `base_rev`, the commit follows the announced history and gets its own
/// `#commit`; otherwise an earlier commit was never announced, and it gets
/// one `#sync` at its own head. Then the mirror moves forward to the commit
/// and `announced_rev` to its rev. Never touches the dirty row: the new path
/// clears it in the same transaction, the old path only after its pod copy.
pub async fn announce_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    base_rev: &Tid,
    commit: &NewCommit<'_>,
) -> Result<Announced, DbError> {
    let announced_rev = lock_mirror(tx, user_id).await?;
    let announced = if announced_rev == base_rev.as_str() {
        Announced::Commit(firehose::record_in(tx, commit).await?)
    } else {
        Announced::Sync(
            firehose::record_sync_in(tx, commit.did, commit.commit_cid, commit.rev).await?,
        )
    };
    advance_mirror(tx, user_id, commit.commit_cid, commit.rev).await?;
    Ok(announced)
}

/// One `#sync` at `head_root`/`head_rev` inside the caller's transaction:
/// the pass's repair for commits that landed unannounced (H4). The mirror
/// moves forward to the head and `announced_rev` to its rev, as in
/// [`announce_in`].
pub async fn sync_in(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    did: &str,
    head_root: &str,
    head_rev: &Tid,
) -> Result<SyncEvent, DbError> {
    lock_mirror(tx, user_id).await?;
    let event = firehose::record_sync_in(tx, did, head_root, head_rev).await?;
    advance_mirror(tx, user_id, head_root, head_rev).await?;
    Ok(event)
}

/// The mirror row, locked for the rest of the transaction, and what it says
/// was announced. A member with no repo has no row: `RowNotFound`.
async fn lock_mirror(tx: &mut Transaction<'_, Postgres>, user_id: Uuid) -> Result<String, DbError> {
    let (announced_rev,): (String,) =
        sqlx::query_as("SELECT announced_rev FROM atproto_repos WHERE user_id = $1 FOR UPDATE")
            .bind(user_id)
            .fetch_one(&mut **tx)
            .await?;
    Ok(announced_rev)
}

/// Move the mirror to `root`/`rev` if that is forward, never back — unlike
/// `state::advance`'s compare-and-set, which would refuse a mirror that lags
/// after a crash — and record `rev` as announced. Every expression reads
/// the row as it was before this statement.
async fn advance_mirror(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    root: &str,
    rev: &Tid,
) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE atproto_repos
            SET root_cid = CASE WHEN rev < $3 THEN $2 ELSE root_cid END,
                updated_at = CASE WHEN rev < $3 THEN now() ELSE updated_at END,
                rev = GREATEST(rev, $3),
                announced_rev = GREATEST(announced_rev, $3)
          WHERE user_id = $1",
    )
    .bind(user_id)
    .bind(root)
    .bind(rev.as_str())
    .execute(&mut **tx)
    .await?;
    Ok(())
}
```

In `adapters/atproto/src/lib.rs`, add `pub mod books;` after `pub mod blocks;`.

In `adapters/atproto/src/state.rs`, replace `RepoState` and `load`:

```rust
/// A repo's current position, as the mirror holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoState {
    pub root_cid: String,
    pub rev: Tid,
    /// The rev of the last `#commit` or `#sync` the firehose holds for this
    /// repo (stage 4c, H4), moved only by the transaction that appended it
    /// (`books`). Genesis sets it to the genesis rev, which no event
    /// announces.
    pub announced_rev: Tid,
}
```

```rust
pub async fn load(pool: &PgPool, user_id: Uuid) -> Result<Option<RepoState>, DbError> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT root_cid, rev, announced_rev FROM atproto_repos WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    row.map(|(root_cid, rev, announced_rev)| {
        Ok(RepoState {
            root_cid,
            rev: parse_rev(rev)?,
            announced_rev: parse_rev(announced_rev)?,
        })
    })
    .transpose()
}
```

- [ ] **Step 4: The `RepoState` literal in `head.rs`'s tests**

Chunk 1's `adapters/atproto/src/head.rs` `mod tests` builds the mirror with a helper; replace it with:

```rust
    fn mirror(root: &str, rev: &str) -> RepoState {
        RepoState {
            root_cid: root.to_string(),
            rev: tid(rev),
            // The books play no part in the current-head rule.
            announced_rev: tid(rev),
        }
    }
```

Then run `grep -rn "RepoState {" --include=*.rs adapters server | grep -v "pub struct"` and expect only `state::load`'s own literal and that helper. Any other hit gets `announced_rev` set to the same Tid as its `rev`.

- [ ] **Step 5: Run them to verify they pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t.log`
Expected: `exit=0`.

- [ ] **Step 6: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Then:

```bash
git add adapters/atproto/src/books.rs adapters/atproto/tests/books.rs adapters/atproto/src/lib.rs \
  adapters/atproto/src/state.rs adapters/atproto/tests/repo_state.rs adapters/atproto/src/head.rs
git commit -m "feat(atproto): the books — announce_in, sync_in and the dirty marks (H4)

announce_in reads the mirror FOR UPDATE and appends a #commit when
announced_rev equals the write's base, or one #sync at the new head when
an earlier commit was never announced, so a later write can't paper over
a lost announcement. It and sync_in move the mirror forward only and
record what was announced in the same transaction, so announced_rev
never claims an event that rolled back. The dirty marks are idempotent,
queue oldest first and cascade with the member. RepoState carries
announced_rev.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

### Task 2.3: The old path keeps the books (H4)

**Files:**
- Modify: `server/src/xrpc.rs` (`unrecorded`, the mark in `perform_write`, `announce` through `announce_in`, the clear in `commit_write`)
- Test: `server/tests/xrpc.rs` (`a_member` writes the pod head if Chunk 1 did not; helpers; five tests; Chunk 1's `a_pod_head_ahead_of_the_mirror_refuses_old_path_writes_until_the_mirror_catches_up` repairs through the books)

- [ ] **Step 0: `a_member` writes the pod head, as genesis does**

Run: `grep -n "head::write" server/tests/xrpc.rs`. If `a_member` already writes the pod head (Chunk 1), skip this step. Otherwise, in `a_member`, after the `brolly_atproto::state::create(…)` call, add:

```rust
    // The pod head, as genesis writes it (stage 4c, H1): the old path's pod
    // copy moves it only from the commit's base, so a member without one
    // would keep a dirty row after every write until the pass caught them up.
    h.stores
        .pod(user.id)
        .unwrap()
        .write(|w| brolly_atproto::head::write(w, &root.to_string(), &genesis_rev))
        .unwrap();
```

- [ ] **Step 1: Write the failing tests**

In `server/tests/xrpc.rs`, after `the_announcement_chains_to_the_previous_commit`, add:

```rust
// --- the books (stage 4c, H4) ------------------------------------------------------

/// Whether the member has a dirty row.
async fn is_dirty(h: &Harness, user: uuid::Uuid) -> bool {
    let (dirty,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM atproto_dirty_repos WHERE user_id = $1)",
    )
    .bind(user)
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    dirty
}

/// The mirror's head rev, and what the firehose has announced.
async fn mirror_books(h: &Harness, user: uuid::Uuid) -> (String, String) {
    sqlx::query_as("SELECT rev, announced_rev FROM atproto_repos WHERE user_id = $1")
        .bind(user)
        .fetch_one(&h.db.pool)
        .await
        .unwrap()
}

/// Every logged event, every kind, in order.
async fn all_events(h: &Harness) -> Vec<brolly_atproto::firehose::Event> {
    brolly_atproto::firehose::since(&h.db.pool, None, 100)
        .await
        .unwrap()
}

/// Make every insert into `table` fail until [`allow_inserts_into`]: the
/// announcement (or the dirty mark) failing after the write began. A
/// trigger, because the failure has to be Postgres's own: each test has a
/// database to itself, so nothing leaks.
async fn refuse_inserts_into(h: &Harness, table: &str) {
    sqlx::raw_sql(&format!(
        "CREATE OR REPLACE FUNCTION refuse_insert() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'inserts into % are refused', TG_TABLE_NAME; END $$;
         CREATE TRIGGER refuse_insert BEFORE INSERT ON {table}
             FOR EACH ROW EXECUTE PROCEDURE refuse_insert();"
    ))
    .execute(&h.db.pool)
    .await
    .unwrap();
}

async fn allow_inserts_into(h: &Harness, table: &str) {
    sqlx::raw_sql(&format!("DROP TRIGGER refuse_insert ON {table};"))
        .execute(&h.db.pool)
        .await
        .unwrap();
}

/// The pod head gone, as on a pod that predates it or whose old-path copy
/// failed (stage 4c, H1).
fn lose_the_pod_head(h: &Harness, user: uuid::Uuid) {
    h.stores
        .pod(user)
        .unwrap()
        .write(|w| w.replace_graph(brolly_atproto::head::GRAPH, &[]))
        .unwrap();
}

#[tokio::test]
async fn a_write_that_lands_in_order_leaves_the_books_clean() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("in order")).await;

    assert!(!is_dirty(&h, user_id).await, "the row comes off when everything landed");
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert_eq!(announced, rev);
    assert!(matches!(
        all_events(&h).await.as_slice(),
        [brolly_atproto::firehose::Event::Commit(_)]
    ));
}

#[tokio::test]
async fn a_write_whose_dirty_mark_fails_is_refused_before_it_commits() {
    // Postgres is down, and so would the announcement be (H3 step 5).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let before = mirror_books(&h, user_id).await;
    refuse_inserts_into(&h, "atproto_dirty_repos").await;

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("unrecorded")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(r.json()["error"], "InternalServerError");
    assert_eq!(r.json()["message"], "the write could not be recorded; try again");

    assert_eq!(mirror_books(&h, user_id).await, before, "the head did not move");
    assert!(all_events(&h).await.is_empty());
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))),
        None
    );
}

#[tokio::test]
async fn a_lost_announcement_leaves_the_row_and_the_mirror_ahead() {
    // The old path moved the mirror (state::advance), then its announcement
    // failed: the write still answers what landed, and the books say so.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("unannounced")).await;
    allow_inserts_into(&h, "atproto_firehose").await;

    assert!(is_dirty(&h, user_id).await);
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert!(announced < rev, "announced {announced}, head {rev}");
    assert!(all_events(&h).await.is_empty());
}

#[tokio::test]
async fn the_write_after_a_lost_announcement_announces_a_sync_and_keeps_the_row() {
    // W0's announcement fails; W1 lands before the pass. W1 must not
    // announce a #commit whose `since` no consumer saw: one #sync at W1's
    // head instead, and the row stays for the pass (H4).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("W0")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(2), post("W1")).await;

    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    match all_events(&h).await.as_slice() {
        [brolly_atproto::firehose::Event::Sync(sync)] => {
            assert_eq!(sync.rev, mirror.rev.as_str());
            assert_eq!(sync.commit_cid, mirror.root_cid);
            assert_eq!(sync.did, format!("did:web:alice.{BASE}"));
        }
        other => panic!("expected one #sync and nothing else, got {other:?}"),
    }
    assert_eq!(mirror.announced_rev, mirror.rev);
    assert!(is_dirty(&h, user_id).await, "a #sync never clears the old path's row");
}

#[tokio::test]
async fn a_write_to_a_pod_whose_head_is_behind_copies_its_records_and_keeps_the_row() {
    // The pod head is absent (a pod from before it, or a lost copy): the
    // records still land, the head stays behind, and the pass catches it
    // up (H4, the old path's books).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    lose_the_pod_head(&h, user_id);
    create(&h, &cookie, POST, &tid(1), post("copied, headless")).await;

    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))).unwrap()["text"],
        "copied, headless"
    );
    assert_eq!(brolly_atproto::head::read(&pod.read_store()).unwrap(), None);
    assert!(is_dirty(&h, user_id).await);
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert_eq!(announced, rev, "the announcement itself was in order");
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- a_write_that_lands a_write_whose_dirty a_lost_announcement the_write_after a_write_to_a_pod > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |panicked" /tmp/t.log | head -12`
Expected: `exit=101`, all five failing: `a_write_that_lands…` on `assert_eq!(announced, rev)` (the old `announce` never moves `announced_rev` off genesis); `a_write_whose_dirty_mark…` on status `200`; `a_lost_announcement…` and `a_write_to_a_pod…` on `assert!(is_dirty…)` (nothing writes a row yet); `the_write_after…` with `expected one #sync and nothing else, got [Commit(…)]`.

- [ ] **Step 3: Implement**

In `server/src/xrpc.rs`, after `write_conflict`, add:

```rust
/// The write's dirty mark could not be recorded (stage 4c, H4): Postgres is
/// down, and so would the announcement be, so nothing is committed.
fn unrecorded() -> Response {
    xrpc_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "InternalServerError",
        "the write could not be recorded; try again",
    )
}
```

In `perform_write`, immediately before the `// Compare-and-set: the head moves only from the root this write read,` comment, add:

```rust
        // The books (stage 4c, H4): the member is marked dirty before the
        // commit, so a commit whose announcement or pod copy is then lost is
        // one the recovery pass finds. Here rather than before the loop, so a
        // write the gate or `apply` refuses leaves no row; one refused after
        // this (a lost race) leaves its row, which the pass deletes.
        // Idempotent across the retries.
        if let Err(e) = brolly_atproto::books::mark_dirty(&state.pool, user.id).await {
            tracing::error!(error = %e, user = %user.id, "marking a write dirty failed; refusing it");
            return Err(unrecorded());
        }
```

Replace `announce` (its doc comment and body) with:

```rust
/// Announce a landed commit through the books and hand the event to attached
/// consumers (stage 4c, H4). `true` when it took the `#commit` branch — the
/// commit followed the announced history — and the transaction committed.
///
/// `announce_in` reads the mirror `FOR UPDATE`: a `#commit` when
/// `announced_rev` equals this write's base, otherwise one `#sync` at this
/// commit, so a write can't paper over an earlier lost announcement. The
/// event and `announced_rev` commit together, before the broadcast: a
/// consumer that misses the broadcast resumes from the log, but an event
/// broadcast and never logged is invisible to anyone who reconnects.
///
/// The broadcast is the **fast path**, not the correctness mechanism (1, G):
/// the notify riding the transaction is what the shared listener turns into a
/// rebroadcast; the duplicate is absorbed by the consumer's seq dedupe.
///
/// A failure here does not fail the write. The commit already landed; the
/// member stays dirty, and the recovery pass announces it with one `#sync`.
async fn announce(state: &AppState, user: &User, landed: &Landed) -> bool {
    let did = did_of(user, state);
    let applied = &landed.applied;
    let commit_cid = applied.commit.to_string();
    let prev_data = applied.prev_data.to_string();
    let commit = brolly_atproto::firehose::NewCommit {
        did: &did,
        commit_cid: &commit_cid,
        prev_cid: Some(&landed.prev_cid),
        rev: &applied.rev,
        since_rev: Some(&applied.since_rev),
        prev_data: Some(&prev_data),
        ops: applied
            .ops
            .iter()
            .map(|op| brolly_atproto::firehose::NewOp {
                action: op.action,
                path: op.path.clone(),
                record_cid: op.record_cid.as_ref().map(atrium_repo::Cid::to_string),
                prev_cid: op.prev_cid.as_ref().map(atrium_repo::Cid::to_string),
            })
            .collect(),
    };
    let announced = async {
        let mut tx = state.pool.begin().await?;
        let announced =
            brolly_atproto::books::announce_in(&mut tx, user.id, &landed.prev_rev, &commit)
                .await?;
        tx.commit().await?;
        Ok::<_, DbError>(announced)
    }
    .await;
    match announced {
        Ok(announced) => {
            let in_order = matches!(announced, brolly_atproto::books::Announced::Commit(_));
            // `send` fails only when nobody is listening, which is normal.
            let _ = state.commits.send(announced.into_event());
            in_order
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                user = %user.id,
                "recording a firehose event failed; the recovery pass announces it"
            );
            false
        }
    }
}
```

In `commit_write`, replace the body of the `finish_holding` closure (from `let landed = perform_write(…)` through `Ok(landed)`) with:

```rust
        let landed = perform_write(&state, &user, writes, head).await?;
        let _ = tell.send(landed.clone());
        let in_order = announce(&state, &user, &landed).await;
        let copied = ingest_written(&state, &user, &landed).await;
        if copied.records && !copied.head {
            tracing::debug!(
                user = %user.id,
                "the pod head was not at this commit's base; it stays behind its mirror until catch-up"
            );
        }
        // The old path announces before its pod copy, so its row comes off
        // only after both, and only when the announcement was the commit's
        // own #commit and the copy moved the pod head (H4). A #sync, a lost
        // announcement or a pod left behind keep it for the recovery pass.
        if in_order
            && copied.head
            && let Err(e) = brolly_atproto::books::clear_dirty(&state.pool, user.id).await
        {
            tracing::warn!(
                error = %e,
                user = %user.id,
                "clearing a write's dirty mark failed; the recovery pass clears it"
            );
        }
        Ok(landed)
```

(The `copied.records && !copied.head` debug line is Chunk 1's, kept: it is the one read of `CopyOutcome.records`, without which clippy's `dead_code` fails the build.)

Leave `ingest_written` as Chunk 1 left it. If `brolly_atproto::firehose::record` now has no caller in `server/`, that is expected: it stays public for the tests and any caller that keeps no books.

- [ ] **Step 3b: Chunk 1's revert test repairs through the books**

Chunk 1's `a_pod_head_ahead_of_the_mirror_refuses_old_path_writes_until_the_mirror_catches_up` repairs the mirror "by hand" with `state::advance`, which moves the mirror and not `announced_rev`. From Step 3 the next write's `announce_in` then sees `announced_rev` behind its base and logs a `#sync`, not a `#commit`, so the test's `commits(…).last()` is the first write's commit and its `prev_cid` assertion fails (`left: Some("<the genesis root>")`, `right: Some("<ahead>")`). Run it to see that:

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc a_pod_head_ahead_of_the_mirror > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |panicked|left:|right:" /tmp/t.log | head`
Expected: `exit=101`, the `prev_cid` assertion (`built on the pod head, not a fork from the mirror`).

In that test, replace the repair:

```rust
    // The pass's repair, by hand: the mirror moves forward to the pod head.
    brolly_atproto::state::advance(&h.db.pool, user_id, &behind.root_cid, &ahead, &ahead_rev)
        .await
        .unwrap();
```

with:

```rust
    // The pass's repair, by hand (stage 4c, H4): one #sync at the pod head,
    // which moves the mirror and what was announced forward together.
    let mut tx = h.db.pool.begin().await.unwrap();
    brolly_atproto::books::sync_in(
        &mut tx,
        user_id,
        &format!("did:web:alice.{BASE}"),
        &ahead,
        &ahead_rev,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
```

The next write then follows the announced history and logs a `#commit` built on `ahead`. (`behind` is still read by the 409 half of the test.) Task 2.4 replaces this by-hand repair with the pass itself.

- [ ] **Step 4: Run them to verify they pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t.log`
Expected: `exit=0` (the firehose tests above, `a_write_is_announced_on_the_firehose` and the chain test included: on the announced history every write is still a `#commit`).

- [ ] **Step 5: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Then:

```bash
git add server/src/xrpc.rs server/tests/xrpc.rs
git commit -m "feat(xrpc): the old path keeps the books (H4)

A write marks its member dirty before the compare-and-set (a 503 if
Postgres can't take the mark, before anything commits), announces
through announce_in, and clears the row only after its pod copy, when
the announcement was its own #commit and the copy moved the pod head.
So a lost announcement, a later write landing on top of one (which now
announces a #sync rather than papering over the gap), and a pod copy
that left the head behind all keep the row for the recovery pass.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

### Task 2.4: The recovery pass (H4, H10's catch-up)

**Files:**
- Create: `server/src/recovery.rs`
- Modify: `server/src/lib.rs` (`pub mod recovery;`)
- Modify: `server/src/main.rs` (spawn after the bind)
- Modify: `server/src/member_locks.rs` (`finish_holding`'s doc: the firehose is repaired now)
- Modify: `server/src/xrpc.rs` (`settle`'s log line and doc)
- Test: `server/tests/xrpc.rs` (the harness keeps its `AppState`; nine tests; Chunk 1's revert test repairs through the pass)

- [ ] **Step 1: The harness keeps its state**

In `server/tests/xrpc.rs`, add to `struct Harness`, after `nonce_secret`:

```rust
    /// The state the router was built from, so a test can run the recovery
    /// pass against the same pool, stores, locks and channel (stage 4c, H4).
    state: AppState,
```

In `harness_with`, the router is built today as `let router = app(\n        AppState { … },\n        "server/static",\n    );`. Bind the literal instead: replace the opening `let router = app(` and `AppState {` lines with `let state = AppState {`, and the closing `},` / `"server/static",` / `);` lines with `};` (`cargo fmt` re-indents the fields). Then build the router from a clone and keep the state:

```rust
    let router = app(state.clone(), "server/static");
    Harness {
        db,
        _dir: dir,
        router,
        stores,
        commits,
        nonce_secret,
        state,
    }
```

- [ ] **Step 2: Write the failing tests**

Add `use brolly_server::recovery::{self, PassReport};` to the file's `use` block (after `use brolly_server::{AppState, app};`). After the Task 2.3 tests (`a_write_to_a_pod_whose_head_is_behind…`), add:

```rust
#[tokio::test]
async fn the_pass_repairs_a_lost_announcement_with_one_sync() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("unannounced")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    let mut witness = h.commits.subscribe();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport { dirty: 1, synced: 1, cleared: 1, ..PassReport::default() }
    );

    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mirror.announced_rev, mirror.rev);
    assert!(!is_dirty(&h, user_id).await);
    match all_events(&h).await.as_slice() {
        [brolly_atproto::firehose::Event::Sync(sync)] => {
            assert_eq!(sync.rev, mirror.rev.as_str());
            assert_eq!(sync.commit_cid, mirror.root_cid);
        }
        other => panic!("expected one #sync, got {other:?}"),
    }
    let sent = tokio::time::timeout(std::time::Duration::from_secs(5), witness.recv())
        .await
        .expect("the pass broadcasts what it logged")
        .unwrap();
    assert!(matches!(sent, brolly_atproto::firehose::Event::Sync(_)));

    // Nothing is announced twice.
    assert_eq!(recovery::pass(&h.state).await, PassReport::default());
    assert_eq!(all_events(&h).await.len(), 1);
}

#[tokio::test]
async fn the_pass_catches_up_a_pod_behind_its_mirror() {
    // An old-path pod copy lost: the record and the head missing from the
    // pod. Catch-up rebuilds the records from the mirror's MST and writes
    // the pod head (H10, before Rollout 3: the old location).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("lost from the pod")).await;
    let pod = h.stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    brolly_atproto::ingest::in_one_write(&pod, |w| {
        brolly_atproto::ingest::remove_resource(w, &root, &resource(POST, &tid(1)))
    })
    .unwrap();
    lose_the_pod_head(&h, user_id);
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport { dirty: 1, caught_up: 1, cleared: 1, ..PassReport::default() }
    );

    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))).unwrap()["text"],
        "lost from the pod"
    );
    let head = brolly_atproto::head::read(&pod.read_store())
        .unwrap()
        .expect("the pod head, written by the catch-up");
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((head.root, head.rev), (mirror.root_cid, mirror.rev));
    assert!(!is_dirty(&h, user_id).await);
    assert_eq!(all_events(&h).await.len(), 1, "nothing was unannounced: no #sync");
}

#[tokio::test]
async fn the_pass_catches_up_an_inactive_member_too() {
    // Their repo state is still true; the pass has no activity check.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("before")).await;
    lose_the_pod_head(&h, user_id);
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(report.caught_up, 1, "{report:?}");
    let pod = h.stores.pod(user_id).unwrap();
    assert!(brolly_atproto::head::read(&pod.read_store()).unwrap().is_some());
    assert!(!is_dirty(&h, user_id).await);
}

#[tokio::test]
async fn the_pass_deletes_a_row_with_nothing_to_repair() {
    // W0 lost its announcement and W1 announced the #sync: everything is
    // announced and the pod is level, so the row just goes.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    refuse_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(1), post("W0")).await;
    allow_inserts_into(&h, "atproto_firehose").await;
    create(&h, &cookie, POST, &tid(2), post("W1")).await;
    assert!(is_dirty(&h, user_id).await);

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport { dirty: 1, cleared: 1, ..PassReport::default() }
    );
    assert!(!is_dirty(&h, user_id).await);
    assert_eq!(all_events(&h).await.len(), 1, "only W1's #sync");
}

#[tokio::test]
async fn the_pass_leaves_a_member_whose_pod_cannot_be_opened() {
    let h = harness().await;
    let user = db::create_user(&h.db.pool, "bob", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    let genesis = brolly_atproto::tid::Tid::new(tid(1)).unwrap();
    brolly_atproto::state::create(&h.db.pool, user.id, "bafyreinotread", &genesis)
        .await
        .unwrap();
    // A file where the pod's directory would be: the store can't open it.
    std::fs::write(
        h._dir.path().join("users").join(user.id.to_string()),
        b"not a pod",
    )
    .unwrap();
    brolly_atproto::books::mark_dirty(&h.db.pool, user.id)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport { dirty: 1, failed: 1, ..PassReport::default() }
    );
    assert!(is_dirty(&h, user.id).await, "left for the next pass");
}

#[tokio::test]
async fn the_spawned_pass_runs_at_once() {
    // The startup run (H4): the first tick is immediate, not a minute away.
    let h = harness().await;
    let (user_id, _) = a_member(&h, "alice").await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();

    recovery::spawn(h.state.clone());
    for _ in 0..100 {
        if !is_dirty(&h, user_id).await {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the spawned pass did not run within five seconds");
}

/// Take the pod's storage root away: its `pim:Storage` type, in whatever
/// graph holds it, through the test-only raw store (so the metadata graph is
/// never named here). Every resource write is then refused with `NoRoot` — a
/// real store failure for the old path's pod copy — while the head graph
/// still reads. Returns what it took, for [`restore_the_storage_root`].
fn take_the_storage_root(h: &Harness, user: uuid::Uuid) -> Vec<oxigraph::model::Quad> {
    let pod = h.stores.pod(user).unwrap();
    let raw = pod.raw_store();
    let storage: Vec<oxigraph::model::Quad> = raw
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::RDF_TYPE)),
            Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::PIM_STORAGE).into()),
            None,
        )
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!storage.is_empty(), "the pod has a storage root to take");
    for quad in &storage {
        raw.remove(quad).unwrap();
    }
    storage
}

fn restore_the_storage_root(h: &Harness, user: uuid::Uuid, storage: &[oxigraph::model::Quad]) {
    let pod = h.stores.pod(user).unwrap();
    for quad in storage {
        pod.raw_store().insert(quad).unwrap();
    }
}

#[tokio::test]
async fn the_pass_catches_up_after_a_pod_copy_the_store_refused() {
    // A real old-path pod-copy failure: the commit and its announcement land,
    // the store refuses the copy, so neither the record nor the head moves
    // and the row stays. Once the store takes writes again, the pass
    // rebuilds the pod from the mirror (H4, H10).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis = pod_head(&h, user_id).expect("genesis wrote the pod head");
    let storage = take_the_storage_root(&h, user_id);

    create(&h, &cookie, POST, &tid(1), post("the store refused the copy")).await;
    let pod = h.stores.pod(user_id).unwrap();
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))),
        None,
        "the copy did not land"
    );
    assert_eq!(pod_head(&h, user_id), Some(genesis), "nor did the head move");
    assert!(is_dirty(&h, user_id).await);
    let (rev, announced) = mirror_books(&h, user_id).await;
    assert_eq!(announced, rev, "the announcement itself was in order");

    restore_the_storage_root(&h, user_id, &storage);
    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport { dirty: 1, caught_up: 1, cleared: 1, ..PassReport::default() }
    );
    assert_eq!(
        brolly_atproto::ingest::read(&pod.read_store(), &resource(POST, &tid(1))).unwrap()["text"],
        "the store refused the copy"
    );
    assert_pod_head_at_the_mirror(&h, user_id, "the pass").await;
    assert!(!is_dirty(&h, user_id).await);
}

#[tokio::test]
async fn the_pass_repairs_a_pod_whose_refused_write_kept_the_row() {
    // A write refused while the pod is behind leaves the row it found: only
    // a write that landed everything in order may clear it (H3 step 7, H4).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    lose_the_pod_head(&h, user_id);
    create(&h, &cookie, POST, &tid(1), post("copied, headless")).await;
    assert!(is_dirty(&h, user_id).await);

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("occupied")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.text());
    assert_eq!(refused.json()["error"], "InvalidSwap");
    assert!(is_dirty(&h, user_id).await, "the refusal kept the row");
    assert_eq!(pod_head(&h, user_id), None, "and the pod is still behind");

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport { dirty: 1, caught_up: 1, cleared: 1, ..PassReport::default() }
    );
    assert_pod_head_at_the_mirror(&h, user_id, "the pass").await;
}

#[tokio::test]
async fn the_pass_announces_a_gap_from_before_the_migration() {
    // The migration backfills announced_rev from the log and marks dirty
    // every repo whose last announcement is behind its head (H1): the pass
    // then announces that gap with exactly one #sync at the head.
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis_rev = mirror(&h, user_id).await.rev;
    create(&h, &cookie, POST, &tid(1), post("announced, then forgotten")).await;
    // What the backfill leaves for a repo whose last #commit is missing.
    sqlx::query("UPDATE atproto_repos SET announced_rev = $1 WHERE user_id = $2")
        .bind(genesis_rev.as_str())
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport { dirty: 1, synced: 1, cleared: 1, ..PassReport::default() }
    );
    let head = mirror(&h, user_id).await;
    let syncs: Vec<_> = all_events(&h)
        .await
        .into_iter()
        .filter_map(|event| match event {
            brolly_atproto::firehose::Event::Sync(sync) => Some(sync),
            _ => None,
        })
        .collect();
    assert_eq!(syncs.len(), 1, "exactly one #sync");
    assert_eq!(
        (syncs[0].commit_cid.as_str(), syncs[0].rev.as_str()),
        (head.root_cid.as_str(), head.rev.as_str())
    );
    assert_eq!(head.announced_rev, head.rev);
    assert!(!is_dirty(&h, user_id).await);
}
```

- [ ] **Step 2b: Chunk 1's revert test repairs through the pass**

In `a_pod_head_ahead_of_the_mirror_refuses_old_path_writes_until_the_mirror_catches_up`, replace the by-hand `books::sync_in` block Task 2.3 Step 3b put there (from `// The pass's repair, by hand (stage 4c, H4)` through `tx.commit().await.unwrap();`) with the pass itself. The refused write marked the member dirty before its compare-and-set, the pod head is ahead (not behind), and its rev is past `announced_rev`, so the pass appends one `#sync` at the pod head and moves the mirror up to it:

```rust
    // The pass's repair (stage 4c, H4): the refused write left its row, and
    // the pod head is past what was announced, so one #sync at the pod head
    // moves the mirror and what was announced forward together.
    let report = recovery::pass(&h.state).await;
    assert_eq!(
        report,
        PassReport { dirty: 1, synced: 1, cleared: 1, ..PassReport::default() }
    );
```

- [ ] **Step 3: Run them to verify they fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc the_pass > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head -3`
Expected: `exit=101`, `unresolved import \`brolly_server::recovery\``.

- [ ] **Step 4: Implement the pass**

Create `server/src/recovery.rs`:

```rust
//! The recovery pass (stage 4c, H4, H10): every committed write is
//! announced, and every pod reaches its repo's head, eventually.
//!
//! A write marks its member dirty (`atproto_dirty_repos`) before it commits,
//! and clears the mark only when its announcement was its own `#commit` and
//! its pod copy moved the pod head. Every other outcome — a lost
//! announcement, a pod copy that failed or left the head behind, a later
//! write that announced a `#sync` over a gap — leaves the row, and this pass
//! resolves it, once at startup and then every minute, holding the member's
//! lock so it can't race an in-flight write:
//!
//! - **the pod head behind the mirror, or absent:** catch the pod up, its
//!   records from the mirror's MST and then its head (`resync::rebuild`, at
//!   the old location until Rollout 3);
//! - **the current head past `announced_rev`:** one `#sync` at that head, the
//!   mirror moved forward to it and the row deleted, in one transaction;
//! - **otherwise:** delete the row.
//!
//! A member whose pod can't be opened, or whose catch-up fails, keeps the row
//! and is retried on the next pass. Inactive members are repaired the same
//! way: their repo state is still true, and relays ignore events for
//! inactive accounts.

use std::time::Duration;

use brolly_atproto::{books, firehose, head, resync, state as repo_state};
use brolly_identity::db::{self, DbError};
use uuid::Uuid;

use crate::AppState;

/// How often the pass runs after its first, immediate run (H4).
pub const PERIOD: Duration = Duration::from_secs(60);

/// How many dirty members one pass takes, oldest mark first (H4's cost).
pub const DIRTY_PER_PASS: i64 = 100;

/// What one pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PassReport {
    /// Dirty members taken.
    pub dirty: usize,
    /// Pods caught up to their mirror.
    pub caught_up: usize,
    /// `#sync` events appended.
    pub synced: usize,
    /// Rows deleted after a repair (or with nothing to repair).
    pub cleared: usize,
    /// Members deleted between the read of the dirty rows and their repair:
    /// their row went with them (`ON DELETE CASCADE`), so nothing was
    /// cleared.
    pub gone: usize,
    /// Members left dirty for the next pass.
    pub failed: usize,
}

/// One pass over up to [`DIRTY_PER_PASS`] dirty members.
pub async fn pass(state: &AppState) -> PassReport {
    let mut report = PassReport::default();
    let members = match books::dirty(&state.pool, DIRTY_PER_PASS).await {
        Ok(members) => members,
        Err(e) => {
            tracing::error!(error = %e, "the recovery pass cannot read the dirty members");
            return report;
        }
    };
    report.dirty = members.len();
    for member in members {
        match repair(state, member).await {
            Ok(repaired) if repaired.gone => report.gone += 1,
            Ok(repaired) => {
                report.cleared += 1;
                report.caught_up += usize::from(repaired.caught_up);
                report.synced += usize::from(repaired.synced);
            }
            Err(e) => {
                report.failed += 1;
                tracing::error!(
                    user = %member,
                    error = %e,
                    "a dirty member could not be repaired; the next pass retries"
                );
            }
        }
    }
    report
}

/// Run the pass now, then every [`PERIOD`], for the life of the process.
/// Spawned after the listener binds, so a slow first pass can't fail a
/// healthcheck; writes that arrive before it reaches a member are safe, since
/// they take the same lock and compare against `announced_rev` (H4).
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(PERIOD);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            // The first tick completes at once: the startup run.
            ticks.tick().await;
            let report = pass(&state).await;
            if report != PassReport::default() {
                tracing::info!(
                    dirty = report.dirty,
                    caught_up = report.caught_up,
                    synced = report.synced,
                    cleared = report.cleared,
                    gone = report.gone,
                    failed = report.failed,
                    "the recovery pass ran"
                );
            }
        }
    });
}

/// What one member's repair did; the row is gone whenever this is `Ok`.
#[derive(Default)]
struct Repaired {
    /// The member was deleted before the pass reached them.
    gone: bool,
    caught_up: bool,
    synced: bool,
}

async fn repair(state: &AppState, member: Uuid) -> Result<Repaired, String> {
    // Not re-entrant, and nothing below takes it again.
    let _held = state.member_locks.lock(member).await;

    let Some(user) = db::find_by_id(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    else {
        // Deleted since the read: the row went with them (ON DELETE CASCADE).
        return Ok(Repaired {
            gone: true,
            ..Repaired::default()
        });
    };
    let Some(mirror) = repo_state::load(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    else {
        // No repo, so nothing to announce or copy.
        books::clear_dirty(&state.pool, member)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(Repaired::default());
    };
    let pod_head = {
        let pod = state
            .stores
            .pod(member)
            .map_err(|e| format!("the pod can't be opened: {e}"))?;
        head::read(&pod.read_store()).map_err(|e| format!("the pod head can't be read: {e}"))?
    };
    let current = head::current(pod_head.as_ref(), &mirror);
    let mut repaired = Repaired::default();

    if current.pod_behind {
        // H10's catch-up, against the mirror (the current head when the pod
        // is behind). `rebuild` writes the pod head only if every record
        // landed; a failure leaves the row.
        let rebuilt = resync::rebuild(
            &state.pool,
            &state.stores,
            &user,
            &state.base_domain,
            &current,
        )
        .await
        .map_err(|e| format!("catch-up: {e}"))?;
        if !rebuilt.failed.is_empty() {
            return Err(format!(
                "catch-up left {} resources unwritten: {:?}",
                rebuilt.failed.len(),
                rebuilt.failed
            ));
        }
        repaired.caught_up = true;
    }

    if current.rev.as_str() > mirror.announced_rev.as_str() {
        // Commits landed unannounced, perhaps several: one #sync at the
        // current head, which can't rewind a consumer (Decision I), the
        // mirror forward to it, and the row gone, in one transaction.
        let did = crate::xrpc::did_of(&user, state);
        let event = async {
            let mut tx = state.pool.begin().await?;
            let event = books::sync_in(&mut tx, member, &did, &current.root, &current.rev).await?;
            books::clear_dirty_in(&mut tx, member).await?;
            tx.commit().await?;
            Ok::<_, DbError>(event)
        }
        .await
        .map_err(|e| format!("the #sync: {e}"))?;
        // `send` fails only when nobody is listening, which is normal.
        let _ = state.commits.send(firehose::Event::Sync(event));
        repaired.synced = true;
    } else {
        books::clear_dirty(&state.pool, member)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(repaired)
}
```

In `server/src/lib.rs`, add `pub mod recovery;` after `pub mod ratelimit;`.

In `server/src/main.rs`, after the `tokio::spawn(brolly_atproto::firehose::listen(…));` statement and before the relay block, add:

```rust
    // The recovery pass (stage 4c, H4): once now, then every minute. After
    // the bind, so a slow first pass can't fail a healthcheck; it repairs
    // lost announcements with one #sync and catches up pods left behind
    // their mirror.
    brolly_server::recovery::spawn(state.clone());
```

In `server/src/member_locks.rs`, replace the last paragraph of `finish_holding`'s doc comment (from `/// Detached, not immortal:`) with:

```rust
/// Detached, not immortal: a runtime shutting down cancels the task
/// silently, wherever it is. The member's dirty row (stage 4c, H4) outlives
/// it: the recovery pass announces a commit whose event was not recorded and
/// catches up a pod copy that did not land.
```

In `server/src/xrpc.rs`'s `settle`, change the doc's `which is logged, and \`brolly-admin atproto resync\` repairs the pod (not the firehose)` to `which is logged, and the recovery pass repairs both (stage 4c, H4)`, and the log message `"a committed write's follow-through did not finish: its announcement or pod copy may be missing; resync repairs the pod"` to `"a committed write's follow-through did not finish: its announcement or pod copy may be missing; the recovery pass repairs them"`.

- [ ] **Step 5: Run them to verify they pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t.log`
Expected: `exit=0`.

Run: `cargo test -p brolly-server --lib member_locks > /tmp/t2.log 2>&1; echo exit=$?`
Expected: `exit=0`.

- [ ] **Step 6: Run it for real once**

Start a local server against a scratch database (as the developer normally does) and confirm the log carries no `the recovery pass cannot read the dirty members` error at startup; with no dirty rows the pass logs nothing. Stop only the server you started.

- [ ] **Step 7: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Then:

```bash
git add server/src/recovery.rs server/src/lib.rs server/src/main.rs server/src/member_locks.rs \
  server/src/xrpc.rs server/tests/xrpc.rs
git commit -m "feat(server): the recovery pass announces and catches up (H4, H10)

Once at startup, after the bind, and every minute, the pass takes up to
100 dirty members, oldest first, under each member's lock. A pod head
behind its mirror (or absent) is caught up with resync::rebuild against
the mirror; a current head past announced_rev gets one #sync at that
head, the mirror moved forward and the row deleted in one transaction,
then the broadcast; anything else just loses its row. A pod that can't
be opened or a catch-up that fails keeps the row for the next pass.
Inactive members are repaired the same way.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

---

## Chunk 3: /~/at/, the guard, and relocation (Rollout 3; H0, H2, H10)

Ends with: records living at `/~/at/{NSID}/{rkey}` behind a store-level guard the server and `brolly-admin` install; Solid writes to a record position refused (409) and to a malformed one under `/~/at/` refused (422); a collection made over Solid getting the collection ACL; the cutover recorded once; and every pod relocated once, by the pass (20 a tick), by the old path before it writes, by genesis (a new pod is born relocated) or by `brolly-admin atproto resync`. Tasks 3.1–3.3 are dormant library code (SPEC CONFLICT 7); Task 3.4 is the one deployable switch-over commit.

> **Note for the plan owner** (where this chunk departs from the skeleton or the spec, and why):
>
> 1. **`Pod::open` gains a second argument** (`Option<Arc<dyn ReservedSpace>>`), so `StoreManager` can hand each pod its guard. It is `pub(crate)`; the six in-crate test call sites (`resources/upgrade.rs`, `resources/settings.rs`) pass `None`.
> 2. **`remove` refuses a `Reserved` position before it looks for the resource**, so a non-record left at a record's position in a `/~/at/` that predates this part (the adoption case) is a 409 on DELETE until plan (b), not "deletable" as the spec's Testing line says. Only `Malformed` leftovers are deletable in plan (a). The spec's "it stays deletable (H6's DELETE)" is H6, which is plan (b).
> 3. **A collection created over Solid gets its ACL in the same write as the container.** `brolly-solid` can't depend on `brolly-atproto` (the adapters rule), so `ldp::put_if`, `append_if` and `patch_if` take an `OnNewCollection` hook (`&dyn Fn(&mut PodWrite<'_>, &str) -> Result<(), StoreError>`), run inside their `in_write` after `put_in`/`append_in`/`patch_in` whenever the created target classifies as `Collection` (new public `PodWrite::classify`, which returns `Result<Class, StoreError>` because it reads the storage root). `server/src/pod.rs` passes a closure writing the collection ACL and, if missing, `/~/at/.acl`; a hook failure rolls the container back and is a 500. PATCH gets the hook rather than a guard refusal of a PATCH-create, so all three creating methods behave alike. The no-precondition wrappers (`put`, `append`, `patch`) pass `ldp::nothing_more`.
> 4. **A member who re-creates `/~/at/` itself over Solid** gets `/~/at/.acl` only when their next collection is made (by either protocol) or their next record write lands. Until then `/~/at/` is governed by the root's ACL (owner only).
> 5. **The xrpc harness's `a_member` lays the pod out the way genesis does** (`/~/at/`, its ACL, the mark, `relocated_at`), so the pass has nothing to relocate in tests that don't ask for it. Tests that need a 4b-shaped pod use `an_unrelocated_member`. This depends on Chunk 2's `Harness.state`, `lose_the_pod_head`, `recovery::{pass, PassReport}` and `repair`'s structure as written in `/tmp/plan-a-chunk-2.md`; if Chunk 2 lands differently, Task 3.4 Step 3e and 3g follow its names.
> 6. **`lose_the_pod_head` (Chunk 2) keeps the layout mark from Task 3.4 on.** A pod head absent *and* unmarked is now an unrelocated pod, which the old path relocates before writing (writing a head), so the Chunk 1/2 tests that pin "a write to a headless pod writes no head" need the mark kept to keep meaning what they say. `head::relocated` (Chunk 1's private `relocated`) is made public for this and for relocation's `AlreadyMarked` check, which must see a mark even with no `brolly:root` beside it.
> 7. **MST records whose position isn't `Reserved` are skipped and logged, not a failure.** The only such records are pre-4b rkeys ending `.acl`/`.meta` (4b's H5 refuses new ones), and failing on them would leave those pods unrelocatable for ever. They stay in the repo and in `Moved.skipped`.
> 8. **A collection's ACL is written by relocation only when the new collection container and its ACL are both absent**, as `write_resource` does: a member who made `/~/at/{c}/` in an adopted `/~/at/` and left it without an ACL keeps it that way (4b, Decision E).
> 9. **An old NSID-named container is cleared only if it was ours**: it held a cleared record copy, or the MST has that collection, or `/~/at/{c}/` exists. An empty `/~/com.example.thing/` the member made for themselves stays.
> 10. **`brolly-admin atproto resync` records the cutover itself** (`layout::cutover(pool, now)`, which keeps an existing value) so it works on an instance whose server has never started at Rollout 3.
> 11. **The relocation pass skips a member the dirty phase of the same pass already took**, so a pod that fails is attempted once a tick, not twice, and Chunk 2's `PassReport` assertions keep their meaning.
> 12. **Not in this chunk:** the Testing line "JSON-LD gets a 415" (it is about Solid writes to records, plan (b)); and the architecture rule added here, `only_the_atproto_adapter_writes_records`, exempts `store/` and `adapters/atproto/` only, so if Chunk 4's `server/src/record_write.rs` calls `put_record` directly rather than through `brolly_atproto::ingest`, Task 4.x must add it to the rule's exemptions.
> 13. **Relocation and genesis create `/~/at/` and its ACL even for a member with no records**, so `/~/at/` lists publicly for everyone after Rollout 3, as the spec's relocation test expects.
> 14. **Rollout 3 makes a pre-existing private `/~/at/` list publicly.** A member who made `/~/at/` themselves before Rollout 3 and left it without an ACL (so the root's owner-only ACL governed it) gets `/~/at/.acl` from relocation, which grants the public Read on the namespace: its listing, not its contents, becomes public. The spec allows this (`/~/at/` is the ATProto namespace); an ACL they had put there is never rewritten.

### Task 3.1: The guard, installed nowhere (H0)

**Files:**
- Create: `store/src/reserved.rs`
- Modify: `store/src/lib.rs` (module, re-exports)
- Modify: `store/src/manager.rs` (`StoreError::{Reserved, Malformed, NoGuard}`, `StoreManager.reserved`, `with_reserved`, `open_pod`)
- Modify: `store/src/resources.rs` (`Pod.reserved`, `Pod::open`, `Pod::classify`, `PodWrite.reserved`, `PodWrite::classify`, `put`/`append`/`remove` guarded, `put_unguarded`/`append_unguarded`/`remove_unguarded`, `put_record`, `remove_record`)
- Modify: `store/src/resources/upgrade.rs` (the unguarded forms; `Pod::open` in tests)
- Modify: `store/src/resources/settings.rs` (`Pod::open` in a test)
- Modify: `adapters/solid/src/ldp.rs` (`LdpError::{Reserved, Malformed}`, `Display`, `From<StoreError>`)
- Modify: `server/src/pod.rs` (`ldp_error`'s 409 and 422, unit test)
- Test: `store/tests/reserved.rs`

- [ ] **Step 1: Write the failing store tests**

Create `store/tests/reserved.rs`:

```rust
//! The reserved-space guard (stage 4c, H0), with a guard of the store's own
//! making: `{root}ns/` is the namespace, `ns/c…/` its collections, and
//! `ns/c…/{name}` their records. Anything else under `ns/` is malformed,
//! except auxiliaries, which stay the member's.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use brolly_domain::vocab;
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, Pod, PodRead};
use brolly_store::{Kind, Store, StoreError, StoreManager};
use oxigraph::model::{GraphName, Literal, NamedNode, Quad};
use uuid::Uuid;

const ROOT: &str = "https://alice.brolly.test/~/";

struct Shaped;

impl ReservedSpace for Shaped {
    fn classify(&self, root: &str, resource: &str) -> Class {
        let Some(rest) = resource
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix("ns/"))
        else {
            return Class::Open;
        };
        if rest.is_empty() || rest.ends_with(".acl") || rest.ends_with(".meta") {
            return Class::Open;
        }
        match rest.split_once('/') {
            Some((collection, "")) if collection.starts_with('c') => Class::Collection,
            Some((collection, name)) if collection.starts_with('c') && !name.contains('/') => {
                Class::Reserved
            }
            _ => Class::Malformed,
        }
    }
}

fn iri(path: &str) -> String {
    format!("{ROOT}{path}")
}

/// One statement in `resource`'s own graph.
fn doc(resource: &str) -> Vec<Quad> {
    let node = NamedNode::new_unchecked(resource);
    vec![Quad::new(
        node.clone(),
        NamedNode::new_unchecked("https://example.org/p"),
        Literal::new_simple_literal("x"),
        GraphName::NamedNode(node),
    )]
}

fn guarded(dir: &std::path::Path) -> StoreManager {
    StoreManager::open(dir, 4, 60)
        .unwrap()
        .with_reserved(Arc::new(Shaped))
}

/// A guarded pod with a storage root.
fn pod() -> (tempfile::TempDir, StoreManager, Arc<Pod>) {
    let dir = tempfile::tempdir().unwrap();
    let stores = guarded(dir.path());
    let pod = stores.pod(Uuid::new_v4()).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();
    (dir, stores, pod)
}

fn exists(pod: &Pod, resource: &str) -> bool {
    pod.read(|r| r.meta(resource)).unwrap().is_some()
}

#[test]
fn put_and_append_refuse_reserved_and_malformed_positions_and_record_nothing() {
    let (_dir, _stores, pod) = pod();
    for (path, refusal) in [
        ("ns/c1/r", "reserved"),
        ("ns/x", "malformed"),
        ("ns/c1/a/b", "malformed"),
    ] {
        let resource = iri(path);
        let put = pod.write(|w| w.put(&resource, Content::Rdf(&doc(&resource))).map(|_| ()));
        let append = pod.write(|w| w.append(&resource, &doc(&resource)).map(|_| ()));
        for result in [put, append] {
            match (refusal, result) {
                ("reserved", Err(StoreError::Reserved)) => {}
                ("malformed", Err(StoreError::Malformed(named))) => assert_eq!(named, resource),
                (_, other) => panic!("{path}: {other:?}"),
            }
        }
        assert!(!exists(&pod, &resource), "{path}");
    }
    assert!(
        !exists(&pod, &iri("ns/")),
        "a refused put makes no container on the way"
    );
}

#[test]
fn the_namespace_its_collections_and_every_auxiliary_stay_open() {
    let (_dir, _stores, pod) = pod();
    for (path, class) in [
        ("notes/x", Class::Open),
        ("ns/", Class::Open),
        ("ns/.acl", Class::Open),
        ("ns/c1/", Class::Collection),
        ("ns/c1/.acl", Class::Open),
        ("ns/c1/r.meta", Class::Open),
        ("ns/c1/r", Class::Reserved),
        ("ns/x", Class::Malformed),
    ] {
        assert_eq!(pod.classify(&iri(path)).unwrap(), class, "{path}");
    }
    assert_eq!(
        pod.classify("https://elsewhere.test/~/ns/c1/r").unwrap(),
        Class::Open,
        "outside the root, the guard is not asked"
    );
    pod.write(|w| {
        w.put(&iri("notes/x"), Content::Rdf(&doc(&iri("notes/x"))))?;
        w.put(&iri("ns/c1/"), Content::Container(&[]))?;
        w.put(&iri("ns/c1/.acl"), Content::Auxiliary(&[]))?;
        w.put(&iri("ns/.acl"), Content::Auxiliary(&[]))?;
        // A write asks the same guard, inside its own transaction.
        assert_eq!(w.classify(&iri("ns/c1/"))?, Class::Collection);
        assert_eq!(w.classify(&iri("ns/c1/r"))?, Class::Reserved);
        assert_eq!(w.classify("https://elsewhere.test/~/ns/c1/r")?, Class::Open);
        Ok(())
    })
    .unwrap();
    assert!(exists(&pod, &iri("ns/")), "made on the way to the collection");
}

#[test]
fn records_are_written_and_removed_only_at_reserved_positions() {
    let (_dir, _stores, pod) = pod();
    let record = iri("ns/c1/r");
    pod.write(|w| w.put_record(&record, &doc(&record)).map(|_| ()))
        .unwrap();
    let meta = pod.read(|r| r.meta(&record)).unwrap().unwrap();
    assert_eq!(meta.kind, Kind::RdfSource);
    assert!(
        pod.read(|r| r.members(&iri("ns/c1/")))
            .unwrap()
            .contains(&record),
        "contained like any put"
    );

    for elsewhere in ["notes/y", "ns/c1/", "ns/x", "ns/c1/r.acl"] {
        let resource = iri(elsewhere);
        assert!(
            matches!(
                pod.write(|w| w.put_record(&resource, &doc(&resource)).map(|_| ())),
                Err(StoreError::Invalid(_))
            ),
            "{elsewhere}"
        );
    }
    assert!(
        matches!(pod.write(|w| w.remove(&record)), Err(StoreError::Reserved)),
        "remove refuses a record"
    );
    assert!(pod.write(|w| w.remove_record(&record)).unwrap());
    assert!(!exists(&pod, &record));
    assert!(
        matches!(
            pod.write(|w| w.remove_record(&iri("notes/x"))),
            Err(StoreError::Invalid(_))
        ),
        "remove_record removes records only"
    );
}

#[test]
fn without_a_guard_everything_is_open_and_records_have_no_writer() {
    let dir = tempfile::tempdir().unwrap();
    let stores = StoreManager::open(dir.path(), 4, 60).unwrap();
    let pod = stores.pod(Uuid::new_v4()).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();
    let record = iri("ns/c1/r");
    assert_eq!(pod.classify(&record).unwrap(), Class::Open);
    pod.write(|w| w.put(&record, Content::Rdf(&doc(&record))).map(|_| ()))
        .unwrap();
    assert!(matches!(
        pod.write(|w| w.put_record(&record, &doc(&record)).map(|_| ())),
        Err(StoreError::NoGuard)
    ));
    assert!(matches!(
        pod.write(|w| w.remove_record(&record)),
        Err(StoreError::NoGuard)
    ));
    assert!(pod.write(|w| w.remove(&record)).unwrap());
}

#[test]
fn a_resource_left_at_a_malformed_position_can_be_removed_and_not_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    let stray = iri("ns/stray");
    let mine = iri("ns/c1/mine");
    {
        // Written before the guard existed.
        let bare = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = bare.pod(user).unwrap();
        pod.write(|w| {
            w.create_root(ROOT)?;
            w.put(&stray, Content::Rdf(&doc(&stray)))?;
            w.put(&mine, Content::Rdf(&doc(&mine)))?;
            Ok(())
        })
        .unwrap();
    } // closed: RocksDB admits one open
    let stores = guarded(dir.path());
    let pod = stores.pod(user).unwrap();
    assert!(matches!(
        pod.write(|w| w.put(&stray, Content::Rdf(&doc(&stray))).map(|_| ())),
        Err(StoreError::Malformed(_))
    ));
    assert!(pod.write(|w| w.remove(&stray)).unwrap(), "deletable");
    assert!(
        matches!(pod.write(|w| w.remove(&mine)), Err(StoreError::Reserved)),
        "a non-record at a record's position waits for its protocol"
    );
}

#[test]
fn a_layout_1_pod_upgrades_under_a_guard() {
    // The upgrade records every graph it finds, wherever it sits: it uses
    // the unguarded forms, or a pod with a record would never open.
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    let record = iri("ns/c1/r");
    let stray = iri("ns/x");
    let rdf = dir.path().join("users").join(user.to_string()).join("rdf");
    std::fs::create_dir_all(&rdf).unwrap();
    {
        let node = |s: &str| NamedNode::new_unchecked(s);
        let mut quads: Vec<Quad> = [
            vocab::LDP_BASIC_CONTAINER,
            vocab::LDP_RESOURCE,
            vocab::PIM_STORAGE,
        ]
        .into_iter()
        .map(|class| {
            Quad::new(
                node(ROOT),
                node(vocab::RDF_TYPE),
                node(class),
                GraphName::NamedNode(node(ROOT)),
            )
        })
        .collect();
        quads.extend(doc(&record));
        quads.extend(doc(&stray));
        Store::open(&rdf).unwrap().extend(quads).unwrap();
    }
    let stores = guarded(dir.path());
    let pod = stores.pod(user).unwrap();
    for resource in [&record, &stray] {
        assert_eq!(
            pod.read(|r| r.meta(resource)).unwrap().map(|meta| meta.kind),
            Some(Kind::RdfSource),
            "{resource}"
        );
    }
}
```

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p brolly-store --test reserved > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | sort -u | head`
Expected: `exit=101`, with `unresolved import \`brolly_store::reserved\`` (and the missing `with_reserved`, `classify`, `put_record`, `remove_record`, `StoreError::Reserved`).

- [ ] **Step 3: Implement the guard in the store**

Create `store/src/reserved.rs`:

```rust
//! The reserved-space guard (stage 4c, H0).
//!
//! A protocol that keeps its own records in a pod (ATProto, under `/~/at/`)
//! reserves the places those records live. The store knows no protocol's
//! shape: a [`ReservedSpace`] installed on the
//! [`StoreManager`](crate::StoreManager) classifies each resource under a
//! pod's storage root, and [`PodWrite`](crate::PodWrite) enforces it:
//!
//! - `put` and `append` refuse [`Class::Reserved`] and [`Class::Malformed`];
//! - `remove` refuses [`Class::Reserved`] only, so a resource left at a
//!   malformed position (from before the guard) can still be deleted;
//! - `put_record` and `remove_record` write [`Class::Reserved`] positions and
//!   nothing else, and refuse with `StoreError::NoGuard` when no guard is
//!   installed.
//!
//! With no guard every resource is [`Class::Open`], and the store behaves as
//! it did before the guard existed.

/// Where a resource sits relative to a reserved space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Ordinary storage: whoever holds the mode writes it.
    Open,
    /// A container the protocol names (an ATProto collection): ordinary to
    /// create and delete; its direct members are `Reserved`.
    Collection,
    /// A record's position: written by the protocol only.
    Reserved,
    /// Inside the reserved space, but no place the protocol names.
    Malformed,
}

/// A protocol's reserved space, as the store enforces it.
pub trait ReservedSpace: Send + Sync {
    /// Classify `resource`, an IRI under the storage root `root` (which ends
    /// in `/`).
    fn classify(&self, root: &str, resource: &str) -> Class;
}
```

In `store/src/lib.rs`, add `pub mod reserved;` after `pub mod manager;`, and after the `pub use resources::{…};` block add:

```rust
pub use reserved::{Class, ReservedSpace};
```

In `store/src/manager.rs`:

1. Add `use crate::reserved::ReservedSpace;` after `use crate::index::InstanceStore;`.

2. Add to `pub enum StoreError`, after `Invalid(String),`:

```rust
    /// A Solid-style write to a position the installed guard reserves for its
    /// protocol's records (stage 4c, H0).
    Reserved,
    /// A write inside a reserved space at no place its protocol names. Carries
    /// the resource's IRI.
    Malformed(String),
    /// `put_record` or `remove_record` on a pod with no guard installed: no
    /// position is reserved, so there are no records to write.
    NoGuard,
```

and to its `Display`, after the `Invalid` arm:

```rust
            StoreError::Reserved => write!(f, "this position is reserved for its protocol's records"),
            StoreError::Malformed(r) => write!(f, "{r} is no place in its reserved space"),
            StoreError::NoGuard => write!(f, "no reserved-space guard is installed"),
```

3. Add a field to `pub struct StoreManager`, after `instance: InstanceStore,`:

```rust
    /// The guard every pod this manager opens enforces (stage 4c, H0), if
    /// one is installed.
    reserved: Option<Arc<dyn ReservedSpace>>,
```

and `reserved: None,` to the `Ok(Self { … })` in `open`, after `live: Mutex::new(HashMap::new()),`. After `open`, add:

```rust
    /// Install the guard every pod this manager opens enforces (stage 4c,
    /// H0). Call it on a fresh manager, before the first [`pod`](Self::pod):
    /// a pod keeps the guard it was opened with.
    pub fn with_reserved(mut self, guard: Arc<dyn ReservedSpace>) -> Self {
        self.reserved = Some(guard);
        self
    }
```

4. In `open_pod`, replace `let pod = Arc::new(Pod::open(&self.pod_dir(user))?);` with:

```rust
        let pod = Arc::new(Pod::open(&self.pod_dir(user), self.reserved.clone())?);
```

In `store/src/resources.rs`:

1. Change `use std::sync::{Mutex, PoisonError};` to `use std::sync::{Arc, Mutex, PoisonError};`, and add `use crate::reserved::{Class, ReservedSpace};` after the `use brolly_domain::vocab;` line.

2. Add a field to `pub struct Pod`, after `write_lock: Mutex<()>,`:

```rust
    /// The reserved-space guard (stage 4c, H0); `None` leaves every resource
    /// `Open`.
    reserved: Option<Arc<dyn ReservedSpace>>,
```

3. Change `pub(crate) fn open(dir: &Path) -> Result<Self, StoreError> {` to:

```rust
    pub(crate) fn open(
        dir: &Path,
        reserved: Option<Arc<dyn ReservedSpace>>,
    ) -> Result<Self, StoreError> {
```

and add `reserved,` to its `Ok(Self { … })`, after `write_lock: Mutex::new(()),`. After `read_store`, add:

```rust
    /// What the guard says about `resource` (stage 4c, H0). `Open` with no
    /// guard, with no storage root, and outside the root: the guard is asked
    /// only about resources under it.
    pub fn classify(&self, resource: &str) -> Result<Class, StoreError> {
        let Some(guard) = &self.reserved else {
            return Ok(Class::Open);
        };
        let Some(root) = self.read_store().storage_root()? else {
            return Ok(Class::Open);
        };
        if !resource.starts_with(&root) {
            return Ok(Class::Open);
        }
        Ok(guard.classify(&root, resource))
    }
```

4. In `Pod::write`, add `reserved: self.reserved.as_deref(),` to the `PodWrite { … }` literal, after `released: Vec::new(),`.

5. Add a field to `pub struct PodWrite<'a>`, after `released: Vec<String>,`:

```rust
    reserved: Option<&'a dyn ReservedSpace>,
```

and add to its doc comment, after the paragraph ending `…so a post and its outbox entry commit together.`:

```rust
///
/// A guard, if the pod has one (stage 4c, H0), narrows the first family:
/// `put` and `append` refuse `Reserved` and `Malformed` positions, `remove`
/// refuses `Reserved` ones, and [`put_record`](Self::put_record) /
/// [`remove_record`](Self::remove_record) write records and nothing else.
```

6. In `impl PodWrite<'_>` under `// --- resources under the storage root`, rename `pub fn put(` to `pub(crate) fn put_unguarded(` (keeping its body), change its doc's first line to `/// [`put`](Self::put) without the guard: for the layout upgrade, which records every graph it finds wherever it sits, and for [`put_record`](Self::put_record).`, and insert above it:

```rust
    /// Store `content` as `resource`, replacing its content graph.
    ///
    /// Records `ldp:Resource` and the kind, sets `modified` to
    /// `max(now, previous + 1 ms)` and a new version, and, unless the resource
    /// is auxiliary, contains it in its parent, creating missing intermediate
    /// containers, each with its own version. The direct parent's version moves
    /// (R9). A binary's previous blob, if it changes, is released.
    ///
    /// Refuses a `Reserved` or `Malformed` position (stage 4c, H0) before
    /// anything is written.
    pub fn put(
        &mut self,
        resource: &str,
        content: Content<'_>,
    ) -> Result<ResourceMeta, StoreError> {
        let root = self.root_for(resource)?;
        self.refuse_reserved(&root, resource)?;
        self.put_unguarded(resource, content)
    }
```

7. Rename `pub fn append(` to `pub(crate) fn append_unguarded(` the same way (doc's first line: `/// [`append`](Self::append) without the guard, for the layout upgrade.`), and insert above it:

```rust
    /// Add quads to `resource`'s content graph, creating it if it doesn't
    /// exist (as a container, an ACL or an RDF document, by its IRI). Keeps an
    /// existing resource's kind and blob, so alt text can go on a binary.
    /// Refuses a `Reserved` or `Malformed` position (stage 4c, H0).
    pub fn append(&mut self, resource: &str, quads: &[Quad]) -> Result<ResourceMeta, StoreError> {
        let root = self.root_for(resource)?;
        self.refuse_reserved(&root, resource)?;
        self.append_unguarded(resource, quads)
    }
```

8. Rename `pub fn remove(` to `fn remove_unguarded(` (keeping its body and doc), and insert above it:

```rust
    /// Remove `resource` if present, returning whether it was there: see
    /// [`remove_unguarded`](Self::remove_unguarded). Refuses a `Reserved`
    /// position (stage 4c, H0) whether or not anything is there; a resource
    /// at a `Malformed` one, left from before the guard, can go.
    pub fn remove(&mut self, resource: &str) -> Result<bool, StoreError> {
        if let Some(root) = self.storage_root()?
            && resource.starts_with(&root)
            && self.class_of(&root, resource) == Class::Reserved
        {
            return Err(StoreError::Reserved);
        }
        self.remove_unguarded(resource)
    }

    /// Store a record: `quads` as the RDF document `resource` (stage 4c,
    /// H0). The protocol's own writer: refuses anything but a `Reserved`
    /// position, and refuses outright (`NoGuard`) when no guard is installed.
    pub fn put_record(&mut self, resource: &str, quads: &[Quad]) -> Result<ResourceMeta, StoreError> {
        self.require_reserved(resource)?;
        self.put_unguarded(resource, Content::Rdf(quads))
    }

    /// Remove a record (stage 4c, H0), as [`remove`](Self::remove) does, at a
    /// `Reserved` position only.
    pub fn remove_record(&mut self, resource: &str) -> Result<bool, StoreError> {
        self.require_reserved(resource)?;
        self.remove_unguarded(resource)
    }
```

9. After `fn root_for`, add:

```rust
    /// What the guard says about `resource` (stage 4c, H0), as
    /// [`Pod::classify`] does but against this write's own view: `Open` with
    /// no guard, with no storage root, and outside the root. For a caller
    /// that adds to a write what the guard's class calls for, in the same
    /// transaction (the pod route's collection ACL).
    pub fn classify(&self, resource: &str) -> Result<Class, StoreError> {
        let Some(root) = self.storage_root()? else {
            return Ok(Class::Open);
        };
        if !resource.starts_with(&root) {
            return Ok(Class::Open);
        }
        Ok(self.class_of(&root, resource))
    }

    /// What the guard says about `resource`, under `root`; `Open` with none.
    fn class_of(&self, root: &str, resource: &str) -> Class {
        self.reserved
            .map_or(Class::Open, |guard| guard.classify(root, resource))
    }

    /// `put` and `append`'s refusal (stage 4c, H0).
    fn refuse_reserved(&self, root: &str, resource: &str) -> Result<(), StoreError> {
        match self.class_of(root, resource) {
            Class::Open | Class::Collection => Ok(()),
            Class::Reserved => Err(StoreError::Reserved),
            Class::Malformed => Err(StoreError::Malformed(resource.to_string())),
        }
    }

    /// `put_record` and `remove_record`'s admission: a guard, and a
    /// `Reserved` position under the root.
    fn require_reserved(&self, resource: &str) -> Result<(), StoreError> {
        let Some(guard) = self.reserved else {
            return Err(StoreError::NoGuard);
        };
        let root = self.root_for(resource)?;
        match guard.classify(&root, resource) {
            Class::Reserved => Ok(()),
            other => Err(StoreError::Invalid(format!(
                "{resource} is not a record's position ({other:?})"
            ))),
        }
    }
```

In `store/src/resources/upgrade.rs`, in the `for (resource, kind) in found` loop (four calls), replace each `w.put(` with `w.put_unguarded(`, and in the function that moves a description replace `w.append(&meta, &moved)?;` with `w.append_unguarded(&meta, &moved)?;`. Then pass `None` to every in-crate `Pod::open`:

```bash
sed -i '' 's/Pod::open(dir.path())/Pod::open(dir.path(), None)/' store/src/resources/upgrade.rs store/src/resources/settings.rs
grep -n "w\.put(\|w\.append(" store/src/resources/upgrade.rs; grep -c "Pod::open(dir.path(), None)" store/src/resources/upgrade.rs store/src/resources/settings.rs
```

Expected: no `w.put(`/`w.append(` lines in `upgrade.rs`; counts `5` and `1`. (`settings.rs`'s own `w.put` calls write `Open` paths and stay guarded.)

- [ ] **Step 4: Run the store tests**

Run: `cargo test -p brolly-store > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .*FAILED|test result" /tmp/t.log`
Expected: `exit=0`, the six `reserved` tests among them. (`blob_bytes_count_towards_the_pod_quota` is a known flake; re-run alone if it fails.)

- [ ] **Step 5: Write the failing HTTP mapping test**

In `server/src/pod.rs`'s `mod tests`, after `a_kind_change_is_a_422_naming_the_kind_and_the_content_type`, add:

```rust
    /// Stage 4c, H0: the guard's two refusals, in the spec's words. The 422
    /// names the path, not the IRI, as the request did.
    #[test]
    fn the_guards_refusals_are_a_409_and_a_422_naming_the_path() {
        let apex = "https://brolly.test";
        let reserved = ldp_error(LdpError::Reserved, true, apex);
        assert_eq!(reserved.status(), StatusCode::CONFLICT);
        assert_eq!(
            body_text(reserved),
            "records under /~/at/ are written over XRPC for now"
        );
        let malformed = ldp_error(
            LdpError::Malformed("https://alice.brolly.test/~/at/readme".into()),
            true,
            apex,
        );
        assert_eq!(malformed.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body_text(malformed),
            "/~/at/readme is not a place in the ATProto namespace: /~/at/ holds \
             collections named by NSIDs, and records named by record keys"
        );
    }
```

Run: `cargo test -p brolly-server --lib pod:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | sort -u | head -3`
Expected: `exit=101`, `no variant named \`Reserved\` found for enum \`LdpError\``.

- [ ] **Step 6: Implement the LDP and HTTP mapping**

In `adapters/solid/src/ldp.rs`, add to `pub enum LdpError`, after `ContentTypeNotAllowed(String),`:

```rust
    /// A write to a position the pod's reserved-space guard keeps for its
    /// protocol's records (stage 4c, H0): a PUT, PATCH or DELETE of a record,
    /// or a POST into a collection. `pod.rs` answers 409. Produced after the
    /// WAC check, so a caller who may not write here learns nothing.
    Reserved,
    /// A write inside the guard's reserved space at no place its protocol
    /// names (stage 4c, H0). Carries the resource's IRI; `pod.rs` answers 422
    /// naming its path. After the WAC check, like [`LdpError::Reserved`].
    Malformed(String),
```

to its `Display`, after the `ContentTypeNotAllowed` arm:

```rust
            LdpError::Reserved => write!(f, "this position is reserved for its protocol's records"),
            LdpError::Malformed(resource) => {
                write!(f, "{resource} is no place in its protocol's reserved space")
            }
```

and to `From<StoreError> for LdpError`, before `other => …`:

```rust
            // Stage 4c, H0: the store's guard, reached through any write.
            StoreError::Reserved => LdpError::Reserved,
            StoreError::Malformed(resource) => LdpError::Malformed(resource),
```

In `server/src/pod.rs`, before `pub(crate) fn ldp_error`, add:

```rust
/// Stage 4c, H0's refusal of a Solid write to a record. Worded for the one
/// guard the server installs, ATProto's.
const RESERVED: &str = "records under /~/at/ are written over XRPC for now";

/// Stage 4c, H0's refusal of a write under `/~/at/` at no place in the
/// namespace, naming the path the request used.
fn malformed(resource: &str) -> String {
    let path = Url::parse(resource).map_or_else(|_| resource.to_string(), |url| url.path().to_string());
    format!(
        "{path} is not a place in the ATProto namespace: /~/at/ holds collections \
         named by NSIDs, and records named by record keys"
    )
}
```

and in `ldp_error`, before the `LdpError::Store(e) => …` arm:

```rust
        // Stage 4c, H0: the reserved-space guard. Records change over XRPC
        // until the Solid record path (plan (b)); the 409 says so. A
        // malformed path is a 422 naming what the namespace holds.
        LdpError::Reserved => (StatusCode::CONFLICT, RESERVED).into_response(),
        LdpError::Malformed(resource) => {
            (StatusCode::UNPROCESSABLE_ENTITY, malformed(&resource)).into_response()
        }
```

- [ ] **Step 7: Run them to verify they pass**

Run: `cargo test -p brolly-server --lib pod:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .*FAILED|test result" /tmp/t.log`
Expected: `exit=0`.

Run: `cargo test -p brolly-solid > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^test .*FAILED|test result" /tmp/t2.log`
Expected: `exit=0` (no guard is installed anywhere; nothing changes for them).

- [ ] **Step 8: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Nothing installs a guard, so the suite is unchanged. Then:

```bash
git add store/src/reserved.rs store/src/lib.rs store/src/manager.rs store/src/resources.rs store/src/resources/upgrade.rs store/src/resources/settings.rs store/tests/reserved.rs adapters/solid/src/ldp.rs server/src/pod.rs
git commit -m "feat(store): a reserved-space guard, installed nowhere (stage 4c, H0)

ATProto records are about to live under /~/at/, and only ATProto may write
them. The store can't know any protocol's shape, so a guard does: a
ReservedSpace installed on the StoreManager classifies each resource under
the root as Open, Collection, Reserved or Malformed. put and append refuse
Reserved and Malformed; remove refuses Reserved, so a stray left from
before the guard stays deletable; put_record and remove_record write
Reserved positions only and refuse with NoGuard when nothing is installed.
The layout upgrade records what it finds through unguarded forms. LDP maps
the refusals to 409 and 422 with the spec's words. Nothing installs a
guard yet, so nothing changes.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

### Task 3.2: The ATProto layout and the Solid edge, dormant (H0, H2)

**Files:**
- Create: `adapters/atproto/src/layout.rs`
- Create: `migrations/20261209000002_atproto_layout.sql`
- Create: `adapters/atproto/tests/layout_cutover.rs`
- Create: `adapters/solid/tests/reserved_space.rs`
- Modify: `adapters/atproto/src/lib.rs` (`pub mod layout;`)
- Modify: `adapters/solid/src/ldp.rs` (`Target::prepare` asks the guard before any bytes land; `release_refused_bytes`; `OnNewCollection`, `nothing_more`, and the hook on `put_if`/`append_if`/`patch_if`)
- Modify: `server/src/pod.rs` (`give_a_new_collection_its_acl`, passed as the LDP write's hook by PUT, POST and PATCH)

- [ ] **Step 1: Write the failing layout tests**

Create `adapters/atproto/src/layout.rs` holding only its tests for now:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use brolly_store::resources::{Content, Pod, PodRead};
    use oxigraph::model::{GraphNameRef, NamedNodeRef};
    use std::sync::Arc;

    const ROOT: &str = "https://alice.brolly.test/~/";
    const WEBID: &str = "https://alice.brolly.test/profile#me";

    fn at(path: &str) -> String {
        format!("{ROOT}at/{path}")
    }

    #[test]
    fn classify_names_every_place_in_the_namespace() {
        let open = [
            format!("{ROOT}www.example.com/index.html"),
            format!("{ROOT}app.bsky.feed.post/3kaaaaaaaaaaa"),
            format!("{ROOT}at"),
            format!("{ROOT}ata/x"),
            at(""),
            at(".acl"),
            at("app.bsky.feed.post/.acl"),
            at("app.bsky.feed.post/3kaaaaaaaaaaa.meta"),
            at("app.bsky.feed.post/.meta"),
            "https://elsewhere.test/~/at/x".to_string(),
        ];
        let collections = [at("app.bsky.feed.post/"), at("com.example.meta/")];
        let reserved = [
            at("app.bsky.feed.post/3kaaaaaaaaaaa"),
            at("app.bsky.actor.profile/self"),
            at("com.example.thing/a:b~c"),
        ];
        let malformed = [
            at("readme"),
            at("app.bsky.feed.post"),
            at("foo/"),
            at("foo/x"),
            at("com.example.thing/a/b"),
            at("com.example.thing/sub/"),
            at("com.example.thing/."),
            at("com.example.thing/.."),
            at("com.example.thing/a%20b"),
            // An auxiliary of no place in the namespace is no place either.
            at("com.example.meta"),
            at("com.example.acl"),
            at("readme.meta"),
            at("foo/.acl"),
            at("foo/bar.acl"),
            at("com.example.thing/a/b.meta"),
        ];
        for (class, resources) in [
            (Class::Open, &open[..]),
            (Class::Collection, &collections[..]),
            (Class::Reserved, &reserved[..]),
            (Class::Malformed, &malformed[..]),
        ] {
            for resource in resources {
                assert_eq!(classify(ROOT, resource), class, "{resource}");
                assert_eq!(AtLayout.classify(ROOT, resource), class, "{resource}");
            }
        }
    }

    #[test]
    fn the_containers_are_named_from_the_root() {
        assert_eq!(at_container(ROOT), at(""));
        assert_eq!(
            collection_container(ROOT, "app.bsky.feed.post"),
            at("app.bsky.feed.post/")
        );
    }

    #[test]
    fn the_namespace_acl_grants_the_owner_everything_and_the_public_read_on_it_alone() {
        let container = at("");
        let quads = at_acl(&container, WEBID);
        let graph = format!("{container}.acl");
        assert!(quads.iter().all(|q| q.graph_name.to_string() == format!("<{graph}>")));
        let text: Vec<String> = quads.iter().map(ToString::to_string).collect();
        let has = |needle: &str| text.iter().any(|q| q.contains(needle));
        assert!(has(&format!("<{WEBID}>")));
        assert!(has(vocab::FOAF_AGENT));
        for mode in ["Read", "Write", "Control"] {
            assert!(has(&format!("{}{mode}>", vocab::ACL)), "{mode}");
        }
        assert!(has(&format!("{}accessTo> <{container}>", vocab::ACL)));
        assert!(
            !has(&format!("{}default>", vocab::ACL)),
            "nothing under /~/at/ inherits from it: each collection has its own"
        );
    }

    fn pod() -> (tempfile::TempDir, Arc<Pod>) {
        let dir = tempfile::tempdir().unwrap();
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(Arc::new(AtLayout));
        let pod = manager.pod(uuid::Uuid::new_v4()).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        (dir, pod)
    }

    #[test]
    fn with_the_layout_installed_only_records_are_written_at_a_records_position() {
        let (_dir, pod) = pod();
        let record = at("app.bsky.feed.post/3kaaaaaaaaaaa");
        assert_eq!(pod.classify(&record).unwrap(), Class::Reserved);
        assert!(matches!(
            pod.write(|w| w.put(&record, Content::Rdf(&[])).map(|_| ())),
            Err(StoreError::Reserved)
        ));
        assert!(matches!(
            pod.write(|w| w.put(&at("readme"), Content::Rdf(&[])).map(|_| ())),
            Err(StoreError::Malformed(_))
        ));
        pod.write(|w| {
            w.put(&at("com.example.notes/"), Content::Container(&[]))?;
            w.put_record(&record, &[])?;
            w.put(&format!("{ROOT}www.example.com/index.html"), Content::Rdf(&[]))?;
            Ok(())
        })
        .unwrap();
        assert!(pod.read_store().meta(&record).unwrap().is_some());
    }

    #[test]
    fn ensure_namespace_makes_at_and_its_acl_once_and_keeps_an_acl_it_finds() {
        let (_dir, pod) = pod();
        pod.write(|w| ensure_namespace(w, ROOT, WEBID)).unwrap();
        let acl = at(".acl");
        let first = pod.read_store().meta(&acl).unwrap().unwrap().version;
        assert!(pod.read_store().meta(&at("")).unwrap().is_some());
        pod.write(|w| ensure_namespace(w, ROOT, WEBID)).unwrap();
        assert_eq!(
            pod.read_store().meta(&acl).unwrap().unwrap().version,
            first,
            "an ACL that exists is never rewritten"
        );
        let graph = NamedNodeRef::new_unchecked(&acl);
        assert_eq!(
            pod.read_store()
                .quads_for_pattern(None, None, None, Some(GraphNameRef::NamedNode(graph)))
                .count(),
            at_acl(&at(""), WEBID).len()
        );
    }
}
```

Create `adapters/atproto/tests/layout_cutover.rs`:

```rust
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
```

In `adapters/atproto/src/lib.rs`, add `pub mod layout;` after `pub mod keys;`.

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p brolly-atproto --lib layout:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | sort -u | head`
Expected: `exit=101`, `cannot find function \`classify\``, `cannot find value \`AtLayout\``, and the other missing items.

- [ ] **Step 3: Implement the layout**

Create `migrations/20261209000002_atproto_layout.sql`:

```sql
-- Stage 4c, H10: when this instance moved ATProto records under /~/at/.
--
-- One row, written by the first server start of Rollout 3 from the app
-- host's clock (the clock that stamps a resource's `modified`), and read by
-- every start after. Relocation keeps an old-location record copy modified
-- within a minute of it, or after it: by then the old location is ordinary
-- storage, and what a Solid app wrote there is the member's. Created empty,
-- so no deploy before Rollout 3 records one.
CREATE TABLE atproto_layout (
    singleton  BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    cutover_ms BIGINT  NOT NULL
);
```

Put this above the `#[cfg(test)]` in `adapters/atproto/src/layout.rs`:

```rust
//! Where ATProto records live in a pod (stage 4c, H0, H2): `/~/at/`, one
//! container per collection, named by its NSID, one RDF document per
//! record, named by its record key. Nothing else.
//!
//! [`AtLayout`] is the store guard that holds the namespace to that shape
//! (`brolly_store::reserved`): a record's position is `Reserved` (written
//! over XRPC, never by a Solid PUT, PATCH or DELETE), a collection container
//! is a `Collection`, and anything else under `/~/at/` is `Malformed`.
//! `/~/at/` itself is `Open`, and so is an auxiliary (`.acl`, `.meta`) of
//! `/~/at/`, a collection or a record, so the member's grants stay theirs
//! to write; an auxiliary of anything else under `/~/at/` is `Malformed`
//! with it. Everything outside `/~/at/` is
//! `Open`: the rest of the pod is the member's.
//!
//! `/~/at/.acl` ([`at_acl`]) grants the owner everything and the public Read
//! on the namespace alone (`accessTo`, no `default`): the namespace lists
//! publicly, and each collection's own ACL governs its records.

use std::time::{SystemTime, UNIX_EPOCH};

use atrium_api::types::string::{Nsid, RecordKey};
use brolly_domain::vocab;
use brolly_identity::db::DbError;
use brolly_store::StoreError;
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, PodRead, PodWrite};
use oxigraph::model::{NamedNode, Quad};
use sqlx::PgPool;

/// The namespace, relative to the storage root.
pub const AT: &str = "at/";

/// `{root}at/`.
pub fn at_container(root: &str) -> String {
    format!("{root}{AT}")
}

/// `{root}at/{nsid}/`.
pub fn collection_container(root: &str, nsid: &str) -> String {
    format!("{root}{AT}{nsid}/")
}

/// Where `resource` sits in `root`'s ATProto namespace (H2).
///
/// An auxiliary (`.acl`, `.meta`) is classified by what it governs: `Open`
/// when that is `/~/at/`, a collection or a record's position, so the
/// member's grants and descriptions stay theirs to write; `Malformed` when
/// that is no place in the namespace (`/~/at/com.example.meta` describes
/// `/~/at/com.example`, which can't exist).
pub fn classify(root: &str, resource: &str) -> Class {
    let Some(rest) = resource
        .strip_prefix(root)
        .and_then(|rest| rest.strip_prefix(AT))
    else {
        return Class::Open;
    };
    if let Some(governed) = rest
        .strip_suffix(".acl")
        .or_else(|| rest.strip_suffix(".meta"))
    {
        return match place(governed) {
            Class::Malformed => Class::Malformed,
            Class::Open | Class::Collection | Class::Reserved => Class::Open,
        };
    }
    place(rest)
}

/// The class of a non-auxiliary path under `/~/at/`, given relative to it.
fn place(rest: &str) -> Class {
    if rest.is_empty() {
        return Class::Open;
    }
    let Some((collection, tail)) = rest.split_once('/') else {
        return Class::Malformed;
    };
    if Nsid::new(collection.to_string()).is_err() {
        return Class::Malformed;
    }
    if tail.is_empty() {
        return Class::Collection;
    }
    if tail.contains('/') || RecordKey::new(tail.to_string()).is_err() {
        return Class::Malformed;
    }
    Class::Reserved
}

/// The ATProto namespace as a store guard (H0).
pub struct AtLayout;

impl ReservedSpace for AtLayout {
    fn classify(&self, root: &str, resource: &str) -> Class {
        classify(root, resource)
    }
}

/// `/~/at/.acl`: the owner may read, write and control the namespace; anyone
/// may read it. `acl:accessTo` only, so no collection inherits from it.
/// Absolute IRIs, in the graph `{at_container}.acl`.
pub fn at_acl(at_container: &str, webid: &str) -> Vec<Quad> {
    let acl = format!("{at_container}.acl");
    let graph = NamedNode::new_unchecked(acl.as_str());
    let term = |local: &str| NamedNode::new_unchecked(format!("{}{local}", vocab::ACL));
    let mut quads = Vec::new();
    for (name, who, agent, modes) in [
        ("owner", "agent", webid, &["Read", "Write", "Control"][..]),
        ("public", "agentClass", vocab::FOAF_AGENT, &["Read"][..]),
    ] {
        let auth = NamedNode::new_unchecked(format!("{acl}#{name}"));
        let mut add = |predicate: NamedNode, object: NamedNode| {
            quads.push(Quad::new(auth.clone(), predicate, object, graph.clone()));
        };
        add(
            NamedNode::new_unchecked(vocab::RDF_TYPE),
            term("Authorization"),
        );
        add(term(who), NamedNode::new_unchecked(agent));
        add(term("accessTo"), NamedNode::new_unchecked(at_container));
        for &mode in modes {
            add(term("mode"), term(mode));
        }
    }
    quads
}

/// Make `/~/at/` and its ACL if they are missing, inside the caller's write:
/// genesis's layout, from Rollout 3 (H10). An ACL that exists is never
/// rewritten (H0).
pub fn ensure_namespace(w: &mut PodWrite<'_>, root: &str, webid: &str) -> Result<(), StoreError> {
    let at = at_container(root);
    if w.meta(&at)?.is_none() {
        w.put(&at, Content::Container(&[]))?;
    }
    let acl = format!("{at}.acl");
    if w.meta(&acl)?.is_none() {
        w.put(&acl, Content::Auxiliary(&at_acl(&at, webid)))?;
    }
    Ok(())
}

/// Milliseconds since the epoch on this host's clock: the clock that stamps
/// `modified`, so the cutover compares with it.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| i64::try_from(since.as_millis()).unwrap_or(i64::MAX))
}

/// The cutover (H10): `now_ms` if none is recorded yet, else the recorded
/// one. The server calls it once at startup, before serving.
pub async fn cutover(pool: &PgPool, now_ms: i64) -> Result<i64, DbError> {
    sqlx::query(
        "INSERT INTO atproto_layout (cutover_ms) VALUES ($1) ON CONFLICT (singleton) DO NOTHING",
    )
    .bind(now_ms)
    .execute(pool)
    .await?;
    let (stored,): (i64,) = sqlx::query_as("SELECT cutover_ms FROM atproto_layout")
        .fetch_one(pool)
        .await?;
    Ok(stored)
}
```

- [ ] **Step 4: Run them to verify they pass**

Run: `cargo test -p brolly-atproto --lib layout:: > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |test result" /tmp/t.log`
Expected: `exit=0`, five `layout::tests::…` tests `ok`.

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto --test layout_cutover > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^test |test result" /tmp/t2.log`
Expected: `exit=0`.

- [ ] **Step 5: Write the failing LDP tests**

Create `adapters/solid/tests/reserved_space.rs`:

```rust
//! The reserved-space guard at the LDP edge (stage 4c, H0), with a guard of
//! the test's own making (`brolly-solid` knows no protocol): `{root}ns/` the
//! namespace, `ns/c…/` its collections, `ns/c…/{name}` their records.
//!
//! WAC first, so a caller who may not write learns nothing; then the guard,
//! before a binary's bytes reach the blob store, so a refusal leaves no
//! orphan.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;

use brolly_identity::{Scope, Subject, Via};
use brolly_solid::ldp::{self, LdpError, PatchBody, RequestedKind};
use brolly_solid::patch::PatchError;
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, Pod, PodRead};
use brolly_store::{BlobStore, StoreManager};
use oxigraph::model::{GraphName, NamedNode, NamedOrBlankNode, Quad, Term};
use uuid::Uuid;

const BASE: &str = "https://alice.brolly.test";
const ROOT: &str = "https://alice.brolly.test/~/";
const ACL: &str = "http://www.w3.org/ns/auth/acl#";
const WEBID: &str = "https://alice.brolly.test/profile#me";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR pretend this is an image";
const TURTLE: &[u8] = b"<> <https://example.org/p> \"x\" .";

struct Shaped;

impl ReservedSpace for Shaped {
    fn classify(&self, root: &str, resource: &str) -> Class {
        let Some(rest) = resource
            .strip_prefix(root)
            .and_then(|rest| rest.strip_prefix("ns/"))
        else {
            return Class::Open;
        };
        if rest.is_empty() || rest.ends_with(".acl") || rest.ends_with(".meta") {
            return Class::Open;
        }
        match rest.split_once('/') {
            Some((collection, "")) if collection.starts_with('c') => Class::Collection,
            Some((collection, name)) if collection.starts_with('c') && !name.contains('/') => {
                Class::Reserved
            }
            _ => Class::Malformed,
        }
    }
}

fn t(g: &str, s: &str, p: &str, o: &str) -> Quad {
    let n = NamedNode::new_unchecked;
    Quad::new(
        NamedOrBlankNode::NamedNode(n(s)),
        n(p),
        Term::NamedNode(n(o)),
        GraphName::NamedNode(n(g)),
    )
}

struct Fixture {
    pod: Arc<Pod>,
    blobs: BlobStore,
    _stores: StoreManager,
    _dir: tempfile::TempDir,
}

/// A guarded pod whose root ACL grants Alice read and write everywhere.
fn fixture_in(dir: tempfile::TempDir, user: Uuid) -> Fixture {
    let stores = StoreManager::open(dir.path(), 4, 60)
        .unwrap()
        .with_reserved(Arc::new(Shaped));
    let pod = stores.pod(user).unwrap();
    let blobs = stores.blobs(user).unwrap();
    let g = format!("{ROOT}.acl");
    let a = format!("{g}#owner");
    pod.write(|w| {
        w.create_root(ROOT)?;
        w.put(
            &g,
            Content::Auxiliary(&[
                t(&g, &a, &format!("{ACL}default"), ROOT),
                t(&g, &a, &format!("{ACL}accessTo"), ROOT),
                t(&g, &a, &format!("{ACL}mode"), &format!("{ACL}Read")),
                t(&g, &a, &format!("{ACL}mode"), &format!("{ACL}Write")),
                t(&g, &a, &format!("{ACL}agent"), WEBID),
            ]),
        )?;
        Ok(())
    })
    .unwrap();
    Fixture {
        pod,
        blobs,
        _stores: stores,
        _dir: dir,
    }
}

fn fixture() -> Fixture {
    fixture_in(tempfile::tempdir().unwrap(), Uuid::new_v4())
}

fn alice() -> Subject {
    Subject::local(
        Uuid::new_v4(),
        String::new(),
        WEBID.into(),
        Scope::parse("webid"),
        Via::SolidDpop,
    )
}

fn a_stranger() -> Subject {
    Subject {
        user_id: None,
        did: None,
        webid: Some("https://mallory.example/profile#me".into()),
        scope: Scope::default(),
        via: Via::SolidDpop,
    }
}

/// No blob in the store: a refused binary left nothing behind.
fn no_bytes(f: &Fixture) -> bool {
    f.blobs.orphans(&[]).unwrap().is_empty()
}

fn put(f: &Fixture, path: &str, who: &Subject, body: &[u8], content_type: &str) -> Result<ldp::Written, LdpError> {
    ldp::put(&f.pod, Some(&f.blobs), BASE, path, who, body, content_type, ROOT)
}

#[test]
fn a_put_to_a_records_position_is_refused_and_leaves_no_bytes() {
    let f = fixture();
    for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
        assert!(
            matches!(put(&f, "/~/ns/c1/r", &alice(), body, content_type), Err(LdpError::Reserved)),
            "{content_type}"
        );
    }
    assert!(no_bytes(&f));
    assert!(f.pod.read_store().meta(&format!("{ROOT}ns/c1/r")).unwrap().is_none());
}

#[test]
fn a_put_to_a_malformed_position_names_it_and_leaves_no_bytes() {
    let f = fixture();
    for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
        match put(&f, "/~/ns/x", &alice(), body, content_type) {
            Err(LdpError::Malformed(resource)) => assert_eq!(resource, format!("{ROOT}ns/x")),
            other => panic!("{content_type}: {other:?}"),
        }
    }
    assert!(no_bytes(&f));
}

#[test]
fn a_caller_who_may_not_write_is_denied_before_the_guard_speaks() {
    let f = fixture();
    for path in ["/~/ns/c1/r", "/~/ns/x"] {
        for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
            assert!(
                matches!(put(&f, path, &a_stranger(), body, content_type), Err(LdpError::Denied)),
                "{path} {content_type}"
            );
        }
    }
    assert!(no_bytes(&f));
}

#[test]
fn a_post_into_a_collection_is_refused_and_one_into_the_namespace_makes_only_collections() {
    let f = fixture();
    let post = |path: &str, body: &[u8], content_type: &str, slug: &str, requested| {
        ldp::append(&f.pod, Some(&f.blobs), BASE, path, &alice(), body, content_type, ROOT, Some(slug), requested)
    };
    // A collection, made by POST into the namespace.
    let minted = post("/~/ns/", b"", "text/turtle", "c2", RequestedKind::Container).unwrap();
    assert_eq!(minted.member, format!("{ROOT}ns/c2/"));
    // A POST into it would mint a record.
    for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
        assert!(
            matches!(post("/~/ns/c2/", body, content_type, "r", RequestedKind::Auto), Err(LdpError::Reserved)),
            "{content_type}"
        );
    }
    // Into the namespace, anything but a collection is malformed, and a
    // binary's bytes are given back.
    for (body, content_type) in [(PNG, "image/png"), (TURTLE, "text/turtle")] {
        assert!(
            matches!(post("/~/ns/", body, content_type, "x", RequestedKind::Auto), Err(LdpError::Malformed(_))),
            "{content_type}"
        );
    }
    assert!(no_bytes(&f));
}

#[test]
fn a_patch_to_a_records_position_is_refused() {
    let f = fixture();
    let patched = ldp::patch(
        &f.pod,
        BASE,
        "/~/ns/c1/r",
        &alice(),
        PatchBody::SparqlUpdate("INSERT DATA { <> <https://example.org/p> \"x\" . }"),
        ROOT,
    );
    assert!(matches!(patched, Err(PatchError::Ldp(LdpError::Reserved))), "{patched:?}");
}

#[test]
fn delete_refuses_a_record_and_takes_a_stray() {
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    {
        // Both written before the guard existed.
        let bare = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = bare.pod(user).unwrap();
        pod.write(|w| {
            w.create_root(ROOT)?;
            w.put(&format!("{ROOT}ns/c1/r"), Content::Rdf(&[]))?;
            w.put(&format!("{ROOT}ns/x"), Content::Rdf(&[]))?;
            Ok(())
        })
        .unwrap();
    }
    let f = fixture_in(dir, user);
    assert!(matches!(
        ldp::delete(&f.pod, BASE, "/~/ns/c1/r", &alice(), ROOT),
        Err(LdpError::Reserved)
    ));
    ldp::delete(&f.pod, BASE, "/~/ns/x", &alice(), ROOT).unwrap();
    assert!(matches!(
        ldp::delete(&f.pod, BASE, "/~/ns/c1/r", &a_stranger(), ROOT),
        Err(LdpError::Denied)
    ));
}
```

Run: `cargo test -p brolly-solid --test reserved_space > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |panicked" /tmp/t.log | head -20`
Expected: `exit=101`. `a_put_to_a_records_position…`, `a_put_to_a_malformed_position…` and `a_post_into_a_collection…` fail on `no_bytes` (the binary's bytes landed before the store refused); the other three pass already (the store's refusal reaches them through `From<StoreError>`, after WAC).

- [ ] **Step 6: Implement the LDP edge**

In `adapters/solid/src/ldp.rs`, add `use brolly_store::reserved::Class;` beside `use brolly_store::{BlobStore, StoreError};`, and replace `impl Target<'_> { … }` with:

```rust
impl Target<'_> {
    /// Refuse what can be refused without the lock, then [`prepare`] the body.
    ///
    /// - Outside the root is refused first, as before.
    /// - `rdf_only` targets (a container or an auxiliary for PUT, a document
    ///   for POST) refuse a binary body here, before its bytes reach the disk.
    ///   `put_in`/`append_in` refuse it too, for callers that skip this.
    /// - WAC is checked against the committed store *before* any bytes land,
    ///   so a caller who may not write leaves nothing in the blob store and
    ///   gets `Denied` whatever the body's type. `put_in`/`append_in` check
    ///   again inside the transaction.
    /// - Then the pod's reserved-space guard (stage 4c, H0), still before the
    ///   bytes: a binary refused at a record's position, or at a malformed
    ///   one, leaves no orphan. An RDF body reaches the store's own refusal,
    ///   after `put_in`'s WAC check.
    fn prepare(
        &self,
        blobs: Option<&BlobStore>,
        rdf_only: bool,
        mode: AccessMode,
        body: &[u8],
        content_type: &str,
    ) -> Result<Body, LdpError> {
        let resource = format!("{}{}", self.base, self.path);
        if !resource.starts_with(self.storage_root) {
            return Err(LdpError::OutsideStorage);
        }
        refuse_rdf_xml(content_type)?;
        let rdf = syntax::is_parseable_rdf(content_type);
        if !rdf && rdf_only {
            return Err(LdpError::NotRdf);
        }
        if !rdf {
            if !check(
                &self.pod.read_store(),
                self.base,
                self.path,
                self.subject,
                mode,
            )? {
                return Err(LdpError::Denied);
            }
            if let Some(refused) = self.reserved(mode)? {
                return Err(refused);
            }
        }
        prepare(blobs, body, content_type)
    }

    /// The guard's refusal of this target, if any (stage 4c, H0): a PUT to a
    /// `Reserved` or `Malformed` position, or a POST (`Append`) into a
    /// `Collection`, whose member would be a record. A POST into anything
    /// else is judged by its member's name, in the store.
    fn reserved(&self, mode: AccessMode) -> Result<Option<LdpError>, LdpError> {
        let resource = format!("{}{}", self.base, self.path);
        let posting = matches!(mode, AccessMode::Append);
        Ok(match self.pod.classify(&resource)? {
            Class::Reserved => Some(LdpError::Reserved),
            Class::Collection if posting => Some(LdpError::Reserved),
            Class::Malformed => Some(LdpError::Malformed(resource)),
            Class::Open | Class::Collection => None,
        })
    }
}
```

and in `release_refused_bytes`, replace the pattern's first half `Err(LdpError::PreconditionFailed | LdpError::KindChange { .. })` with:

```rust
Err(
            LdpError::PreconditionFailed
            | LdpError::KindChange { .. }
            | LdpError::Reserved
            | LdpError::Malformed(_),
        )
```

and add to its doc, after `…(spec 5c, H8) then records no digest,`: ` as does the guard's refusal of the member a POST into the namespace would mint (stage 4c, H0),`.

Then the hook that lets a caller finish a new collection in the request's own write. After `release_refused_bytes`, add:

```rust
/// What a caller adds, inside the request's own write, when the request
/// creates a container the pod's guard calls a `Collection` (stage 4c, H0):
/// the pod route's collection ACL. Called with the write and the new
/// container's IRI, after `put_in`, `append_in` or `patch_in` and before the
/// commit, so a refusal rolls the container back with it. `brolly-solid`
/// knows no protocol, so what goes in is the caller's.
pub type OnNewCollection<'a> = &'a dyn Fn(&mut PodWrite<'_>, &str) -> Result<(), StoreError>;

/// No hook: for every caller that isn't the pod route.
pub fn nothing_more(_: &mut PodWrite<'_>, _: &str) -> Result<(), StoreError> {
    Ok(())
}

/// Run `on_new_collection` when this write created `resource` and the guard
/// calls it a `Collection`. A collection is only ever the addressed target:
/// one made on the way to a deeper target would contain a record, and that
/// target is `Reserved`, refused before anything is written; an auxiliary
/// makes no parents.
fn finish_a_new_collection(
    w: &mut PodWrite<'_>,
    resource: &str,
    created: bool,
    on_new_collection: OnNewCollection<'_>,
) -> Result<(), StoreError> {
    if created && w.classify(resource)? == Class::Collection {
        on_new_collection(w, resource)?;
    }
    Ok(())
}
```

Give `put_if`, `append_if` and `patch_if` a last parameter, `on_new_collection: OnNewCollection<'_>`, documented as `/// `on_new_collection` runs in the same write when the request creates a `Collection` ([`OnNewCollection`]).`, and call it inside their `in_write`:

```rust
        // put_if
        let written = in_write(pod, |w| {
            let written = put_in(w, base, path, subject, &body, storage_root, preconditions)?;
            finish_a_new_collection(w, &resource, written == Written::Created, on_new_collection)?;
            Ok(written)
        });
```

```rust
        // append_if: a POST always creates its member.
        let written = in_write(pod, |w| {
            let minted = append_in(
                w,
                base,
                path,
                subject,
                &body,
                storage_root,
                preconditions,
                slug,
                requested,
            )?;
            finish_a_new_collection(w, &minted.member, true, on_new_collection)?;
            Ok(minted)
        });
```

```rust
    // patch_if: a PATCH can create a container too (spec 5c, H4).
    in_write(pod, |w| {
        let written = patch_in(w, base, path, subject, body, storage_root, preconditions)?;
        let resource = format!("{base}{path}");
        finish_a_new_collection(w, &resource, written == Written::Created, on_new_collection)?;
        Ok(written)
    })
```

(`patch_if` reaches eight parameters, `clippy.toml`'s threshold, so it needs no `allow`; `put_if` and `append_if` already carry one.) The no-precondition wrappers `put`, `append` and `patch` pass `&nothing_more` as the new last argument. `PodWrite` joins the `brolly_store::resources` import if it isn't there.

Append to `adapters/solid/tests/reserved_space.rs`:

```rust
use brolly_solid::conditional::Preconditions;
use brolly_store::StoreError;
use brolly_store::resources::PodWrite;

/// The hook a pod route would pass: an ACL beside the new collection.
fn an_acl(w: &mut PodWrite<'_>, container: &str) -> Result<(), StoreError> {
    let acl = format!("{container}.acl");
    let grant = t(&acl, &format!("{acl}#owner"), &format!("{ACL}agent"), WEBID);
    w.put(&acl, Content::Auxiliary(&[grant])).map(|_| ())
}

fn refusing(_: &mut PodWrite<'_>, _: &str) -> Result<(), StoreError> {
    Err(StoreError::Invalid("the hook refused".into()))
}

fn exists(f: &Fixture, resource: &str) -> bool {
    f.pod.read_store().meta(resource).unwrap().is_some()
}

#[test]
fn a_new_collection_is_finished_in_the_same_write_by_put_post_and_patch() {
    let f = fixture();
    let put = ldp::put_if(&f.pod, None, BASE, "/~/ns/c1/", &alice(), b"", "text/turtle", ROOT, &Preconditions::NONE, &an_acl);
    assert!(matches!(put, Ok(ldp::Written::Created)), "{put:?}");
    let minted = ldp::append_if(
        &f.pod, None, BASE, "/~/ns/", &alice(), b"", "text/turtle", ROOT, &Preconditions::NONE,
        Some("c2"), RequestedKind::Container, &an_acl,
    )
    .unwrap();
    assert_eq!(minted.member, format!("{ROOT}ns/c2/"));
    let patched = ldp::patch_if(
        &f.pod, BASE, "/~/ns/c3/", &alice(),
        PatchBody::SparqlUpdate("INSERT DATA { <> <https://example.org/p> \"x\" . }"),
        ROOT, &Preconditions::NONE, &an_acl,
    );
    assert!(matches!(patched, Ok(ldp::Written::Created)), "{patched:?}");
    for c in ["c1", "c2", "c3"] {
        assert!(exists(&f, &format!("{ROOT}ns/{c}/.acl")), "{c}");
    }

    // Replacing a collection, or making an Open container, calls nothing.
    ldp::put_if(&f.pod, None, BASE, "/~/ns/c1/", &alice(), b"", "text/turtle", ROOT, &Preconditions::NONE, &refusing).unwrap();
    ldp::put_if(&f.pod, None, BASE, "/~/notes/", &alice(), b"", "text/turtle", ROOT, &Preconditions::NONE, &refusing).unwrap();
}

#[test]
fn a_hook_that_fails_takes_the_new_collection_back_with_it() {
    let f = fixture();
    let put = ldp::put_if(&f.pod, None, BASE, "/~/ns/c1/", &alice(), b"", "text/turtle", ROOT, &Preconditions::NONE, &refusing);
    assert!(put.is_err(), "{put:?}");
    let posted = ldp::append_if(
        &f.pod, None, BASE, "/~/ns/", &alice(), b"", "text/turtle", ROOT, &Preconditions::NONE,
        Some("c2"), RequestedKind::Container, &refusing,
    );
    assert!(posted.is_err(), "{posted:?}");
    let patched = ldp::patch_if(
        &f.pod, BASE, "/~/ns/c3/", &alice(),
        PatchBody::SparqlUpdate("INSERT DATA { <> <https://example.org/p> \"x\" . }"),
        ROOT, &Preconditions::NONE, &refusing,
    );
    assert!(patched.is_err(), "{patched:?}");
    for c in ["c1", "c2", "c3"] {
        assert!(!exists(&f, &format!("{ROOT}ns/{c}/")), "{c}: no collection without its ACL");
    }
    assert!(!exists(&f, &format!("{ROOT}ns/")), "nor the namespace made on the way");
}
```

(Move the three new `use` lines up into the file's `use` block; `rustfmt` will lay the calls out. `brolly_solid::conditional` is already `pub`.)

- [ ] **Step 7: Implement the pod route's collection ACL (dormant)**

In `server/src/pod.rs`, change `use brolly_store::resources::{Kind, Pod};` to:

```rust
use brolly_store::StoreError;
use brolly_store::resources::{Content, Kind, Pod, PodRead, PodWrite};
```

(If `StoreError` is already imported, keep the one import.) After `fn malformed`, add:

```rust
/// What a collection a Solid client makes under `/~/at/` gets (stage 4c,
/// H0), as an ATProto write's new collection does: the collection ACL, if
/// the container has none, and `/~/at/.acl`, if the namespace has none. An
/// ACL that exists is never rewritten.
///
/// The LDP write's [`ldp::OnNewCollection`] hook, so it lands in the same
/// write as the container: a failure refuses the request and takes the
/// container back with it, and no collection is ever left without its ACL.
/// `brolly-solid` knows no protocol, so the ATProto ACLs come from here.
/// With no guard installed no container is a `Collection` and this never
/// runs.
fn give_a_new_collection_its_acl(
    w: &mut PodWrite<'_>,
    container: &str,
    storage_root: &str,
    webid: &str,
) -> Result<(), StoreError> {
    let acl = format!("{container}.acl");
    if w.meta(&acl)?.is_none() {
        let grants = brolly_atproto::ingest::collection_acl(container, webid);
        w.put(&acl, Content::Auxiliary(&grants))?;
    }
    let at = brolly_atproto::layout::at_container(storage_root);
    let at_acl = format!("{at}.acl");
    if w.meta(&at_acl)?.is_none() {
        let grants = brolly_atproto::layout::at_acl(&at, webid);
        w.put(&at_acl, Content::Auxiliary(&grants))?;
    }
    Ok(())
}
```

In `put`, `post` and `patch`, bind the hook after `let request = match resolve(…) { … };`:

```rust
    let finish = |w: &mut PodWrite<'_>, container: &str| {
        give_a_new_collection_its_acl(w, container, &request.storage_root, &request.webid)
    };
```

and pass `&finish` as the new last argument of `ldp::put_if(…)`, `ldp::append_if(…)` and `ldp::patch_if(…)` (after `&preconditions(&headers),` in `put` and `patch`, after `requested,` in `post`). The annotated parameter types make the closure generic over the write's lifetime, as `OnNewCollection` needs. A hook failure comes back as `LdpError::Store` (or `PatchError::Ldp(LdpError::Store)`), a 500 through `ldp_error` like any store failure.

Add to `pod.rs`'s `mod tests`, after `the_guards_refusals_are_a_409_and_a_422_naming_the_path`:

```rust
    #[test]
    fn a_new_collections_acls_are_written_once_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let stores = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = stores.pod(uuid::Uuid::new_v4()).unwrap();
        let root = "https://alice.brolly.test/~/";
        let webid = "https://alice.brolly.test/profile#me";
        let container = format!("{root}at/com.example.thing/");
        pod.write(|w| {
            w.create_root(root)?;
            give_a_new_collection_its_acl(w, &container, root, webid)
        })
        .unwrap();
        let read = pod.read_store();
        let first = read.meta(&format!("{container}.acl")).unwrap().unwrap().version;
        let namespace = read.meta(&format!("{root}at/.acl")).unwrap().unwrap().version;
        drop(read);
        pod.write(|w| give_a_new_collection_its_acl(w, &container, root, webid))
            .unwrap();
        let read = pod.read_store();
        assert_eq!(read.meta(&format!("{container}.acl")).unwrap().unwrap().version, first);
        assert_eq!(read.meta(&format!("{root}at/.acl")).unwrap().unwrap().version, namespace);
    }
```

- [ ] **Step 8: Run them to verify they pass**

Run: `cargo test -p brolly-solid > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .*FAILED|test result" /tmp/t.log`
Expected: `exit=0`, the eight `reserved_space` tests among them.

Run: `cargo test -p brolly-server --lib > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^test .*FAILED|test result" /tmp/t2.log`
Expected: `exit=0`.

- [ ] **Step 9: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). The new migration creates an empty table; nothing reads it yet. Then:

```bash
git add adapters/atproto/src/layout.rs adapters/atproto/src/lib.rs migrations/20261209000002_atproto_layout.sql adapters/atproto/tests/layout_cutover.rs adapters/solid/src/ldp.rs adapters/solid/tests/reserved_space.rs server/src/pod.rs
git commit -m "feat(atproto): the /~/at/ layout and its Solid edge, dormant (stage 4c, H0, H2)

The layout records will move to: /~/at/ holds one container per
collection, named by its NSID, and one document per record, named by its
record key. AtLayout is the store guard that holds it to that shape;
at_acl is the namespace's ACL (owner everything, public Read, accessTo
only); ensure_namespace makes both for genesis; the cutover table and
layout::cutover record when the move happened, once. LDP now asks the
guard before a binary's bytes land, so a refused upload leaves no orphan,
and a collection made over Solid gets the collection ACL. Nothing
installs the guard yet.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

### Task 3.3: Relocation, dormant (H10)

**Files:**
- Create: `adapters/atproto/src/relocate.rs`
- Create: `adapters/atproto/tests/relocate.rs`
- Modify: `adapters/atproto/src/lib.rs` (`pub mod relocate;`)
- Modify: `adapters/atproto/src/head.rs` (`relocated` is public)
- Modify: `adapters/atproto/src/ingest.rs` (`record_quads`, shared `encode`)
- Modify: `adapters/atproto/src/resync.rs` (`is_record_resource` is `pub(crate)`)

- [ ] **Step 1: Write the failing tests**

Create `adapters/atproto/tests/relocate.rs`:

```rust
//! Relocation (stage 4c, H10): a pod in 4b's layout brought to `/~/at/`,
//! once. Every pod here has the ATProto guard installed, as every pod will
//! from Task 3.4 on.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use atrium_api::types::string::Tid;
use brolly_atproto::blocks::PodBlocks;
use brolly_atproto::head::{self, Current};
use brolly_atproto::layout::{self, AtLayout};
use brolly_atproto::relocate::{self, Moved, RelocateError, Relocated};
use brolly_atproto::resync::RepoRecord;
use brolly_atproto::{ingest, keys, record, repo, state};
use brolly_domain::vocab;
use brolly_identity::db::{self, MIGRATOR};
use brolly_store::reserved::{Class, ReservedSpace};
use brolly_store::resources::{Content, Pod, PodRead};
use brolly_store::{StoreError, StoreManager};
use oxigraph::model::{GraphNameRef, NamedNode, NamedNodeRef, Quad, TermRef};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const ROOT: &str = "https://alice.brolly.test/~/";
const AT: &str = "https://alice.brolly.test/~/at/";
const WEBID: &str = "https://alice.brolly.test/profile#me";
const POST: &str = "app.bsky.feed.post";

fn post(text: &str) -> Value {
    json!({"$type": POST, "text": text, "createdAt": "2026-12-09T00:00:00.000Z"})
}

fn record(rkey: &str, value: Value) -> RepoRecord {
    RepoRecord {
        collection: POST.into(),
        rkey: rkey.into(),
        value: Ok(value),
    }
}

/// 4b's place for a post, and this part's.
fn old(rkey: &str) -> String {
    format!("{ROOT}{POST}/{rkey}")
}
fn new(rkey: &str) -> String {
    format!("{AT}{POST}/{rkey}")
}

/// The head relocation ends at.
fn head() -> Current {
    Current {
        root: "bafyreihead".into(),
        rev: Tid::new("3kccccccccccc".into()).unwrap(),
        pod_behind: true,
    }
}

/// A cutover after every write in these tests, and one before.
fn later() -> i64 {
    layout::now_ms() + 600_000
}
fn earlier() -> i64 {
    layout::now_ms() - 600_000
}

fn guarded(dir: &std::path::Path) -> StoreManager {
    StoreManager::open(dir, 4, 60)
        .unwrap()
        .with_reserved(Arc::new(AtLayout))
}

fn a_pod() -> (tempfile::TempDir, StoreManager, Arc<Pod>) {
    let dir = tempfile::tempdir().unwrap();
    let stores = guarded(dir.path());
    let pod = stores.pod(Uuid::new_v4()).unwrap();
    pod.write(|w| w.create_root(ROOT)).unwrap();
    (dir, stores, pod)
}

/// `value` at `resource` as the old path wrote it: plain `put`, at 4b's
/// (open) location.
fn old_copy(pod: &Pod, resource: &str, value: &Value) {
    let quads = ingest::record_quads(value, resource).unwrap();
    pod.write(|w| w.put(resource, Content::Rdf(&quads)).map(|_| ()))
        .unwrap();
}

fn exists(pod: &Pod, resource: &str) -> bool {
    pod.read_store().meta(resource).unwrap().is_some()
}

fn graph(pod: &Pod, iri: &str) -> Vec<Quad> {
    pod.read_store()
        .quads_for_pattern(
            None,
            None,
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(iri))),
        )
        .map(Result::unwrap)
        .collect()
}

/// Whether the ACL at `acl` grants something `acl:accessTo` `target`.
fn grants_access_to(pod: &Pod, acl: &str, target: &str) -> bool {
    let access_to = format!("{}accessTo", vocab::ACL);
    pod.read_store()
        .quads_for_pattern(
            None,
            Some(NamedNodeRef::new_unchecked(&access_to)),
            Some(TermRef::NamedNode(NamedNodeRef::new_unchecked(target))),
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(acl))),
        )
        .next()
        .is_some()
}

fn done(relocated: Result<Relocated, RelocateError>) -> Moved {
    match relocated.unwrap() {
        Relocated::Done(moved) => moved,
        Relocated::AlreadyMarked => panic!("expected a relocation, got AlreadyMarked"),
    }
}

fn marked(pod: &Pod) -> bool {
    head::relocated(&pod.read_store()).unwrap()
}

/// An ACL with an app grant and the owner, on 4b's collection.
fn an_app_grant(container: &str) -> Vec<Quad> {
    let acl = format!("{container}.acl");
    let n = |s: &str| NamedNode::new_unchecked(s);
    let t = |s: &str, p: &str, o: &str| Quad::new(n(s), n(&format!("{}{p}", vocab::ACL)), n(o), n(&acl));
    let app = format!("{acl}#app");
    let owner = format!("{acl}#owner");
    vec![
        t(&app, "origin", "https://app.example"),
        t(&app, "agent", WEBID),
        t(&app, "accessTo", container),
        t(&app, "default", container),
        t(&app, "mode", &format!("{}Read", vocab::ACL)),
        t(&owner, "agent", WEBID),
        t(&owner, "accessTo", container),
        t(&owner, "default", container),
        t(&owner, "mode", &format!("{}Control", vocab::ACL)),
    ]
}

#[test]
fn records_move_under_at_and_the_copies_they_replace_go() {
    let (_dir, _stores, pod) = a_pod();
    let records = [record("3kaaa", post("one")), record("3kbbb", post("two"))];
    for r in &records {
        old_copy(&pod, &old(&r.rkey), r.value.as_ref().unwrap());
    }
    let old_container = format!("{ROOT}{POST}/");
    let old_acl = format!("{old_container}.acl");
    let grants = ingest::collection_acl(&old_container, WEBID);
    pod.write(|w| w.put(&old_acl, Content::Auxiliary(&grants)).map(|_| ()))
        .unwrap();

    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()));
    assert_eq!(
        (moved.written, moved.unchanged, moved.removed, moved.cleared, moved.carried, moved.chunks),
        (2, 0, 0, 3, 1, 1),
        "{moved:?}"
    );
    for r in &records {
        assert_eq!(
            ingest::read(&pod.read_store(), &new(&r.rkey)).as_ref(),
            r.value.as_ref().ok()
        );
        assert!(!exists(&pod, &old(&r.rkey)), "{}", r.rkey);
    }
    assert!(!exists(&pod, &old_container) && !exists(&pod, &old_acl));

    let new_container = format!("{AT}{POST}/");
    let new_acl = format!("{new_container}.acl");
    assert!(grants_access_to(&pod, &new_acl, &new_container), "rebased");
    assert!(
        graph(&pod, &new_acl).iter().all(|q| !q.to_string().contains(&old_container)),
        "nothing still names the old container"
    );
    assert!(grants_access_to(&pod, &format!("{AT}.acl"), AT));

    let written = head::read(&pod.read_store()).unwrap().unwrap();
    assert_eq!(
        (written.root.as_str(), written.rev.as_str(), written.relocated),
        ("bafyreihead", "3kccccccccccc", true)
    );
    assert!(matches!(
        relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()),
        Ok(Relocated::AlreadyMarked)
    ));
}

#[test]
fn a_drifted_copy_goes_only_when_it_predates_the_cutover() {
    // The repo wins once, at relocation (Decision H). A copy a Solid app
    // changed, or wrote, before Rollout 3 is a stale copy; one it wrote
    // after is the member's, at what is by then ordinary storage.
    for (cutover, gone) in [(later(), true), (earlier(), false)] {
        let (_dir, _stores, pod) = a_pod();
        let records = [record("3kaaa", post("from the repo"))];
        old_copy(&pod, &old("3kaaa"), &post("edited over Solid"));
        old_copy(&pod, &old("3kzzz"), &post("written over Solid"));

        let moved = done(relocate::relocate(&pod, ROOT, WEBID, &records, &head(), cutover));
        assert_eq!(
            ingest::read(&pod.read_store(), &new("3kaaa")).unwrap()["text"],
            "from the repo"
        );
        for rkey in ["3kaaa", "3kzzz"] {
            assert_eq!(exists(&pod, &old(rkey)), !gone, "{rkey}, cutover {cutover}");
            assert_eq!(moved.kept.contains(&old(rkey)), !gone, "{moved:?}");
        }
        assert_eq!(exists(&pod, &format!("{ROOT}{POST}/")), !gone);
        assert!(marked(&pod));
    }
}

#[test]
fn a_copy_equal_to_the_repo_goes_even_after_the_cutover() {
    let (_dir, _stores, pod) = a_pod();
    let records = [record("3kaaa", post("same"))];
    old_copy(&pod, &old("3kaaa"), &post("same"));
    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &records, &head(), earlier()));
    assert!(!exists(&pod, &old("3kaaa")));
    assert_eq!(moved.cleared, 2, "the copy and its emptied container: {moved:?}");
}

#[test]
fn a_record_the_repo_no_longer_holds_goes_from_at_and_a_foreign_one_stays() {
    let (_dir, _stores, pod) = a_pod();
    let other = json!({"$type": "com.example.other", "x": 1});
    for (rkey, value) in [("3kaaa", post("kept")), ("3kgone", post("gone")), ("3kforeign", other)] {
        let quads = ingest::record_quads(&value, &new(rkey)).unwrap();
        pod.write(|w| w.put_record(&new(rkey), &quads).map(|_| ())).unwrap();
    }
    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &[record("3kaaa", post("kept"))], &head(), later()));
    assert_eq!((moved.unchanged, moved.removed), (1, 1), "{moved:?}");
    assert!(exists(&pod, &new("3kaaa")) && !exists(&pod, &new("3kgone")));
    assert!(exists(&pod, &new("3kforeign")), "another lexicon's marker is not this collection's record");
    assert!(moved.kept.contains(&new("3kforeign")));
}

#[test]
fn a_dotted_folder_that_holds_no_records_is_untouched() {
    let (_dir, _stores, pod) = a_pod();
    let site = format!("{ROOT}www.example.com/index.html");
    let notes = format!("{ROOT}notes/x");
    pod.write(|w| {
        w.put(&site, Content::Rdf(&[]))?;
        w.put(&notes, Content::Rdf(&[]))?;
        Ok(())
    })
    .unwrap();
    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &[], &head(), later()));
    assert_eq!(moved.cleared, 0, "{moved:?}");
    assert!(exists(&pod, &site) && exists(&pod, &format!("{ROOT}www.example.com/")));
    assert!(exists(&pod, &notes));
    assert!(exists(&pod, AT), "the namespace exists for a member with no records");
}

#[test]
fn a_customised_collection_acl_moves_rebased_and_an_existing_one_is_never_rewritten() {
    let (_dir, _stores, pod) = a_pod();
    let old_container = format!("{ROOT}{POST}/");
    let grants = an_app_grant(&old_container);
    pod.write(|w| w.put(&format!("{old_container}.acl"), Content::Auxiliary(&grants)).map(|_| ()))
        .unwrap();
    old_copy(&pod, &old("3kaaa"), &post("one"));

    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &[record("3kaaa", post("one"))], &head(), later()));
    assert_eq!(moved.carried, 1);
    let new_container = format!("{AT}{POST}/");
    let new_acl = format!("{new_container}.acl");
    let carried = graph(&pod, &new_acl);
    assert_eq!(carried.len(), grants.len());
    assert!(grants_access_to(&pod, &new_acl, &new_container));
    assert!(
        carried.iter().any(|q| q.subject.to_string() == format!("<{new_acl}#app>")),
        "the app grant, rebased onto the new ACL"
    );
    assert!(
        carried.iter().all(|q| !q.to_string().contains("agentClass")),
        "never the public default"
    );

    // A second pod whose /~/at/ collection already has an ACL of its own.
    let (_dir2, _stores2, pod2) = a_pod();
    let theirs = an_app_grant(&new_container);
    pod2.write(|w| {
        w.put(&new_container, Content::Container(&[]))?;
        w.put(&new_acl, Content::Auxiliary(&theirs))?;
        Ok(())
    })
    .unwrap();
    let before = pod2.read_store().meta(&new_acl).unwrap().unwrap().version;
    done(relocate::relocate(&pod2, ROOT, WEBID, &[record("3kaaa", post("one"))], &head(), later()));
    assert_eq!(pod2.read_store().meta(&new_acl).unwrap().unwrap().version, before);
}

#[test]
fn a_records_own_acl_and_meta_move_with_it() {
    let (_dir, _stores, pod) = a_pod();
    old_copy(&pod, &old("3kaaa"), &post("one"));
    let acl = format!("{}.acl", old("3kaaa"));
    let meta = format!("{}.meta", old("3kaaa"));
    let n = |s: &str| NamedNode::new_unchecked(s);
    let grant = vec![Quad::new(n(&format!("{acl}#me")), n(&format!("{}accessTo", vocab::ACL)), n(&old("3kaaa")), n(&acl))];
    let note = vec![Quad::new(n(&old("3kaaa")), n("https://example.org/note"), n("https://example.org/x"), n(&meta))];
    pod.write(|w| {
        w.put(&acl, Content::Auxiliary(&grant))?;
        w.put(&meta, Content::Auxiliary(&note))?;
        Ok(())
    })
    .unwrap();

    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &[record("3kaaa", post("one"))], &head(), later()));
    assert_eq!(moved.carried, 2, "{moved:?}");
    let new_acl = format!("{}.acl", new("3kaaa"));
    assert!(grants_access_to(&pod, &new_acl, &new("3kaaa")));
    let described = graph(&pod, &format!("{}.meta", new("3kaaa")));
    assert_eq!(described.len(), 1);
    assert_eq!(described[0].subject.to_string(), format!("<{}>", new("3kaaa")));
    assert!(!exists(&pod, &acl) && !exists(&pod, &meta), "gone with the old copy");
}

#[test]
fn an_existing_namespace_acl_is_untouched() {
    let (_dir, _stores, pod) = a_pod();
    let at_acl = format!("{AT}.acl");
    pod.write(|w| {
        w.put(AT, Content::Container(&[]))?;
        w.put(&at_acl, Content::Auxiliary(&[]))?;
        Ok(())
    })
    .unwrap();
    let before = pod.read_store().meta(&at_acl).unwrap().unwrap().version;
    done(relocate::relocate(&pod, ROOT, WEBID, &[record("3kaaa", post("one"))], &head(), later()));
    assert_eq!(pod.read_store().meta(&at_acl).unwrap().unwrap().version, before);
    assert!(graph(&pod, &at_acl).is_empty());
}

#[test]
fn what_the_member_put_in_an_at_that_predates_this_part_is_left_and_logged() {
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    let mine = format!("{AT}com.example.notes/mine");
    let readme = format!("{AT}readme");
    {
        let bare = StoreManager::open(dir.path(), 4, 60).unwrap();
        let pod = bare.pod(user).unwrap();
        pod.write(|w| {
            w.create_root(ROOT)?;
            w.put(&mine, Content::Rdf(&[]))?;
            w.put(&readme, Content::Rdf(&[]))?;
            Ok(())
        })
        .unwrap();
    }
    let stores = guarded(dir.path());
    let pod = stores.pod(user).unwrap();
    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &[], &head(), later()));
    assert!(exists(&pod, &mine) && exists(&pod, &readme));
    assert!(moved.kept.contains(&mine) && moved.kept.contains(&readme), "{moved:?}");
    assert!(marked(&pod));
}

#[test]
fn an_unreadable_record_stops_relocation_before_anything_is_written() {
    let (_dir, _stores, pod) = a_pod();
    let records = [
        record("3kaaa", post("fine")),
        RepoRecord {
            collection: POST.into(),
            rkey: "3kbbb".into(),
            value: Err("the block is missing".into()),
        },
    ];
    match relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()) {
        Err(RelocateError::Unreadable { resource, error }) => {
            assert_eq!((resource, error.as_str()), (new("3kbbb"), "the block is missing"));
        }
        other => panic!("{other:?}"),
    }
    assert!(!exists(&pod, AT) && !marked(&pod));
}

/// AtLayout, except that one position stops being a record's position the
/// second time it is asked about: planning sees it `Reserved`, the write
/// is refused, as any store failure mid-relocation would be.
struct FailsOnSecondLook {
    target: String,
    looks: AtomicUsize,
}

impl ReservedSpace for FailsOnSecondLook {
    fn classify(&self, root: &str, resource: &str) -> Class {
        if resource == self.target && self.looks.fetch_add(1, Ordering::SeqCst) >= 1 {
            return Class::Malformed;
        }
        layout::classify(root, resource)
    }
}

#[test]
fn a_failed_chunk_stops_before_the_mark_and_the_next_run_completes() {
    let dir = tempfile::tempdir().unwrap();
    let user = Uuid::new_v4();
    let rkeys: Vec<String> = (0..600).map(|n| format!("3k{n:011}")).collect();
    let records: Vec<RepoRecord> = rkeys.iter().map(|rkey| record(rkey, post(rkey))).collect();
    {
        let stores = StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(Arc::new(FailsOnSecondLook {
                target: new(&rkeys[550]),
                looks: AtomicUsize::new(0),
            }));
        let pod = stores.pod(user).unwrap();
        pod.write(|w| w.create_root(ROOT)).unwrap();
        match relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()) {
            Err(RelocateError::Write { chunk: 1, error: StoreError::Invalid(_) }) => {}
            other => panic!("{other:?}"),
        }
        assert!(exists(&pod, &new(&rkeys[0])), "the first chunk landed");
        assert!(!exists(&pod, &new(&rkeys[550])) && !exists(&pod, &new(&rkeys[599])));
        assert!(!marked(&pod), "no mark until every chunk has landed");
    } // the crash: closed between chunks

    let stores = guarded(dir.path());
    let pod = stores.pod(user).unwrap();
    let moved = done(relocate::relocate(&pod, ROOT, WEBID, &records, &head(), later()));
    assert_eq!(
        (moved.unchanged, moved.written, moved.chunks),
        (497, 103, 1),
        "starts over and skips what landed: {moved:?}"
    );
    assert!(marked(&pod));
}

#[test]
fn a_pod_already_marked_is_not_moved_again() {
    let (_dir, _stores, pod) = a_pod();
    pod.write(head::mark_relocated).unwrap();
    old_copy(&pod, &old("3kaaa"), &post("left"));
    assert!(matches!(
        relocate::relocate(&pod, ROOT, WEBID, &[record("3kaaa", post("left"))], &head(), later()),
        Ok(Relocated::AlreadyMarked)
    ));
    assert!(exists(&pod, &old("3kaaa")) && !exists(&pod, AT));
}

async fn flags(pool: &PgPool, user: Uuid) -> (bool, bool) {
    sqlx::query_as(
        "SELECT relocation_attempted_at IS NOT NULL, relocated_at IS NOT NULL \
         FROM atproto_repos WHERE user_id = $1",
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn run_records_its_attempt_and_finishes_a_crash_between_the_mark_and_postgres() {
    let db = brolly_test_support::postgres().await;
    MIGRATOR.run(&db.pool).await.expect("migrations run");
    let pool = db.pool.clone();
    let user = db::create_user(&pool, "alice", None, "correct-horse-battery", "member")
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let stores = guarded(dir.path());
    stores.pod(user.id).unwrap().write(|w| w.create_root(ROOT)).unwrap();
    let (private, _) = keys::generate_pair().unwrap();
    let key = keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = || PodBlocks::new(stores.repo_blocks(user.id).unwrap());
    let (root, rev) = repo::create(blocks(), "did:web:alice.brolly.test", &key)
        .await
        .unwrap();
    let write = repo::PlannedWrite::create(POST, Some("3kaaaaaaaaaaa"), &post("from the repo"), record::Validate::Optimistic)
        .unwrap();
    let applied = repo::apply(blocks(), root, &key, vec![write], &rev).await.unwrap();
    state::create(&pool, user.id, &applied.commit.to_string(), &applied.rev)
        .await
        .unwrap();
    assert_eq!(relocate::due(&pool, 20).await.unwrap(), vec![user.id]);

    let moved = done(relocate::run(&pool, &stores, &user, "brolly.test", later()).await);
    assert_eq!(moved.written, 1);
    assert_eq!(flags(&pool, user.id).await, (true, true));
    let pod = stores.pod(user.id).unwrap();
    let written = head::read(&pod.read_store()).unwrap().unwrap();
    assert_eq!(written.root, applied.commit.to_string());
    assert!(written.relocated);
    assert!(relocate::due(&pool, 20).await.unwrap().is_empty());

    // The pod was marked, and the process died before Postgres heard.
    sqlx::query("UPDATE atproto_repos SET relocated_at = NULL WHERE user_id = $1")
        .bind(user.id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        relocate::run(&pool, &stores, &user, "brolly.test", later()).await,
        Ok(Relocated::AlreadyMarked)
    ));
    assert_eq!(flags(&pool, user.id).await, (true, true));
}
```

In `adapters/atproto/src/lib.rs`, add `pub mod relocate;` after `pub mod record;`.

- [ ] **Step 2: Run them to verify they fail**

Run: `cargo test -p brolly-atproto --test relocate > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | sort -u | head`
Expected: `exit=101`, `file not found for module \`relocate\`` (and the missing `ingest::record_quads`, `head::relocated`).

- [ ] **Step 3: Implement**

In `adapters/atproto/src/head.rs`, change `fn relocated(r: &impl PodRead) -> Result<bool, StoreError> {` to `pub fn relocated(r: &impl PodRead) -> Result<bool, StoreError> {` and replace its doc comment with:

```rust
/// Whether the layout mark is present (H10), with or without a `brolly:root`
/// beside it: relocation's "already done" and the old path's "relocate
/// first" ask this, not [`read`], so a pod whose head was lost after it was
/// relocated still reads as relocated. A value this server doesn't know is
/// an error, not "unrelocated": a newer server wrote it.
```

In `adapters/atproto/src/ingest.rs`, in `put_resource`, replace:

```rust
    let (subject, graph) = faithful::resource_nodes(resource);
    let quads = faithful::encode(record, &subject, &graph, lexicon)?;
```

with:

```rust
    let quads = encode(record, lexicon, resource)?;
```

and after `put_resource`, add:

```rust
/// A record's faithful encoding as the content of `resource`: what
/// [`write_resource`] puts, for a writer that puts it itself (relocation,
/// stage 4c, H10).
pub fn record_quads(record: &Value, resource: &str) -> Result<Vec<Quad>, IngestError> {
    let lexicon = record_type(record).ok_or(IngestError::NoType)?;
    encode(record, lexicon, resource)
}

/// [`record_quads`] with the record's `$type` already read.
fn encode(record: &Value, lexicon: &str, resource: &str) -> Result<Vec<Quad>, IngestError> {
    let (subject, graph) = faithful::resource_nodes(resource);
    Ok(faithful::encode(record, &subject, &graph, lexicon)?)
}
```

In `adapters/atproto/src/resync.rs`, change `fn is_record_resource(` to `pub(crate) fn is_record_resource(`.

Create `adapters/atproto/src/relocate.rs`:

```rust
//! Relocation (stage 4c, H10): bring a pod to the `/~/at/` layout, once.
//!
//! A resync plus a move, from the current head's MST:
//!
//! 1. **Write** every record to `/~/at/{c}/{r}`, ACLs first, in the same
//!    write as the first record they cover: `/~/at/.acl` if the namespace
//!    has none; for a new collection, 4b's `{root}{c}/.acl` carried over
//!    with every IRI under the old container rebased onto the new one, or
//!    [`ingest::collection_acl`] when there was none; a record's own `.acl`
//!    and `.meta`, carried and rebased. An ACL that exists is never
//!    rewritten (H0), and a collection none of whose records has a place
//!    under `/~/at/` gets none. A record already there and decoding equal
//!    is left.
//! 2. **Remove** every record resource under `/~/at/` the MST lacks. A
//!    resource at a record's position that is not one (no lexicon marker:
//!    something the member put in a `/~/at/` that predates this part), and
//!    anything at a malformed one, is kept and logged.
//! 3. **Clear the old location:** in each root child named like an NSID,
//!    each resource carrying that NSID's lexicon marker that decodes equal
//!    to the MST's record at that key, or was last modified more than
//!    [`MARGIN_MS`] before the cutover. A marker-carrying resource modified
//!    since was written by a Solid app into what is by then ordinary
//!    storage: kept and logged. Other content stays. The container (and its
//!    `.acl`) goes once nothing is left in it, if it was ours.
//! 4. **Mark:** the pod head, at the head relocated from, and
//!    `brolly:layout "at"`.
//!
//! Steps 1–3 are planned from one read of the pod and written in chunks of
//! at most [`CHUNK`] resources, one `Pod::write` each, never splitting what
//! must land together. Every step is idempotent, so a relocation that stops
//! (any failure stops it, before the mark) starts over on the next run and
//! skips what landed.
//!
//! The caller holds the member lock throughout (H10, *The lock*);
//! `brolly-admin` runs with the server stopped instead.

use std::collections::{BTreeMap, HashMap, HashSet};

use atrium_api::types::string::Nsid;
use atrium_repo::Cid;
use brolly_identity::db::{DbError, User};
use brolly_identity::{routing, webid};
use brolly_store::reserved::Class;
use brolly_store::resources::{Content, Pod, PodRead, PodWrite};
use brolly_store::{StoreError, StoreManager, modified_ms};
use oxigraph::model::{GraphNameRef, NamedNode, NamedNodeRef, NamedOrBlankNode, Quad, Term};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::blocks::PodBlocks;
use crate::head::{self, Current};
use crate::ingest;
use crate::layout;
use crate::repo::RepoError;
use crate::resync::{self, RepoRecord, Report};
use crate::state;

/// At most this many resources per `Pod::write` (H10).
pub const CHUNK: usize = 500;

/// The cutover's margin either way, keeping the resource when in doubt.
pub const MARGIN_MS: i64 = 60_000;

/// What a relocation did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Moved {
    /// Records written under `/~/at/`.
    pub written: usize,
    /// Records already there, decoding equal.
    pub unchanged: usize,
    /// Record resources under `/~/at/` the MST lacks, removed.
    pub removed: usize,
    /// Old-location record copies, and emptied old containers, removed.
    pub cleared: usize,
    /// ACLs and `.meta`s carried from the old location.
    pub carried: usize,
    /// Resources left where they were, and logged: not records, or written
    /// at the old location after the cutover.
    pub kept: Vec<String>,
    /// MST records with no position under `/~/at/` (a pre-4b rkey naming an
    /// auxiliary), left in the repo and logged.
    pub skipped: Vec<String>,
    /// `Pod::write`s steps 1–3 took.
    pub chunks: usize,
}

impl Moved {
    /// As a resync reports it, for `brolly-admin atproto resync`.
    pub fn report(&self) -> Report {
        Report {
            written: self.written,
            unchanged: self.unchanged,
            removed: self.removed + self.cleared,
            failed: Vec::new(),
        }
    }
}

/// How a relocation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Relocated {
    Done(Moved),
    /// The pod already carried the mark: nothing was moved.
    AlreadyMarked,
}

/// Why a relocation stopped. Every one of these leaves no mark.
#[derive(Debug)]
pub enum RelocateError {
    /// An MST record block could not be read: repo corruption.
    Unreadable { resource: String, error: String },
    /// A record could not be encoded.
    Encode { resource: String, error: String },
    /// Chunk `chunk` (zero-based; the mark's write is the last index) failed.
    Write { chunk: usize, error: StoreError },
    Store(StoreError),
    Repo(RepoError),
    Db(DbError),
    NoRepo(String),
    /// The blocking task didn't finish.
    Task(String),
}

impl std::fmt::Display for RelocateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RelocateError::Unreadable { resource, error } => {
                write!(f, "the repo's record for {resource} can't be read: {error}")
            }
            RelocateError::Encode { resource, error } => write!(f, "{resource}: {error}"),
            RelocateError::Write { chunk, error } => write!(f, "write {chunk}: {error}"),
            RelocateError::Store(e) => write!(f, "store: {e}"),
            RelocateError::Repo(e) => write!(f, "repo: {e}"),
            RelocateError::Db(e) => write!(f, "db: {e}"),
            RelocateError::NoRepo(username) => write!(f, "{username} has no repo"),
            RelocateError::Task(e) => write!(f, "the relocation's pod work did not finish: {e}"),
        }
    }
}

impl std::error::Error for RelocateError {}

impl From<StoreError> for RelocateError {
    fn from(e: StoreError) -> Self {
        RelocateError::Store(e)
    }
}

impl From<RepoError> for RelocateError {
    fn from(e: RepoError) -> Self {
        RelocateError::Repo(e)
    }
}

impl From<DbError> for RelocateError {
    fn from(e: DbError) -> Self {
        RelocateError::Db(e)
    }
}

/// One write relocation makes.
#[derive(Debug)]
enum Step {
    /// `/~/at/` itself.
    Namespace(String),
    /// An ACL or a `.meta`, unless one is already there.
    Auxiliary { resource: String, quads: Vec<Quad> },
    Record { resource: String, quads: Vec<Quad> },
    /// A record under `/~/at/` the MST lacks.
    RemoveRecord(String),
    /// An old-location copy, or an emptied old container (an `Open` path,
    /// so plain `remove`).
    Clear(String),
}

/// Relocate `pod` to the head `head`, whose MST holds `records` (H10).
/// Synchronous: callers on the runtime use [`run`], which runs it in
/// `spawn_blocking`.
pub fn relocate(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    head: &Current,
    cutover_ms: i64,
) -> Result<Relocated, RelocateError> {
    if head::relocated(&pod.read_store())? {
        return Ok(Relocated::AlreadyMarked);
    }
    let (units, mut moved) = plan(pod, root, webid, records, cutover_ms)?;
    let chunks = chunked(units);
    moved.chunks = chunks.len();
    for (index, chunk) in chunks.iter().enumerate() {
        pod.write(|w| chunk.iter().try_for_each(|step| apply(w, step)))
            .map_err(|error| RelocateError::Write {
                chunk: index,
                error,
            })?;
    }
    pod.write(|w| {
        head::write(w, &head.root, &head.rev)?;
        head::mark_relocated(w)
    })
    .map_err(|error| RelocateError::Write {
        chunk: chunks.len(),
        error,
    })?;
    Ok(Relocated::Done(moved))
}

/// Steps 1–3, as units that must each land in one write, from one read.
fn plan(
    pod: &Pod,
    root: &str,
    webid: &str,
    records: &[RepoRecord],
    cutover_ms: i64,
) -> Result<(Vec<Vec<Step>>, Moved), RelocateError> {
    let read = pod.read_store();
    let at = layout::at_container(root);
    let mut moved = Moved::default();
    let mut units: Vec<Vec<Step>> = Vec::new();

    // Every record must be readable before anything moves.
    let mut by_collection: BTreeMap<&str, Vec<(&str, &Value)>> = BTreeMap::new();
    for record in records {
        match &record.value {
            Ok(value) => by_collection
                .entry(record.collection.as_str())
                .or_default()
                .push((record.rkey.as_str(), value)),
            Err(error) => {
                return Err(RelocateError::Unreadable {
                    resource: format!(
                        "{}{}",
                        layout::collection_container(root, &record.collection),
                        record.rkey
                    ),
                    error: error.clone(),
                });
            }
        }
    }

    // Step 1: the namespace and its ACL…
    let mut namespace = Vec::new();
    if read.meta(&at)?.is_none() {
        namespace.push(Step::Namespace(at.clone()));
    }
    let at_acl = format!("{at}.acl");
    if read.meta(&at_acl)?.is_none() {
        namespace.push(Step::Auxiliary {
            quads: layout::at_acl(&at, webid),
            resource: at_acl,
        });
    }
    if !namespace.is_empty() {
        units.push(namespace);
    }

    // …then each collection, its ACL with its first record.
    let mut wanted = HashSet::new();
    let mut mst: HashMap<String, &Value> = HashMap::new();
    for (collection, members) in &by_collection {
        let old = format!("{root}{collection}/");
        let new = layout::collection_container(root, collection);
        let new_acl = format!("{new}.acl");
        // The collection's ACL rides with its first record's unit, and only
        // there: a collection none of whose records has a place under /~/at/
        // gets none, since an ACL beside no container governs nothing.
        let mut first = Vec::new();
        let mut first_carried = false;
        if read.meta(&new)?.is_none() && read.meta(&new_acl)?.is_none() {
            let old_acl = format!("{old}.acl");
            let quads = if read.meta(&old_acl)?.is_some() {
                first_carried = true;
                rebased(&content(&read, &old_acl)?, &old, &new, &new_acl)
            } else {
                ingest::collection_acl(&new, webid)
            };
            first.push(Step::Auxiliary {
                resource: new_acl,
                quads,
            });
        }
        for (rkey, value) in members {
            mst.insert(format!("{collection}/{rkey}"), *value);
            let resource = format!("{new}{rkey}");
            if pod.classify(&resource)? != Class::Reserved {
                tracing::warn!(%resource, "relocation skips a record with no place under /~/at/; it stays in the repo");
                moved.skipped.push(resource);
                continue;
            }
            wanted.insert(resource.clone());
            let mut unit = std::mem::take(&mut first);
            if std::mem::take(&mut first_carried) {
                moved.carried += 1;
            }
            for suffix in [".acl", ".meta"] {
                let theirs = format!("{old}{rkey}{suffix}");
                let ours = format!("{resource}{suffix}");
                if read.meta(&theirs)?.is_some() && read.meta(&ours)?.is_none() {
                    moved.carried += 1;
                    unit.push(Step::Auxiliary {
                        quads: rebased(&content(&read, &theirs)?, &old, &new, &ours),
                        resource: ours,
                    });
                }
            }
            if ingest::read(&read, &resource).as_ref() == Some(*value) {
                moved.unchanged += 1;
            } else {
                let quads = ingest::record_quads(value, &resource).map_err(|e| {
                    RelocateError::Encode {
                        resource: resource.clone(),
                        error: e.to_string(),
                    }
                })?;
                unit.push(Step::Record { resource, quads });
                moved.written += 1;
            }
            if !unit.is_empty() {
                units.push(unit);
            }
        }
    }

    // Step 2: what the MST lacks under /~/at/.
    for child in read.members(&at)? {
        if pod.classify(&child)? != Class::Collection {
            tracing::info!(resource = %child, "relocation keeps what the member put in /~/at/");
            moved.kept.push(child);
            continue;
        }
        let Some(nsid) = child
            .strip_prefix(at.as_str())
            .and_then(|rest| rest.strip_suffix('/'))
        else {
            continue;
        };
        for member in read.members(&child)? {
            if wanted.contains(&member) {
                continue;
            }
            if pod.classify(&member)? == Class::Reserved
                && resync::is_record_resource(&read, &member, nsid)?
            {
                units.push(vec![Step::RemoveRecord(member)]);
                moved.removed += 1;
            } else {
                tracing::info!(resource = %member, "relocation keeps a resource under /~/at/ that is not this collection's record");
                moved.kept.push(member);
            }
        }
    }

    // Step 3: the old location.
    let floor = cutover_ms.saturating_sub(MARGIN_MS);
    for container in read.members(root)? {
        let Some(nsid) = container
            .strip_prefix(root)
            .and_then(|rest| rest.strip_suffix('/'))
        else {
            continue;
        };
        if Nsid::new(nsid.to_string()).is_err() {
            continue;
        }
        let members = read.members(&container)?;
        let mut gone = 0;
        for member in &members {
            if !resync::is_record_resource(&read, member, nsid)? {
                continue;
            }
            let rkey = member.strip_prefix(container.as_str()).unwrap_or(member);
            let equal = mst
                .get(&format!("{nsid}/{rkey}"))
                .is_some_and(|value| ingest::read(&read, member).as_ref() == Some(*value));
            let stale = read
                .meta(member)?
                .and_then(|meta| modified_ms(&meta.modified))
                .is_some_and(|ms| ms < floor);
            if equal || stale {
                units.push(vec![Step::Clear(member.clone())]);
                moved.cleared += 1;
                gone += 1;
            } else {
                tracing::warn!(resource = %member, "relocation keeps a record copy written at the old location after the cutover");
                moved.kept.push(member.clone());
            }
        }
        let ours = gone > 0
            || by_collection.contains_key(nsid)
            || read.meta(&layout::collection_container(root, nsid))?.is_some();
        if ours && gone == members.len() {
            units.push(vec![Step::Clear(container.clone())]);
            moved.cleared += 1;
        }
    }
    Ok((units, moved))
}

/// Units packed into writes of at most [`CHUNK`] steps, in order; a unit is
/// never split (one larger than a chunk is a chunk of its own).
fn chunked(units: Vec<Vec<Step>>) -> Vec<Vec<Step>> {
    let mut chunks = Vec::new();
    let mut current: Vec<Step> = Vec::new();
    for unit in units {
        if !current.is_empty() && current.len() + unit.len() > CHUNK {
            chunks.push(std::mem::take(&mut current));
        }
        current.extend(unit);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// One step, inside a chunk's write. Re-checks absence, so a rerun never
/// rewrites an ACL that landed.
fn apply(w: &mut PodWrite<'_>, step: &Step) -> Result<(), StoreError> {
    match step {
        Step::Namespace(at) => {
            if w.meta(at)?.is_none() {
                w.put(at, Content::Container(&[]))?;
            }
        }
        Step::Auxiliary { resource, quads } => {
            if w.meta(resource)?.is_none() {
                w.put(resource, Content::Auxiliary(quads))?;
            }
        }
        Step::Record { resource, quads } => {
            w.put_record(resource, quads)?;
        }
        Step::RemoveRecord(resource) => {
            w.remove_record(resource)?;
        }
        Step::Clear(resource) => {
            w.remove(resource)?;
        }
    }
    Ok(())
}

/// One graph's quads.
fn content(read: &impl PodRead, resource: &str) -> Result<Vec<Quad>, StoreError> {
    read.quads_for_pattern(
        None,
        None,
        None,
        Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(resource))),
    )
    .collect()
}

/// `quads` moved into `graph`, with every IRI that starts with `from`
/// rebased onto `to`, so a grant on the old container or a record in it
/// names the new one.
pub fn rebased(quads: &[Quad], from: &str, to: &str, graph: &str) -> Vec<Quad> {
    let moved = |node: &NamedNode| match node.as_str().strip_prefix(from) {
        Some(rest) => NamedNode::new_unchecked(format!("{to}{rest}")),
        None => node.clone(),
    };
    let graph = NamedNode::new_unchecked(graph);
    quads
        .iter()
        .map(|quad| {
            let subject = match &quad.subject {
                NamedOrBlankNode::NamedNode(node) => NamedOrBlankNode::NamedNode(moved(node)),
                other => other.clone(),
            };
            let object = match &quad.object {
                Term::NamedNode(node) => Term::NamedNode(moved(node)),
                other => other.clone(),
            };
            Quad::new(subject, quad.predicate.clone(), object, graph.clone())
        })
        .collect()
}

/// Relocate one member (H10): record the attempt, walk the current head's
/// MST, [`relocate`] on a blocking thread, then record `relocated_at`. A pod
/// already marked only records `relocated_at`, which finishes a crash
/// between the mark and Postgres. No activity check: every pod is
/// relocated. The caller holds the member lock.
pub async fn run(
    pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
    cutover_ms: i64,
) -> Result<Relocated, RelocateError> {
    record_attempt(pool, user.id).await?;
    let mirror = state::load(pool, user.id)
        .await?
        .ok_or_else(|| RelocateError::NoRepo(user.username.clone()))?;
    let pod = stores.pod(user.id)?;
    let (pod_head, marked) = {
        let read = pod.read_store();
        (head::read(&read)?, head::relocated(&read)?)
    };
    if marked {
        record_relocated(pool, user.id).await?;
        return Ok(Relocated::AlreadyMarked);
    }
    let current = head::current(pod_head.as_ref(), &mirror);
    let root: Cid = current
        .root
        .parse()
        .map_err(|e| RepoError::Repo(format!("the head's root is not a CID: {e}")))?;
    let mut blocks = PodBlocks::new(stores.repo_blocks(user.id)?);
    let records = resync::records(&mut blocks, root).await?;
    let storage = routing::storage_root(&user.username, base_domain);
    let owner = webid::webid(&user.username, base_domain);
    let relocated = tokio::task::spawn_blocking(move || {
        relocate(&pod, &storage, &owner, &records, &current, cutover_ms)
    })
    .await
    .map_err(|e| RelocateError::Task(e.to_string()))??;
    record_relocated(pool, user.id).await?;
    Ok(relocated)
}

/// `relocation_attempted_at`, on every attempt, first (H10 step 4).
pub async fn record_attempt(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query("UPDATE atproto_repos SET relocation_attempted_at = now() WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// `relocated_at`, once the mark is in the pod. Kept if already set.
pub async fn record_relocated(pool: &PgPool, user_id: Uuid) -> Result<(), DbError> {
    sqlx::query(
        "UPDATE atproto_repos SET relocated_at = now() WHERE user_id = $1 AND relocated_at IS NULL",
    )
    .bind(user_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Up to `limit` members still to relocate, never attempted first, then the
/// longest since their last attempt, so pods that keep failing can't starve
/// the rest (H4's Cost).
pub async fn due(pool: &PgPool, limit: i64) -> Result<Vec<Uuid>, DbError> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT user_id FROM atproto_repos WHERE relocated_at IS NULL \
         ORDER BY relocation_attempted_at ASC NULLS FIRST, user_id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}
```

- [ ] **Step 4: Run them to verify they pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto --test relocate > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |test result" /tmp/t.log`
Expected: `exit=0`, all twelve tests `ok`.

Run: `cargo test -p brolly-atproto --lib > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^test .*FAILED|test result" /tmp/t2.log`
Expected: `exit=0` (the `ingest` tests cover `put_resource`'s shared `encode`).

- [ ] **Step 5: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Nothing calls `relocate` yet. Then:

```bash
git add adapters/atproto/src/relocate.rs adapters/atproto/src/lib.rs adapters/atproto/src/head.rs adapters/atproto/src/ingest.rs adapters/atproto/src/resync.rs adapters/atproto/tests/relocate.rs
git commit -m "feat(atproto): relocation to /~/at/, dormant (stage 4c, H10)

Every deployed pod has its records at 4b's /~/{collection}/{rkey}, and
has to be moved once. relocate plans from one read of the pod and the
current head's MST: records written under /~/at/ with their ACLs first
(an old collection's .acl and a record's own .acl and .meta carried over,
rebased; nothing that exists rewritten), records the MST lacks removed,
and old copies cleared only when they equal the repo's record or predate
the cutover, so what a Solid app wrote there since is kept. It writes in
chunks of at most 500 resources and marks the pod only when every chunk
landed; any failure stops it before the mark, and the next run skips
what landed. run records each attempt and relocated_at around it. Nothing
calls it yet.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

### Task 3.4: The switch-over: records under /~/at/, the guard installed, every pod relocated (Rollout 3)

One deployable commit. From it: `resource_iri` is `/~/at/{c}/{r}`; ingest writes and removes through `put_record`/`remove_record`; resync walks `/~/at/` and, for an unrelocated pod, *is* a relocation; the server and `brolly-admin` install `AtLayout`; `main.rs` records the cutover; the pass relocates up to 20 pods a tick and relocates (never catches up at the old location) an unrelocated pod behind its mirror; the old path relocates an unrelocated pod before writing; genesis writes `/~/at/`, the mark and `relocated_at`.

**Files:**
- Modify: `adapters/atproto/src/ingest.rs` (`resource_iri`, `put_resource`, `remove_resource`, docs, tests)
- Modify: `adapters/atproto/src/resync.rs` (`ResyncError::{NotRelocated, Relocate}`, `reconcile` walks `/~/at/`, `rebuild` refuses an unrelocated pod, `resync` relocates first, docs, tests)
- Modify: `adapters/atproto/src/repo.rs` (doc comments)
- Modify: `server/src/lib.rs` (`open_stores`, `AppState.layout_cutover_ms`)
- Modify: `server/src/main.rs` (the cutover, `open_stores`)
- Modify: `server/src/bin/admin.rs` (`open_stores` ×3, help)
- Modify: `server/src/xrpc.rs` (`relocate_first`, `being_moved`, `commit_write`, a doc comment)
- Modify: `server/src/provision.rs` (genesis lays the pod out)
- Modify: `server/src/recovery.rs` (the relocation half, relocation instead of old-location catch-up, the startup run)
- Modify: `server/src/account.rs` (the Records row)
- Test: `server/tests/xrpc.rs`, `server/tests/dashboard.rs`, `server/tests/architecture.rs`, and every other `server/tests/*.rs` that builds an `AppState` (`open_stores`, `layout_cutover_ms`)

- [ ] **Step 1: Move the test suite's record paths to /~/at/**

```bash
sed -i '' -E 's#"/~/(app\.bsky|com\.example)#"/~/at/\1#g; s#/~/\{collection\}/\{rkey\}#/~/at/{collection}/{rkey}#g' server/tests/xrpc.rs
grep -nE '"/~/(app|com)\.' server/tests/xrpc.rs; grep -c '"/~/at/' server/tests/xrpc.rs
```

Expected: no line from the first `grep`; the count `23` (Task 1–2 tests use `resource`/`path_of`, which follow the layout).

- [ ] **Step 2: Write the failing tests**

**a. The harness lays pods out as genesis does.** In `server/tests/xrpc.rs`:

1. Rename `async fn harness_with(appview: Option<std::sync::Arc<brolly_server::appview::AppView>>) -> Harness {` to `async fn harness_built(appview: Option<std::sync::Arc<brolly_server::appview::AppView>>, cutover_ms: Option<i64>) -> Harness {`, and insert above it:

```rust
async fn harness_with(appview: Option<std::sync::Arc<brolly_server::appview::AppView>>) -> Harness {
    harness_built(appview, None).await
}

/// A harness whose instance moved records under `/~/at/` at `cutover_ms`
/// (stage 4c, H10), for relocation tests that put old copies either side of
/// it.
async fn harness_with_cutover(cutover_ms: i64) -> Harness {
    harness_built(None, Some(cutover_ms)).await
}
```

2. In `harness_built`, replace `let stores = std::sync::Arc::new(brolly_store::StoreManager::open(dir.path(), 8, 60).unwrap());` with:

```rust
    // The guard installed, as `main` installs it (stage 4c, H0).
    let stores = std::sync::Arc::new(brolly_server::open_stores(dir.path(), 8, 60).unwrap());
    // The cutover recorded, as `main` records it before serving (H10).
    let layout_cutover_ms = brolly_atproto::layout::cutover(
        &db.pool,
        cutover_ms.unwrap_or_else(brolly_atproto::layout::now_ms),
    )
    .await
    .unwrap();
```

and add `layout_cutover_ms,` to its `AppState { … }` literal, after `member_locks: Default::default(),`.

3. Rename `async fn a_member(h: &Harness, username: &str) -> (uuid::Uuid, String) {` to `async fn a_member_in(h: &Harness, username: &str, relocated: bool) -> (uuid::Uuid, String) {`, and directly after its `pod.write(|w| brolly_atproto::head::write(w, &root.to_string(), &genesis_rev)).unwrap();` (Chunk 1) add:

```rust
    if relocated {
        // And the layout, as genesis lays a new pod out from Rollout 3
        // (stage 4c, H10): /~/at/ and its ACL, the mark, relocated_at.
        let storage = brolly_identity::routing::storage_root(username, BASE);
        let owner = brolly_identity::webid::webid(username, BASE);
        pod.write(|w| {
            brolly_atproto::layout::ensure_namespace(w, &storage, &owner)?;
            brolly_atproto::head::mark_relocated(w)
        })
        .unwrap();
        brolly_atproto::relocate::record_relocated(&h.db.pool, user.id)
            .await
            .unwrap();
    }
```

Above it, add:

```rust
/// A member with a pod, a repo, a signing key and a session, their pod laid
/// out as genesis lays it out (stage 4c, H10).
async fn a_member(h: &Harness, username: &str) -> (uuid::Uuid, String) {
    a_member_in(h, username, true).await
}

/// A member whose pod is in 4b's layout: no `/~/at/`, no layout mark,
/// `relocated_at` unset. Every pod deployed before Rollout 3.
async fn an_unrelocated_member(h: &Harness, username: &str) -> (uuid::Uuid, String) {
    a_member_in(h, username, false).await
}
```

**b. Chunk 1 and 2's tests, on a pod that is laid out.** In `assert_pod_head_at_the_mirror`, replace `assert!(!head.relocated, "{after}: no layout mark before Rollout 3");` with `assert!(head.relocated, "{after}: genesis and relocation lay the pod out (Rollout 3)");`. In `a_pod_head_not_at_the_commits_base_stays_put_and_the_records_still_land`, replace `pod.write(|w| w.clear_graph(brolly_atproto::head::GRAPH)).unwrap();` with `lose_the_pod_head(&h, user_id);`. Replace `lose_the_pod_head` with:

```rust
/// The pod head gone, as an old-path copy that failed leaves it, on a pod
/// already relocated (stage 4c, H1, H10): the layout mark stays, so the next
/// write doesn't relocate first, and catch-up happens at `/~/at/`.
fn lose_the_pod_head(h: &Harness, user: uuid::Uuid) {
    h.stores
        .pod(user)
        .unwrap()
        .write(|w| {
            w.replace_graph(brolly_atproto::head::GRAPH, &[])?;
            brolly_atproto::head::mark_relocated(w)
        })
        .unwrap();
}
```

**c. 4b's tests where Solid wrote a record.** Above `async fn resync_alice`, add:

```rust
/// A record's resource gone from the pod, as a lost pod copy leaves it. A
/// Solid DELETE can't do this any more (stage 4c, H0).
fn lose_a_record(h: &Harness, user_id: uuid::Uuid, collection: &str, rkey: &str) {
    let pod = h.stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    assert!(
        brolly_atproto::ingest::in_one_write(&pod, |w| {
            brolly_atproto::ingest::remove_resource(w, &root, &resource(collection, rkey))
        })
        .unwrap()
    );
}
```

- In `deleting_a_record_deletes_its_resource`, change `let (_, cookie) = a_member(&h, "alice").await;` to `let (user_id, cookie) = …`, and replace the block from `// Already deleted over Solid: the repo delete still succeeds (H2).` through its `assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.text());` with:

```rust
    // A Solid DELETE of a record is refused (stage 4c, H0): the record
    // stays until the repo deletes it.
    let r = pod_request(
        &h,
        "DELETE",
        &path_of("app.bsky.feed.post", &tid(3)),
        Some(&cookie),
        &[],
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    // Already gone from the pod (a lost copy): the repo delete still
    // succeeds (H2).
    lose_a_record(&h, user_id, "app.bsky.feed.post", &tid(3));
```

- In `a_container_the_member_made_first_keeps_their_acl`, change the first `pod_request`'s target `"/~/at/com.example.thing/mine"` to `"/~/at/com.example.thing/"` and its body `doc` to `Some(("text/turtle", ""))`: the member makes the collection itself, the one thing they may make there.
- Rename `a_resync_restores_a_record_resource_deleted_over_solid_and_a_second_changes_nothing` to `a_resync_restores_a_lost_record_resource_and_a_second_changes_nothing`, bind `let (user_id, cookie) = …`, and replace its two lines `let r = pod_request(&h, "DELETE", &path, Some(&cookie), &[], None).await;` / `assert_eq!(r.status, StatusCode::NO_CONTENT);` with `lose_a_record(&h, user_id, "app.bsky.feed.post", &tid(1));`.
- In `a_resync_leaves_the_webid_name_as_the_member_last_set_it`, replace the `let r = pod_request(&h, "DELETE", "/~/at/app.bsky.actor.profile/self", …)` statement and the `assert_eq!(r.status, StatusCode::NO_CONTENT);` after it with `lose_a_record(&h, user_id, "app.bsky.actor.profile", "self");`.
- Replace the whole of `a_resync_never_touches_a_members_own_files_in_an_nsid_folder` with:

```rust
#[tokio::test]
async fn a_resync_never_touches_a_members_own_files_or_another_lexicons_record() {
    // Only a member of a collection under /~/at/ carrying *this*
    // collection's faithful marker is a record resource. A faithful resource
    // of another lexicon is not, and nothing outside /~/at/ is, NSID-named
    // folders included (stage 4c, H0).
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let doc = Some(("text/turtle", "<> <https://example.org/p> \"mine\" ."));
    for path in ["/~/com.example.notes/mine", "/~/com.example.notes/sub/deep"] {
        let r = pod_request(&h, "PUT", path, Some(&cookie), &[], doc).await;
        assert!(r.status.is_success(), "{path}: {}", r.text());
    }
    let foreign = resource("com.example.notes", "foreign");
    let webid = brolly_identity::webid::webid("alice", BASE);
    let other = json!({"$type": "com.example.other", "x": 1});
    let pod = h.stores.pod(user_id).unwrap();
    brolly_atproto::ingest::in_one_write(&pod, |w| {
        brolly_atproto::ingest::write_resource(w, &other, &foreign, &webid)
    })
    .unwrap();

    let report = resync_alice(&h).await;
    assert_eq!(report.removed, 0, "{report:?}");
    for path in [
        "/~/com.example.notes/mine",
        "/~/com.example.notes/sub/deep",
        "/~/at/com.example.notes/foreign",
    ] {
        let r = pod_request(&h, "GET", path, Some(&cookie), &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "{path}");
    }
}
```

**d. The new behaviour.** Add `use brolly_atproto::repo::PlannedWrite;` and `use brolly_atproto::record::Validate;` to the file's `use` block, and append:

```rust
// --- stage 4c, H0 and H10: /~/at/, the guard, relocation -----------------------

/// Whether the mirror row says the pod is relocated (stage 4c, H10).
async fn relocated_at_is_set(h: &Harness, user_id: uuid::Uuid) -> bool {
    let (set,): (bool,) =
        sqlx::query_as("SELECT relocated_at IS NOT NULL FROM atproto_repos WHERE user_id = $1")
            .bind(user_id)
            .fetch_one(&h.db.pool)
            .await
            .unwrap();
    set
}

/// Commit `writes` to the repo and the mirror only: the pod never hears of
/// them, as a lost pod copy leaves things. A test that wants 4b's copies
/// puts them itself ([`an_old_copy`]).
async fn a_commit_the_pod_never_saw(h: &Harness, user_id: uuid::Uuid, writes: Vec<PlannedWrite>) {
    let head = mirror(h, user_id).await;
    let (private, _) = db::load_key(&h.db.pool, user_id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .unwrap()
        .unwrap();
    let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let applied = brolly_atproto::repo::apply(blocks, head.root_cid.parse().unwrap(), &key, writes, &head.rev)
        .await
        .unwrap();
    brolly_atproto::state::advance(&h.db.pool, user_id, &head.root_cid, &applied.commit.to_string(), &applied.rev)
        .await
        .unwrap();
}

fn creates(records: &[(String, serde_json::Value)]) -> Vec<PlannedWrite> {
    records
        .iter()
        .map(|(rkey, value)| PlannedWrite::create(POST, Some(rkey), value, Validate::Optimistic).unwrap())
        .collect()
}

/// `record` at 4b's location, as the old path's pod copy put it there.
fn an_old_copy(h: &Harness, user_id: uuid::Uuid, rkey: &str, record: &serde_json::Value) {
    let old = format!("{}{POST}/{rkey}", brolly_identity::routing::storage_root("alice", BASE));
    let quads = brolly_atproto::ingest::record_quads(record, &old).unwrap();
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| w.put(&old, brolly_store::Content::Rdf(&quads)).map(|_| ()))
        .unwrap();
}

/// 4b's path for a post.
fn old_path(rkey: &str) -> String {
    format!("/~/{POST}/{rkey}")
}

#[tokio::test]
async fn a_website_folder_round_trips_as_an_ordinary_document() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let page = "<!doctype html><title>hi</title>";
    let r = pod_request(&h, "PUT", "/~/www.example.com/index.html", Some(&cookie), &[], Some(("text/html", page))).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    let r = pod_request(&h, "GET", "/~/www.example.com/index.html", Some(&cookie), &[], None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.text(), page);
    assert!(r.content_type.as_deref().is_some_and(|t| t.starts_with("text/html")));
}

#[tokio::test]
async fn a_solid_write_to_a_record_is_a_409_and_changes_nothing() {
    let h = harness().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("as committed")).await;
    let path = path_of(POST, &tid(1));
    let fresh = path_of(POST, &tid(2));
    let collection = format!("/~/at/{POST}/");
    let doc = Some(("text/turtle", "<> <https://example.org/p> \"x\" ."));
    let insert = Some(("application/sparql-update", "INSERT DATA { <> <https://example.org/p> \"x\" . }"));
    for (method, target, body) in [
        ("PUT", path.as_str(), doc),
        ("PATCH", path.as_str(), insert),
        ("DELETE", path.as_str(), None),
        ("POST", collection.as_str(), doc),
        ("PUT", fresh.as_str(), doc),
        ("PUT", fresh.as_str(), Some(("image/png", "not really a png"))),
    ] {
        let r = pod_request(&h, method, target, Some(&cookie), &[], body).await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{method} {target}: {}", r.text());
        assert_eq!(r.text(), "records under /~/at/ are written over XRPC for now");
    }
    assert_eq!(served_record(&h, &path).await, record_value(&h, POST, &tid(1)).await);
    assert_eq!(
        pod_request(&h, "GET", &fresh, Some(&cookie), &[], None).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(
        h.stores.blobs(user_id).unwrap().orphans(&[]).unwrap().is_empty(),
        "the refused upload left no bytes"
    );
    let r = pod_request(&h, "PUT", &path, None, &[], doc).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "WAC first: an anonymous caller learns nothing");
}

#[tokio::test]
async fn a_path_under_at_that_is_no_place_in_the_namespace_is_a_422() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, POST, &tid(1), post("so the collection exists")).await;
    let doc = Some(("text/turtle", "<> <https://example.org/p> \"x\" ."));
    let says = |path: &str| {
        format!(
            "{path} is not a place in the ATProto namespace: /~/at/ holds collections \
             named by NSIDs, and records named by record keys"
        )
    };
    for path in [
        "/~/at/readme",
        "/~/at/app.bsky.feed.post",
        "/~/at/foo/",
        "/~/at/com.example.thing/a/b",
        "/~/at/com.example.meta",
        "/~/at/com.example.acl",
    ] {
        let r = pod_request(&h, "PUT", path, Some(&cookie), &[], doc).await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{path}: {}", r.text());
        assert_eq!(r.text(), says(path));
    }
    let r = pod_request(&h, "POST", "/~/at/", Some(&cookie), &[("slug", "notes")], doc).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", r.text());
    assert_eq!(r.text(), says("/~/at/notes"));
}

#[tokio::test]
async fn a_collection_made_over_solid_gets_the_collection_acl_and_its_records_list_publicly() {
    let h = harness().await;
    let (_, cookie) = a_member(&h, "alice").await;
    let link = ("link", "<http://www.w3.org/ns/ldp#BasicContainer>; rel=\"type\"");
    let empty = Some(("text/turtle", ""));
    let r = pod_request(&h, "POST", "/~/at/", Some(&cookie), &[("slug", "com.example.posted"), link], empty).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());
    assert_eq!(r.header("location"), Some(format!("https://alice.{BASE}/~/at/com.example.posted/").as_str()));
    let r = pod_request(&h, "PUT", "/~/at/com.example.put/", Some(&cookie), &[], empty).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.text());

    for collection in ["com.example.posted", "com.example.put"] {
        create(&h, &cookie, collection, &tid(1), json!({"$type": collection, "x": 1})).await;
        let listing = pod_request(&h, "GET", &format!("/~/at/{collection}/"), None, &[("accept", "text/turtle")], None).await;
        assert_eq!(listing.status, StatusCode::OK, "{collection}: {}", listing.text());
        assert!(listing.text().contains(&resource(collection, &tid(1))), "{}", listing.text());
        let r = pod_request(&h, "GET", &path_of(collection, &tid(1)), None, &[], None).await;
        assert_eq!(r.status, StatusCode::OK, "{collection}");
    }
    let r = pod_request(&h, "GET", "/~/at/", None, &[("accept", "text/turtle")], None).await;
    assert_eq!(r.status, StatusCode::OK, "/~/at/ lists publicly: {}", r.text());
}

#[tokio::test]
async fn genesis_lays_a_new_pod_out_and_the_pass_has_nothing_to_move() {
    let h = harness().await;
    a_registered_member(&h, "alice").await;
    let user = db::find_by_username(&h.db.pool, "alice").await.unwrap().unwrap();
    assert!(pod_head(&h, user.id).unwrap().relocated);
    assert!(relocated_at_is_set(&h, user.id).await);
    let r = pod_request(&h, "GET", "/~/at/", None, &[("accept", "text/turtle")], None).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());
    assert_eq!(recovery::pass(&h.state).await, PassReport::default());
}

#[tokio::test]
async fn the_pass_relocates_a_pod_from_4bs_layout() {
    // The spec's relocation test: records at 4b's location, a drifted
    // Solid-only edit, a record the repo deleted, and a dotted folder that
    // holds no records. The pass moves it with no write to prompt it (H10).
    let h = harness_with_cutover(brolly_atproto::layout::now_ms() + 600_000).await;
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    let root = brolly_identity::routing::storage_root("alice", BASE);
    let records = [(tid(1), post("kept")), (tid(2), post("deleted")), (tid(3), post("drifted"))];
    a_commit_the_pod_never_saw(&h, user_id, creates(&records)).await;
    for (rkey, value) in &records {
        an_old_copy(&h, user_id, rkey, value);
    }
    an_old_copy(&h, user_id, &tid(3), &post("edited over Solid before Rollout 3"));
    let old_container = format!("{root}{POST}/");
    let webid = brolly_identity::webid::webid("alice", BASE);
    let grants = brolly_atproto::ingest::collection_acl(&old_container, &webid);
    h.stores
        .pod(user_id)
        .unwrap()
        .write(|w| w.put(&format!("{old_container}.acl"), brolly_store::Content::Auxiliary(&grants)).map(|_| ()))
        .unwrap();
    delete_from_the_repo_only(&h, user_id, POST, &tid(2)).await;
    let page = "<!doctype html><title>mine</title>";
    let r = pod_request(&h, "PUT", "/~/www.example.com/index.html", Some(&cookie), &[], Some(("text/html", page))).await;
    assert_eq!(r.status, StatusCode::CREATED);

    let report = recovery::pass(&h.state).await;
    assert_eq!(report.relocated, 1, "{report:?}");

    for (rkey, text) in [(tid(1), "kept"), (tid(3), "drifted")] {
        assert_eq!(served_record(&h, &path_of(POST, &rkey)).await["text"], text);
    }
    for path in [
        path_of(POST, &tid(2)),
        old_path(&tid(1)),
        old_path(&tid(2)),
        old_path(&tid(3)),
        format!("/~/{POST}/"),
    ] {
        let r = pod_request(&h, "GET", &path, Some(&cookie), &[], None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    let r = pod_request(&h, "GET", "/~/www.example.com/index.html", Some(&cookie), &[], None).await;
    assert_eq!((r.status, r.text()), (StatusCode::OK, page.to_string()));
    let listing = pod_request(&h, "GET", "/~/at/", None, &[("accept", "text/turtle")], None).await;
    assert_eq!(listing.status, StatusCode::OK, "{}", listing.text());
    assert!(listing.text().contains(&format!("{root}at/{POST}/")), "{}", listing.text());

    let head = pod_head(&h, user_id).unwrap();
    let at = mirror(&h, user_id).await;
    assert!(head.relocated);
    assert_eq!((head.root, head.rev), (at.root_cid, at.rev));
    assert!(relocated_at_is_set(&h, user_id).await);
    assert_eq!(recovery::pass(&h.state).await, PassReport::default(), "once");
}

#[tokio::test]
async fn after_the_cutover_the_pass_relocates_a_pod_behind_and_keeps_what_solid_wrote_since() {
    let h = harness_with_cutover(brolly_atproto::layout::now_ms() - 600_000).await;
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    a_commit_the_pod_never_saw(&h, user_id, creates(&[(tid(1), post("in the repo"))])).await;
    an_old_copy(&h, user_id, &tid(1), &post("in the repo"));
    an_old_copy(&h, user_id, &tid(2), &post("a Solid app wrote this since"));
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id).await.unwrap();

    let report = recovery::pass(&h.state).await;
    assert_eq!((report.relocated, report.caught_up), (1, 0), "relocated, never caught up at the old location: {report:?}");
    assert_eq!(served_record(&h, &path_of(POST, &tid(1))).await["text"], "in the repo");
    for (path, status) in [
        (old_path(&tid(1)), StatusCode::NOT_FOUND),
        (old_path(&tid(2)), StatusCode::OK),
    ] {
        let r = pod_request(&h, "GET", &path, Some(&cookie), &[], None).await;
        assert_eq!(r.status, status, "{path}");
    }
    assert!(pod_head(&h, user_id).unwrap().relocated);
}

#[tokio::test]
async fn an_old_path_write_relocates_first_and_a_private_collection_stays_private() {
    let h = harness_with_cutover(brolly_atproto::layout::now_ms() + 600_000).await;
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    let root = brolly_identity::routing::storage_root("alice", BASE);
    a_commit_the_pod_never_saw(&h, user_id, creates(&[(tid(1), post("private"))])).await;
    an_old_copy(&h, user_id, &tid(1), &post("private"));
    let r = pod_request(&h, "PUT", &format!("/~/{POST}/.acl"), Some(&cookie), &[], Some(("text/turtle", OWNER_ONLY_ACL))).await;
    assert!(r.status.is_success(), "{}", r.text());

    create(&h, &cookie, POST, &tid(2), post("after")).await;

    for rkey in [tid(1), tid(2)] {
        let path = path_of(POST, &rkey);
        let anonymous = pod_request(&h, "GET", &path, None, &[], None).await;
        assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "{path}: the member's ACL moved with it");
        let owner = pod_request(&h, "GET", &path, Some(&cookie), &[], None).await;
        assert_eq!(owner.status, StatusCode::OK, "{path}");
    }
    let new_container = format!("{root}at/{POST}/");
    let acl = format!("{new_container}.acl");
    let pod = h.stores.pod(user_id).unwrap();
    let access_to = "http://www.w3.org/ns/auth/acl#accessTo";
    assert!(
        pod.read_store()
            .quads_for_pattern(
                None,
                Some(NamedNodeRef::new_unchecked(access_to)),
                Some(oxigraph::model::TermRef::NamedNode(NamedNodeRef::new_unchecked(&new_container))),
                Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(&acl))),
            )
            .next()
            .is_some(),
        "rebased onto the new collection"
    );
    assert!(relocated_at_is_set(&h, user_id).await);
}

#[tokio::test]
async fn a_write_whose_relocation_fails_is_a_503_and_commits_nothing() {
    let h = harness().await;
    let (user_id, cookie) = an_unrelocated_member(&h, "alice").await;
    // A repo this server can't walk: relocation can't end at its head.
    sqlx::query("UPDATE atproto_repos SET root_cid = 'not-a-cid' WHERE user_id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();
    let before = mirror(&h, user_id).await;
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": POST, "rkey": tid(1), "record": post("refused")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE, "{}", r.text());
    assert_eq!(r.json()["message"], "this repository is being moved; try again shortly");
    assert_eq!(mirror(&h, user_id).await, before, "nothing committed");
    assert!(!pod_head(&h, user_id).unwrap().relocated);
    let (attempted,): (bool,) = sqlx::query_as(
        "SELECT relocation_attempted_at IS NOT NULL FROM atproto_repos WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    assert!(attempted);
}

#[tokio::test]
async fn twenty_pods_that_fail_relocation_do_not_starve_an_inactive_twenty_first() {
    let h = harness().await;
    let genesis = brolly_atproto::tid::Tid::new(tid(1)).unwrap();
    for n in 0..20 {
        let user = db::create_user(&h.db.pool, &format!("member{n}"), None, "correct-horse-battery", "member")
            .await
            .unwrap();
        brolly_atproto::state::create(&h.db.pool, user.id, "not-a-cid", &genesis)
            .await
            .unwrap();
    }
    let (user_id, _) = an_unrelocated_member(&h, "alice").await;
    sqlx::query("UPDATE users SET status = 'disabled' WHERE id = $1")
        .bind(user_id)
        .execute(&h.db.pool)
        .await
        .unwrap();

    let first = recovery::pass(&h.state).await;
    let second = recovery::pass(&h.state).await;
    for report in [&first, &second] {
        assert_eq!(report.relocated + report.relocations_failed, 20, "{report:?}");
    }
    assert_eq!(first.relocated + second.relocated, 1, "{first:?} {second:?}");
    assert!(pod_head(&h, user_id).unwrap().relocated);
    assert!(relocated_at_is_set(&h, user_id).await);
}

#[tokio::test]
async fn an_at_that_predates_this_part_is_adopted_by_relocation() {
    // A member made /~/at/ before Rollout 3: their own ACL on it, a file at
    // no place in the namespace, and one at a record's place. The admin
    // resync relocates around them (H0, H10).
    let h = harness().await;
    let dir = tempfile::tempdir().unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    let acl = format!("{root}at/.acl");
    let readme = format!("{root}at/readme");
    let mine = format!("{root}at/com.example.notes/mine");
    let rkey = tid(1);
    let (user_id, version) = {
        let stores = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap(); // no guard: before Rollout 3
        let user = db::create_user(&h.db.pool, "alice", None, "correct-horse-battery", "member")
            .await
            .unwrap();
        let pod = stores.pod(user.id).unwrap();
        brolly_server::provision::pod(&pod, "alice", BASE).unwrap();
        let version = pod
            .write(|w| {
                w.put(&readme, brolly_store::Content::Rdf(&[]))?;
                w.put(&mine, brolly_store::Content::Rdf(&[]))?;
                w.put(&acl, brolly_store::Content::Auxiliary(&[])).map(|meta| meta.version)
            })
            .unwrap();
        let (private, public) = brolly_atproto::keys::generate_pair().unwrap();
        db::store_key(&h.db.pool, user.id, brolly_atproto::keys::ATPROTO_SIGNING, &private, &public)
            .await
            .unwrap();
        let key = brolly_atproto::keys::SigningKey::from_bytes(&private).unwrap();
        let blocks = || brolly_atproto::blocks::PodBlocks::new(stores.repo_blocks(user.id).unwrap());
        let (genesis, rev) = brolly_atproto::repo::create(blocks(), &format!("did:web:alice.{BASE}"), &key)
            .await
            .unwrap();
        let write = PlannedWrite::create(POST, Some(&rkey), &post("from the repo"), Validate::Optimistic).unwrap();
        let applied = brolly_atproto::repo::apply(blocks(), genesis, &key, vec![write], &rev)
            .await
            .unwrap();
        brolly_atproto::state::create(&h.db.pool, user.id, &applied.commit.to_string(), &applied.rev)
            .await
            .unwrap();
        (user.id, version)
    }; // closed: the CLI must be the only process holding the stores

    let (ok, stdout, stderr) = run_admin(&h, dir.path(), &["atproto", "resync", "alice"]).await;
    assert!(ok, "resync alice failed: {stderr}");
    assert_eq!(stdout.trim(), "alice\t1 written\t0 unchanged\t0 removed");

    let stores = brolly_server::open_stores(dir.path(), 4, 60).unwrap();
    let pod = stores.pod(user_id).unwrap();
    let read = pod.read_store();
    assert_eq!(read.meta(&acl).unwrap().unwrap().version, version, "their /~/at/.acl, untouched");
    assert!(read.meta(&readme).unwrap().is_some() && read.meta(&mine).unwrap().is_some());
    assert_eq!(
        brolly_atproto::ingest::read(&read, &resource(POST, &rkey)).unwrap()["text"],
        "from the repo"
    );
    assert!(brolly_atproto::head::relocated(&read).unwrap());
    assert!(relocated_at_is_set(&h, user_id).await);
    assert!(matches!(
        pod.write(|w| w.put(&readme, brolly_store::Content::Rdf(&[])).map(|_| ())),
        Err(brolly_store::StoreError::Malformed(_))
    ), "can't be overwritten");
    assert!(pod.write(|w| w.remove(&readme)).unwrap(), "can be deleted");
    assert!(matches!(
        pod.write(|w| w.remove(&mine)),
        Err(brolly_store::StoreError::Reserved)
    ), "at a record's place, it waits for plan (b)'s DELETE");
}
```

**e. The rest.** In `server/tests/dashboard.rs`'s `the_developers_page_lists_the_members_connection_details`, change `format!("{ROOT}app.bsky.feed.post/"),` to `format!("{ROOT}at/app.bsky.feed.post/"),`, and replace the two assertions after the loop (`does not reach Bluesky`, and the `for says in ["inherits its public read", "beside the folder"]` loop) with:

```rust
    for says in [
        "/~/at/{collection}/{rkey}",
        "change only through ATProto",
        "The rest of your pod is your own",
    ] {
        assert!(reply.body.contains(says), "the records row says: {says}");
    }
```

In `server/tests/architecture.rs`, append:

```rust
/// Records under `/~/at/` are ATProto's to write (stage 4c, H0): the store's
/// record writers are called from `brolly-atproto` alone, and from the store
/// that defines them. Anything else writing a record would bypass the commit
/// the record belongs to.
#[test]
fn only_the_atproto_adapter_writes_records() {
    // Built at runtime, so this file doesn't name the calls it forbids.
    let calls = ["put_record", "remove_record"].map(|method| format!(".{method}("));
    let owner = workspace_root().join("adapters/atproto/src/ingest.rs");
    assert!(
        std::fs::read_to_string(&owner)
            .is_ok_and(|text| calls.iter().all(|call| text.contains(call.as_str()))),
        "{} no longer writes records through the guard; this rule would pass vacuously",
        owner.display()
    );
    let store = workspace_root().join("store");
    let atproto = workspace_root().join("adapters/atproto");
    let offenders: Vec<_> = rust_files()
        .into_iter()
        .filter(|p| !p.starts_with(&store) && !p.starts_with(&atproto))
        .filter(|p| {
            std::fs::read_to_string(p)
                .is_ok_and(|text| calls.iter().any(|call| text.contains(call.as_str())))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "put_record or remove_record is called outside brolly-atproto in {offenders:?}. \
         Write records through brolly_atproto::ingest."
    );
}
```

In `adapters/atproto/src/ingest.rs`'s `mod tests`, add `const AT: &str = "https://alice.brolly.test/~/at/";` after `const ROOT`, change `store()`'s `let manager = brolly_store::StoreManager::open(dir.path(), 4, 60).unwrap();` to:

```rust
        let manager = brolly_store::StoreManager::open(dir.path(), 4, 60)
            .unwrap()
            .with_reserved(std::sync::Arc::new(crate::layout::AtLayout));
```

and append:

```rust
    #[test]
    fn the_first_record_makes_the_namespace_acl_once_and_only_the_record_writer_writes_records() {
        let (_dir, store) = store();
        put(
            &store,
            &json!({"$type": "app.bsky.feed.post", "text": "one"}),
            &resource("app.bsky.feed.post", "3kaaa"),
        )
        .unwrap();
        let acl = format!("{AT}.acl");
        let first = store.read_store().meta(&acl).unwrap().expect("the namespace's ACL").version;
        put(
            &store,
            &json!({"$type": "com.example.notes", "x": 1}),
            &resource("com.example.notes", "3kaaa"),
        )
        .unwrap();
        assert_eq!(store.read_store().meta(&acl).unwrap().unwrap().version, first);
        let uri = resource("app.bsky.feed.post", "3kbbb");
        assert!(matches!(
            store.write(|w| w.put(&uri, Content::Rdf(&[])).map(|_| ())),
            Err(StoreError::Reserved)
        ));
    }
```

Then move the unit tests' literals and fix the two that wrote a record position with `put`:

```bash
sed -i '' -E 's/\{ROOT\}(app\.bsky|com\.example)/{AT}\1/g' adapters/atproto/src/ingest.rs
grep -n 'ROOT}' adapters/atproto/src/ingest.rs
```

Expected: only `resource_iri(ROOT, …)` in `fn resource` and the refused list's `{ROOT}3kaaa` and `{ROOT}settings/3kaaa`. In `a_container_that_already_existed_keeps_its_own_acl_or_none`, change `.write(|w| w.put(&format!("{AT}com.example.notes/mine"), Content::Rdf(&[])))` to `.write(|w| w.put(&format!("{AT}com.example.notes/"), Content::Container(&[])))`. In `a_failed_ingest_commits_nothing_it_did_before_failing`, change `w.put(&uri, Content::Rdf(&[]))?;` to `w.put_record(&uri, &[])?;`.

In `adapters/atproto/src/resync.rs`'s `mod tests` (Chunk 1's), change `pod()`'s `let manager = StoreManager::open(dir.path(), 4, 60).unwrap();` the same way, with `.with_reserved(std::sync::Arc::new(crate::layout::AtLayout))`.

Every other test harness that builds an `AppState` opens its stores as `main` does, so a record write in any suite meets the guard rather than `NoGuard`, and gets the new field:

```bash
for f in server/tests/*.rs; do
  [ "$f" = server/tests/xrpc.rs ] && continue
  perl -pi -e 's/(?:brolly_store::)?StoreManager::open\(dir\.path\(\)/brolly_server::open_stores(dir.path()/g' "$f"
  perl -0pi -e 's/^([ \t]*)member_locks: Default::default\(\),\n/$1member_locks: Default::default(),\n$1layout_cutover_ms: 0,\n/mg' "$f"
done
sed -i '' '/^use brolly_store::StoreManager;$/d' server/tests/solid_token_access.rs
grep -n "StoreManager::open" server/tests/*.rs | grep -v "^server/tests/xrpc.rs"
grep -c "layout_cutover_ms" server/tests/*.rs | grep -v ":0"
```

Expected: no line from the first `grep` (every harness, `auth_flow.rs`'s reopen and both of `solid_oidc_flow.rs`'s included; `xrpc.rs` keeps its one deliberate bare manager, the pre-Rollout-3 pod in `an_at_that_predates_this_part_is_adopted_by_relocation`); then 19 files, each `1` except `solid_oidc_flow.rs` (`2`). `solid_token_access.rs` named `StoreManager` only to open it, hence the dropped import; the others still name it in their harness's `stores` field. These harnesses' pods are never unrelocated-and-written, so the cutover's value (`0`) doesn't matter to them.

- [ ] **Step 3: Run them to verify they fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --test architecture --test dashboard > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | sort -u | head`
Expected: `exit=101`, with `cannot find function \`open_stores\` in crate \`brolly_server\`` and `struct \`AppState\` has no field named \`layout_cutover_ms\``.

- [ ] **Step 4: Implement the atproto side**

In `adapters/atproto/src/ingest.rs`:

1. Move the layout in the docs and the IRI: `sed -i '' 's#{root}{collection}/#{root}at/{collection}/#g' adapters/atproto/src/ingest.rs`, then add `use crate::layout;` after the `use brolly_store::resources::{…};` line, and replace `resource_iri`'s body (now `format!("{root}at/{collection}/{rkey}")`) and its doc with:

```rust
/// The resource a record is: `{root}at/{collection}/{rkey}` (ADR 0022;
/// stage 4b, H1; stage 4c, H0). `root` is the member's storage root, ending
/// in `/`.
pub fn resource_iri(root: &str, collection: &str, rkey: &str) -> String {
    format!("{}{rkey}", layout::collection_container(root, collection))
}
```

2. Replace `put_resource` with:

```rust
/// [`write_resource`] with the record's `$type` already read. The record
/// goes in through `put_record`, the guard's record writer (stage 4c, H0);
/// a new collection gets its ACL, and a new namespace `/~/at/.acl`, in the
/// same write.
fn put_resource(
    w: &mut PodWrite<'_>,
    record: &Value,
    lexicon: &str,
    resource: &str,
    webid: &str,
) -> Result<usize, IngestError> {
    let container = container_of(resource)?;
    let namespace = container_of(container.strip_suffix('/').unwrap_or(container))?;
    let namespace_acl = format!("{namespace}.acl");
    let new_namespace = w.meta(namespace)?.is_none() && w.meta(&namespace_acl)?.is_none();
    let acl = format!("{container}.acl");
    let new_collection = w.meta(container)?.is_none() && w.meta(&acl)?.is_none();
    let quads = encode(record, lexicon, resource)?;
    w.put_record(resource, &quads)?;
    if new_collection {
        w.put(&acl, Content::Auxiliary(&collection_acl(container, webid)))?;
    }
    if new_namespace {
        w.put(&namespace_acl, Content::Auxiliary(&layout::at_acl(namespace, webid)))?;
    }
    Ok(quads.len())
}
```

and add to `write_resource`'s doc, after its ACL-rule paragraph: `/// The first record in a pod also makes `/~/at/` and, if it has none, `/~/at/.acl` ([`layout::at_acl`]).`

3. In `remove_resource`, replace `.strip_prefix(root)` with `.strip_prefix(layout::at_container(root).as_str())`, replace `Ok(w.remove(resource)?)` with `Ok(w.remove_record(resource)?)`, and in its doc replace `not a direct member `{root}{collection}/{rkey}` of a collection container under `root`` with `not a direct member `{root}at/{collection}/{rkey}` of a collection container (`root` is the storage root)`.

In `adapters/atproto/src/resync.rs`:

1. Add `use crate::layout;` and `use crate::relocate::{self, RelocateError, Relocated};` after `use crate::ingest;`.

2. Add to `pub enum ResyncError`:

```rust
    /// `rebuild` on a pod not yet relocated to `/~/at/` (stage 4c, H10):
    /// relocate it instead.
    NotRelocated(String),
    Relocate(RelocateError),
```

and to its `Display`:

```rust
            ResyncError::NotRelocated(username) => {
                write!(f, "{username}'s pod has not been relocated to /~/at/ yet")
            }
            ResyncError::Relocate(e) => write!(f, "relocation: {e}"),
```

3. In `reconcile`, replace the block from `let read = pod.read_store();` through `.strip_prefix(root)` with:

```rust
    // The collections under /~/at/ (stage 4c, H0). 4b's root children are
    // relocation's to clear, never resync's.
    let read = pod.read_store();
    let at = layout::at_container(root);
    let containers = match read.members(&at) {
        Ok(containers) => containers,
        Err(e) => {
            report.failed.push((at.clone(), e.to_string()));
            return report;
        }
    };
    for container in containers {
        let Some(nsid) = container
            .strip_prefix(at.as_str())
```

4. At the top of `rebuild`'s body, add:

```rust
    // Catch-up happens at /~/at/ only; an unrelocated pod is relocated
    // instead (stage 4c, H10), which ends at the current head too.
    if !head::relocated(&stores.pod(user.id)?.read_store())? {
        return Err(ResyncError::NotRelocated(user.username.clone()));
    }
```

5. Replace `pub async fn resync(…) { … }` and its doc with:

```rust
/// Resync one member (`brolly-admin atproto resync`). An unrelocated pod is
/// relocated (stage 4c, H10: from Rollout 3, resync *is* a relocation),
/// recording the cutover first if no server start has. A relocated one is
/// rebuilt at `/~/at/` from the current head, never the mirror alone, so it
/// can't move a pod head backwards. Refuses a member who is not active,
/// whose pod already answers 404 (`server/src/pod.rs`); the pass relocates
/// those.
pub async fn resync(
    pool: &PgPool,
    stores: &StoreManager,
    user: &User,
    base_domain: &str,
) -> Result<Report, ResyncError> {
    if !user.is_active() {
        return Err(ResyncError::Inactive(user.username.clone()));
    }
    let mirror = state::load(pool, user.id)
        .await
        .map_err(ResyncError::Db)?
        .ok_or_else(|| ResyncError::NoRepo(user.username.clone()))?;
    let (pod_head, relocated) = {
        let pod = stores.pod(user.id)?;
        let read = pod.read_store();
        (head::read(&read)?, head::relocated(&read)?)
    };
    if !relocated {
        let cutover = layout::cutover(pool, layout::now_ms())
            .await
            .map_err(ResyncError::Db)?;
        match relocate::run(pool, stores, user, base_domain, cutover)
            .await
            .map_err(ResyncError::Relocate)?
        {
            Relocated::Done(moved) => return Ok(moved.report()),
            Relocated::AlreadyMarked => {}
        }
    }
    let current = head::current(pod_head.as_ref(), &mirror);
    rebuild(pool, stores, user, base_domain, &current).await
}
```

6. In the module doc, replace `/~/{collection}/{rkey}` (and `{root}{collection}/`) with the `/~/at/` forms, and append:

```rust
//!
//! From Rollout 3 (stage 4c, H10) a pod not yet relocated is relocated
//! instead ([`crate::relocate`]); `rebuild` refuses one.
```

In `adapters/atproto/src/repo.rs`: `sed -i '' 's#/~/{collection}/{rkey}#/~/at/{collection}/{rkey}#g' adapters/atproto/src/repo.rs` (three doc comments; the H5 refusal they describe is unchanged).

Run: `cargo test -p brolly-atproto --lib > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .*FAILED|test result" /tmp/t.log`
Expected: `exit=0`.

- [ ] **Step 5: Implement the server side**

In `server/src/lib.rs`, add to `pub struct AppState`, after `member_locks`:

```rust
    /// When this instance moved ATProto records under `/~/at/` (stage 4c,
    /// H10), in milliseconds on the app host's clock: recorded by the first
    /// start of Rollout 3, read by every start after. Relocation keeps an
    /// old-location record copy modified within a minute of it, or after.
    pub layout_cutover_ms: i64,
```

and, after the `AppState` impl, add:

```rust
/// The stores, with the ATProto layout's guard installed (stage 4c, H0):
/// records under `/~/at/` are written over XRPC alone. The server and
/// `brolly-admin` open them this way, and so does every test that writes
/// records.
pub fn open_stores(
    base: impl Into<std::path::PathBuf>,
    max_open: u64,
    idle_secs: u64,
) -> Result<brolly_store::StoreManager, brolly_store::StoreError> {
    Ok(brolly_store::StoreManager::open(base, max_open, idle_secs)?
        .with_reserved(std::sync::Arc::new(brolly_atproto::layout::AtLayout)))
}
```

In `server/src/main.rs`, change `let stores = brolly_store::StoreManager::open(` to `let stores = brolly_server::open_stores(`, after `brolly_server::admin::bootstrap(&pool).await?;` add:

```rust
    // Stage 4c, H10: when records moved under /~/at/. Recorded once, by the
    // first start of Rollout 3, from this host's clock (the clock that
    // stamps `modified`), before serving; every later start reads it.
    let layout_cutover_ms =
        brolly_atproto::layout::cutover(&pool, brolly_atproto::layout::now_ms()).await?;
```

and add `layout_cutover_ms,` to the `AppState { … }` literal after `member_locks: Default::default(),`.

In `server/src/bin/admin.rs`: `sed -i '' 's/brolly_store::StoreManager::open(&data_dir, 4, 60)/brolly_server::open_stores(\&data_dir, 4, 60)/' server/src/bin/admin.rs` (three sites; `grep -c "open_stores" server/src/bin/admin.rs` → `3`), and replace the `atproto resync` paragraph under `COMMANDS:` with:

```
    atproto resync
                 Move a member's records to /~/at/{collection}/{rkey} if
                 their pod is still in the old layout, or else rebuild
                 them there from their ATProto repo, repairing a logged
                 pod-write failure; touches nothing a record write did not
                 make. --all does every active member with a repo. Runs
                 with the server STOPPED. A taken-down member is refused.
```

In `server/src/xrpc.rs`:

1. After `fn storage_unavailable`, add:

```rust
/// The repository's move to `/~/at/` did not finish (stage 4c, H10), so the
/// write was refused before anything committed.
fn being_moved() -> Response {
    xrpc_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "InternalServerError",
        "this repository is being moved; try again shortly",
    )
}

/// Relocate an unrelocated pod before the old path writes to it (stage 4c,
/// H10), under the member lock the write already holds. Otherwise the
/// write's new collection would get the default ACL under `/~/at/`, and
/// relocation, which never overwrites an ACL, would lose the member's
/// customised one. A failure refuses the write (503) before anything
/// commits; the pass retries the relocation.
async fn relocate_first(state: &AppState, user: &User) -> Result<(), Response> {
    let marked = state
        .stores
        .pod(user.id)
        .and_then(|pod| brolly_atproto::head::relocated(&pod.read_store()));
    match marked {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "the pod's layout can't be read before a write");
            return Err(storage_unavailable());
        }
    }
    match brolly_atproto::relocate::run(
        &state.pool,
        &state.stores,
        user,
        &state.base_domain,
        state.layout_cutover_ms,
    )
    .await
    {
        Ok(_) => Ok(()),
        Err(e) => {
            tracing::error!(error = %e, user = %user.id, "relocating a pod before its write failed; the write is refused");
            Err(being_moved())
        }
    }
}
```

2. In `commit_write`'s task, make `relocate_first(&state, &user).await?;` the first statement, before `let landed = perform_write(…)`.

3. `sed -i '' 's#/~/{collection}/{rkey}#/~/at/{collection}/{rkey}#' server/src/xrpc.rs` (`ingest_written`'s doc).

In `server/src/provision.rs`'s `atproto_identity`, change the `use` line to `use brolly_atproto::{blocks::PodBlocks, head, identity, keys, layout, plc, relocate, repo, state};`, and replace Chunk 1's genesis block (from `// The pod head at genesis (stage 4c, H1).` through its `if let Err(e) = pod_head { … }`) with:

```rust
    // The pod head and the layout at genesis (stage 4c, H1, H10): a new
    // pod's empty /~/at/ is already the layout, so it is marked here, and
    // relocated_at is set only after the mark lands. Never fatal: an
    // unmarked pod is relocated by the pass, or before its first write.
    let storage = brolly_identity::routing::storage_root(username, base_domain);
    let owner = brolly_identity::webid::webid(username, base_domain);
    let laid_out = stores.pod(user_id).and_then(|pod| {
        pod.write(|w| {
            head::write(w, &root.to_string(), &genesis_rev)?;
            layout::ensure_namespace(w, &storage, &owner)?;
            head::mark_relocated(w)
        })
    });
    match laid_out {
        Ok(()) => {
            if let Err(e) = relocate::record_relocated(pool, user_id).await {
                tracing::error!(error = %e, user = %user_id, "the genesis layout landed and relocated_at did not; the pass sets it");
            }
        }
        Err(e) => tracing::error!(
            error = %e,
            user = %user_id,
            "the genesis pod head and layout were not written; the pass relocates this pod"
        ),
    }
```

In `server/src/recovery.rs` (Chunk 2's):

1. In the module doc, replace the first bullet's `catch the pod up, its records from the mirror's MST and then its head (`resync::rebuild`, at the old location until Rollout 3);` with `relocate an unrelocated pod (stage 4c, H10: relocation ends at the current head and keeps what Solid wrote at the old location since the cutover), or catch a relocated one up at `/~/at/` (`resync::rebuild`);`, and append:

```rust
//!
//! Then, on the minute ticks only, up to [`RELOCATIONS_PER_TICK`] members
//! still to relocate, never attempted first, then the longest waiting, so
//! pods that keep failing can't starve the rest. The startup run takes the
//! dirty rows only.
```

2. Change `use brolly_atproto::{books, firehose, head, resync, state as repo_state};` to `use brolly_atproto::{books, firehose, head, relocate, resync, state as repo_state};` and add `use std::collections::HashSet;` above `use std::time::Duration;`. After `DIRTY_PER_PASS`, add:

```rust
/// How many unrelocated members one pass relocates (stage 4c, H10).
pub const RELOCATIONS_PER_TICK: i64 = 20;
```

3. Add to `PassReport`, after `caught_up`:

```rust
    /// Pods relocated to `/~/at/` (stage 4c, H10), by either half.
    pub relocated: usize,
```

and after `failed`:

```rust
    /// Relocations the relocation half attempted that failed; a later tick
    /// retries them, after the pods that waited longer.
    pub relocations_failed: usize,
```

4. Replace `pub async fn pass` and `pub fn spawn` (with their docs) with:

```rust
/// One pass: up to [`DIRTY_PER_PASS`] dirty members, then up to
/// [`RELOCATIONS_PER_TICK`] unrelocated ones the first half didn't take.
pub async fn pass(state: &AppState) -> PassReport {
    let (mut report, handled) = repair_dirty(state).await;
    relocate_some(state, &handled, &mut report).await;
    report
}

/// The dirty half, and the whole of the startup run (H4's Cost). Answers
/// which members it took.
async fn repair_dirty(state: &AppState) -> (PassReport, HashSet<Uuid>) {
    let mut report = PassReport::default();
    let mut handled = HashSet::new();
    let members = match books::dirty(&state.pool, DIRTY_PER_PASS).await {
        Ok(members) => members,
        Err(e) => {
            tracing::error!(error = %e, "the recovery pass cannot read the dirty members");
            return (report, handled);
        }
    };
    report.dirty = members.len();
    for member in members {
        handled.insert(member);
        match repair(state, member).await {
            Ok(repaired) => {
                report.cleared += 1;
                report.caught_up += usize::from(repaired.caught_up);
                report.relocated += usize::from(repaired.relocated);
                report.synced += usize::from(repaired.synced);
            }
            Err(e) => {
                report.failed += 1;
                tracing::error!(
                    user = %member,
                    error = %e,
                    "a dirty member could not be repaired; the next pass retries"
                );
            }
        }
    }
    (report, handled)
}

/// The relocation half (stage 4c, H10): members whose `relocated_at` is
/// unset, never attempted first, skipping any the dirty half just took.
/// Inactive members too: relocation is pod-internal and announces nothing.
async fn relocate_some(state: &AppState, handled: &HashSet<Uuid>, report: &mut PassReport) {
    let due = match relocate::due(&state.pool, RELOCATIONS_PER_TICK).await {
        Ok(due) => due,
        Err(e) => {
            tracing::error!(error = %e, "the recovery pass cannot read the members still to relocate");
            return;
        }
    };
    for member in due {
        if handled.contains(&member) {
            continue;
        }
        match relocate_one(state, member).await {
            Ok(true) => report.relocated += 1,
            Ok(false) => {}
            Err(e) => {
                report.relocations_failed += 1;
                tracing::error!(user = %member, error = %e, "a pod could not be relocated; a later tick retries it");
            }
        }
    }
}

/// One member's relocation, under their lock. `false` when they were
/// deleted since the read.
async fn relocate_one(state: &AppState, member: Uuid) -> Result<bool, String> {
    let _held = state.member_locks.lock(member).await;
    let Some(user) = db::find_by_id(&state.pool, member)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    relocate::run(
        &state.pool,
        &state.stores,
        &user,
        &state.base_domain,
        state.layout_cutover_ms,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(true)
}

/// The startup run (dirty rows only), then a [`pass`] every [`PERIOD`], for
/// the life of the process. Spawned after the listener binds, so a slow
/// first run can't fail a healthcheck; writes that arrive before it reaches
/// a member are safe, since they take the same lock and compare against
/// `announced_rev` (H4).
pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(PERIOD);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick completes at once.
        ticks.tick().await;
        log(&repair_dirty(&state).await.0);
        loop {
            ticks.tick().await;
            log(&pass(&state).await);
        }
    });
}

fn log(report: &PassReport) {
    if *report != PassReport::default() {
        tracing::info!(
            dirty = report.dirty,
            caught_up = report.caught_up,
            relocated = report.relocated,
            synced = report.synced,
            cleared = report.cleared,
            failed = report.failed,
            relocations_failed = report.relocations_failed,
            "the recovery pass ran"
        );
    }
}
```

5. Add `relocated: bool,` to `struct Repaired`, after `caught_up: bool,`. In `repair`, replace the `let pod_head = { … };` block with:

```rust
    let (pod_head, relocated) = {
        let pod = state
            .stores
            .pod(member)
            .map_err(|e| format!("the pod can't be opened: {e}"))?;
        let read = pod.read_store();
        (
            head::read(&read).map_err(|e| format!("the pod head can't be read: {e}"))?,
            head::relocated(&read).map_err(|e| format!("the layout mark can't be read: {e}"))?,
        )
    };
```

and the `if current.pod_behind { … }` block (with its comment) with:

```rust
    if current.pod_behind {
        if relocated {
            // H10's catch-up at /~/at/, against the mirror (the current head
            // when the pod is behind). `rebuild` writes the pod head only if
            // every record landed; a failure leaves the row.
            let rebuilt = resync::rebuild(
                &state.pool,
                &state.stores,
                &user,
                &state.base_domain,
                &current,
            )
            .await
            .map_err(|e| format!("catch-up: {e}"))?;
            if !rebuilt.failed.is_empty() {
                return Err(format!(
                    "catch-up left {} resources unwritten: {:?}",
                    rebuilt.failed.len(),
                    rebuilt.failed
                ));
            }
            repaired.caught_up = true;
        } else {
            // From Rollout 3 an unrelocated pod is relocated instead: it
            // ends at the current head, so it covers catch-up, and its
            // step 3 keeps what Solid wrote at the old location since the
            // cutover, which catch-up's removals would not (H10).
            relocate::run(
                &state.pool,
                &state.stores,
                &user,
                &state.base_domain,
                state.layout_cutover_ms,
            )
            .await
            .map_err(|e| format!("relocation: {e}"))?;
            repaired.relocated = true;
        }
    }
```

In `server/src/account.rs`, replace the Records `Detail`'s `value` and `hint` with:

```rust
                    value: format!(
                        "{}at/app.bsky.feed.post/",
                        routing::storage_root(username, base)
                    ),
                    hint: "What you write through ATProto — your posts are here — is public in \
                           your pod, one resource per record at /~/at/{collection}/{rkey}. \
                           Records change only through ATProto for now: a Solid app can read \
                           them, and its changes there are refused. A collection folder you \
                           empty and delete comes back, public again, with your next record \
                           there. The rest of your pod is your own.",
```

- [ ] **Step 6: Run them to verify they pass**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --test architecture --test dashboard --test harmonization > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t.log`
Expected: `exit=0`, no `FAILED`. The relocation tests and the Chunk 1/2 tests pass together: `a_member`'s pods are laid out, so the pass's relocation half has nothing to take, and `lose_the_pod_head` keeps the mark.

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-atproto > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t2.log`
Expected: `exit=0`.

Run: `cargo test -p brolly-server --bin brolly-admin > /tmp/t3.log 2>&1; echo exit=$?; ./target/debug/brolly-admin --help 2>&1 | grep -c "atproto resync"`
Expected: `exit=0`; `3`.

- [ ] **Step 7: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules). Every registration now lays `/~/at/` out in the new pod; a test elsewhere that pins a new pod's exact root listing would need `{root}at/` added (none is known). Then:

```bash
git add adapters/atproto/src/ingest.rs adapters/atproto/src/resync.rs adapters/atproto/src/repo.rs server/src/lib.rs server/src/main.rs server/src/bin/admin.rs server/src/xrpc.rs server/src/provision.rs server/src/recovery.rs server/src/account.rs server/tests/*.rs
git commit -m "feat(atproto): records live under /~/at/, and every pod moves there (stage 4c, Rollout 3)

The switch-over, in one deploy. Records are /~/at/{collection}/{rkey},
written and removed through the guard's record writers; the server and
brolly-admin install the ATProto layout, so a Solid write to a record is
a 409 and one to no place in the namespace a 422, while the rest of the
pod stays the member's. main records the cutover once, before serving.
Every pod is relocated once: by the pass, 20 a tick, longest waiting
first, inactive members too; by the old path, before it writes, so a
customised collection ACL moves before a default could take its place;
by genesis, whose new pod is born laid out; and by brolly-admin atproto
resync, which for an unrelocated pod is now a relocation. A dirty pod
behind its mirror is relocated, never caught up at the old location.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

---

## Chunk 4: The sequence (Rollout 4; H2, H3)

Ends with: `server/src/record_write.rs` holds the one sequence (lock, snapshot, relocate-first, `repo::apply` against the current head, dirty mark, one `Pod::write` of records, ACLs, the owner's profile triples and the pod head, then `announce_in` + `clear_dirty_in` in one transaction and the broadcast), with `HeadMoved` retried from the snapshot, `swapCommit` answered `InvalidSwap`, H3 step 7's dirty-row rule, and H10's catch-up inside step 6. `xrpc::commit_write` routes to it when `AppState.one_write_path` is set. `ONE_WRITE_PATH` is still `false`, so production runs the old path; the whole suite passes both with and without `BROLLY_TEST_ONE_WRITE_PATH=1`.

> **Note for the plan owner:** where this chunk departs from the pinned table, the skeleton or the brief, and why.
>
> 1. **`write_response` takes `&Applied`, not `Landed`/`Written`.** Chunk 1 adds `prev_rev` to `Landed`, so `Written { applied, prev_cid }` can't become a `Landed` without inventing a rev. Every handler only ever reads `landed.applied`, so `commit_write` now returns `brolly_atproto::repo::Applied` on both paths and `write_response(state, user, &Applied)` serves both. `Written` keeps the pinned shape.
> 2. **The sequence's refusals are typed.** `record_write::run(state, user, Batch) -> Result<Written, Refused>` is the surface-neutral core, and the pinned `record_write::write(…) -> Result<Written, Response>` is its XRPC entry, mapping `Refused` to XRPC's shapes. Plan (b) adds a Solid entry that builds a `Batch` with `Author::Grantee`/per-op preconditions and maps the same `Refused` to LDP statuses, without reshaping `run`. `settle` isn't reused for the same reason: it builds an XRPC `Response`. `run` has its own ten-line equivalent.
> 3. **XRPC answers stay as they are (H8's "XRPC (unchanged)").** A member with no repo row or no signing key still gets the old path's 404 `RecordNotFound` (`this repository does not exist` / `this repository has no signing key`), not H8's 500. The only new XRPC messages are the 503s from the skeleton's table, plus one for H10's unreadable block: `this repository cannot be written until it is repaired`.
> 4. **The retry loop lands in Task 4.1, not 4.2.** A single attempt that answered 409 on `HeadMoved` would be a step back from the old path, which retries. The loop is five lines, so it ships with the happy path. Task 4.2 adds what makes it testable (the seam) and the tests. Task 4.1 refuses a pod that is behind its mirror with a 503 (`this repository is catching up; try again shortly`) until Task 4.2's catch-up replaces it. The whole sequence is dormant, so nothing deployed sees either.
> 5. **Forcing `HeadMoved` deterministically.** Under the member lock nothing in production moves a pod head, so the test needs a seam. The seam is `record_write::seam::before_pod_write(member, times, async hook)`, run between step 5 and step 6 and keyed by member UUID, so parallel tests never see each other's hooks. It is behind a `test-hooks` feature that only `brolly-server`'s own dev-dependency on itself enables, exactly as `brolly-store` does for `test-fixtures`. Release builds don't contain it. `cfg(test)` can't reach integration tests.
> 6. **`BROLLY_TEST_ONE_WRITE_PATH` reaches every harness.** `brolly_test_support::one_write_path()` reads it, and every `AppState` literal under `server/tests/` uses it, not just `xrpc.rs`'s. "The full suite passes with it on" (Rollout 6) then means the whole suite. It never skips a test, which respects test-support's no-skipping rule.
> 7. **Catch-up's diff is a merge of both MSTs' key lists** (`repo::changes_between`, new). It reads every MST node of both heads, but no record blocks except the changed ones, and does so outside the transaction (step 4). It writes only the changed keys. A subtree-skipping diff would be an optimisation, not a change of contract. A relocated pod with no pod head (the layout mark without `brolly:root`, which a lost head graph leaves: Chunk 3's `lose_the_pod_head`) is caught up from the empty repo. Every record is rewritten, and before that, inside the same transaction, every record resource under `/~/at/` whose path the base's MST lacks is removed (`PodPlan.prune_except`, listed by a new `resync::record_resources`). Otherwise a record deleted while the head was lost would survive the catch-up. Task 4.2 tests it.
> 8. **The refusal rule reads fresh state, and applies whoever marked the row.** After any refusal the rule re-reads the pod head and the mirror under the lock. A refused step 6 rolled back its catch-up, and a hook or another writer may have moved the head. It then deletes the row only if `announced_rev == current.rev && !pod_behind`. That can also delete a row an earlier failure left once nothing is unannounced or missing, which is safe by the same rule the pass uses. A refusal at step 4 (before this write marked anything) keeps the row of an earlier failure whenever the pod is behind or something is unannounced. Task 4.2's last test pins that.
> 9. **`HeadMoved` compares root, rev and the layout mark, and the mark is read on its own.** "Exactly what step 3 read" includes the mark, since `head::write` keeps it. `head::read` answers `None` when `brolly:root` is gone even if the mark is there, so step 3 decides "relocate first" with `head::relocated` (made `pub` by Chunk 3), never with `PodHead.relocated`. Otherwise a pod that lost its head would ask `relocate::run` every time, get `AlreadyMarked`, and answer 503 on every write.
> 10. **Step 6 runs in `spawn_blocking`.** A catch-up can be large, and `Pod::write` is synchronous. If the blocking task fails, the answer is the "may have landed" 500 (`Refused::Unfinished`), not a refusal. Any dirty row stays.
> 11. **Assumed from Chunks 1–3**, beyond the pinned table:
>     - `PodHead`'s fields are `pub`, and it is `Debug`.
>     - `relocate::RelocateError: Debug`.
>     - `firehose::Event::Sync(SyncEvent)` exists, with `SyncEvent.commit_cid` (SPEC CONFLICT 4).
>     - `books::{mark_dirty, clear_dirty}` take `(&PgPool, Uuid)` and `clear_dirty_in` takes `(&mut Transaction<'_, Postgres>, Uuid)`, all returning `Result<(), DbError>`.
>     - `ingest::write_resource(w, record, resource, webid)` and `ingest::ingest(w, record, resource, webid, document)` keep their 4b signatures.
>     - `ingest::remove_resource(w, root, resource)` takes the **storage root** and strips `layout::at_container(root)` itself (Chunk 3, Task 3.4).
>     - The `xrpc.rs` harness is Chunk 3's `harness_built(appview, cutover_ms)`, with `harness_with` and `harness_with_cutover` calling it; this chunk gives it a third parameter, `one_write_path`.
>     - `lose_the_pod_head` (Chunks 2–3) clears the head graph and keeps the layout mark.
>     - The `xrpc.rs` harness's `StoreManager` has the `AtLayout` guard installed (Task 3.4); without it `put_record` answers `NoGuard`.
>     - `path_of` maps to `/~/at/`.
>
>     Where a name differs, adapt the call, not the design.

### Task 4.1: The switch, the harness, and the sequence's happy path

**Files:**
- Create: `server/src/record_write.rs`
- Modify: `server/src/lib.rs` (`pub mod record_write;`, `AppState.one_write_path`)
- Modify: `server/src/main.rs` (the field)
- Modify: `server/src/xrpc.rs` (helpers `pub(crate)`, `commit_write` routes and returns `Applied`, `write_response` and `apply_writes` read `Applied`)
- Modify: `test-support/src/lib.rs` (`one_write_path()`)
- Modify: every `AppState { … }` literal under `server/tests/` (the sweep in Step 4 finds them)
- Test: `server/tests/xrpc.rs` (`harness_built`'s third parameter, `harness_with_one_write_path`, two tests)

- [ ] **Step 1: The harness can choose the path**

In `test-support/src/lib.rs`, after `pub mod atproto;`, add:

```rust
/// Whether this run puts XRPC record writes through stage 4c's one sequence:
/// `BROLLY_TEST_ONE_WRITE_PATH=1`. Every test harness that builds an
/// `AppState` reads it, so the whole suite runs on either path; it never
/// skips a test. The switch production flips is
/// `record_write::ONE_WRITE_PATH` (stage 4c, Decision G); this only lets the
/// suite prove the flip safe before it happens.
pub fn one_write_path() -> bool {
    std::env::var("BROLLY_TEST_ONE_WRITE_PATH").is_ok_and(|value| value == "1")
}
```

In `server/tests/xrpc.rs`, as Chunk 3 (Task 3.4) left it, give `harness_built` a third parameter. Its signature becomes:

```rust
/// The harness: an AppView or none, a cutover or now, and the one write
/// path or the old one (stage 4c, SPEC CONFLICT 8).
async fn harness_built(
    appview: Option<std::sync::Arc<brolly_server::appview::AppView>>,
    cutover_ms: Option<i64>,
    one_write_path: bool,
) -> Harness {
```

In its `AppState` literal, after `member_locks: Default::default(),`, add the line `one_write_path,`. Replace `harness_with` and `harness_with_cutover` (with their docs) with:

```rust
/// The harness with an AppView configured (stage 3, D), on the write path
/// the environment names (`BROLLY_TEST_ONE_WRITE_PATH`).
async fn harness_with(appview: Option<std::sync::Arc<brolly_server::appview::AppView>>) -> Harness {
    harness_built(appview, None, brolly_test_support::one_write_path()).await
}

/// A harness whose instance moved records under `/~/at/` at `cutover_ms`
/// (stage 4c, H10), for relocation tests that put old copies either side of
/// it.
async fn harness_with_cutover(cutover_ms: i64) -> Harness {
    harness_built(None, Some(cutover_ms), brolly_test_support::one_write_path()).await
}

/// XRPC writes through stage 4c's one sequence, whatever the environment
/// says: the sequence's own tests.
async fn harness_with_one_write_path() -> Harness {
    harness_built(None, None, true).await
}
```

`harness()` still calls `harness_with(None)`.

- [ ] **Step 2: Write the failing tests**

Append to `server/tests/xrpc.rs`:

```rust
// --- stage 4c: the sequence --------------------------------------------------

/// Alice's pod head as `(root, rev, relocated)` (stage 4c, H1).
fn sequence_pod_head(h: &Harness, user_id: uuid::Uuid) -> Option<(String, String, bool)> {
    let pod = h.stores.pod(user_id).unwrap();
    brolly_atproto::head::read(&pod.read_store())
        .unwrap()
        .map(|head| (head.root, head.rev.as_str().to_string(), head.relocated))
}

/// Whether alice has a dirty row (stage 4c, H4).
async fn sequence_dirty(h: &Harness, user_id: uuid::Uuid) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM atproto_dirty_repos WHERE user_id = $1)",
    )
    .bind(user_id)
    .fetch_one(&h.db.pool)
    .await
    .unwrap()
}

/// After a landed write the books agree (H1, H4): the pod head (relocated),
/// the mirror and the announcement are all at `commit`/`rev`, and no dirty
/// row is left.
async fn assert_books_settled(h: &Harness, user_id: uuid::Uuid, commit: &str, rev: &str) {
    assert_eq!(
        sequence_pod_head(h, user_id),
        Some((commit.to_string(), rev.to_string(), true)),
        "the pod head"
    );
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            mirror.root_cid.as_str(),
            mirror.rev.as_str(),
            mirror.announced_rev.as_str()
        ),
        (commit, rev, rev),
        "the mirror, and what it says was announced"
    );
    assert!(!sequence_dirty(h, user_id).await, "no dirty row is left");
}

/// A write answer's commit, `(cid, rev)`.
fn landed_commit(reply: &Reply) -> (String, String) {
    let commit = &reply.json()["commit"];
    (
        commit["cid"].as_str().unwrap().to_string(),
        commit["rev"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn the_sequence_lands_every_write_verb_under_at_and_keeps_the_books() {
    // Stage 4c, H3: create, put, applyWrites and delete each land at /~/at/
    // in one pod write with the pod head, are announced as a #commit, and
    // leave the pod head, the mirror and the announcement agreeing.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let at = |rkey: &str| format!("/~/at/app.bsky.feed.post/{rkey}");

    // createRecord. The first write relocates the pod before anything else
    // (H3 step 3), so the pod head carries the layout mark.
    let created = create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("one")).await;
    let (cid, rev) = landed_commit(&created);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    let relocated: bool = sqlx::query_scalar(
        "SELECT relocated_at IS NOT NULL FROM atproto_repos WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(&h.db.pool)
    .await
    .unwrap();
    assert!(relocated, "relocated_at is set");
    assert_eq!(
        served_record(&h, &at(&tid(1))).await,
        record_value(&h, "app.bsky.feed.post", &tid(1)).await
    );

    // putRecord replaces.
    let put = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("one, edited")}),
        Some(&cookie),
    )
    .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.text());
    let (cid, rev) = landed_commit(&put);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    assert_eq!(served_record(&h, &at(&tid(1))).await["text"], "one, edited");

    // applyWrites: one commit, a create and a delete.
    let applied = post_json(
        &h,
        "/xrpc/com.atproto.repo.applyWrites",
        json!({"writes": [
            {"$type": "com.atproto.repo.applyWrites#create",
             "collection": "app.bsky.feed.post", "rkey": tid(2), "value": post("two")},
            {"$type": "com.atproto.repo.applyWrites#delete",
             "collection": "app.bsky.feed.post", "rkey": tid(1)},
        ]}),
        Some(&cookie),
    )
    .await;
    assert_eq!(applied.status, StatusCode::OK, "{}", applied.text());
    let (cid, rev) = landed_commit(&applied);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    assert_eq!(
        served_record(&h, &at(&tid(2))).await,
        record_value(&h, "app.bsky.feed.post", &tid(2)).await
    );
    let gone = pod_request(&h, "GET", &at(&tid(1)), None, &[], None).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    // deleteRecord answers no commit; the mirror names it.
    let deleted = post_json(
        &h,
        "/xrpc/com.atproto.repo.deleteRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(2)}),
        Some(&cookie),
    )
    .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_books_settled(&h, user_id, &mirror.root_cid, mirror.rev.as_str()).await;
    let gone = pod_request(&h, "GET", &at(&tid(2)), None, &[], None).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    let gone = get(
        &h,
        &format!(
            "/xrpc/com.atproto.repo.getRecord?repo=alice.{BASE}&collection=app.bsky.feed.post&rkey={}",
            tid(2)
        ),
    )
    .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);

    // The log: four #commits with the right ops, each following the last.
    let events = commits(&h.db.pool).await;
    let path = |rkey: String| format!("app.bsky.feed.post/{rkey}");
    let shape: Vec<Vec<(&str, String)>> = events
        .iter()
        .map(|e| e.ops.iter().map(|op| (op.action.as_str(), op.path.clone())).collect())
        .collect();
    assert_eq!(
        shape,
        vec![
            vec![("create", path(tid(1)))],
            vec![("update", path(tid(1)))],
            vec![("create", path(tid(2))), ("delete", path(tid(1)))],
            vec![("delete", path(tid(2)))],
        ]
    );
    assert_eq!(events[0].since_rev.as_ref(), Some(&genesis.rev));
    assert_eq!(events[0].prev_cid.as_deref(), Some(genesis.root_cid.as_str()));
    for pair in events.windows(2) {
        assert_eq!(pair[1].since_rev.as_ref(), Some(&pair[0].rev), "since chains");
        assert_eq!(
            pair[1].prev_cid.as_deref(),
            Some(pair[0].commit_cid.as_str()),
            "prevCid chains"
        );
        let blocks =
            brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
        let previous = atrium_repo::Repository::open(blocks, pair[0].commit_cid.parse().unwrap())
            .await
            .unwrap();
        assert_eq!(
            pair[1].prev_data.as_deref(),
            Some(previous.commit().data().to_string().as_str()),
            "prevData is the previous commit's MST root"
        );
    }

    // And the frames a relay reads say the same.
    let addr = serve(h.router.clone()).await;
    let (mut socket, _) = tokio_tungstenite::connect_async(format!(
        "ws://{addr}/xrpc/com.atproto.sync.subscribeRepos?cursor=0"
    ))
    .await
    .expect("a relay must be able to open the stream");
    for event in &events {
        match the_next_frame(&mut socket).await {
            AFrame::Commit(frame) => {
                assert_eq!(frame.rev.as_str(), event.rev.as_str());
                assert_eq!(
                    frame.since.as_ref().map(|since| since.as_str()),
                    event.since_rev.as_ref().map(|since| since.as_str())
                );
                assert_eq!(
                    frame.prev_data.as_ref().map(|link| link.0.to_string()),
                    event.prev_data
                );
                let framed: Vec<(String, String)> = frame
                    .ops
                    .iter()
                    .map(|op| (op.action.clone(), op.path.clone()))
                    .collect();
                let logged: Vec<(String, String)> = event
                    .ops
                    .iter()
                    .map(|op| (op.action.as_str().to_string(), op.path.clone()))
                    .collect();
                assert_eq!(framed, logged);
            }
            other => panic!("a #commit frame, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn the_owners_profile_write_reaches_the_webid_in_the_same_pod_write() {
    // Stage 4c, H7: an owner-authored app.bsky.actor.profile/self asserts
    // the canonical triples onto the WebID, as the old path's ingest did,
    // inside step 6's transaction.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.actor.profile", "rkey": "self",
               "record": {"$type": "app.bsky.actor.profile", "displayName": "Alice Example"}}),
        Some(&cookie),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text());

    let webid = brolly_identity::webid::webid("alice", BASE);
    let document = brolly_identity::webid::profile_document("alice", BASE);
    let pod = h.stores.pod(user_id).unwrap();
    let names: Vec<String> = pod
        .read_store()
        .quads_for_pattern(
            Some(NamedNodeRef::new_unchecked(&webid).into()),
            Some(NamedNodeRef::new_unchecked(brolly_domain::vocab::FOAF_NAME)),
            None,
            Some(GraphNameRef::NamedNode(NamedNodeRef::new_unchecked(&document))),
        )
        .filter_map(Result::ok)
        .map(|q| q.object.to_string())
        .collect();
    assert!(names.contains(&"\"Alice Example\"".to_string()), "{names:?}");
    assert_eq!(
        served_record(&h, "/~/at/app.bsky.actor.profile/self").await["displayName"],
        "Alice Example"
    );
}
```

- [ ] **Step 3: Run them to verify they fail**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- the_sequence_lands the_owners_profile_write > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head -5`
Expected: `exit=101`, `error[E0560]: struct AppState has no field named one_write_path` (and `cannot find function one_write_path in crate brolly_test_support` until Step 1's edit is compiled with the field).

- [ ] **Step 4: Give `AppState` the switch**

In `server/src/lib.rs`, add `pub mod record_write;` after `pub mod ratelimit;` (before `pub mod recovery;`, which Chunk 2 added). In `AppState`, directly after `member_locks`:

```rust
    /// Whether XRPC record writes go through [`record_write`]'s one sequence
    /// (stage 4c) or the old repo-first path. `main` sets it from
    /// [`record_write::ONE_WRITE_PATH`], the one switch production flips
    /// (Decision G). It is a field, not the const read in place, so the test
    /// harnesses can run either path (`BROLLY_TEST_ONE_WRITE_PATH=1`).
    pub one_write_path: bool,
```

In `server/src/main.rs`, after `member_locks: Default::default(),`:

```rust
        // The one switch (stage 4c, Decision G); tests set it per harness.
        one_write_path: brolly_server::record_write::ONE_WRITE_PATH,
```

Every other test literal reads the environment. Insert the line after each `member_locks: Default::default(),` outside `xrpc.rs` (Step 1 did that one):

```bash
bash -c '
files=$(grep -l "member_locks: Default::default()," server/tests/*.rs | grep -v "^server/tests/xrpc.rs$")
perl -pi -e "s/^(\s*)member_locks: Default::default\(\),\$/\$&\n\$1one_write_path: brolly_test_support::one_write_path(),/" $files
grep -c "one_write_path: brolly_test_support::one_write_path()," $files
'
```

Expected: `1` for every file listed, except `server/tests/solid_oidc_flow.rs` (`2`). The list includes any test file Chunks 1–3 added that builds an `AppState`. The build in Step 7 names any literal missed.

- [ ] **Step 5: Open the XRPC helpers the sequence answers with**

In `server/src/xrpc.rs`, make these `pub(crate)`, unchanged otherwise:
- `fn xrpc_error`, `fn not_found`, `fn invalid_swap`, `fn write_conflict`, `fn write_refused`;
- `const WRITE_ATTEMPTS`.

Change `commit_write`'s return type from `Result<Landed, Response>` to `Result<brolly_atproto::repo::Applied, Response>`. Add one paragraph to its doc comment:

```rust
/// When the switch is on (`AppState::one_write_path`, stage 4c), the write
/// goes through `record_write`'s one sequence instead, which takes the
/// member's lock itself. Either way the answer is the applied batch.
```

Directly after the quota check (before `let serial = state.member_locks.lock(user.id).await;` and before anything Chunk 3 added to relocate), insert:

```rust
    // Stage 4c: the one sequence, when the switch is on (Decision G). It
    // takes the member's lock itself (H3 step 2).
    if state.one_write_path {
        let swap_commit = match head {
            HeadSwap::AtCommit(cid) => Some(cid),
            HeadSwap::Plain => None,
        };
        return crate::record_write::write(state, user, writes, swap_commit)
            .await
            .map(|written| written.applied);
    }
```

The old path's final expression `settle(joined, committed)` becomes `settle(joined, committed).map(|landed| landed.applied)`.

Replace `write_response` with:

```rust
/// The create/put answer: the lexicon's `uri`, `cid`, and the commit that
/// landed the write, from whichever path landed it.
fn write_response(state: &AppState, user: &User, applied: &brolly_atproto::repo::Applied) -> Response {
    let Some(op) = applied.ops.first() else {
        return xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the write landed without an op",
        );
    };
    let Some((collection, rkey)) = op.path.split_once('/') else {
        return xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the write landed without a path",
        );
    };
    Json(json!({
        "uri": ingest::at_uri(&did_of(user, state), collection, rkey),
        "cid": op.record_cid.map(|cid| cid.to_string()),
        "validationStatus": op.status.map(|s| s.as_str()),
        "commit": {
            "cid": applied.commit.to_string(),
            "rev": applied.rev.as_str(),
        },
    }))
    .into_response()
}
```

In `create_record`, `put_record`, `swap_record` and `swap_commit`, rename the binding `landed` to `applied` and pass it: `let applied = match commit_write(…).await { Ok(applied) => applied, Err(response) => return private(response) };` then `private(write_response(&state, &user, &applied))`. In `apply_writes`, the same rename. `landed.applied.ops` becomes `applied.ops`, `landed.applied.commit` becomes `applied.commit`, and `landed.applied.rev` becomes `applied.rev`. `delete_record` is unchanged (`Ok(_)`).

- [ ] **Step 6: The sequence**

Create `server/src/record_write.rs`:

```rust
//! One sequence for every record write (stage 4c, H2–H4).
//!
//! The repo is a projection of the pod (ADR 0022), so a record write is one
//! pod write: the records and the new repo head commit in a single
//! `Pod::write`. The commit is then announced in one Postgres transaction
//! that also moves the mirror and clears the member's dirty row. Until
//! [`ONE_WRITE_PATH`] is flipped (Decision G), only XRPC reaches this, and
//! only when `AppState::one_write_path` is set; the old repo-first path in
//! `xrpc.rs` serves everyone else.
//!
//! The steps, numbered as in the spec (H3):
//! 1. resolve and precheck: the XRPC handler, and `commit_write`'s quota;
//! 2. the member lock, and one task that holds it to the end;
//! 3. one snapshot: the pod head, the mirror, and the base (H1's current
//!    head), relocating an unrelocated pod first (H10);
//! 4. the commit, signed against the base (`repo::apply`);
//! 5. the dirty mark (H4);
//! 6. one `Pod::write`. The pod head must be exactly what step 3 read,
//!    otherwise `HeadMoved`. Then the records, their ACLs, the owner's
//!    profile triples, and the new head;
//! 7. on `HeadMoved`, back to step 3, up to `WRITE_ATTEMPTS` times in all;
//! 8. `announce_in` and `clear_dirty_in` in one transaction, then the
//!    broadcast.
//!
//! ATProto contributes the gate, `repo::apply`, the record resources and
//! the head; it never takes the member lock. This module does (H2).

use std::sync::Arc;

use atrium_repo::Cid;
use axum::http::StatusCode;
use axum::response::Response;
use brolly_atproto::blocks::PodBlocks;
use brolly_atproto::books::{self, Announced};
use brolly_atproto::firehose::{self, Action, NewCommit, NewOp};
use brolly_atproto::head::{self, Current, PodHead};
use brolly_atproto::ingest::{self, IngestError};
use brolly_atproto::keys::SigningKey;
use brolly_atproto::repo::{self, Applied, PlannedWrite, RepoError};
use brolly_atproto::tid::Tid;
use brolly_atproto::{data_model, relocate, state};
use brolly_identity::db::{self, DbError, User};
use brolly_identity::{routing, webid};
use brolly_store::StoreError;
use brolly_store::resources::{Pod, PodRead, PodWrite};
use serde_json::Value;

use crate::AppState;
use crate::xrpc::{self, WRITE_ATTEMPTS};

/// The switch (Decision G): XRPC record writes go through this sequence
/// when it is on. Plan (b) flips it once, after Solid writes go through it
/// too and the full suite passes with it on (`BROLLY_TEST_ONE_WRITE_PATH=1`).
/// Only `main.rs` reads it, into `AppState::one_write_path`.
pub const ONE_WRITE_PATH: bool = false;

/// A write as it landed: the applied batch and the commit it replaced.
#[derive(Debug, Clone)]
pub struct Written {
    pub applied: Applied,
    pub prev_cid: String,
}

/// Who is writing (H2: "the acting agent, and whether it is the owner").
/// XRPC writes are the owner's alone (Decision F). Plan (b) adds the Solid
/// grantee, whose writes never reach the WebID (H7, Decision K).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Author {
    Owner,
}

/// One batch for the sequence (H2's entry point). Plan (b) adds per-op LDP
/// preconditions beside `writes`, and a Solid entry that builds one.
pub(crate) struct Batch {
    pub(crate) author: Author,
    pub(crate) writes: Vec<PlannedWrite>,
    pub(crate) swap_commit: Option<String>,
}

/// Why the sequence did not land a write. Each surface answers in its own
/// shape (H8): [`write`] in XRPC's, plan (b)'s Solid entry in LDP's.
#[derive(Debug)]
pub(crate) enum Refused {
    /// The member has no repo row.
    NoRepo,
    /// The member has no signing key.
    NoKey,
    /// `repo::apply` refused: the gate, a `swapRecord`, a size limit.
    Repo(RepoError),
    /// `swapCommit` did not name the base, or the head moved under it.
    SwapCommit,
    /// `HeadMoved` on every attempt.
    Concurrent,
    /// The dirty mark could not be written (H3 step 5).
    Unrecorded,
    /// The relocation did not finish (H10).
    Relocating,
    /// The pod head is behind the mirror; Task 4.2's catch-up replaces this.
    Behind,
    /// The task died before the outcome was known: it may have landed.
    Unfinished,
    /// Storage, the database or the pod failed.
    Internal(String),
}

/// The sequence for XRPC's six write routes (H3): the owner's batch, against
/// the head `swapCommit` names if it names one.
pub async fn write(
    state: &AppState,
    user: &User,
    writes: Vec<PlannedWrite>,
    swap_commit: Option<String>,
) -> Result<Written, Response> {
    let batch = Batch {
        author: Author::Owner,
        writes,
        swap_commit,
    };
    run(state, user, batch).await.map_err(answer)
}

/// A refusal in XRPC's shape. What the old path answered, it still answers
/// (H8: "XRPC (unchanged)"); the 503s are this part's own.
fn answer(refused: Refused) -> Response {
    match refused {
        Refused::NoRepo => xrpc::not_found("this repository does not exist"),
        Refused::NoKey => xrpc::not_found("this repository has no signing key"),
        Refused::Repo(e) => xrpc::write_refused(e),
        Refused::SwapCommit => {
            xrpc::invalid_swap("swapCommit did not match the current repo commit")
        }
        Refused::Concurrent => xrpc::write_conflict(),
        Refused::Unrecorded => unavailable("the write could not be recorded; try again"),
        Refused::Relocating => unavailable("this repository is being moved; try again shortly"),
        Refused::Behind => unavailable("this repository is catching up; try again shortly"),
        Refused::Unfinished => xrpc::xrpc_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalServerError",
            "the write did not finish and may have landed: check with getRecord before retrying",
        ),
        Refused::Internal(why) => {
            tracing::error!(%why, "a record write failed");
            xrpc::xrpc_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                "the write could not be completed",
            )
        }
    }
}

fn unavailable(message: &str) -> Response {
    xrpc::xrpc_error(StatusCode::SERVICE_UNAVAILABLE, "InternalServerError", message)
}

/// Steps 2 to 8 for one batch, whichever surface it came from.
///
/// Step 2: the member's lock, then one task that holds it to the end
/// (stage 4b, H6), so a client that disconnects cannot cancel a write part
/// way through. `committed` carries the write out once its pod write has
/// landed, so a task that dies after that still answers what landed. Its
/// dirty row stays for the recovery pass.
pub(crate) async fn run(state: &AppState, user: &User, batch: Batch) -> Result<Written, Refused> {
    let serial = state.member_locks.lock(user.id).await;
    let (tell, mut committed) = tokio::sync::oneshot::channel();
    let (state, user) = (state.clone(), user.clone());
    let joined = crate::member_locks::finish_holding(serial, async move {
        attempts(&state, &user, batch, tell).await
    })
    .await;
    match joined {
        Ok(answer) => answer,
        Err(failure) => match committed.try_recv() {
            Ok(written) => {
                tracing::error!(
                    error = %failure,
                    "a landed record write did not finish announcing; its dirty row stays for the recovery pass"
                );
                Ok(written)
            }
            Err(_) => {
                tracing::error!(error = %failure, "a record write's task did not finish; it may have landed");
                Err(Refused::Unfinished)
            }
        },
    }
}

/// Steps 3 to 8, from step 3 again on `HeadMoved` (H3 step 7).
async fn attempts(
    state: &AppState,
    user: &User,
    batch: Batch,
    tell: tokio::sync::oneshot::Sender<Written>,
) -> Result<Written, Refused> {
    let pod = state
        .stores
        .pod(user.id)
        .map_err(|e| Refused::Internal(format!("the pod did not open: {e}")))?;
    let places = Places::of(user, &state.base_domain);
    for _ in 0..WRITE_ATTEMPTS {
        // 3. One snapshot.
        let base = snapshot(state, user, &pod).await?;
        // 4. The commit, against the base.
        if let Some(expected) = &batch.swap_commit
            && base.current.root != *expected
        {
            return Err(Refused::SwapCommit);
        }
        if base.current.pod_behind {
            return Err(Refused::Behind);
        }
        let Prepared { applied, ops } =
            prepare(state, user, &base, batch.writes.clone(), batch.author).await?;
        // 5. The dirty mark, before the pod is touched (H4).
        if let Err(e) = books::mark_dirty(&state.pool, user.id).await {
            tracing::error!(error = %e, user = %user.id, "marking a member dirty failed; the write is refused");
            return Err(Refused::Unrecorded);
        }
        // 6. One pod write.
        let plan = PodPlan {
            expected: base.pod_head.clone(),
            ops,
            root: applied.commit.to_string(),
            rev: applied.rev.clone(),
        };
        match land(Arc::clone(&pod), places.clone(), plan).await? {
            PodOutcome::Written => {}
            // 7. A client that named the head bought exactly that answer.
            PodOutcome::HeadMoved if batch.swap_commit.is_some() => {
                return Err(Refused::SwapCommit);
            }
            PodOutcome::HeadMoved => continue,
        }
        let written = Written {
            applied,
            prev_cid: base.current.root.clone(),
        };
        let _ = tell.send(written.clone());
        // 8. Announce.
        announce(state, user, &base.current.rev, &written).await;
        return Ok(written);
    }
    Err(Refused::Concurrent)
}

/// The pod head graph as step 6 compares it: the head's root and rev, if
/// there is one, and the layout mark, which can be there without them (a
/// head graph lost after the pod was relocated).
type HeadSeen = (Option<(String, Tid)>, bool);

/// One read of the pod head graph. The mark is read on its own
/// (`head::relocated`): `head::read` is `None` whenever `brolly:root` is
/// gone, mark or no mark.
struct PodSeen {
    head: Option<PodHead>,
    relocated: bool,
}

impl PodSeen {
    fn read(r: &impl PodRead) -> Result<Self, StoreError> {
        Ok(PodSeen {
            head: head::read(r)?,
            relocated: head::relocated(r)?,
        })
    }

    fn key(&self) -> HeadSeen {
        (
            self.head.as_ref().map(|h| (h.root.clone(), h.rev.clone())),
            self.relocated,
        )
    }
}

/// What step 3 read: the pod head graph exactly as it was, and the base.
struct Snapshot {
    pod_head: HeadSeen,
    current: Current,
}

fn look(pod: &Pod) -> Result<PodSeen, Refused> {
    pod.read(|r| PodSeen::read(r))
        .map_err(|e| Refused::Internal(format!("the pod head did not read: {e}")))
}

/// Step 3. A pod not yet relocated (no layout mark) is relocated here, under
/// the lock step 2 holds (`MemberLocks` is not re-entrant, so
/// `relocate::run` never takes it), and the head is read again. A marked pod
/// with no head is relocated already; it is behind its mirror, and
/// Task 4.2's catch-up rebuilds it.
async fn snapshot(state: &AppState, user: &User, pod: &Pod) -> Result<Snapshot, Refused> {
    let mut found = look(pod)?;
    if !found.relocated {
        if let Err(e) = relocate::run(
            &state.pool,
            &state.stores,
            user,
            &state.base_domain,
            state.layout_cutover_ms,
        )
        .await
        {
            tracing::error!(error = ?e, user = %user.id, "relocating a pod before its write failed");
            return Err(Refused::Relocating);
        }
        found = look(pod)?;
        if !found.relocated {
            tracing::error!(user = %user.id, "a relocation finished without the layout mark");
            return Err(Refused::Relocating);
        }
    }
    let mirror = match state::load(&state.pool, user.id).await {
        Ok(Some(mirror)) => mirror,
        Ok(None) => return Err(Refused::NoRepo),
        Err(e) => return Err(Refused::Internal(format!("the repo mirror did not load: {e}"))),
    };
    Ok(Snapshot {
        current: head::current(found.head.as_ref(), &mirror),
        pod_head: found.key(),
    })
}

/// What step 4 made: the signed commit, and its resource changes.
struct Prepared {
    applied: Applied,
    /// The write's own resource changes, in op order.
    ops: Vec<PodOp>,
}

/// Step 4: load the key and run `repo::apply` against the base. Block files
/// are written here; an orphan from a lost race is harmless. `apply` checks
/// `swapRecord` and create-on-occupied against the base's MST, which step 6
/// makes sound by refusing a head that moved.
async fn prepare(
    state: &AppState,
    user: &User,
    base: &Snapshot,
    writes: Vec<PlannedWrite>,
    author: Author,
) -> Result<Prepared, Refused> {
    let root: Cid = base
        .current
        .root
        .parse()
        .map_err(|e| Refused::Internal(format!("the base root is not a CID: {e}")))?;
    let key = signing_key(state, user).await?;
    let applied = repo::apply(repo_blocks(state, user)?, root, &key, writes, &base.current.rev)
        .await
        .map_err(Refused::Repo)?;
    let ops = own_ops(&applied, author)?;
    Ok(Prepared { applied, ops })
}

fn repo_blocks(state: &AppState, user: &User) -> Result<PodBlocks, Refused> {
    state
        .stores
        .repo_blocks(user.id)
        .map(PodBlocks::new)
        .map_err(|e| Refused::Internal(format!("the repo blocks did not open: {e}")))
}

async fn signing_key(state: &AppState, user: &User) -> Result<SigningKey, Refused> {
    let stored = db::load_key(&state.pool, user.id, brolly_atproto::keys::ATPROTO_SIGNING)
        .await
        .map_err(|e| Refused::Internal(format!("the signing key did not load: {e}")))?;
    let Some((private, _)) = stored else {
        return Err(Refused::NoKey);
    };
    SigningKey::from_bytes(&private)
        .map_err(|e| Refused::Internal(format!("the signing key is unreadable: {e}")))
}

/// The one record whose owner-authored writes also assert onto the WebID
/// (H7, Decision K).
const PROFILE_SELF: &str = "app.bsky.actor.profile/self";

/// One resource change inside step 6, named by its repo path.
enum PodOp {
    /// Put the record JSON as `collection/rkey`'s resource. `canonical` also
    /// asserts the owner's profile triples (H7).
    Put {
        path: String,
        value: Value,
        canonical: bool,
    },
    /// Remove `collection/rkey`'s resource.
    Remove { path: String },
}

/// The pod's half of the commit: each op's committed record (stage 4a, H1),
/// never the request's.
fn own_ops(applied: &Applied, author: Author) -> Result<Vec<PodOp>, Refused> {
    applied
        .ops
        .iter()
        .map(|op| match (op.action, op.record.as_ref()) {
            (Action::Delete, _) => Ok(PodOp::Remove {
                path: op.path.clone(),
            }),
            (_, Some(record)) => Ok(PodOp::Put {
                path: op.path.clone(),
                value: data_model::to_json(record),
                canonical: author == Author::Owner && op.path == PROFILE_SELF,
            }),
            (_, None) => Err(Refused::Internal(format!(
                "{}: a create or update landed without its record",
                op.path
            ))),
        })
        .collect()
}

/// Where a member's records and profile live.
#[derive(Clone)]
struct Places {
    /// The storage root, `https://{member}.{base}/~/`: `resource_iri` and
    /// `remove_resource` both take it, and find `/~/at/` under it (H0).
    root: String,
    webid: String,
    profile: String,
}

impl Places {
    fn of(user: &User, base_domain: &str) -> Self {
        let root = routing::storage_root(&user.username, base_domain);
        Places {
            webid: webid::webid(&user.username, base_domain),
            profile: webid::profile_document(&user.username, base_domain),
            root,
        }
    }
}

/// Everything step 6 writes.
struct PodPlan {
    /// The pod head graph exactly as step 3 read it.
    expected: HeadSeen,
    /// In order: catch-up first (Task 4.2), then the write's own ops.
    ops: Vec<PodOp>,
    /// The new head.
    root: String,
    rev: Tid,
}

/// How step 6 ended, when nothing failed.
enum PodOutcome {
    Written,
    HeadMoved,
}

/// Step 6, off the async runtime: `Pod::write` is synchronous, and a
/// catch-up can be large.
async fn land(pod: Arc<Pod>, places: Places, plan: PodPlan) -> Result<PodOutcome, Refused> {
    match tokio::task::spawn_blocking(move || land_in_pod(&pod, &places, &plan)).await {
        Ok(outcome) => outcome,
        Err(e) => {
            tracing::error!(error = %e, "a record write's pod transaction did not finish");
            Err(Refused::Unfinished)
        }
    }
}

/// Why step 6's closure aborted its transaction.
enum Abort {
    HeadMoved,
    Refused(IngestError),
}

/// One `Pod::write`. Any refusal aborts all of it: `Pod::write` commits only
/// when its closure returns `Ok`, the way `ingest::in_one_write` relies on.
fn land_in_pod(pod: &Pod, places: &Places, plan: &PodPlan) -> Result<PodOutcome, Refused> {
    let mut aborted = None;
    let written = pod.write(|w| {
        if PodSeen::read(&*w)?.key() != plan.expected {
            aborted = Some(Abort::HeadMoved);
            return Err(StoreError::Invalid(
                "the pod head moved since the snapshot".into(),
            ));
        }
        for op in &plan.ops {
            if let Err(e) = apply_op(w, places, op) {
                let reason = e.to_string();
                aborted = Some(Abort::Refused(e));
                return Err(StoreError::Invalid(reason));
            }
        }
        head::write(w, &plan.root, &plan.rev)
    });
    match (written, aborted) {
        (Ok(()), _) => Ok(PodOutcome::Written),
        (Err(_), Some(Abort::HeadMoved)) => Ok(PodOutcome::HeadMoved),
        (Err(_), Some(Abort::Refused(e))) => {
            Err(Refused::Internal(format!("the pod refused a record: {e}")))
        }
        (Err(e), None) => Err(Refused::Internal(format!("the pod write failed: {e}"))),
    }
}

/// One record resource. `write_resource` and `ingest` create a new
/// collection's `.acl`, and `/~/at/.acl` when `/~/at/` is new (H0, Task 3.4).
fn apply_op(w: &mut PodWrite<'_>, places: &Places, op: &PodOp) -> Result<(), IngestError> {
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

/// Step 8 (H4): one transaction appends a `#commit` if the commit follows
/// what was announced (a `#sync` at the new head otherwise), moves the
/// mirror forward, and deletes the dirty row, whose marker this write's pod
/// write already made unnecessary. Then the broadcast. A failure is logged
/// and leaves the row, and the recovery pass announces what is missing. The
/// write has landed either way.
async fn announce(state: &AppState, user: &User, base_rev: &Tid, written: &Written) {
    let applied = &written.applied;
    let did = xrpc::did_of(user, state);
    let commit_cid = applied.commit.to_string();
    let prev_data = applied.prev_data.to_string();
    let commit = NewCommit {
        did: &did,
        commit_cid: &commit_cid,
        prev_cid: Some(&written.prev_cid),
        rev: &applied.rev,
        since_rev: Some(&applied.since_rev),
        prev_data: Some(&prev_data),
        ops: applied
            .ops
            .iter()
            .map(|op| NewOp {
                action: op.action,
                path: op.path.clone(),
                record_cid: op.record_cid.as_ref().map(Cid::to_string),
                prev_cid: op.prev_cid.as_ref().map(Cid::to_string),
            })
            .collect(),
    };
    match announced(state, user, base_rev, &commit).await {
        // `send` fails only when nobody is listening, which is normal.
        Ok(Announced::Commit(event)) => {
            let _ = state.commits.send(firehose::Event::Commit(event));
        }
        Ok(Announced::Sync(event)) => {
            let _ = state.commits.send(firehose::Event::Sync(event));
        }
        Err(e) => tracing::error!(
            error = %e,
            user = %user.id,
            "announcing a landed record write failed; its dirty row stays for the recovery pass"
        ),
    }
}

async fn announced(
    state: &AppState,
    user: &User,
    base_rev: &Tid,
    commit: &NewCommit<'_>,
) -> Result<Announced, DbError> {
    let mut tx = state.pool.begin().await?;
    let announced = books::announce_in(&mut tx, user.id, base_rev, commit).await?;
    books::clear_dirty_in(&mut tx, user.id).await?;
    tx.commit().await?;
    Ok(announced)
}
```

- [ ] **Step 7: Build, then run the tests**

Run: `cargo build -p brolly-server --all-targets > /tmp/b.log 2>&1; echo exit=$?; grep -E "^error" /tmp/b.log | head`
Expected: `exit=0`. A `missing field one_write_path` error names a literal the sweep missed; add the line there.

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- the_sequence_lands the_owners_profile_write > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |test result|panicked" /tmp/t.log`
Expected: `exit=0`, `test result: ok. 2 passed`.

Run the whole XRPC suite on the default (old) path: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc --no-fail-fast > /tmp/t2.log 2>&1; echo exit=$?; grep -E "^test .* FAILED|test result" /tmp/t2.log`
Expected: `exit=0`. The old path's only change is the `Applied` it hands back.

- [ ] **Step 8: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules), with `BROLLY_TEST_ONE_WRITE_PATH` unset. Then:

```bash
git add server/src/record_write.rs server/src/lib.rs server/src/main.rs server/src/xrpc.rs \
  test-support/src/lib.rs server/tests/xrpc.rs
git add $(grep -l "one_write_path: brolly_test_support::one_write_path()," server/tests/*.rs)
git status --short
git commit -m "feat(atproto): the one write sequence, dormant behind ONE_WRITE_PATH (4c, H2, H3)

record_write runs a record write as the spec's one sequence: the member
lock and one task holding it; a snapshot of the pod head and the mirror,
relocating an unrelocated pod first; repo::apply against the current
head; the dirty mark; one Pod::write that refuses a moved pod head and
otherwise puts or removes each record under /~/at/, asserts the owner's
profile triples and writes the new head; then announce_in and
clear_dirty_in in one transaction, and the broadcast. A moved head is
retried from the snapshot, three attempts in all; swapCommit is never
retried.

commit_write routes to it when AppState.one_write_path is set. main.rs
sets that from ONE_WRITE_PATH, which stays false, so production still
runs the old path. Every test harness reads BROLLY_TEST_ONE_WRITE_PATH,
so the whole suite can run on either path. Both paths hand back the
applied batch, which is all the write answers ever read.

A pod behind its mirror is refused with a 503 until the catch-up lands
(next commit).

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

`git status --short` must show nothing else staged.

### Task 4.2: Moved heads, the refusal rule, and catch-up inside the write

**Files:**
- Modify: `adapters/atproto/src/repo.rs` (`Change`, `changes_between`, a unit test)
- Modify: `adapters/atproto/src/resync.rs` (`record_resources`)
- Modify: `server/src/record_write.rs` (catch-up, with pruning from no head; the refusal rule; `Refused::Corrupt`; the seam)
- Modify: `server/Cargo.toml` (`test-hooks` feature; the crate's dev-dependency on itself)
- Test: `server/tests/xrpc.rs`

- [ ] **Step 1: Write the failing unit test for the diff**

Append to `mod tests` in `adapters/atproto/src/repo.rs`:

```rust
    #[tokio::test]
    async fn changes_between_two_heads_are_exactly_the_keys_that_differ() {
        // Stage 4c, H10's catch-up inside a write: only the keys whose
        // record differs between the two heads, in key order.
        let (_dir, manager, user) = fixture();
        let key = SigningKey::generate();
        let (genesis_root, genesis) = create(blocks(&manager, user), DID, &key).await.unwrap();
        let first = apply(
            blocks(&manager, user),
            genesis_root,
            &key,
            vec![
                a_put("com.example.thing", "a", "kept").unwrap(),
                a_put("com.example.thing", "b", "changed").unwrap(),
                a_put("com.example.thing", "c", "removed").unwrap(),
            ],
            &genesis,
        )
        .await
        .unwrap();
        let second = apply(
            blocks(&manager, user),
            first.commit,
            &key,
            vec![
                a_put("com.example.thing", "b", "changed again").unwrap(),
                PlannedWrite::delete("com.example.thing", "c").unwrap(),
                a_put("com.example.thing", "d", "added").unwrap(),
            ],
            &first.rev,
        )
        .await
        .unwrap();
        let cid_of = |path: &str| {
            second
                .ops
                .iter()
                .find(|op| op.path == path)
                .and_then(|op| op.record_cid)
                .unwrap()
        };

        let mut store = blocks(&manager, user);
        assert_eq!(
            changes_between(&mut store, Some(first.commit), second.commit)
                .await
                .unwrap(),
            vec![
                Change::Put {
                    path: "com.example.thing/b".into(),
                    cid: cid_of("com.example.thing/b"),
                },
                Change::Remove {
                    path: "com.example.thing/c".into(),
                },
                Change::Put {
                    path: "com.example.thing/d".into(),
                    cid: cid_of("com.example.thing/d"),
                },
            ]
        );
        assert!(
            changes_between(&mut store, Some(second.commit), second.commit)
                .await
                .unwrap()
                .is_empty(),
            "a head against itself has nothing to catch up"
        );
        let everything = changes_between(&mut store, None, first.commit).await.unwrap();
        assert_eq!(everything.len(), 3, "from no head, every record");
        assert!(everything.iter().all(|c| matches!(c, Change::Put { .. })));
    }
```

Run: `cargo test -p brolly-atproto --lib changes_between > /tmp/t.log 2>&1; echo exit=$?; grep -E "^error" /tmp/t.log | head -3`
Expected: `exit=101`, `cannot find function changes_between`.

- [ ] **Step 2: The diff**

In `adapters/atproto/src/repo.rs`, after `entries`:

```rust
/// One key that differs between two heads (stage 4c, H10's catch-up).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// `to` holds `cid` at `path`, where `from` held nothing or another record.
    Put { path: String, cid: Cid },
    /// `from` held a record at `path`, and `to` holds none.
    Remove { path: String },
}

/// What changed from the repo at `from` to the repo at `to` (both head
/// commits; `None` is the empty repo), in key order.
///
/// Both MSTs' keys are walked, which reads their node blocks and no record
/// block, and the two sorted lists are merged. A catch-up then writes the
/// difference, not the repo (stage 4c, H3 step 6). The walk runs outside
/// the pod transaction.
pub async fn changes_between(
    blocks: &mut PodBlocks,
    from: Option<Cid>,
    to: Cid,
) -> Result<Vec<Change>, RepoError> {
    let old = match from {
        Some(from) => entries(blocks, from).await?,
        None => Vec::new(),
    };
    let new = entries(blocks, to).await?;
    let (mut old, mut new) = (old.into_iter().peekable(), new.into_iter().peekable());
    let mut changes = Vec::new();
    loop {
        let order = match (old.peek(), new.peek()) {
            (None, None) => break,
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some((was, _)), Some((is, _))) => was.cmp(is),
        };
        match order {
            std::cmp::Ordering::Less => {
                if let Some((path, _)) = old.next() {
                    changes.push(Change::Remove { path });
                }
            }
            std::cmp::Ordering::Greater => {
                if let Some((path, cid)) = new.next() {
                    changes.push(Change::Put { path, cid });
                }
            }
            std::cmp::Ordering::Equal => {
                if let (Some((_, was)), Some((path, cid))) = (old.next(), new.next())
                    && was != cid
                {
                    changes.push(Change::Put { path, cid });
                }
            }
        }
    }
    Ok(changes)
}
```

Run: `cargo test -p brolly-atproto --lib changes_between > /tmp/t.log 2>&1; echo exit=$?`
Expected: `exit=0`.

In `adapters/atproto/src/resync.rs` (Chunk 3 left `layout` imported and `is_record_resource` `pub(crate)`), after `reconcile`, add the listing a catch-up from no pod head prunes with:

```rust
/// Every record resource under `/~/at/` (stage 4c, H0), as
/// `(collection/rkey, resource)`: a direct member of a collection container
/// named by an NSID, carrying that lexicon's faithful marker, as
/// [`reconcile`] judges one. A member's own files there are not listed.
/// The one write sequence's catch-up from no pod head removes the ones the
/// base's MST lacks, inside its pod write.
pub fn record_resources(
    read: &impl PodRead,
    root: &str,
) -> Result<Vec<(String, String)>, StoreError> {
    let at = layout::at_container(root);
    let mut found = Vec::new();
    for container in read.members(&at)? {
        let Some(nsid) = container
            .strip_prefix(at.as_str())
            .and_then(|rest| rest.strip_suffix('/'))
        else {
            continue;
        };
        if Nsid::new(nsid.to_string()).is_err() {
            continue;
        }
        for member in read.members(&container)? {
            let Some(rkey) = member.strip_prefix(container.as_str()) else {
                continue;
            };
            if rkey.is_empty() || rkey.contains('/') {
                continue;
            }
            if is_record_resource(read, &member, nsid)? {
                found.push((format!("{nsid}/{rkey}"), member.clone()));
            }
        }
    }
    Ok(found)
}
```

Run: `cargo build -p brolly-atproto > /tmp/b.log 2>&1; echo exit=$?` (expect `exit=0`). The integration test in Step 4 covers it through the sequence.

- [ ] **Step 3: The seam the tests drive**

In `server/Cargo.toml`, before `[dependencies]`:

```toml
[features]
# `record_write::seam`, which runs a test's hook between a write's dirty mark
# and its pod write (stage 4c). Enabled only from `[dev-dependencies]`, below:
# `cfg(test)` doesn't reach integration tests, and release builds must not
# carry it.
test-hooks = []
```

At the end of `[dev-dependencies]`:

```toml
# Itself, with the seam, so its own integration tests can move a pod head
# under a write — the way brolly-store enables its test fixtures.
brolly-server = { path = ".", features = ["test-hooks"] }
```

At the end of `server/src/record_write.rs`:

```rust
/// A seam for tests (the `test-hooks` feature, which only this crate's own
/// dev-dependency on itself enables): something to run between step 5 and
/// step 6 of one member's write, standing in for a writer outside the
/// member lock. Nothing in production moves a pod head without that lock,
/// so this is the only deterministic way to make step 6 meet `HeadMoved`.
/// Keyed by member, so tests running in parallel never see each other's
/// hooks.
#[cfg(feature = "test-hooks")]
pub mod seam {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Mutex, PoisonError};

    use uuid::Uuid;

    type Hook = Box<dyn FnMut() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

    static BEFORE_POD_WRITE: Mutex<BTreeMap<Uuid, (usize, Hook)>> = Mutex::new(BTreeMap::new());

    /// Run `hook` before each of `member`'s next `times` step-6 pod writes.
    pub fn before_pod_write<F, Fut>(member: Uuid, times: usize, mut hook: F)
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let hook: Hook = Box::new(move || Box::pin(hook()));
        BEFORE_POD_WRITE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(member, (times, hook));
    }

    /// The seam itself. The map's lock is never held across the hook.
    pub(super) async fn run(member: Uuid) {
        let taken = BEFORE_POD_WRITE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&member);
        let Some((times, mut hook)) = taken else {
            return;
        };
        hook().await;
        if times > 1 {
            BEFORE_POD_WRITE
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(member, (times - 1, hook));
        }
    }
}
```

In `attempts`, between step 5's `if let Err(e) = books::mark_dirty(…) { … }` block and `// 6. One pod write.`, insert:

```rust
        #[cfg(feature = "test-hooks")]
        seam::run(user.id).await;
```

Run: `cargo build -p brolly-server --all-targets > /tmp/b.log 2>&1; echo exit=$?` — expect `exit=0`. If `Cargo.lock` changed, it is staged with this task.

- [ ] **Step 4: Write the failing integration tests**

Append to `server/tests/xrpc.rs`, after Task 4.1's tests:

```rust
/// A commit on top of alice's mirror that nobody has landed: its blocks are
/// written, and neither the pod head nor the mirror points at it. Every test
/// here starts with the pod head level with the mirror.
async fn a_commit_nobody_landed(
    h: &Harness,
    user_id: uuid::Uuid,
    writes: Vec<brolly_atproto::repo::PlannedWrite>,
) -> (
    brolly_atproto::state::RepoState,
    brolly_atproto::repo::Applied,
) {
    let base = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let key = signing_key_of(h, "alice").await;
    let blocks = brolly_atproto::blocks::PodBlocks::new(h.stores.repo_blocks(user_id).unwrap());
    let applied = brolly_atproto::repo::apply(
        blocks,
        base.root_cid.parse().unwrap(),
        &key,
        writes,
        &base.rev,
    )
    .await
    .unwrap();
    (base, applied)
}

/// Land `applied` in alice's pod alone, its records and the pod head in one
/// write, as a writer outside the member lock would.
fn land_in_the_pod_only(
    stores: &brolly_store::StoreManager,
    user_id: uuid::Uuid,
    applied: &brolly_atproto::repo::Applied,
) {
    use brolly_atproto::ingest;
    let pod = stores.pod(user_id).unwrap();
    let root = brolly_identity::routing::storage_root("alice", BASE);
    let webid = brolly_identity::webid::webid("alice", BASE);
    ingest::in_one_write(&pod, |w| {
        for op in &applied.ops {
            let (collection, rkey) = op.path.split_once('/').unwrap();
            let resource = ingest::resource_iri(&root, collection, rkey);
            match &op.record {
                Some(record) => {
                    let value = brolly_atproto::data_model::to_json(record);
                    ingest::write_resource(w, &value, &resource, &webid)?;
                }
                None => {
                    ingest::remove_resource(w, &root, &resource)?;
                }
            }
        }
        brolly_atproto::head::write(w, &applied.commit.to_string(), &applied.rev)?;
        Ok(())
    })
    .unwrap();
}

/// Move alice's mirror from `base` to `applied` and announce it as a
/// `#commit`, as the old path does before its pod copy (spec H4).
async fn advance_and_announce(
    pool: &sqlx::PgPool,
    user_id: uuid::Uuid,
    base: &brolly_atproto::state::RepoState,
    applied: &brolly_atproto::repo::Applied,
) {
    brolly_atproto::state::advance(
        pool,
        user_id,
        &base.root_cid,
        &applied.commit.to_string(),
        &applied.rev,
    )
    .await
    .unwrap();
    let did = format!("did:web:alice.{BASE}");
    let (commit_cid, prev_data) = (applied.commit.to_string(), applied.prev_data.to_string());
    let commit = brolly_atproto::firehose::NewCommit {
        did: &did,
        commit_cid: &commit_cid,
        prev_cid: Some(&base.root_cid),
        rev: &applied.rev,
        since_rev: Some(&applied.since_rev),
        prev_data: Some(&prev_data),
        ops: applied
            .ops
            .iter()
            .map(|op| brolly_atproto::firehose::NewOp {
                action: op.action,
                path: op.path.clone(),
                record_cid: op.record_cid.map(|cid| cid.to_string()),
                prev_cid: op.prev_cid.map(|cid| cid.to_string()),
            })
            .collect(),
    };
    let mut tx = pool.begin().await.unwrap();
    brolly_atproto::books::announce_in(&mut tx, user_id, &base.rev, &commit)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// A planned create of a post, for the setups above.
fn planned_post(rkey: &str, text: &str) -> brolly_atproto::repo::PlannedWrite {
    brolly_atproto::repo::PlannedWrite::create(
        "app.bsky.feed.post",
        Some(rkey),
        &post(text),
        brolly_atproto::record::Validate::Optimistic,
    )
    .unwrap()
}

/// A counter for the seam's hook to bump.
fn a_counter() -> std::sync::Arc<std::sync::atomic::AtomicUsize> {
    std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0))
}

fn count(counter: &std::sync::atomic::AtomicUsize) -> usize {
    counter.load(std::sync::atomic::Ordering::SeqCst)
}

#[tokio::test]
async fn a_pod_head_moved_under_a_write_is_retried_from_a_fresh_snapshot() {
    // H3 step 7: another writer lands a commit in the pod between this
    // write's snapshot and its pod write. Step 6 sees the head moved and
    // refuses its whole transaction; the write starts again from step 3, on
    // top of the competitor. The competitor was never announced, so step 8
    // announces with a #sync at the new head, not a #commit (H4).
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let (_, competitor) =
        a_commit_nobody_landed(&h, user_id, vec![planned_post(&tid(2), "the competitor")]).await;
    let moves = a_counter();
    {
        let (stores, moves) = (std::sync::Arc::clone(&h.stores), std::sync::Arc::clone(&moves));
        brolly_server::record_write::seam::before_pod_write(user_id, 1, move || {
            let (stores, moves, landed) = (
                std::sync::Arc::clone(&stores),
                std::sync::Arc::clone(&moves),
                competitor.clone(),
            );
            async move {
                moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                land_in_the_pod_only(&stores, user_id, &landed);
            }
        });
    }
    let before = commits(&h.db.pool).await.len();

    let mine = create(&h, &cookie, "app.bsky.feed.post", &tid(3), post("mine")).await;

    assert_eq!(count(&moves), 1);
    for (rkey, text) in [(tid(2), "the competitor"), (tid(3), "mine")] {
        assert_eq!(record_value(&h, "app.bsky.feed.post", &rkey).await["text"], text);
        assert_eq!(
            served_record(&h, &path_of("app.bsky.feed.post", &rkey)).await["text"],
            text
        );
    }
    let (cid, rev) = landed_commit(&mine);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    assert_eq!(
        commits(&h.db.pool).await.len(),
        before,
        "no #commit: the competitor was never announced"
    );
    match brolly_atproto::firehose::since(&h.db.pool, None, 100)
        .await
        .unwrap()
        .pop()
    {
        Some(brolly_atproto::firehose::Event::Sync(sync)) => {
            assert_eq!((sync.commit_cid.as_str(), sync.rev.as_str()), (cid.as_str(), rev.as_str()));
        }
        other => panic!("a #sync at the new head, got {other:?}"),
    }
}

#[tokio::test]
async fn a_head_that_keeps_moving_is_a_concurrent_write_after_three_attempts() {
    // H3 step 7: WRITE_ATTEMPTS (3) attempts in all, then 409
    // ConcurrentWrite. The head the hook left is unannounced, so the refused
    // write keeps its dirty row for the pass.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let moves = a_counter();
    {
        let (stores, moves) = (std::sync::Arc::clone(&h.stores), std::sync::Arc::clone(&moves));
        brolly_server::record_write::seam::before_pod_write(user_id, 3, move || {
            let (stores, moves) = (std::sync::Arc::clone(&stores), std::sync::Arc::clone(&moves));
            async move {
                moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let pod = stores.pod(user_id).unwrap();
                pod.write(|w| {
                    let now = brolly_atproto::head::read(&*w)?.expect("a pod head");
                    brolly_atproto::head::write(
                        w,
                        &now.root,
                        &brolly_atproto::tid::mint_after(&now.rev),
                    )
                })
                .unwrap();
            }
        });
    }
    let before = commits(&h.db.pool).await.len();

    let r = post_json(
        &h,
        "/xrpc/com.atproto.repo.createRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(2), "record": post("never lands")}),
        Some(&cookie),
    )
    .await;

    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.text());
    assert_eq!(r.json()["error"], "ConcurrentWrite");
    assert_eq!(count(&moves), 3, "three attempts, no more");
    assert_eq!(commits(&h.db.pool).await.len(), before);
    let after = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((after.root_cid, after.rev), (mirror.root_cid.clone(), mirror.rev));
    assert_eq!(
        sequence_pod_head(&h, user_id).map(|(root, _, _)| root),
        Some(mirror.root_cid),
        "only the hook moved the pod head"
    );
    let missing = pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(2)), None, &[], None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    assert!(sequence_dirty(&h, user_id).await, "something is unannounced: the row stays");
}

#[tokio::test]
async fn a_swap_commit_whose_head_moved_is_invalid_swap_and_clears_its_own_row() {
    // H3 step 7: a write naming swapCommit is never retried. Refused at step
    // 6, after its dirty mark, it leaves the pod, the head, the mirror and
    // the firehose as the competitor left them. Everything that landed was
    // announced and the pod is not behind, so it deletes its own row.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let first = create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let (head0, _) = landed_commit(&first);
    let (base, competitor) =
        a_commit_nobody_landed(&h, user_id, vec![planned_post(&tid(2), "the competitor")]).await;
    let moves = a_counter();
    {
        let (stores, pool, moves) = (
            std::sync::Arc::clone(&h.stores),
            h.db.pool.clone(),
            std::sync::Arc::clone(&moves),
        );
        let competitor = competitor.clone();
        brolly_server::record_write::seam::before_pod_write(user_id, 1, move || {
            let (stores, pool, moves, base, landed) = (
                std::sync::Arc::clone(&stores),
                pool.clone(),
                std::sync::Arc::clone(&moves),
                base.clone(),
                competitor.clone(),
            );
            async move {
                moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                land_in_the_pod_only(&stores, user_id, &landed);
                advance_and_announce(&pool, user_id, &base, &landed).await;
            }
        });
    }
    let before = commits(&h.db.pool).await.len();

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.swapCommit",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(3), "record": post("refused"),
               "commitCid": head0}),
        Some(&cookie),
    )
    .await;

    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.text());
    assert_eq!(refused.json()["error"], "InvalidSwap");
    assert_eq!(
        refused.json()["message"],
        "swapCommit did not match the current repo commit"
    );
    assert_eq!(count(&moves), 1, "never retried");
    // The competitor's books, untouched, and no dirty row.
    assert_books_settled(
        &h,
        user_id,
        &competitor.commit.to_string(),
        competitor.rev.as_str(),
    )
    .await;
    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), before + 1, "only the competitor's #commit");
    assert_eq!(
        events.last().unwrap().commit_cid,
        competitor.commit.to_string()
    );
    let missing = pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(3)), None, &[], None).await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_swap_record_is_checked_again_against_the_moved_head() {
    // H3 step 7: a write with only swapRecord goes back to step 3, and its
    // swapRecord is judged against the new base. The competitor is
    // unannounced, so the row stays for the pass.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let first = create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let first_cid = first.json()["cid"].as_str().unwrap().to_string();
    let (_, competitor) = a_commit_nobody_landed(
        &h,
        user_id,
        vec![
            brolly_atproto::repo::PlannedWrite::put(
                "app.bsky.feed.post",
                &tid(1),
                &post("the competitor"),
                brolly_atproto::repo::RecordSwap::Any,
                brolly_atproto::record::Validate::Optimistic,
            )
            .unwrap(),
        ],
    )
    .await;
    let moves = a_counter();
    {
        let (stores, moves) = (std::sync::Arc::clone(&h.stores), std::sync::Arc::clone(&moves));
        let competitor = competitor.clone();
        brolly_server::record_write::seam::before_pod_write(user_id, 1, move || {
            let (stores, moves, landed) = (
                std::sync::Arc::clone(&stores),
                std::sync::Arc::clone(&moves),
                competitor.clone(),
            );
            async move {
                moves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                land_in_the_pod_only(&stores, user_id, &landed);
            }
        });
    }

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("mine"),
               "swapRecord": first_cid}),
        Some(&cookie),
    )
    .await;

    // The first attempt's base held first_cid, so only the second attempt,
    // against the competitor, could refuse it.
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.text());
    assert_eq!(refused.json()["error"], "InvalidSwap");
    assert!(
        refused.json()["message"]
            .as_str()
            .unwrap()
            .contains("swapRecord did not hold"),
        "{}",
        refused.text()
    );
    assert_eq!(count(&moves), 1);
    assert_eq!(
        record_value(&h, "app.bsky.feed.post", &tid(1)).await["text"],
        "the competitor"
    );
    assert_eq!(
        sequence_pod_head(&h, user_id).map(|(root, _, _)| root),
        Some(competitor.commit.to_string())
    );
    assert!(sequence_dirty(&h, user_id).await, "the competitor is unannounced: the row stays");
}

#[tokio::test]
async fn concurrent_sequence_writes_chain_with_no_gap() {
    // Spec Testing, Concurrency: revs strictly increase and the firehose has
    // no gaps. The member lock makes the writes take turns; each bases on
    // the last.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    let genesis = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    let writes = (1..=8u64).map(|n| {
        post_json(
            &h,
            "/xrpc/com.atproto.repo.createRecord",
            json!({"collection": "app.bsky.feed.post", "rkey": tid(n),
                   "record": post(&format!("post {n}"))}),
            Some(&cookie),
        )
    });
    for reply in futures_util::future::join_all(writes).await {
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text());
    }

    let events = commits(&h.db.pool).await;
    assert_eq!(events.len(), 8);
    assert_eq!(events[0].since_rev.as_ref(), Some(&genesis.rev));
    for pair in events.windows(2) {
        assert_eq!(pair[1].seq, pair[0].seq + 1, "no gap in the log");
        assert!(
            pair[1].rev.as_str() > pair[0].rev.as_str(),
            "revs strictly increase"
        );
        assert_eq!(pair[1].since_rev.as_ref(), Some(&pair[0].rev));
        assert_eq!(
            pair[1].prev_cid.as_deref(),
            Some(pair[0].commit_cid.as_str())
        );
    }
    let last = events.last().unwrap();
    assert_books_settled(&h, user_id, &last.commit_cid, last.rev.as_str()).await;
}

#[tokio::test]
async fn a_pod_behind_its_mirror_is_caught_up_inside_the_next_write() {
    // H3 step 6, H10: the old path's pod copy failed after its commit was
    // announced, leaving the mirror ahead of the pod head and a dirty row.
    // The next sequence write bases on the mirror. In its one pod write it
    // lands exactly the keys between the two heads, then its own op. The
    // missed commit was announced, so this one is a #commit that follows it.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("deleted while behind")).await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(2), post("untouched")).await;
    let etag = |reply: Reply| reply.header("etag").map(str::to_string);
    let untouched = etag(
        pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(2)), None, &[], None).await,
    );
    let behind = sequence_pod_head(&h, user_id).unwrap();
    let (base, missed) = a_commit_nobody_landed(
        &h,
        user_id,
        vec![
            brolly_atproto::repo::PlannedWrite::delete("app.bsky.feed.post", &tid(1)).unwrap(),
            planned_post(&tid(3), "landed on the mirror only"),
        ],
    )
    .await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    advance_and_announce(&h.db.pool, user_id, &base, &missed).await;
    assert_eq!(sequence_pod_head(&h, user_id), Some(behind.clone()), "the setup");
    let lagging = pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(3)), None, &[], None).await;
    assert_eq!(lagging.status, StatusCode::NOT_FOUND, "the setup: the pod lags");

    let mine = create(&h, &cookie, "app.bsky.feed.post", &tid(4), post("the next write")).await;

    let removed = pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(1)), None, &[], None).await;
    assert_eq!(removed.status, StatusCode::NOT_FOUND, "the missed delete landed");
    for rkey in [tid(3), tid(4)] {
        assert_eq!(
            served_record(&h, &path_of("app.bsky.feed.post", &rkey)).await,
            record_value(&h, "app.bsky.feed.post", &rkey).await,
            "{rkey}"
        );
    }
    assert_eq!(
        etag(pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(2)), None, &[], None).await),
        untouched,
        "catch-up writes only the keys between the two heads"
    );
    let (cid, rev) = landed_commit(&mine);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    let last = commits(&h.db.pool).await.pop().unwrap();
    assert_eq!(last.commit_cid, cid, "a #commit, not a #sync");
    assert_eq!(last.since_rev.as_ref(), Some(&missed.rev));
    assert_eq!(last.prev_cid, Some(missed.commit.to_string()));
}

#[tokio::test]
async fn a_write_refused_while_the_pod_is_behind_keeps_the_dirty_row() {
    // H3 step 7: a refusal deletes the dirty row only when nothing is
    // unannounced and the pod is not behind. Here the pod is behind, so the
    // row an old-path failure left stays for the pass. The refused write
    // catches nothing up: its catch-up would have rolled back with it.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("first")).await;
    let behind = sequence_pod_head(&h, user_id).unwrap();
    let (base, missed) =
        a_commit_nobody_landed(&h, user_id, vec![planned_post(&tid(2), "on the mirror only")]).await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    advance_and_announce(&h.db.pool, user_id, &base, &missed).await;
    let before = commits(&h.db.pool).await.len();

    let refused = post_json(
        &h,
        "/xrpc/com.atproto.repo.putRecord",
        json!({"collection": "app.bsky.feed.post", "rkey": tid(1), "record": post("refused"),
               "swapRecord": "bafyreig7fderwgqduywg2x3jlygcgszsozt4xcctjkykzkdxvxdvhxrdvy"}),
        Some(&cookie),
    )
    .await;

    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.text());
    assert_eq!(refused.json()["error"], "InvalidSwap");
    assert!(sequence_dirty(&h, user_id).await, "the pod is behind: the row stays");
    assert_eq!(sequence_pod_head(&h, user_id), Some(behind));
    let mirror = brolly_atproto::state::load(&h.db.pool, user_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mirror.root_cid, missed.commit.to_string());
    assert_eq!(commits(&h.db.pool).await.len(), before);
    let lagging = pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(2)), None, &[], None).await;
    assert_eq!(lagging.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_relocated_pod_that_lost_its_head_is_rebuilt_inside_the_next_write() {
    // H10 with no pod head: the layout mark is there, brolly:root is not
    // (lose_the_pod_head). The write must not try to relocate again. It
    // catches up from the empty repo in its own pod write: every record the
    // base holds is rewritten, and a record resource the base no longer
    // holds is removed, which a diff from nothing alone would never do.
    let h = harness_with_one_write_path().await;
    let (user_id, cookie) = a_member(&h, "alice").await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(1), post("kept")).await;
    create(&h, &cookie, "app.bsky.feed.post", &tid(2), post("deleted while headless")).await;
    let (base, missed) = a_commit_nobody_landed(
        &h,
        user_id,
        vec![brolly_atproto::repo::PlannedWrite::delete("app.bsky.feed.post", &tid(2)).unwrap()],
    )
    .await;
    brolly_atproto::books::mark_dirty(&h.db.pool, user_id)
        .await
        .unwrap();
    advance_and_announce(&h.db.pool, user_id, &base, &missed).await;
    lose_the_pod_head(&h, user_id);
    assert_eq!(sequence_pod_head(&h, user_id), None, "the setup: no head");
    let stale = pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(2)), None, &[], None).await;
    assert_eq!(stale.status, StatusCode::OK, "the setup: the deleted record's resource is still there");

    let mine = create(&h, &cookie, "app.bsky.feed.post", &tid(3), post("the next write")).await;

    let removed = pod_request(&h, "GET", &path_of("app.bsky.feed.post", &tid(2)), None, &[], None).await;
    assert_eq!(removed.status, StatusCode::NOT_FOUND, "pruned: the base has no tid(2)");
    for rkey in [tid(1), tid(3)] {
        assert_eq!(
            served_record(&h, &path_of("app.bsky.feed.post", &rkey)).await,
            record_value(&h, "app.bsky.feed.post", &rkey).await,
            "{rkey}"
        );
    }
    let (cid, rev) = landed_commit(&mine);
    assert_books_settled(&h, user_id, &cid, &rev).await;
    let last = commits(&h.db.pool).await.pop().unwrap();
    assert_eq!(last.since_rev.as_ref(), Some(&missed.rev), "built on the mirror");
}
```

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- a_pod_head_moved a_head_that_keeps a_swap_commit_whose a_swap_record_is_checked concurrent_sequence_writes a_pod_behind_its_mirror a_write_refused_while a_relocated_pod_that_lost > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |test result" /tmp/t.log`
Expected: `exit=101`. `a_pod_head_moved…`, `a_head_that_keeps…` and `concurrent_sequence_writes…` pass, because Task 4.1 already retries. `a_swap_commit_whose…` fails on `no dirty row is left`, because there is no refusal rule yet. `a_pod_behind_its_mirror…` and `a_relocated_pod_that_lost…` fail on status `503` (`this repository is catching up`). The other two pass: their rows come from unannounced heads or the setup.

- [ ] **Step 5: Catch-up and the refusal rule**

In `server/src/record_write.rs`:

1. Imports: change `use brolly_atproto::repo::{self, Applied, PlannedWrite, RepoError};` to `use brolly_atproto::repo::{self, Applied, Change, PlannedWrite, RepoError};`, change `use brolly_atproto::{data_model, relocate, state};` to `use brolly_atproto::{data_model, relocate, resync, state};`, and add `use std::collections::HashSet;` after `use std::sync::Arc;`.

2. In `Refused`, replace the `Behind` variant (and its doc line) with:

```rust
    /// A block the catch-up needs could not be read: repo corruption (H10).
    /// Logged where it is found; writes get a 503 until an operator repairs it.
    Corrupt,
```

In `answer`, replace the `Refused::Behind` arm with:

```rust
        Refused::Corrupt => unavailable("this repository cannot be written until it is repaired"),
```

3. Replace `run` with:

```rust
pub(crate) async fn run(state: &AppState, user: &User, batch: Batch) -> Result<Written, Refused> {
    let serial = state.member_locks.lock(user.id).await;
    let (tell, mut committed) = tokio::sync::oneshot::channel();
    let (state, user) = (state.clone(), user.clone());
    let joined = crate::member_locks::finish_holding(serial, async move {
        let answer = attempts(&state, &user, batch, tell).await;
        if answer.is_err() {
            after_refusal(&state, &user).await;
        }
        answer
    })
    .await;
    match joined {
        Ok(answer) => answer,
        Err(failure) => match committed.try_recv() {
            Ok(written) => {
                tracing::error!(
                    error = %failure,
                    "a landed record write did not finish announcing; its dirty row stays for the recovery pass"
                );
                Ok(written)
            }
            Err(_) => {
                tracing::error!(error = %failure, "a record write's task did not finish; it may have landed");
                Err(Refused::Unfinished)
            }
        },
    }
}
```

4. In `attempts`, delete the block

```rust
        if base.current.pod_behind {
            return Err(Refused::Behind);
        }
```

change `let Prepared { applied, ops } =` to `let Prepared { applied, catch_up, ops } =`, and in the `PodPlan` literal replace `ops,` with:

```rust
            prune_except: catch_up.prune_except,
            ops: catch_up.ops.into_iter().chain(ops).collect(),
```

5. Replace `Prepared` and `prepare` with:

```rust
/// H10's catch-up, when the base came from the mirror.
#[derive(Default)]
struct CatchUp {
    /// The keys whose record differs between the pod head and the base.
    ops: Vec<PodOp>,
    /// With no pod head to diff from: every path the base holds. Step 6
    /// first removes each record resource under `/~/at/` not among them.
    prune_except: Option<HashSet<String>>,
}

/// What step 4 made: the signed commit, and the pod's half of it.
struct Prepared {
    applied: Applied,
    /// Empty unless the pod is behind.
    catch_up: CatchUp,
    /// The write's own resource changes, in op order.
    ops: Vec<PodOp>,
}

/// Step 4: load the key and run `repo::apply` against the base. Block files
/// are written here; an orphan from a lost race is harmless. `apply` checks
/// `swapRecord` and create-on-occupied against the base's MST, which step 6
/// makes sound by refusing a head that moved. The catch-up's MST walk also
/// runs here, outside the transaction (H10).
async fn prepare(
    state: &AppState,
    user: &User,
    base: &Snapshot,
    writes: Vec<PlannedWrite>,
    author: Author,
) -> Result<Prepared, Refused> {
    let root: Cid = base
        .current
        .root
        .parse()
        .map_err(|e| Refused::Internal(format!("the base root is not a CID: {e}")))?;
    let key = signing_key(state, user).await?;
    let applied = repo::apply(repo_blocks(state, user)?, root, &key, writes, &base.current.rev)
        .await
        .map_err(Refused::Repo)?;
    let ops = own_ops(&applied, author)?;
    let catch_up = if base.current.pod_behind {
        catch_up(state, user, base, root).await?
    } else {
        CatchUp::default()
    };
    Ok(Prepared {
        applied,
        catch_up,
        ops,
    })
}

/// H10's catch-up as step 6's first ops: every key whose record differs
/// between the pod head and the base (the mirror), read now. With no pod
/// head (the mark without `brolly:root`), that is every key the base holds,
/// and step 6 also prunes what the base lacks. Only the old path's failed
/// pod copy leaves a pod behind; after Rollout 7 this goes with it. No
/// canonical triples: catch-up is resync's write, not the member's.
async fn catch_up(
    state: &AppState,
    user: &User,
    base: &Snapshot,
    to: Cid,
) -> Result<CatchUp, Refused> {
    let corrupt = |why: String| {
        tracing::error!(user = %user.id, %why, "repo corruption: a block the catch-up needs is unreadable");
        Refused::Corrupt
    };
    let from = match &base.pod_head.0 {
        Some((root, _)) => Some(
            root.parse::<Cid>()
                .map_err(|e| corrupt(format!("the pod head's root is not a CID: {e}")))?,
        ),
        None => None,
    };
    let mut blocks = repo_blocks(state, user)?;
    let changes = repo::changes_between(&mut blocks, from, to)
        .await
        .map_err(|e| corrupt(e.to_string()))?;
    // From nothing, every change is a put: the base's whole key set.
    let prune_except = from.is_none().then(|| {
        changes
            .iter()
            .filter_map(|change| match change {
                Change::Put { path, .. } => Some(path.clone()),
                Change::Remove { .. } => None,
            })
            .collect::<HashSet<_>>()
    });
    let mut ops = Vec::with_capacity(changes.len());
    for change in changes {
        ops.push(match change {
            Change::Put { path, cid } => PodOp::Put {
                value: repo::record_at(&mut blocks, cid)
                    .await
                    .map_err(|e| corrupt(format!("{path}: {e}")))?,
                path,
                canonical: false,
            },
            Change::Remove { path } => PodOp::Remove { path },
        });
    }
    Ok(CatchUp { ops, prune_except })
}
```

6. After `announced`, add the refusal rule:

```rust
/// H3 step 7's rule for the dirty row after a refusal: delete it only when
/// nothing is unannounced (`announced_rev` is the current head's rev) and
/// nothing is missing from the pod (the pod head is not behind the mirror).
/// Otherwise the row stays for the recovery pass.
///
/// Read fresh, under the lock, not from the last snapshot: a refused step 6
/// rolled back its catch-up, so a pod that was behind still is, and a head
/// another writer moved is what counts. The rule holds whoever marked the
/// row, this write or an earlier failure, by the same reasoning the pass
/// uses.
async fn after_refusal(state: &AppState, user: &User) {
    let pod_head = match state
        .stores
        .pod(user.id)
        .and_then(|pod| pod.read(|r| head::read(r)))
    {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(error = %e, user = %user.id, "a refused write could not read its pod head; its dirty row stays");
            return;
        }
    };
    let mirror = match state::load(&state.pool, user.id).await {
        Ok(Some(mirror)) => mirror,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(error = %e, user = %user.id, "a refused write could not read its mirror; its dirty row stays");
            return;
        }
    };
    let current = head::current(pod_head.as_ref(), &mirror);
    if mirror.announced_rev == current.rev
        && !current.pod_behind
        && let Err(e) = books::clear_dirty(&state.pool, user.id).await
    {
        tracing::warn!(error = %e, user = %user.id, "a refused write's dirty row was not deleted; the pass will");
    }
}
```

7. In `PodPlan`, change the doc for `ops` from `catch-up first (Task 4.2)` to `catch-up first`, and add, before `ops`:

```rust
    /// A catch-up from no pod head: the paths the base holds. Every record
    /// resource under `/~/at/` not among them is removed first.
    prune_except: Option<HashSet<String>>,
```

In `land_in_pod`'s closure, between the `HeadMoved` check and `for op in &plan.ops {`, insert:

```rust
        if let Some(keep) = &plan.prune_except {
            for (path, resource) in resync::record_resources(&*w, &places.root)? {
                if keep.contains(&path) {
                    continue;
                }
                if let Err(e) = ingest::remove_resource(w, &places.root, &resource) {
                    let reason = e.to_string();
                    aborted = Some(Abort::Refused(e));
                    return Err(StoreError::Invalid(reason));
                }
            }
        }
```

In Task 4.1's `attempts`, the `PodPlan` literal has no `prune_except` yet; item 4 above adds it.

- [ ] **Step 6: Run them**

Run: `DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test -p brolly-server --test xrpc -- a_pod_head_moved a_head_that_keeps a_swap_commit_whose a_swap_record_is_checked concurrent_sequence_writes a_pod_behind_its_mirror a_write_refused_while a_relocated_pod_that_lost the_sequence_lands the_owners_profile_write > /tmp/t.log 2>&1; echo exit=$?; grep -E "^test |test result" /tmp/t.log`
Expected: `exit=0`, `test result: ok. 10 passed`.

Run: `cargo test -p brolly-atproto --lib > /tmp/t3.log 2>&1; echo exit=$?` — expect `exit=0`.

- [ ] **Step 7: Checks, the full suite, commit**

Run the pre-commit checks and the full suite (House rules), with `BROLLY_TEST_ONE_WRITE_PATH` unset. Then:

```bash
git add adapters/atproto/src/repo.rs adapters/atproto/src/resync.rs server/src/record_write.rs server/Cargo.toml server/tests/xrpc.rs
git add Cargo.lock 2>/dev/null; git status --short
git commit -m "feat(atproto): the sequence retries moved heads, catches pods up, and keeps its books (4c, H3, H10)

A pod head that moved between the snapshot and the pod write sends the
write back to the snapshot, three attempts in all, then 409
ConcurrentWrite. A swapCommit write answers InvalidSwap instead, and a
swapRecord is judged again against the new base.

A refused write deletes the member's dirty row only when nothing is
unannounced and the pod is not behind its mirror, read fresh under the
lock; otherwise the row stays for the recovery pass.

A base taken from the mirror (the old path's pod copy failed) is caught
up inside the write's own transaction: repo::changes_between merges the
two heads' MST keys outside it, and only the keys that differ are written.
A relocated pod that lost its head graph is caught up from the empty repo,
first removing every record resource under /~/at/ the base lacks
(resync::record_resources). An unreadable block is repo corruption and a
503.

The tests move the pod head under a write through record_write::seam,
behind a test-hooks feature that only the crate's own dev-dependency on
itself enables.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

(`git add Cargo.lock` is a no-op when the lock did not change; `git status --short` must show only the files named.)

### Task 4.3: The whole suite on the one write path

The flip (Rollout 6) waits on "the full suite passes with it on". This task makes that true for XRPC, so plan (b) adds only Solid's half. It ends with both modes green and `ONE_WRITE_PATH` still `false`.

**Files:**
- Modify: `server/tests/xrpc.rs` (`harness_with_old_path`, if any test needs pinning)
- Modify: any other `server/tests/*.rs` whose tests are about the old path (pin its literal to `false`)
- Modify: `server/src/record_write.rs` (only if Step 2 finds a real difference)

- [ ] **Step 1: Run the whole suite on the one write path**

Run: `BROLLY_TEST_ONE_WRITE_PATH=1 DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test --workspace --no-fail-fast > /tmp/one.log 2>&1; echo exit=$?; grep -E "^test .* FAILED" /tmp/one.log | sort -u`

It takes 10–15 minutes; run it in the background. Re-run each failure alone, with the variable set, before triaging it; the house rules' known flakes apply.

- [ ] **Step 2: Triage each failure into one of three kinds**

These are the kinds a failure can be, and what to do with each:

| Kind | How to recognise it | What to do |
|---|---|---|
| **A test of the old path itself** | It asserts the old path's own mechanics. Examples: `ingest_written`'s `CopyOutcome`; the pod head written only from the commit's base; the old path's 409 when the pod head is ahead of the mirror (SPEC CONFLICT 3, Task 1.2); old-path dirty-row books (Task 2.x: "its pod copy fails, the row stays"; "W0 fails, then W1 lands" as the old path; "an old-path write to a pod with no pod head writes its records and no head"). It also counts if it makes the old path fail through a hook the sequence never calls. | Pin it to the old path (below). The old path is deleted at Rollout 7, and its tests with it. |
| **Shared behaviour with a path-specific detail** | Both paths are right, but the spec gives them different books. Example: after a lost announcement, the next old-path write keeps the row, while the next sequence write announces a `#sync` and clears it (H4). | Keep the default harness. Branch the one expectation on `brolly_test_support::one_write_path()`, with a comment citing the spec section that makes them differ. |
| **A real difference** | An XRPC status, error name, message or body that differs between the paths, or a record, head, mirror or firehose state that H3/H4 says should be the same. | Fix `record_write.rs`, not the test. H8 keeps XRPC unchanged. Add a test with `harness_with_one_write_path()` that fails before the fix. |

From reading the tree at `2477359` (before Chunks 1–3), **no pre-existing `xrpc.rs` test is expected to fail**. In detail:
- Every write test asserts XRPC answers, firehose rows or pod contents, and the sequence keeps all of those.
- The firehose-gate tests (`an_event_committed_during_the_backfill…`, `a_subscriber_without_a_cursor…`, `a_second_processs_writes…`, `a_subscriber_slower…`) block the same `INSERT INTO atproto_firehose`, now in step 8.
- `two_concurrent_put_records_both_land` and the racing tests serialise on the lock either way.
- `a_stale_swap_commit_refuses_invalid_swap` relocates first on both paths (Chunk 3), then answers `InvalidSwap` with the same message.
- The quota and auxiliary-rkey refusals happen before routing.
- The resync tests build their states by hand and never write over XRPC afterwards.

These Chunk 1–2 tests in `server/tests/xrpc.rs` fail by design on the one write path. Each drives an old-path failure, or the old path's own books, through an XRPC write. Pin every one of them to the old path:

| Test | From | Why the sequence differs (correctly) |
|---|---|---|
| `a_pod_head_ahead_of_the_mirror_refuses_old_path_writes_until_the_mirror_catches_up` | Task 1.2 (pass-driven since Task 2.4 Step 2b) | The sequence bases on the pod head and lands; there is no 409 to pin (H1, SPEC CONFLICT 3). |
| `a_pod_head_not_at_the_commits_base_stays_put_and_the_records_still_land` | Task 1.3 | The sequence catches the pod up and writes the head, rather than leaving it absent or behind (H10). |
| `a_lost_announcement_leaves_the_row_and_the_mirror_ahead` | Task 2.3 | The sequence moves the mirror inside `announce_in`'s transaction, so a refused firehose insert leaves the mirror behind, not ahead (H4). |
| `the_write_after_a_lost_announcement_announces_a_sync_and_keeps_the_row` | Task 2.3 | The sequence's `#sync` clears the row; only the old path keeps it. |
| `a_write_to_a_pod_whose_head_is_behind_copies_its_records_and_keeps_the_row` | Task 2.3 | The sequence catches up, writes the head and clears the row. |
| `the_pass_repairs_a_lost_announcement_with_one_sync` | Task 2.4 | Its setup is the old path's lost announcement (mirror ahead of what was announced); on the sequence the mirror stays behind the pod head, which is a different repair. |
| `the_pass_deletes_a_row_with_nothing_to_repair` | Task 2.4 | Its setup needs W1 to keep the row; the sequence's W1 clears it. |
| `the_pass_catches_up_after_a_pod_copy_the_store_refused` | Task 2.4 | The sequence's pod write is all or nothing: with the storage root taken, nothing lands and nothing is announced, so there is no copy to lose. |
| `the_pass_repairs_a_pod_whose_refused_write_kept_the_row` | Task 2.4 | Its first write is the old path's headless copy. The sequence catches up and clears the row instead. |

These pass unchanged on both paths, so leave them on the default harness:
- `a_write_that_lands_in_order_leaves_the_books_clean`.
- `a_write_whose_dirty_mark_fails_is_refused_before_it_commits`: the same 503 and message, refused before the pod write.
- `every_xrpc_write_moves_the_pod_head_with_the_mirror` and `repo_readers_follow_a_pod_head_ahead_of_the_mirror_and_sync_readers_do_not`.
- `the_pass_catches_up_a_pod_behind_its_mirror`, `the_pass_catches_up_an_inactive_member_too` and `the_pass_announces_a_gap_from_before_the_migration`: each sets up the failure by hand after an ordinary write.
- The other pass tests, which write nothing over XRPC.
- Chunk 3's relocation tests: both paths relocate first.

Chunk 2 may have gained pass tests since this was written. Pin any test that makes an XRPC write fail part-way, then asserts what that write left (`refuse_inserts_into` around a `create`, `take_the_storage_root`, or `lose_the_pod_head` before a write), the way the table above does. To find them all, run `grep -n "refuse_inserts_into\|take_the_storage_root\|lose_the_pod_head\|old path\|old_path\|ingest_written\|CopyOutcome\|pod copy" server/tests/*.rs`.

To pin a test in `xrpc.rs`, add beside `harness_with_one_write_path`:

```rust
/// XRPC writes through the old repo-first path, whatever the environment
/// says: tests of that path's own books, which go when it does (Rollout 7).
async fn harness_with_old_path() -> Harness {
    harness_built(None, None, false).await
}
```

and change that test's `harness().await` to `harness_with_old_path().await`. In another test file whose tests are all about the old path, change its literal's `one_write_path: brolly_test_support::one_write_path(),` to:

```rust
            // The old path's own books (stage 4c (a), Chunks 1–2): pinned,
            // and deleted with the old path at Rollout 7.
            one_write_path: false,
```

If a file mixes the two kinds, give its harness a `bool` parameter the way `harness_built` has one, rather than pinning the whole file.

- [ ] **Step 3: Both modes, green**

Run: `BROLLY_TEST_ONE_WRITE_PATH=1 DOCKER_HOST=unix:///Users/nk/.orbstack/run/docker.sock cargo test --workspace --no-fail-fast > /tmp/one.log 2>&1; echo exit=$?; grep -E "^test .* FAILED" /tmp/one.log | sort -u`
Expected: `exit=0`, no `FAILED` lines.

Run the full suite with the variable unset (House rules). Expected: `exit=0`, no `FAILED` lines.

Run: `grep -n "pub const ONE_WRITE_PATH: bool = false;" server/src/record_write.rs`
Expected: one line. The switch is still off; plan (b) flips it.

- [ ] **Step 4: Checks, commit**

Run the pre-commit checks (House rules). Stage exactly the files Step 2 changed. If Step 2 changed nothing (every failure was a flake), skip the commit. Record in the plan's report that the suite passed in both modes, with the date. Otherwise:

```bash
git add server/tests/xrpc.rs   # plus each other file Step 2 changed, by name
git status --short
git commit -m "test(atproto): the whole suite passes on both write paths (4c, Rollout 4)

BROLLY_TEST_ONE_WRITE_PATH=1 runs every test through the one sequence.
Tests of the old path's own books are pinned to it with
harness_with_old_path(), since they go when it does (Rollout 7); every
other test passes unchanged on both paths. ONE_WRITE_PATH stays false:
plan (b) routes Solid writes through the sequence and then flips it.

Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>"
git push
```

If Step 2 changed `record_write.rs`, name it in the `git add` line too and say in the commit body what differed and why it was a bug.

