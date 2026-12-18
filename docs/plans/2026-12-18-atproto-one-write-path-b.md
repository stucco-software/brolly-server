# Stage 4c (b): One Write Path, Steps 5–8 — Implementation Plan

<!-- doc-paths: skip -->
<!-- The plan names files it creates (the strict decode, the Solid record
     entry, the readiness page, its tests), so not every path it cites
     resolves until it lands. -->

> **For agentic workers:** REQUIRED: Use superpowers:subagent-driven-development (if subagents available) or superpowers:executing-plans to implement this plan. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Solid writes to records under `/~/at/` go through the same sequence as XRPC writes, so a record written by either protocol is one signed commit, one pod write and one announcement. Then turn `ONE_WRITE_PATH` on in production, delete the old repo-first path, and update the docs.

**Architecture:** Spec Rollout steps 5–8. Chunk 1 adds the strict faithful decode and record-body admission (H5) as library code. Chunk 2 adds a Solid entry to `record_write::run` and routes the four LDP write methods at record positions through it when the switch is on (H6, H8). Chunk 3 covers who may write (H7) together with what landed after the spec: one profile, media and moderation. Chunk 4 gets both switch values green and adds a readiness page that answers the flip's preconditions on production. Chunk 5 is the flip, run *after* the big deploy. Chunk 6 deletes the old path and writes the docs, gated on the flip having run in production.

**Tech Stack:** Rust 2024, axum 0.8, oxigraph 0.5 / oxrdf 0.3, atrium-repo 0.1.8, sqlx 0.8 (Postgres), tokio. No new dependencies.

**Spec:** `docs/specs/2026-12-09-atproto-one-write-path.md`. Read H5–H8 and Testing before Chunk 1; Rollout 6–8 and the 2026-12-18 amendment (A1–A7) before Chunk 4. Plan (a) (`docs/plans/2026-12-09-atproto-one-write-path-a.md`) built steps 1–4 and pinned the names this plan extends: `Batch`, `Writes`, `Author`, `Refused`, `run`, `seam`, `harness_with_one_write_path`, `harness_with_old_path`.

**Speed mode** (the operator's standing instruction): write every task's code and tests, committing locally after each task, then compile, then run. Never push; the controller deploys to test.brolly.cc and pushes only with the operator's go-ahead.

---

## SPEC CONFLICT notes (read before starting)

1. **H6's "PATCH is applied to the snapshot's graph".** `brolly_solid::patch::Patch::solve` takes a `PodWrite` (`adapters/solid/src/patch.rs:320`). **Resolution:** add `Patch::solve_on(self, graph: &[Quad], resource) -> Result<Vec<Quad>, PatchError>`, which evaluates the WHERE/deletes/inserts against an in-memory graph; `solve` becomes a wrapper that reads the graph and calls it. Task 1.3.
2. **H7's `authorize_write_in` does not exist.** LDP checks the mode its parse classifies (`patch_in`, `append_in`, `put_in`). **Resolution:** the Solid record entry runs its own WAC check before the sequence, using `brolly_authz::wac::{effective_acl, authorize}` the way `ldp::check` (`adapters/solid/src/ldp.rs:467`) does: Write for PUT, PATCH and DELETE on the record; Append (or Write) on the collection container for POST. The LDP functions are not touched. Task 2.3.
3. **H7's "canonical-triples insert into the profile document".** With one profile on (production since 2026-12-15), the owner's `profile/self` lands through `ingest::ingest_profile`, not `ingest::ingest` (`record_write.rs` `apply_op`). **Resolution:** nothing new. `own_ops` already sets `canonical` only for `Author::Owner`; the new `Author::Grantee` gets `canonical: false` under both values of `profile_sync`. Spec amendment A1. Task 3.1.
4. **Blob checks.** The sequence already runs `media::verify_writes` on each attempt (`record_write.rs:379`), and the blob index advances inside the announcement transaction. **Resolution:** a Solid write gets both for free. A `VerifyError::Refused` maps to 422 with the blob error's name in the body; `VerifyError::Internal` maps to 500. Amendment A2. Task 3.3.
5. **The flip's precondition checks can't be run from outside.** Production Postgres has no public URL. `brolly-admin` can't open member pods while the server runs, because each pod store holds its lock file. **Resolution:** an admin-only, read-only console page, `GET /admin/checks/write-path`, runs the checks inside the server. Amendment A4. Task 4.2.
6. **The five pinned pass tests** (`server/tests/xrpc.rs`, each marked "rebuild its setup by hand at Rollout 7") use `harness_with_old_path`. They pass with the switch on, because they force the old path. **Resolution:** they aren't a flip precondition; they're rebuilt as the first task of the old-path deletion. Amendment A6. Task 6.1.

## Choices this plan pins

| Question | Answer |
|---|---|
| Strict decode | `domain/src/faithful.rs`: `pub fn decode_strict(quads: &[Quad], resource: &str, collection: &str) -> Result<Value, Leftover>`, where `pub struct Leftover { pub triple: String, pub why: &'static str }`. It shares `decode`'s bounds (one entry per blank node, depth 128). The marker is filled when missing and refused when foreign *before* the call, by the caller. |
| Body admission | `adapters/atproto/src/record_body.rs`: `pub fn admit(content_type: &str, body: &[u8], resource: &str, collection: &str) -> Result<Value, BodyRefusal>`, where `BodyRefusal { Unsupported(String) /*415*/, JsonLd /*415*/, Leftover(Leftover) /*422*/, ForeignMarker(String) /*422*/, NamedGraph(String) /*422*/, Malformed(String) /*422*/ }`. JSON goes through the data model's own parse; Turtle, N-Triples, N-Quads and TriG go through `decode_strict`. |
| The Solid op | `record_write::SolidOp { method: SolidMethod, collection: String, rkey: Option<String> /*None for POST*/, slug: Option<String>, body: SolidBody, preconditions: Preconditions, agent: Author }`; `enum SolidMethod { Put, Post, Patch, Delete }`; `enum SolidBody { Value(Value), Patch(brolly_solid::patch::Patch), None }`. |
| Batches | `Writes` gains `Solid(SolidOp)`. Each attempt resolves it on that attempt's snapshot, as `Writes::Built` does: the POST name, the preconditions, and the PATCH re-applied to the snapshot's record graph (H6 concurrency). It resolves to `Vec<PlannedWrite>`, or to a refusal. |
| Authors | `Author` gains `Grantee`. `own_ops`'s `canonical` stays `author == Author::Owner && path == SELF_PATH`. |
| The Solid entry | `pub(crate) async fn solid(state, user, op) -> Result<SolidWritten, Response>`, where `SolidWritten { rkey: String, etag: String, created: bool, committed: bool }`. `committed` is false for H6's no-commit DELETE of a leftover. It maps `Refused` to H8's Solid column (Task 2.2). |
| Routing | `server/src/pod.rs` `put`, `post`, `patch` and `delete`. When `state.one_write_path` and `pod.classify(target)` is `Reserved` (PUT, PATCH, DELETE) or `Collection` with POST, the handler calls `record_write::solid` instead of `ldp::*_if`. With the switch off, the guard's 409 is unchanged. Moderation's `is_held` check in `pod.rs` runs first, as now. |
| Readiness | `server/src/admin_checks.rs`: `GET /admin/checks/write-path`, admin-only, no forms. Read-only and unconditional: it's an operator tool and changes nothing. |
| Test switch | `BROLLY_TEST_ONE_WRITE_PATH` as today. New integration tests go in `server/tests/solid_records.rs` and branch on `brolly_test_support::one_write_path()` (off: each write is a 409). |

## Chunk 1: Strict decode and record bodies (H5)

### Task 1.1: `faithful::decode_strict`

**Files:** `domain/src/faithful.rs`; tests in `domain/tests/decode_strict.rs`.

- [ ] Implement H5's shape walk from the record IRI. Allowed:
  - **the record:** one marker, an optional `rdf:type brolly:JsonObject`, and field triples;
  - **object nodes;**
  - **list cells:** exactly one `rdf:first` and exactly one `rdf:rest`;
  - **field predicates:** only under the record's collection, at most once per subject;
  - **values:** `xsd:string` or simple literals with no language tag, canonical `xsd:integer`, canonical `xsd:boolean`, blank nodes reached exactly once, `rdf:nil`, `brolly:null`.

  Every other triple is a `Leftover` naming it. `xsd:double` and `xsd:decimal` get the reason "the data model has no floats". A triple about any subject the walk never reached is a leftover too.
- [ ] Tests: every refused and accepted case in the spec's "decode, strict" list, each one also as a list item. The bounds tests (a cycle, a shared blank node, 10,000 levels) return errors, not panics.
- [ ] Commit `feat(domain): a strict faithful decode that names the first leftover (4c-b, H5)`.

### Task 1.2: Record body admission

**Files:** `adapters/atproto/src/record_body.rs` (new), `adapters/atproto/src/lib.rs`; unit tests in the file.

- [ ] Choose by media type:
  - `application/json`: the data model's parse.
  - Turtle, N-Triples, N-Quads, TriG: parse into quads. Any quad in a named graph is a `NamedGraph` refusal. Fill a missing `brolly:lexicon` marker from the collection; a marker naming another lexicon is `ForeignMarker`. Then `decode_strict`.
  - `application/ld+json`: `JsonLd` (415, pointing at `application/json`).
  - Anything else: `Unsupported`.
- [ ] The decoded value goes through the gate's admission (`data_model`), as an XRPC body does; a refusal there is `Malformed`.
- [ ] A missing `$type` is filled, as the gate does.
- [ ] Commit `feat(atproto): Solid record bodies are admitted or refused, never dropped (4c-b, H5)`.

### Task 1.3: PATCH against a snapshot

**Files:** `adapters/solid/src/patch.rs`.

- [ ] Add `Patch::solve_on(&self, graph: &[Quad], resource: &str) -> Result<Vec<Quad>, PatchError>`, which returns the resulting graph. `solve` reads the resource's graph and delegates to it, so behaviour is unchanged.
- [ ] Tests:
  - `solve_on` agrees with `solve` on the existing patch fixtures;
  - an N3 patch whose WHERE fails on the snapshot is the same `PatchError` as today.
- [ ] Commit `refactor(solid): a patch solves against a graph, not only a write (4c-b, H6)`.

## Chunk 2: The Solid entry (H6, H8)

### Task 2.1: `Writes::Solid` resolved per attempt

**Files:** `server/src/record_write.rs`.

- [ ] Add `Author::Grantee`, `SolidOp`, `SolidMethod`, `SolidBody` and `Writes::Solid`. In `attempts`, resolve a `Writes::Solid` against the attempt's snapshot as follows.
  - **Preconditions:** evaluate the op's `Preconditions` against the record resource's version and existence in the snapshot. That covers `If-Match` and `If-None-Match: *`, using the same `conditional` module as LDP (`If-Unmodified-Since` is ignored there too, R11). A failure is `Refused::Precondition` (a new variant).
  - **The POST name:**
    - the `Slug` is used when it passes the gate's key check for the collection's key type and is free in both the base MST and the pod. A non-record file at that place counts as taken.
    - Otherwise mint a TID with `tid::mint_after(base.rev)`.
    - A collection whose keys can't be minted (`literal:self`) with no usable `Slug` is `Refused::Repo(RepoError::…)`, a 422 saying to PUT `…/self`.
  - **PUT:** `PlannedWrite::Create`, or `Update` if the base MST holds the key.
  - **PATCH:** read the record's graph from the snapshot (or start from an empty graph to create), apply `solve_on`, then admit the result through Task 1.2's RDF arm.
  - **DELETE:** `PlannedWrite::Delete` when the base MST holds the key. When it doesn't, resolve to the no-commit removal (Task 2.2).
- [ ] With `HeadMoved`, the next attempt re-resolves from its own snapshot. So a PATCH is re-applied to the winner's record and never written over it.
- [ ] Commit `feat(server): a Solid record op resolves on each attempt's snapshot (4c-b, H6)`.

### Task 2.2: `record_write::solid` and H8's Solid column

**Files:** `server/src/record_write.rs`.

- [ ] `solid(state, user, op)` builds the `Batch` (author `Owner` or `Grantee`, no `swap_commit`) and calls `run`. It maps the outcome:

  | Outcome | Answer |
  |---|---|
  | Written | 201 with `Location` (POST, or a PUT that created) or 204, with the record resource's new `ETag` |
  | `Refused::Repo` (gate, key, lexicon, a blob refusal from verify) | 422, reason in the body |
  | `TooLarge` | 413 |
  | `Precondition` | 412 |
  | `Concurrent` | 409 |
  | `Relocating` / `Unreadable` / `Unrecorded` | 503 |
  | `NoStorageRoot` | 500 with `NO_STORAGE_ROOT` |
  | `Unfinished` | 500, "may have landed; GET it to check" |
  | quota | 507 |
  | `NoRepo`, `NoKey`, `Internal`, `Unrelocatable` | 500, logged once by `run` |
  | inactive member | 404, as the pod surface already answers before reaching here |

- [ ] The no-commit DELETE (H6: a leftover the base MST lacks) runs under the member lock as one `Pod::write` calling `remove_record`. It answers 204, with no commit, no event and no dirty row.
- [ ] Unit tests for the mapping table.
- [ ] Commit `feat(server): the sequence answers Solid in LDP's shape (4c-b, H8)`.

### Task 2.3: Route Solid writes at record positions

**Files:** `server/src/pod.rs`; a new private helper module `server/src/solid_records.rs` for the WAC check, the body read and the op build.

- [ ] In `put`, `post`, `patch` and `delete`: after the existing inactive-member and moderation-hold checks, when `state.one_write_path` and the target is `Reserved` (or a `Collection` with POST), do the following.
  1. **WAC (H7):**
     - Write on the record for PUT, PATCH and DELETE, whether or not the record exists;
     - Append or Write on the collection container for POST;
     - the owner always passes (ADR 0019).

     A refusal is 403, or 401 with no credential, matching `ldp::check`'s answers. A stranger therefore gets no commit, no event and no dirty row.
  2. Read the body with the existing size limit, admit it (Task 1.2), and build the `SolidOp`. The author is `Owner` when the caller is the member, otherwise `Grantee`.
  3. Call `record_write::solid`.
  4. Answer as LDP does: `Location`, `ETag`, and the usual `Link` and `WAC-Allow` headers.
- [ ] A POST with `Link rel=type` naming a container, into a collection, is a 422 (H6).
- [ ] A Solid write whose `Slug` names a container under `/~/at/` stays ordinary LDP (H6: POST `/~/at/`).
- [ ] With the switch off, nothing changes: the guard's 409.
- [ ] Commit `feat(server): Solid writes to records go through the sequence when the switch is on (4c-b, H6, H7)`.

### Task 2.4: Integration tests per method and surface

**Files:** `server/tests/solid_records.rs` (new).

- [ ] These cases, from the spec's Testing section. With the switch off, each write asserts 409 and nothing else.
  - **Writes:**
    - a PUT with a JSON body, and one with a Turtle body;
    - a POST with no `Slug`, a valid `Slug`, a taken `Slug` and an invalid `Slug`;
    - a PATCH;
    - a DELETE.
  - **After each one:**
    - XRPC `getRecord` returns the same value, or `RecordNotFound`;
    - one lexicon-shaped `#commit` with the right ops, `prevData` and `since`;
    - the exported MST holds exactly the pod's records;
    - `getLatestCommit` equals the pod head.
  - **Content types and preconditions:**
    - JSON-LD is a 415;
    - a leftover triple is a 422 naming it;
    - `If-Match` with a stale ETag is a 412;
    - `If-None-Match: *` on an existing record is a 412.
  - **DELETE of a leftover** at a record position the MST lacks: 204, no commit.
  - **XRPC writes reach the pod:** an XRPC create, update and delete each change the `/~/at/` resource (already covered in xrpc.rs; reference it, don't duplicate it).
- [ ] Commit `test(server): Solid record writes, method by method (4c-b, Testing)`.

## Chunk 3: Who may write, and what has landed since the spec (H7, A1–A3)

### Task 3.1: Grantees and the WebID

**Files:** `server/tests/solid_records.rs`.

- [ ] Tests:
  - **Write grantee:** a grantee with Write on a collection creates a record. The commit is signed by the member and announced under the member's DID.
  - **Grantee profile write:** a grantee's `app.bsky.actor.profile/self` changes the record but leaves the WebID's name and bio untouched, with `profile_sync` on and off.
  - **Append-only grantee:** POST succeeds; PUT and PATCH, to a new key or an existing one, are 403.
  - **Stranger:** 403, with no commit, no firehose event and no dirty row.
- [ ] Commit `test(server): grantees publish as the member and never reach the WebID (4c-b, H7)`.

### Task 3.2: The owner's profile over Solid with one profile on

**Files:** `server/tests/solid_records.rs`.

- [ ] Tests, with `profile_sync` on:
  - the owner's Solid PUT of `profile/self` replaces the WebID's name and bio, as an XRPC `putRecord` does (part e, P3);
  - the recovery pass after it publishes nothing more (the projection is `Unchanged`).
- [ ] Commit `test(server): the owner's Solid profile write is one profile's write (4c-b, A1)`.

### Task 3.3: Blobs and moderation

**Files:** `server/tests/solid_records.rs`.

- [ ] Tests:
  - **Media off:** a Solid JSON record with an image `blob` ref is 422 `BlobNotFound` when the blob doesn't exist.
  - **Media on, after `uploadBlob`:** the same record lands, and the blob index is advanced in the announcement transaction.
  - **Moderation on:** removing a record written over Solid deletes it in a commit, and restoring re-creates it. This is the existing `moderation::remove_post` path with `one_write_path` on.
  - **Held copy:** the held copy under `/~/moderation/held/` classifies `Open`, never `Reserved`.
- [ ] Commit `test(server): Solid records meet media's checks and moderation's hold (4c-b, A2, A3)`.

## Chunk 4: Both modes green, and readiness (Rollout 6)

### Task 4.1: The spec's changed tests, concurrency and the property test

**Files:** `server/tests/xrpc.rs`, `server/tests/solid_records.rs`.

- [ ] Stage 4b's Decision A tests (a Solid write "does not reach the repo") branch on `one_write_path()`: off, the 409; on, it does reach the repo.
- [ ] Rewrite "already deleted over Solid: the repo delete still succeeds" as "a Solid delete commits, so a later XRPC delete is a 400" (switch on). It stays as it is with the switch off.
- [ ] Concurrency:
  - a Solid PATCH and an XRPC `putRecord` racing on one rkey: the PATCH is re-applied to the winner;
  - concurrent POSTs with no `Slug` get distinct TIDs;
  - revs strictly increase, and the firehose has no gaps.
- [ ] Property test: 200 steps of seeded random interleavings of Solid and XRPC creates, PUTs, PATCHes and deletes over 3 collections and 5 keys. After every step:
  - the pod's `/~/at/` records equal the MST's;
  - the pod head is at least the mirror;
  - every commit is covered by a `#commit` or a later `#sync`.
- [ ] Commit `test(server): both surfaces interleave on one repo (4c-b, Testing)`.

### Task 4.2: The readiness page

**Files:** `server/src/admin_checks.rs` (new), `server/src/admin.rs` (route and nav link), `server/templates/admin/checks.html`; tests in `server/tests/admin.rs`.

- [ ] `GET /admin/checks/write-path`, behind `require_admin`. It reads, and writes nothing.
  - **The dirty count:** `SELECT count(*) FROM atproto_dirty_repos`, and the oldest `marked_at`.
  - **Unannounced repos:** `announced_rev < rev`.
  - **Unrelocated repos:** `relocated_at IS NULL`.
  - **Per active member,** up to 500 (more is a note, not a scan):
    - the pod head, read through one snapshot, compared with the mirror;
    - the storage root: does it exist?
    - drift: are the record keys under `/~/at/` the MST's keys? This catches records left by pre-`de645b5` copies, which only the pass's rebuild clears.
- [ ] Every row shows ok or not ok, and the page says **Ready** only when all of these hold:
  - dirty is 0;
  - nothing is unannounced;
  - nothing is unrelocated;
  - every head equals its mirror;
  - every pod has a root;
  - nothing has drifted.
- [ ] The pod reads run under `spawn_blocking`, one member at a time, holding no lock.
- [ ] Tests:
  - a ready instance says Ready;
  - each failure is reported: a dirty row, a pod head behind its mirror, a rootless pod and a stray record;
  - a non-admin gets 404, as other admin pages answer.
- [ ] Commit `feat(admin): a read-only check of the write path's flip preconditions (4c-b, Rollout 6)`.

### Task 4.3: The gate

- [ ] Run the full workspace suite in these combinations of `ONE_WRITE_PATH / PROFILE_SYNC / MEDIA_SYNC / MASTODON_TIER_1 / INSTANCE_MODERATION`, logging each to `/tmp/owp-<combo>.log`:

  | Combo | What it is |
  |---|---|
  | `0 1 0 0 0` | production today |
  | `0 1 1 1 1` | after the big deploy |
  | `1 1 1 1 1` | after this flip |
  | `1 1 0 0 0` | the flip alone |

- [ ] Triage every failure. Change a test only when it pins behaviour that this part changes on purpose.
- [ ] Commit any fixes. The switch stays `false`.

## Chunk 5: The flip (after the big deploy)

**Timing decision:** `ONE_WRITE_PATH` flips in its own deploy, after the big deploy has run in production and its own switches are on. It isn't part of the big deploy, for three reasons:
- Its preconditions have to be read on the build that's running.
- It turns on a new write surface: Solid record writes.
- If it goes wrong, it should be the only thing that changed.

Turning it back off is safe: after a revert, writes answer 409 for at most a minute, until the pass repairs the mirror (spec Rollout 1).

### Task 5.1: Preconditions, then the one-line commit

- [ ] On test.brolly.cc: `railway up` from a worktree with the switch flipped and not committed. Then check:
  - a post from bsky.app;
  - a Solid PUT with a JSON body and with a Turtle body;
  - a POST, a PATCH and a DELETE under `/~/at/app.bsky.feed.post/`;
  - each one appears on bsky.app, or disappears from it.
- [ ] On production, open `/admin/checks/write-path`. It must say **Ready**. If any row isn't ok, wait one pass (60 s) and reload; if it still isn't, stop and investigate.
- [ ] Back up the app and Postgres volumes, labelled "before ONE_WRITE_PATH".
- [ ] Commit `feat(server): one write path on (4c-b, Rollout 6)`, which sets `ONE_WRITE_PATH: bool = true`. Push only with the operator's go-ahead.
- [ ] After the deploy:
  - watch the logs for two passes;
  - the readiness page is still Ready;
  - the operator's live check: a post from bsky.app, and an edit from a Solid app.

### Task 5.2: Decision point for the operator: a CI leg

CI runs `cargo test --workspace` with no switch variables, so it tests every switch off. That stopped matching production when `PROFILE_SYNC` went on (2026-12-15), and the gap grows with each flip.

**Recommendation:** don't add a second leg. Change CI's one leg to production's switch values (set `BROLLY_TEST_*` in `ci.yml`), and update it in each flip commit. Keep the local combo gate before each push. Once the old path is deleted (Chunk 6), `ONE_WRITE_PATH` stops being a dimension.

- [ ] Ask the operator. If they accept, change `ci.yml`'s environment in the flip commit.

## Chunk 6: Delete the old path and write the docs (Rollout 7, 8)

**Gate:** the flip has run in production for at least 7 days, and the readiness page still says Ready.

### Task 6.1: Rebuild the five pinned pass tests

**Files:** `server/tests/xrpc.rs`.

- [ ] Rebuild each test's setup by hand so it no longer needs `harness_with_old_path`:
  - `the_pass_deletes_a_row_with_nothing_to_repair`
  - `the_pass_catches_up_after_a_pod_copy_the_store_refused`
  - `the_pass_repairs_a_pod_whose_refused_write_kept_the_row`
  - `a_sync_another_actor_already_announced_is_cleared_not_retried`
  - `a_failed_catch_up_still_announces_and_keeps_the_row`

  The setup writes the dirty row, the pod head and the mirror directly through `books`, `head` and `state`, or uses `record_write::seam` to fail a step.
- [ ] Delete the old path's own book tests, which go with it.
- [ ] Commit `test(server): the pass tests build their own setup (4c-b, Rollout 7)`.

### Task 6.2: Delete the old path

- [ ] Remove:
  - `perform_write`;
  - `ingest_written`;
  - the old path's catch-up and its dirty-mark placement;
  - `ONE_WRITE_PATH`, `AppState::one_write_path` and `brolly_test_support::one_write_path`;
  - `harness_with_old_path`;
  - every `one_write_path()` branch in the tests, keeping the on branch;
  - the AppState-literal field across the test files, swept the way the switches were added.
- [ ] `xrpc::commit_write` calls `record_write::write` unconditionally.
- [ ] Full suite in `1 1 1 1 1`, which is now `1 1 1 1` without the dimension.
- [ ] Commit `refactor(server): one write path, the only one (4c-b, Rollout 7)`.

### Task 6.3: Docs

- [ ] **Roadmap:** part c done; part d (media) and part e (one profile) noted as shipped.
- [ ] **ADR 0029:** "Records live under `/~/at/`, and the repo won once". It amends ADR 0022 for H0 and Decision H.
- [ ] **4b spec status:** Decision A is superseded by 4c.
- [ ] **The Developers page** (`server/templates/account/developers.html`), Records row:
  - records live under `/~/at/{NSID}/{rkey}`;
  - a Solid write there publishes, checked against the lexicon;
  - JSON and Turtle bodies are accepted, JSON-LD is not;
  - the rest of the pod is the member's own.
- [ ] Commit `docs: one write path, done (4c-b, Rollout 8)`.

---

**Counts:** 6 chunks, 19 tasks (1.0–1.3, 2.1–2.4, 3.1–3.3, 4.1–4.3, 5.1–5.2, 6.1–6.3). Read "Review revisions" below first; where it differs from a task above, it wins.

---

## Review revisions (2026-12-18, binding)

An independent review checked this plan against the code. Every item below was verified against the source before being accepted. Where one differs from a task above, it wins.

### Task 1.0 (new, first): the moderation removal deletes the record it held

**Files:** `server/src/moderation.rs` (≈387–409); test in `server/tests/instance_moderation.rs`.

- [ ] Between the hold write and `delete_record`, the member lock is released. An XRPC `putRecord` or, once this plan lands, a Solid PATCH can change the record in that gap, and then the version deleted isn't the version held.
- [ ] Send `delete_record`'s delete with `swapRecord` set to the held record's CID. On `InvalidSwap`, redo the hold from the current record and retry, up to `WRITE_ATTEMPTS` times. If it still fails, the action is `failed`, with the error recorded.
- [ ] Test: use `moderation::seam` to land an update between the hold and the delete. The held copy must equal the record that was deleted.
- [ ] Commit `fix(server): a moderator's removal deletes the version it held (item 3, 4c-b)`.

### R1. Quota (Task 2.3)

`run` has no quota check; only `xrpc::commit_write` calls `within_quota` (`xrpc.rs` ≈2034).

- Before `record_write::solid`, call `pod::within_quota(state, &user, body.len())` for PUT, POST and PATCH (never DELETE), and answer `quota_exceeded()` (507).
- Test: a member at quota gets 507 for a Solid PUT, and a DELETE still lands.

### R2. Routing order (Task 2.3)

`streams()` (`pod.rs:1946`) sends a JSON PUT or POST to `stream_upload` before any buffered code runs.

- The record branch goes right after `declared_over_limit` and before the streams split.
- It buffers up to the ATProto record limit, so an oversized body is a 413.
- A missing `Content-Type` is a 415.

### R3. PATCH (Tasks 1.2, 1.3, 2.1)

`solve_scoped` returns quads in the resource's named graph, and the method is `Prepared::solve(self, …)`, which consumes `self`.

- Split admission into `admit_bytes(content_type, body, resource, collection)` and `admit_graph(quads, resource, collection)`. The PATCH arm re-homes the solved quads to the default graph, then calls `admit_graph`.
- Task 1.3 adds `Prepared::solve_on(&self, graph: &[Quad], resource)`, which borrows `self`, so the same patch can be re-applied on every attempt.

### R4. The no-commit DELETE (Tasks 2.1, 2.2)

- It runs inside `attempts`, before step 5, as a `Pod::write` that compares `PodSeen::key()` with `base.pod_head`. If they differ (`HeadMoved`), it continues to the next attempt.
- It never takes the member lock again: `MemberLocks` isn't re-entrant. That replaces Task 2.2's "under the member lock as one `Pod::write`".
- Add `Outcome::RemovedUncommitted`, and handle it in `write()` and `projected()`, whose matches are exhaustive. For both, it's unreachable and an internal error.
- A DELETE of a key that is in neither the MST nor the pod is a 404.

### R5. A grantee's `profile/self` (Task 3.1; amendment A1)

With `PROFILE_SYNC` on, a grantee's `profile/self` would be overwritten by the next WebID projection.

- Decision (coordinator): while `profile_sync` is on, refuse a grantee's write to `app.bsky.actor.profile/self` with 403, "the profile is the member's".
- With `profile_sync` off, Task 3.1's behaviour stands: the record changes and the WebID doesn't.
- Test both, setting `profile_sync` explicitly in the harness rather than reading the environment.

### R6. A grantee's blobs (Task 3.3; amendment A2)

`blob::verify` cases (a) and (b) would let a grantee publish the owner's private `/~/media` uploads under the owner's name.

- Decision (coordinator): `verify_writes` gains an `author` argument. For `Author::Grantee` it accepts case (c) only: blobs already referenced by the repo.
- Test: a grantee's record naming the owner's unreferenced upload is 422 `BlobNotFound`. The owner's own record naming the same upload lands.

### R7. The readiness page (Task 4.2)

- **a.** A truncated scan is never Ready. Show "N not checked".
- **b.** Scan every `atproto_repos` row, inactive members included, in batches. No 500-row cap on what counts.
- **c.** Check `stores.pod_exists(user)` before `stores.pod()`, which would otherwise create a pod. A missing pod is a not-ok row.
- **d.** Measure drift by the pass's own rules. Ignore keys whose place isn't `Reserved` (`record_write.rs` ≈1022–1026) and files that aren't records (`resync::is_record_resource`). Count only:
  - record resources the MST lacks;
  - MST keys with a `Reserved` place that the pod lacks.
- **e.** Unannounced means `announced_rev IS NULL OR announced_rev < rev`.
- **f.** Drift gets a remedy. A "Rebuild" POST, behind CSRF and `require_admin`, marks the member dirty and drops the pod head, so the pass rebuilds the pod from the repo. The pass never clears drift while the head equals the mirror (`recovery.rs` ≈598–650). The remedy writes, so the page is no longer read-only; the GET still is.
- **Hardening:**
  - `Cache-Control: no-store`;
  - one scan at a time, so a second request waits or sees "a check is running";
  - test that an anonymous request redirects to `/login`;
  - flag records with no `$type`.

### R8. Task 3.3's media-off test

`verify_writes` runs only when `media_sync` is on (`record_write.rs:376`).

- With media off, a record naming a missing blob **lands**, as it does on XRPC today.
- With media on and no upload, it's 422 `BlobNotFound`.

### R9. Task 6.2's lists

**Keep:**
- `record_write::catch_up`, because a headless pod or a restore skew still needs it;
- `open_handle` and `HeadSource`, which the readers use (`xrpc.rs` ≈866–1359);
- `books`, the recovery pass and relocation.

**Change:**
- `commit_built` (`xrpc.rs:2315`) calls `projected` unconditionally;
- `commit_write` calls `write` unconditionally;
- the `RESERVED` 409 text no longer says records are written over XRPC for now.

### R10. Strict decode (Task 1.1)

- A field predicate is a leftover unless `nsid::predicate(collection, &key) == iri`. `nsid::split` unescapes, so `#a` and `#%61` would otherwise both decode to field `a`.
- An `xsd:integer` that doesn't fit in `i64` is a leftover, with the reason "out of range".

### R11. Minor items, each accepted

- **Preconditions:**
  - `If-Unmodified-Since` is dropped; `conditional` ignores it for every resource.
  - POST's preconditions apply to the collection container.
  - When the pod is behind its mirror, `If-None-Match: *` asks the base MST whether the record exists.
- **ETag:** `land_in_pod` reads `w.meta(resource).version` inside the transaction and returns it with `PodOutcome::Written`, so the response's `ETag` is the one the write produced.
- **Mapping table (Task 2.2):**
  - `Refused::NotARecord` is a 422;
  - `Refused::SwapCommit` is unreachable from Solid, an internal error;
  - XRPC's `answer` maps `Refused::Precondition` the same way (unreachable, internal).
- **WAC timing:** Task 2.3's check runs before the sequence. A grant revoked between that check and the commit can let one write through. This is documented as accepted, as for any LDP write today, rather than re-checked under the lock.
- **Bodies:**
  - a JSON body with duplicate keys is a 422;
  - Turtle is parsed with the record's IRI as base, so `<>` is the record.
- **Developers page (Task 6.3):** says that a Solid app attaches only uploads the member has marked for it, and that a grantee attaches only blobs already published.
- **More tests (Task 2.4, 3.1):**
  - Solid GET round-trips: a JSON PUT reads back with `$type` added, and a Turtle PUT reads back isomorphic, plus the marker and typing;
  - a grantee DELETE;
  - the owner's `profile/self` with `profile_sync` off.

### CI leg

Unchanged: Task 5.2's recommendation stands, one leg at production's switch values. The coordinator has asked the operator.
