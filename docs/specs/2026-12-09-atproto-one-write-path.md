# Stage 4c: one write path

<!-- doc-paths: skip -->
<!-- The spec names files this part creates (the reserved-space guard, the
     record write module, the relocation, the migrations), so not every path
     it cites resolves until it lands. -->

**Status:** Drafted 2026-12-09; design agreed with the operator the same
day (Decisions A and B by the operator, the rest proposed and accepted).
Revised the same day after five adversarial reviews against the tree:
- the first review reshaped H2 (a guard plus a server-side sequence, in
  place of one hook), H3 (lock first, one snapshot, retry from it), H4
  (dirty markers resolved under the lock) and H5 (leftover triples, not
  equality), and corrected H8 against the code;
- the operator then moved records under `/~/at/` (Decision B), after the
  review showed that dotted folder names pass as NSIDs;
- the second review replaced lazy catch-up with a proactive relocation
  (H10), made the guard three-way and moved it onto the pod (H2), and
  closed a lost-announcement gap in step 8 (H4). It also had the old path
  write the pod head (Rollout 1), pinned POST naming (H6) and the literal
  rules (H5), and limited the canonical profile insert to the owner (H7);
- the third review moved "what has been announced" onto its own column
  (H4, which closes the old path's lost announcements), made the pass
  catch up any pod behind its mirror (H10), held the layout mark back to a
  complete relocation, recast H5 as a strict tree shape, settled Append
  as POST only (H7), and closed the guard's gaps (`append`, guardless
  managers, the store upgrade, `/~/at/` that already exists). Its finding
  that `faithful::decode` had no cycle or depth bound was a live crash,
  fixed ahead of this part (Rollout 0);
- the fourth review made the old path keep the same books as the new one
  (P1: its pod head moves only from its base, and it announces through
  H4's function), kept dirty rows for pods behind their mirror (P2), had
  the old path relocate before writing (P3), protected Solid data written
  at the old location after the cutover (P4), stopped failing pods from
  starving the relocation queue (P5), and settled `announced_rev` for new
  repos and old gaps (P6). Fixing its decode-cost finding (P9) turned up a
  second live crash: `encode` recursed once per array item. Both ship in
  Rollout 0;
- the fifth review split announcing from clearing the dirty row (Q1), kept
  the old path's pod copy writing records when the pod head is absent
  (Q2), had the pass relocate rather than catch up once `/~/at/` exists
  (Q3), shipped catch-up with the pass (Q4), put carried-over ACLs before
  the records (Q5), and took the cutover from the app's clock (Q8).
**Roadmap:** `docs/specs/2026-09-17-interop-roadmap.md`, stage 4's ATProto
half, part c (of a–e).
**Depends on:** ADR 0022 (the pod is the core; the repo is a projection of
it; this part amends its mapping, H0), stage 4a
(`docs/specs/2026-11-26-atproto-data-model-and-lexicons.md`: the gate),
stage 4b (`docs/specs/2026-12-01-atproto-records-as-resources.md`: records
as resources, collection ACLs, the member lock, the JSON form, resync),
ADR 0019 (the owner always has full access), stage 1's `#sync` frame
(`adapters/atproto/src/firehose.rs`).

## Problem

ADR 0022 says every write is a pod write, and the repo is its signed
projection, kept in step in the same write. After 4b, records are pod
resources, but the write path is still repo-first. It makes four separate
commits, and only an in-process lock ties them together:

1. repo blocks, as content-addressed files (`users/{uuid}/repo/`);
2. the head, by a compare-and-set on Postgres `atproto_repos`;
3. the firehose event, in its own Postgres transaction (a failure is logged);
4. the pod copy, one `Pod::write` per op (a failure is logged).

So the pod can fall behind the repo, and 4b's H7 resync is the repair.

- **Solid writes never reach the repo.** A Solid write into a collection
  lands in the pod only (4b, Decision A). It is not signed, not announced,
  invisible to XRPC reads, and overwritten by the next XRPC write to the
  same key.
- **Only XRPC is gated.** The lexicon gate guards XRPC writes only.
- **Collections collide with ordinary folders.** Collections sit directly
  under the storage root (`/~/{collection}/`), where they compete with
  ordinary Solid folders. NSID syntax accepts `www.example.com` and
  `photos.2024.summer`, and Solid apps that host websites (pushbroom,
  stuccotl) name folders exactly like that.

## Goals

1. **ATProto gets its own part of the pod.** Records live under `/~/at/`,
   and everything else in the pod stays ordinary Solid storage.
2. **One sequence for every record write, from any surface.** XRPC and
   Solid writes are the same pod write, checked by the same lexicon gate,
   and projected into a signed commit in the same transaction.
3. **The pod and the repo cannot disagree.** Records and the repo head
   commit atomically, and a projection that can't be built refuses the write.
4. **Every committed write is announced, eventually.** A crash between the
   commit and the firehose append is repaired, and never silently.
5. **Solid apps write ATProto data on ATProto's terms.** A body that is not a
   valid record is refused with a reason. Nothing is dropped or retyped
   silently.
6. **WAC decides who may write over Solid,** within what the member owns.

## Non-goals

- **Blobs** (part d). A record referencing a blob is admitted on the data
  model's check alone, as today.
- **The profile both ways** (part e). The canonical-triples insert, with
  its insert-only `foaf:name`, keeps its current behaviour, and moves into
  the transaction for owner-authored writes (H3, H7).
- **An admin "pod → repo" rebuild.** For new writes the two can't disagree.
  Old drift is resolved once, in the repo's favour (H10, Decision H).
- **Cross-account XRPC writes** (Decision F).
- **Spaces** (stage 8), and **ActivityPub's `/~/notes/`**, which is untouched.
- **Write throughput.** One member's writes stay serial, as before.

## Design

### H0. Records live under `/~/at/`

The record `at://{did}/{collection}/{rkey}` is the resource
`https://{member}.{base}/~/at/{collection}/{rkey}`. The mapping is a fixed
prefix, still total and still needing no lookup. It amends ADR 0022's
"identity function" (Decision B).

The layout:

| Path | What it is |
|---|---|
| `/~/at/` | The ATProto namespace, a container. Its listing is publicly readable, because the set of collections is public through `describeRepo` anyway. |
| `/~/at/{NSID}/` | A collection, a container, with 4b's H3 `.acl` (public read, owner write, `default`). |
| `/~/at/{NSID}/{rkey}` | A record: an RDF source, the faithful encoding. |
| `.acl` / `.meta` of any of the above | Ordinary auxiliaries. |
| Anything else under `/~/at/` | Malformed: refused (H2). |
| Everything else under `/~/` | Ordinary Solid storage, never claimed (e.g. `/~/www.example.com/`). |

`/~/at/.acl` grants the owner Read, Write and Control, and the public Read,
with `accessTo` only, so collections keep their own defaults. Whatever
first creates `/~/at/` writes it, and the relocation (H10) writes it for
existing pods — but only when `/~/at/` has no ACL. An ACL the member wrote
is never rewritten (4b's Decision E).

**Every collection gets its ACL when it is created,** whichever way: the
sequence's first record in it, a POST to `/~/at/` with an NSID `Slug`, or a
PUT of the container. The pod routes write `collection_acl` (4b's H3) beside
a new `Collection` container when it has none. Otherwise a collection made
as plain LDP falls back to `/~/at/.acl`, whose grant is `accessTo` only, and
its records would be readable by the owner alone.

**A `/~/at/` that already exists** is adopted, not cleared. Content that
fits the layout stays. Content that doesn't (a file, a non-NSID child) is
`Malformed` from then on: it is logged by the relocation, can't be
changed, and can still be deleted (H2).

Code that knows the old location and moves to the new one:
- `ingest::resource_iri`;
- `ingest::remove_resource`, which parses `{collection}/{rkey}` relative
  to a root it is given and must be given `/~/at/`;
- resync's walk of root children (`resync.rs` ≈148–188), which walks
  `/~/at/`'s children instead;
- the Developers page's Records row (`account.rs` ≈238–249);
- `brolly-admin`'s help text (`admin.rs` ≈47);
- the doc comments in `repo.rs` (≈400, 425, 2340);
- the tests' `path_of` helper (`xrpc.rs` ≈1260) and their HTTP path
  literals.

The JSON read form (`ldp::read_in`) keys on the lexicon marker, not the
path, and needs no change.

### H1. The head lives in the pod

A member's repo head (the root CID and rev of their latest signed commit)
moves into the pod, as protocol state outside the storage root: the named
graph `urn:brolly:atproto:repo`, holding

```turtle
<urn:brolly:atproto:repo> brolly:root "bafyrei…" ;
                          brolly:rev "3mx7jkbynlu22" ;
                          brolly:layout "at" .
```

(`brolly:` is `https://brolly.id/ns#`.)
- **`brolly:layout "at"`** records that H10's relocation has run for this
  pod.
- **Writing it:** the graph is written with `PodWrite`'s outside-root
  `replace_graph`, so it commits in the same Oxigraph transaction as the
  record resources.
- **The export:** it is in the export, since `account.rs`'s export writes
  every graph.

`atproto_repos` stays as a **mirror**: an index, rebuildable. It is
updated after each commit by a forward-only upsert inside H4's
transaction, never by the compare-and-set `state::advance`, which would
refuse a mirror that lags after a crash. Nothing decides a write on the
mirror.

It gains two columns that are not the head:
- **`announced_rev`**, the rev of the last `#commit` or `#sync` the
  firehose holds for this repo. Only the transaction that appends that
  event writes it, so it can't claim an announcement that didn't land.
  Two exceptions set a starting value: genesis and the migration's
  backfill (below). "Is
  anything unannounced" is `current head rev > announced_rev`, never a
  comparison against the mirror's own `rev`, which the old path moves
  *before* it announces. It is `NOT NULL`. Genesis (`state::create`) sets
  it to the genesis rev, which no event announces: a new repo's first
  `#commit` names it as `since`. The migration backfills it from each
  repo's latest `#commit` in the log, or its `rev` where the log has none,
  and inserts a dirty row wherever that leaves `announced_rev < rev`, so
  a trailing gap from before this part is announced by the pass too.
  Interior gaps (a lost `#commit` followed by announced ones) are already
  visible to consumers through each event's `since`, and heal there.
- **`relocated_at`**, set once the relocation has written the layout mark,
  and **`relocation_attempted_at`**, set on every attempt. They are how the
  pass finds pods still to relocate without opening every pod. The pod's
  `brolly:layout` stays the truth; the columns are its index.

The head lives in the pod because only there can it commit atomically with
the records (Decision A).

**The current head** is whichever of the pod head and the mirror has the
higher rev. An absent pod head counts as behind any mirror. Readers and every write's base use it (H9). A pod head behind
its mirror is only ever left by the old path's failed pod copy, and the
pass catches it up (H10). Rollout step 7 waits until none is left.

### H2. A guard on the pod, a sequence in the server

**The guard** (`store`, protocol-neutral). A trait `ReservedSpace` in
`store/src/reserved.rs` classifies a resource path into one of four
answers:

- **`Open`:** ordinary storage. This covers everything outside `/~/at/`,
  plus `/~/at/` itself and every `.acl`/`.meta` of `/~/at/`, a collection
  or a record position (an auxiliary of anything else under `/~/at/` is
  `Malformed`). _Amended 2026-12-10 (plan (a), Task 3.2's review): the
  store never reads an auxiliary as `Reserved` or `Collection`, and keeps
  the guard's `Malformed` for one, so `remove` still takes it._
- **`Collection`:** a collection container, `/~/at/{NSID}/`. Ordinary LDP
  for the container itself, but a POST to it is a record create, and
  creating it writes its ACL (H0). Naming the case here saves the pod
  routes from deriving it again.
- **`Reserved`:** a record position, `/~/at/{NSID}/{rkey}`. Only a
  projected write may change it.
- **`Malformed`:** anything else under `/~/at/`: a non-NSID child, a
  deeper path, a non-container at a collection position.

The server builds the ATProto implementation and hands it to
`StoreManager`, which gives it to every `Pod` it opens. Enforcement is in
`PodWrite`:
- `put` and `append` refuse `Reserved` with `StoreError::Reserved` and
  `Malformed` with `StoreError::Malformed`;
- `remove` refuses `Reserved` but allows `Malformed`: a delete can't create
  drift, and nothing the member owns may become undeletable;
- the projected write uses `PodWrite::put_record` / `remove_record`, which
  accept only `Reserved` paths, and `put_record` only `Content::Rdf`.

**Installing it.** `StoreManager::open` keeps its signature and installs no
guard; `with_reserved(guard)` installs one. Both binaries install the
ATProto guard: the server, and `brolly-admin`, whose resync and relocation
call `put_record`. On a pod with no guard, `put_record` and `remove_record`
refuse (`StoreError::NoGuard`), so a manager built without one can't write
records at all — it can't write them unchecked either. Test suites that
open a bare manager are unaffected unless they write records, and those go
through the server's `AppState`, which installs it.

**The store's own upgrade** (`upgrade.rs`, run inside `open_pod`) writes
through crate-private unguarded forms of `put` and `append`. It is store
code, it runs before any caller sees the pod, and it only re-records
resources that already exist in an older format, so it can't introduce a
record the repo lacks.

`server/tests/architecture.rs` gains a rule: outside the store's own
tests, only `brolly-atproto` calls `put_record` or `remove_record`.

So every existing caller (the pod routes, the internal service-file API,
Mastodon uploads, preferences' `append`) is covered without changes, and nothing reaches a record
position except through the sequence. The trait lives in `store`, ATProto
implements it, and the server wires it, which the architecture test
allows.

`ldp::put_if` and its siblings ask `Pod::classify` **before**
`Target::prepare` writes a binary's bytes, so a refused binary leaves no
orphan blob. `release_refused_bytes` also releases on the new refusals.
The pod routes send `Reserved` targets, and POSTs to a `Collection`, to the
sequence (H3). They map a `Malformed` write to 422.

**The sequence** (`server/src/record_write.rs`). One module owns every
record write, because the server is the only crate that may combine the
Solid and ATProto adapters.

Its entry point takes:
- the member;
- the acting agent, and whether it is the owner;
- a batch of ops, `Create { name: Option, value }`, `Put { name, value }`
  or `Delete { name }`, each with its collection;
- per-op preconditions: an LDP ETag, or `swapRecord`'s CID;
- an optional `swapCommit`;
- the validation mode: XRPC passes the caller's `Validate`, Solid passes
  `Optimistic`.

It returns, per op, the name, the CID, the `validationStatus` (4a's H6)
and the new ETag, plus the commit.

**What ATProto contributes:**
- the gate: `PlannedWrite`'s constructors, which run `check_record`,
  `check_key`, `check_mintable` and 4b's `.acl`/`.meta` suffix refusal
  (`repo.rs`, `check_key`);
- `repo::apply`;
- `ingest::write_resource` and `remove_resource`, which go through
  `put_record`/`remove_record`;
- a new `head` module: read the head from a `PodRead`, and write it inside a
  `PodWrite`;
- the relocation (H10), as functions that run against a pod and assume the
  caller holds the member lock. The server owns `MemberLocks`, so the
  server takes the lock; ATProto never does.

**What Solid contributes:**
- body decoding (H5) and PATCH evaluation against a `PodRead` snapshot
  (`patch::Prepared::solve` gains a read-only form);
- the WAC check and LDP preconditions as functions that take a `PodWrite`
  and a target, without writing it: `ldp::authorize_write_in` and
  `ldp::check_preconditions_in`, split out of `put_in`, `delete_in` and
  `patch_in`.

### H3. One sequence

Every record write runs this, whatever surface it arrived on:
- **XRPC:** `createRecord`, `putRecord`, `deleteRecord`, `applyWrites`, and
  `com.atproto.repo.swapRecord` / `swapCommit`, the six routes that call
  `commit_write` today. A batch is one transaction and one commit.
- **Solid:** PUT, POST, PATCH and DELETE whose target is `Reserved`, and
  POST to a collection container (H6).

1. **Resolve and precheck**, outside the lock:
   - the member is active (every repo surface's `is_active` rule);
   - WAC precheck against committed state (H7);
   - quota, as each surface checks it now.
2. **Lock.** Take the member lock (`MemberLocks`). Steps 3–8 then run in
   one spawned task holding it (`finish_holding`), as 4b settled, so a
   client disconnect cannot cancel a write part way through.
3. **Snapshot.** From one read of committed state:
   - the pod head;
   - the current head (H1), which is the **base**;
   - whether the pod has been relocated (`brolly:layout`);
   - and, for a Solid PATCH, the record's current graph.

   A pod not yet relocated gets relocated here first (H10), under the lock
   step 2 already holds (`MemberLocks` is not re-entrant, so the
   relocation never takes it itself), and then the snapshot is taken
   again.
4. **Name, body, admit, prepare.**
   - **Name.** A Solid POST picks its name now (H6): a usable `Slug`, or a
     TID minted past the base's rev. A Solid body is then decoded about the
     final IRI. XRPC creates with no rkey leave minting to `repo::apply`,
     as now; both mint under the lock.
   - **Body.** XRPC has JSON. Solid decodes its body (H5), or applies its
     PATCH to the snapshot (H6).
   - **Admit** through the gate.
   - **Prepare.** Load the key and run `repo::apply` against the base.
     Block files are written here; an orphan from a lost race is harmless,
     as now. `apply` checks `swapRecord` and create-on-occupied against the
     base MST. That is sound because step 6 verifies nothing moved.
5. **Mark dirty.** Insert `(member)` into `atproto_dirty_repos` (H4),
   idempotently. If that insert fails, the write gets a 503: Postgres is
   down, and so would the announcement be.
6. **One `Pod::write`.** Any refusal aborts the whole transaction:
   - WAC check and LDP preconditions inside the transaction (Solid);
   - **the pod head is exactly what step 3 read** (including "absent");
     otherwise `HeadMoved`;
   - H10's catch-up, when the base came from the mirror (pod head behind).
     It touches only the ops between the two heads (a diff of the two
     MSTs), not every record, so it fits one transaction;
   - put or remove each record resource; create a new collection's `.acl`,
     and `/~/at/.acl` if `/~/at/` is new;
   - for an owner-authored `app.bsky.actor.profile/self`, the
     canonical-triples insert, as `ingest::ingest` does today (H7);
   - write the new head.
7. **Refused or moved.**
   - On `HeadMoved`: a write with `swapCommit` answers `InvalidSwap`.
     Every other write, including one with only `swapRecord` (re-checked
     against the new base), goes back to step 3, for `WRITE_ATTEMPTS` (3)
     attempts in all. A write still losing then gets 409
     `ConcurrentWrite`, as now. Because the retry starts from step 3, a
     PATCH is re-applied to the new state, never written over it.
   - On any refusal: if `announced_rev` equals the current head's rev
     **and** the pod head is not behind the mirror, nothing earlier is
     unannounced or missing, so the write deletes its own dirty row.
     Otherwise it leaves the row for the pass. (A refused write's catch-up
     rolled back with it, so a pod that was behind still is.)
8. **After** (H4), still under the lock.

### H4. Announcing, and the crash window

After step 6 commits, one Postgres transaction:

1. Read the mirror row `FOR UPDATE`.
2. **If `announced_rev` equals the write's base rev,** the commit follows
   the announced history. Append its `#commit`, as now.
   **Otherwise** an earlier commit was never announced. Append one
   **`#sync`** at the new head instead (see below), so nothing is skipped
   silently.
3. Upsert the mirror to the new head (forward-only), and set
   `announced_rev` to the new rev.
4. Delete the member's `atproto_dirty_repos` row.
5. `pg_notify`, as now.

Then the in-process broadcast. `firehose::record` is refactored to append
inside a caller's transaction (`record_in(&mut Transaction, …)`), and
`record_in` is the only writer of `announced_rev`. Its current callers keep
a wrapper that opens one.

Steps 1–3 are one function, `announce_in(tx, base_rev, head) -> Commit |
Sync`, which never touches the dirty row. The new path's step 8 calls it
and deletes the row in the same transaction (step 4), because its pod
write already landed in step 6. The old path calls it too, but clears the
row separately (below).

**The old path** (until Rollout step 7) keeps its order: `state::advance`
moves the mirror's head, then it announces, then it copies into the pod.
From Rollout 2 it keeps the same books as the new path:
- it marks the member dirty before it commits;
- it announces through `announce_in` (`#commit` if `announced_rev` equals
  its base rev, `#sync` otherwise), so a second old-path write can't paper
  over a first one's lost announcement by setting `announced_rev` past
  it;
- its pod copy is one `Pod::write` that writes the ops' records and the
  pod head only if the pod head equals the commit's base. An absent or
  older pod head means the pod is already behind; the copy lands nothing,
  the head stays behind, and the pass catches it up. _Amended 2026-12-14
  (plan (a), Task 4.2's review): the copy used to land the records anyway.
  That broke what H3's catch-up relies on, that a pod holds exactly what
  its pod head's MST holds: a record created and copied while behind, then
  deleted by a copy that failed, was named by neither head, so a diff
  between them never removed it._
- after its pod copy, in its own statement, it deletes its dirty row only
  when its announcement took the `#commit` branch and its pod copy landed
  with the head. The old path announces *before* its pod copy, so clearing
  the row inside the announcement would lose the marker of a pod copy
  that then failed.

So every old-path failure, or a later write landing on top of one, leaves
the row: an announcement lost (`H.rev > announced_rev`) or a pod copy lost
(P < M).

**The recovery pass** runs every minute, and once at startup. For each
dirty member, it takes the member lock (so it can't race an in-flight
step 8), reads the pod head `P` and the mirror `M`, and takes the current
head `H` (the higher of the two):

- **`P` behind `M`** (or absent): an old-path pod copy failed, or the pod
  predates the pod head. Before Rollout 3, catch the pod up (H10's
  catch-up, against `M`'s MST, writing the pod head). From Rollout 3 on,
  **relocate** an unrelocated pod instead: relocation ends at the current
  head, so it covers catch-up, and its step 3 protects data written at the
  old location after the cutover, which catch-up's removals would not. A
  relocated pod that is behind is caught up at `/~/at/`. Then continue.
- **`H.rev > announced_rev`:** commits landed unannounced, perhaps several.
  In one transaction: upsert the mirror to `H`, append one `#sync` at `H`
  (which sets `announced_rev`), delete the row, `pg_notify`.
- **Otherwise:** nothing is unannounced. Delete the row.
- **The pod can't be opened**, or catch-up fails: leave the row, log, and
  retry on the next pass. The row's foreign key has `ON DELETE CASCADE`,
  so a deleted member's row goes with them.

The pass handles takendown and deactivated members the same way. Their
repo state is still true, and relays already ignore events for inactive
accounts.

**Cost.** The startup run handles dirty rows only, and runs after
`axum::serve` binds, so a slow pass can't fail a healthcheck. Writes that
arrive before it reaches a member are safe: the write takes the same lock,
and its step 8 compares against `announced_rev`. Relocation runs only on
the minute ticks, for at most 20 members a tick, chosen by
`relocated_at IS NULL` from the mirror (H1), oldest
`relocation_attempted_at` first (never attempted before all), so no tick
opens pods it doesn't need and pods that keep failing can't starve the
rest. Inactive members are relocated too: relocation is pod-internal and
announces nothing. Each relocation chunk and each catch-up runs its pod work in
`spawn_blocking`; a 500-resource `Pod::write` would otherwise hold a
runtime worker.

**Why `#sync`:** it is the Sync spec's reset ("re-fetch this repo from
here"). Emitted at the *current* head, never an older rev, it can't rewind
a consumer that has seen a later `#commit` (Decision I).

**Making `#sync` a logged kind.** Stage 1 defined the frame, with no row
and no emitter. This part adds:

- a migration widening `atproto_firehose`'s `kind` check to `sync`, and
  relaxing `atproto_firehose_commit_is_a_commit_check` so that a `sync` row
  carries `commit_cid` and `rev`. The frame's `blocks` are a CAR holding
  the commit block, read from `repo/` when the frame is built;
- `Event::Sync`, and the arms in `since`, `frame_event` and the listener;
- `atproto_dirty_repos (user_id uuid primary key references users on delete
  cascade, marked_at timestamptz not null)`;
- `atproto_repos.announced_rev`, `relocated_at` and
  `relocation_attempted_at` (H1);
- at Rollout 3, the cutover instant (H10 step 3), in a one-row
  `atproto_layout` table.

### H5. Solid bodies for a record

| Body | Result |
|---|---|
| `application/json` | The record JSON. Admitted, then stored as its faithful RDF encoding, not as a binary (Decision D). It reads back through 4b's JSON form unchanged. |
| Turtle, N-Triples, N-Quads, TriG | Decoded with `faithful::decode` about the resource IRI. A missing `brolly:lexicon` marker is filled from the collection's name; a marker naming another lexicon is a 422. |
| `application/ld+json` | 415, pointing at `application/json`. JSON-LD without a context drops unmapped keys during expansion, before any triple exists, so leftover detection can't see what was lost. |
| Anything else | 415. |

**What is stored is the faithful encoding of the admitted value.** No body
triple may be dropped or retyped silently (Decision C).
`faithful::decode` gains a strict form that checks the body's **shape**
as it decodes. Any triple outside the shape is a 422 naming the first one.

**Bounded, as every decode now is** (Rollout 0). The walk enters each blank
node once and nests at most 128 levels, serde_json's own limit, so no
record that arrived as JSON is deeper. A cycle, a shared blank node, a
looping `rdf:rest` or deeper nesting is an error, never a crash.

**Graphs.** A TriG or N-Quads body must put every quad in the default
graph; a quad in a named graph is a 422 naming it, not flattened in.

**The shape** is checked after the marker is filled. Starting from the
record, every node reached is exactly one of these:

- **The record** (the resource IRI): exactly one lexicon marker, at most
  `rdf:type brolly:JsonObject`, and field triples.
- **An object node** (a blank node): at most `rdf:type brolly:JsonObject`,
  and field triples. No `rdf:first` or `rdf:rest`.
- **A list cell** (a blank node): exactly one `rdf:first` and exactly one
  `rdf:rest`, whose object is another list cell or `rdf:nil`. Nothing else
  — a field on a list cell would be dropped by decode, so it is a leftover.

A **field triple** has a predicate whose lexicon part **equals the record's
collection** (encode puts every field under the record's lexicon), and
each field appears at most once on its subject. A field's object, and every
`rdf:first` object alike, is a **value**:

- a string: `xsd:string` or a simple literal, with no language tag;
- `xsd:integer` in canonical form (`-?(0|[1-9][0-9]*)`, so `"+01"` is
  refused);
- `xsd:boolean` in canonical form (`true`/`false`; `"1"` is refused, since
  decode would read it as `false`);
- a blank node, an object node or a list cell, reached here for the only
  time;
- `rdf:nil` (an empty array), or `brolly:null`.

Everything else is a leftover. That includes:
- a triple about any other subject;
- any other `rdf:type`;
- a second marker;
- a field under another lexicon;
- an IRI value, which decode would turn into a string;
- `xsd:decimal` (`5.0` would become the string `"5.0"`) and `xsd:double`,
  which would decode exactly but which the data model forbids, so the 422
  says why.

**`$type`:** the gate fills a missing one, and the stored encoding carries
it. That adds to the body and drops nothing.

### H6. Solid methods

- **PUT `/~/at/{nsid}/{rkey}`** creates or updates. The path segment is the
  rkey and must pass the gate's key check. `If-Match` and `If-None-Match`
  behave as on any resource.
- **POST `/~/at/{nsid}/`** creates a record. Its name, chosen in step 4
  under the lock, is the `Slug` if that is a valid rkey for the lexicon and
  not already taken, in the base MST or in the pod (an adopted `/~/at/`
  may hold a non-record file there, which must not be overwritten). Otherwise it is a TID minted past the
  base's rev (`tid::mint_after`) and passed to `apply` as the rkey (Decision
  E). A collection whose key type can't be minted (`literal:self`) answers
  422 to a POST without a usable `Slug`, saying to PUT `…/self`. `Location`
  is the chosen name. A POST with `Link rel=type` naming a container is a
  422: collections hold no containers.
- **POST `/~/at/`** creates a collection container. Its `Slug` must be an
  NSID, otherwise 422 (`Malformed`). Ordinary LDP, not projected.
- **PATCH** (`text/n3`, `application/sparql-update`) is applied to the
  snapshot's graph (H3 step 3), or to the empty graph to create. The result
  goes through H5's decode and leftover check like a PUT body.
- **DELETE `/~/at/{nsid}/{rkey}`** commits a delete when the base MST holds
  the record. When it doesn't (a leftover from before relocation; rare
  afterwards), it removes the resource through `remove_record` with no
  commit, so nothing becomes undeletable.
- **Containers.** PUT and DELETE on `/~/at/` or a collection container are
  ordinary LDP, not projected. Deleting an empty collection is allowed; a
  non-empty one is a 409, as now.
- **`.acl` and `.meta`** under `/~/at/` are ordinary auxiliaries, never
  projected. Read ACLs govern Solid reads only, because the signed repo is
  public (ADR 0022).

### H7. Who may write

- **Over Solid, WAC decides,** with one narrowing:
  - **Write** creates, updates and deletes records.
  - **Append** allows creating records through **POST only**, checked on
    the collection container, as `append_in` checks every POST today. PUT
    and PATCH need Write, whether or not the record exists. For PUT that is
    `put_in`'s rule today. For PATCH it narrows today's rule, under which
    an insert-only PATCH passes on Append (`patch_in` checks the mode its
    parse classifies): `authorize_write_in` requires Write for any PATCH
    to a `Reserved` path. That keeps Append's meaning independent of whether a
    grant also carries `acl:default`, which only it would carry to a
    record path. Append never changes an existing record, because an
    insert-only PATCH on a signed record would rewrite the member's
    published words.
  - A grantee's write is signed with the member's key and announced as the
    member's, because the member granted it (ADR 0022's Consequences).
- **The WebID stays the member's.** The canonical-triples insert into the
  profile document (`foaf:name`, `vcard:note`) runs only for
  owner-authored writes of `app.bsky.actor.profile/self`. A grantee with
  Write on that collection changes the Bluesky profile record, but not the
  WebID, which feeds the ActivityPub actor and the Mastodon account.
- **Over XRPC, the repo owner only, as now** (Decision F). An ATProto repo
  is written by its account, and ATProto OAuth scopes are issued for the
  caller's own repo. The owner always passes WAC (ADR 0019).

### H8. Errors

| Cause | Solid | XRPC (unchanged) |
|---|---|---|
| Gate refusal (record, key, lexicon) | 422, the reason in the body | 400 `InvalidRequest` |
| Leftover triple, foreign marker (H5) | 422 naming it | n/a |
| JSON-LD or another type (H5) | 415 | n/a |
| A `Malformed` path (H0, H2) | 422 | n/a |
| Batch, record or diff over its limit (`TooLarge`) | 413 | 413 `PayloadTooLarge` |
| Create on an occupied key | 412 (`If-None-Match: *`); a POST takes another name instead (H6) | 400 `InvalidSwap` |
| `swapRecord` / `swapCommit` mismatch | 412 (`If-Match`) | 400 `InvalidSwap` |
| Update or delete of a record the repo lacks | PUT creates it; DELETE removes without a commit (H6) | 400, as now |
| PUT or PATCH with Append only (H7) | 403 | n/a |
| `HeadMoved` three times | 409 | 409 `ConcurrentWrite` |
| Task fails after the commit | the commit's success response | `settle`'s answer, as now |
| Task fails before the commit is known | 500, "may have landed; GET it to check" | `settle`'s 500, as now |
| Relocation fails, or catch-up meets an unreadable block (H10) | 503 | 503 |
| Dirty-mark insert fails | 503 | 503 |
| Quota | 507, as now | 400, as now |
| Inactive member | 404, as now | as now |
| A Solid write to a `Reserved` path before the switch is on (Rollout 3–5) | 409, saying records are written over XRPC for now | n/a |
| `put` or `append` on a `Reserved` path from any other store caller | `StoreError::Reserved`, a 409 if it ever reaches a route. Not reachable over HTTP today: the internal file API takes `bt/` paths only, and Mastodon writes `/~/media/`. | n/a |

Every member has a repo (provisioning creates it unconditionally, ADR
0016). A pod with no repo row is an internal error, a 500, and is logged.

### H9. Readers of the head

- `getLatestCommit`, `getRepoStatus` and `listRepos` read the mirror.
  `listRepos` must, because it can't open every pod. The mirror lags only
  inside H4's window, which the pass closes.
- The `sync.*` readers (`getRepo`, `getBlocks`, `getRecord`) read the MST
  from the **mirror** too. They are what relays and AppViews hit, and
  today they touch only Postgres and block files; reading the pod head
  would open the member's pod on every call. The mirror lags the pod only
  inside H4's window, and what it names is a valid signed commit whose
  blocks exist, so a lagging answer is old, never wrong.
- The `repo.*` readers (`getRecord`, `listRecords`, `describeRepo`) read
  from the **current head** (H1): whichever of the pod head and the mirror
  has the higher rev. A client reading back its own write is the case
  that must not see the lag. One rule covers every phase of the rollout,
  with no switch check in the readers.

### H10. Relocation and catch-up

**Relocation** brings a pod to this part's layout, once. It is a resync
plus a move, run by:

- **the recovery pass,** for members with `relocated_at IS NULL`, at most 20
  a tick, from Rollout step 3 on (H4's Cost). Dormant members are
  therefore relocated too;
- **H3 step 3,** for the member being written, if the pass hasn't reached
  them yet;
- **the old path,** before it writes, for an unrelocated pod (Rollout 3 to
  7), under the lock it already holds. Otherwise its first write would
  create `/~/at/{c}/` with a default ACL, and relocation, which never
  overwrites an ACL, would lose the member's customised one;
- **`brolly-admin atproto resync`,** which from step 3 on *is* a
  relocation (below).

**The lock.** The caller holds the member lock across **every** chunk,
from the first read of the head to the layout mark. Otherwise step 2's
"remove what the MST lacks", computed from the starting head, could delete
a record an interleaved old-path write had just created. The pass takes
the lock; H3 step 3 and the old path already hold it. `brolly-admin` can't
take an in-process lock, and doesn't need one: it runs with the server
stopped, since RocksDB admits one process. Readers
mid-relocation may see a record at both locations; XRPC reads the MST and
is unaffected.

From the current head's MST:

1. **Write** every record to `/~/at/{c}/{r}` (resync's reconcile: skipped
   when it already decodes equal), creating `/~/at/` and its collections.
   ACLs come **first**, in the same `Pod::write` as the first record they
   cover; `write_resource` writes a default collection ACL whenever it
   creates a container that has none, and that default would otherwise
   win over the carried-over one. Never overwriting an ACL that exists
   (H0):
   - `/~/at/.acl`: written only if `/~/at/` has none;
   - a collection's `.acl`: if 4b's old container had a `.acl`, it is
     carried over, with every IRI that named the old container or a
     resource in it rebased onto the new location, so app grants and
     restrictions survive the move; if it had none, `collection_acl`;
   - a record's own `.acl` and `.meta`, if it had any, carried over and
     rebased the same way.
2. **Remove** every record resource under `/~/at/` that the MST lacks.
   A resource at a `Reserved` position that is not a record (no lexicon
   marker; something the member put in a `/~/at/` that predates this part)
   is left alone and logged. It stays deletable (H6's DELETE).
3. **Clear the old location:** in each root child named like an NSID,
   remove each resource that carries that NSID's lexicon marker
   (`resync.rs`'s `is_record_resource`) **and** is a copy this part made
   stale: it decodes equal to the MST's record at that key, or it was last
   modified before the cutover. The cutover is recorded once, from the app
   host's clock (the clock that stamps `modified`), at the first startup
   of Rollout 3, before serving; comparisons allow a minute's margin
   either way, keeping the resource when in doubt. A marker-carrying resource
   modified after the cutover was written there by a Solid app into what
   is by then ordinary storage; it is logged and kept. The container and
   its `.acl` go once nothing else is left in it. Other content stays.
   These paths are `Open`, so this uses plain `remove`, not
   `remove_record`.
4. **Mark:** write the pod head (the current head) and `brolly:layout
   "at"`, then set `relocated_at` in the mirror. Every attempt sets
   `relocation_attempted_at` first, whether or not it completes. An
   attempt that finds the mark already in the pod only sets
   `relocated_at`, which covers a crash between the pod mark and the
   Postgres update.

Relocation does not reuse resync's refusal of inactive members
(`resync.rs`, `ResyncError::Inactive`); it relocates every pod, or Rollout
7's query never passes.

Steps 1–3 are idempotent, so they run in chunks of at most 500 resources
per `Pod::write`, to bound each transaction. Step 4 runs only after every
chunk has succeeded. **Any failure** (an unreadable MST block, a refused or
failed write, a store error) stops the relocation before step 4, unlike
resync's reconcile, which logs and continues. The next run starts over
and skips what already landed.

An **unreadable MST record block** is logged as repo corruption, and the
member's record writes get a 503 until an operator repairs it. A corrupt
repo is not one to sign new commits on.

**Only a complete relocation writes the layout mark.** Nothing else does:
- **genesis** (`provision.rs`) writes the pod head from Rollout step 1, and
  the layout mark only from step 3, when a new pod's empty `/~/at/` is
  already the layout. It sets `relocated_at` only after the mark lands;
- **resync**, before step 3, writes the records at the old location and,
  only if its reconcile reported no failure, the pod head; never the
  mark. (`reconcile` carries on past a failed write, so a head written
  regardless could claim records that never landed.) From step 3 on, resync runs a relocation,
  which ends with the mark only if it completes. Either way it takes the
  current head, never the mirror alone, so it can't move a pod head
  backwards.

A pod marked relocated while its records sat elsewhere would never be
relocated, and would keep its stale public copies forever.

**Catch-up** brings a pod head that is behind its mirror (P < M) up to it:
relocation steps 1–2 against `M`'s MST, writing records where the pod's
layout says they live (the old root children before `brolly:layout`,
`/~/at/` after), and the pod head set to `M`. Only
the old path's failed pod copy leaves a pod behind, and that marks the
member dirty (Rollout 2), so the pass finds every such pod. H3's step 6
also runs catch-up inside its own transaction when its base came from the
mirror (the MST walk is in step 4, outside the transaction). Step 6 writes
only the keys whose record differs between `P`'s MST and `M`'s, which is
sound because a pod behind its mirror either holds exactly `P`'s records
or has no `P`. Two things leave a pod behind, and each keeps that: the old
path's pod copy is one transaction that lands nothing unless `P` is at the
commit's base (H4), so a failed or refused copy leaves the pod at `P`; and
the pass's catch-up writes one record per transaction, so when any of them
fails it drops `brolly:root` and the rev and keeps the layout mark, leaving
the pod headless rather than at a `P` it no longer matches. With no `P`,
step 6 (and the pass) rewrites every record and removes the rest, and the
kept mark means nothing relocates the pod again. _Amended 2026-12-14
(plan (a), Task 4.2's review)._ A failed rebuild drops the head only when
it is older than the head being rebuilt to. A head already at it (or
past it) is kept: the records the rebuild wrote are that head's own, so it
claims nothing it didn't before. On the one write path such a head is
often ahead of the mirror (a write whose announcement failed), and until
the pass announces it, it is the only pointer to that commit; dropping it
would let the pass rebuild the pod to the mirror and prune a write its
client was told had landed. _Amended 2026-12-14 (plan (a), Chunk 4's
final review)._ After Rollout
step 7 there is no old path, and catch-up is deleted along with it. That
waits until every pod is relocated and no dirty row is left, which one
Postgres query answers: a pod behind its mirror always has a dirty row
(H3 step 7 and the old path keep it), and relocation brings any pod left
behind before Rollout 2 up to the current head.

## Data flow (after this part)

```
XRPC repo writes ──┐                         ┌── Solid writes to Reserved
                   │                         │   paths, POST to a collection
                   ▼                         ▼
            resolve · active · WAC precheck · quota
                              │
              member lock ── one spawned task ────────────────┐
                              │                               │
   snapshot (pod head, current head, layout, PATCH target)    │
   [relocate once] · name · body → ops · gate ·               │ retry from
   repo::apply (blocks, signed commit)                        │ snapshot on
                              │      dirty mark (Postgres)    │ HeadMoved
                              ▼                               │
 Pod::write { WAC · preconditions · pod head unchanged ·  ────┘
              [catch-up] · put_record/remove_record · ACLs ·
              canonical triples (owner) · new head }    ← one transaction
                              │
 Postgres { mirror FOR UPDATE → #commit, or #sync if behind ·
            mirror upsert · clear mark · notify }
                              │
                          broadcast
```

## Testing

**Unit (adapters/atproto, adapters/solid, store):**
- **the guard:** `/~/at/` is `Open` and collection containers are
  `Collection`; records are `Reserved`; `/~/at/foo/`, `/~/at/{nsid}/a/b`
  and a binary at a collection position are `Malformed`;
  `/~/www.example.com/…` and `/~/notes/…` are `Open`;
- **the guard at the store** (the routes that would reach it over HTTP
  don't exist, H8): `put` and `append` refuse `Reserved` and `Malformed`,
  and leave no orphan blob; `remove` refuses `Reserved` and allows
  `Malformed`; `put_record` accepts only `Reserved` and only RDF; with no
  guard installed, `put_record` refuses; the store upgrade still runs;
- **the layout:** `resource_iri` and `remove_resource` map to `/~/at/`;
- **the head:** the head round-trips; the current-head rule (pod ahead,
  mirror ahead, pod absent);
- **the faithful layer, bounded** (Rollout 0,
  `domain/tests/decode_bounds.rs`): an object cycle, a looping `rdf:rest`,
  a shared blank node and 10,000 levels of nesting are errors, not
  crashes; 100 levels decode; a 50,000-item array encodes and decodes in
  seconds at most in a debug build (it used to crash at ~1,500);
- **decode, strict** (H5): refused, each naming the triple: an extra
  subject, an extra `rdf:type`, a second marker, a foreign-lexicon field, a
  field given twice, an IRI value, `xsd:decimal`, `xsd:double`,
  `"1"^^xsd:boolean`, `"+01"^^xsd:integer`, a language-tagged string, a
  quad in a named graph; each
  of those as a list item too; a field on a list cell; a second `rdf:first`
  or `rdf:rest`; an `rdf:rest` to an IRI or a literal. Accepted: the
  encoding's own typing, lists, nested objects, `brolly:null`, `rdf:nil`.
  The marker is filled when missing and refused when foreign;
- **PATCH** solved against a `PodRead` snapshot.

**Integration (server/tests), per surface and method.** Each of these, made
under `/~/at/`:
- a Solid PUT, with a JSON body and with a Turtle body;
- a POST with no `Slug`, a valid `Slug`, a taken `Slug`, and an invalid
  `Slug`;
- a PATCH;
- a DELETE.

Each is followed by:
- XRPC `getRecord` returning the same value (or `RecordNotFound`);
- a lexicon-shaped `#commit` frame with the right ops, `prevData` and
  `since`;
- the repo export's MST holding exactly the pod's records;
- `getLatestCommit` agreeing with the pod head.

An XRPC create, update and delete each change the `/~/at/` resource.

**Guard and layout:**
- `/~/www.example.com/index.html` round-trips as an ordinary document;
- JSON-LD gets a 415;
- a Solid PUT to a record position before the switch is a 409;
- a collection created by POST `/~/at/` with an NSID `Slug`, and one
  created by PUT, each get the collection ACL, and their records list
  publicly;
- a pod whose `/~/at/` predates this part: its non-conforming file is
  logged, can't be overwritten, and can be deleted; its `/~/at/.acl` is
  untouched by relocation.

**WAC:**
- a grantee with Write creates a record; the commit is the member's, and
  the WebID is untouched by a grantee's profile write;
- an Append-only grantee can POST, and gets 403 for any PUT or PATCH,
  to a new key or an existing one;
- a stranger gets 403, with no commit, no firehose event, and no dirty row.

**Failure injection:**
- a refusal at step 6 leaves the pod, the head, the mirror and the firehose
  untouched, and clears its own dirty row;
- a firehose append failure after the pod commit leaves the row; the pass
  emits one `#sync` at the pod head, fixes the mirror, and clears the row;
- W1's step 8 fails, then W2 commits before the pass. W2's step 8 emits
  `#sync`, not `#commit`, and nothing is announced twice or skipped;
- the pass and an in-flight write never both announce (the lock);
- a dirty-mark insert failure refuses the write before the pod is touched;
- **the old path** (Rollout 2): its announcement fails after
  `state::advance` moved the mirror; the pass emits one `#sync` at the
  head, and `announced_rev` catches up. Its pod copy fails; the row stays,
  and the pass catches the pod up;
- **W0 fails, then W1 lands before the pass,** for each of W0's
  announcement and W0's pod copy: W1 announces `#sync`, or writes no head,
  keeps the row, and the pass repairs it; nothing is skipped silently;
- a write refused while its pod is behind keeps the dirty row;
- the old path's announcement succeeds and its pod copy fails: the row
  stays;
- an old-path write to a pod with no pod head writes its records and no
  head;
- a migration over a repo whose last announcement failed marks it dirty,
  and the pass announces it;
- a pod left behind its mirror at the flip is caught up by the pass before
  the Rollout 7 query can pass.

**Concurrency:**
- a Solid PATCH and an XRPC `putRecord` racing on one rkey: the PATCH is
  re-applied to the winner's state, never written over it;
- concurrent POSTs with no `Slug` get distinct TIDs;
- revs strictly increase and the firehose has no gaps;
- `swapCommit` and `swapRecord` keep their tests.

**Relocation:** a pod with records at 4b's location, a drifted Solid-only
record, a record deleted over XRPC after Rollout step 3, and a dotted
non-record folder. After the pass runs (with no write):
- records are at `/~/at/`;
- the drifted record and every old copy are gone, including the deleted
  record's;
- the dotted folder is untouched;
- `/~/at/` lists publicly;
- the layout is set.

Also:
- an old collection with a customised `.acl` (an app grant, a private
  collection) keeps it at the new location, rebased;
- an interrupted relocation (a crash between chunks) completes on the next
  pass, with no layout mark until it does;
- a failed chunk write stops it before the mark;
- an unreadable block stops it, and writes get a 503;
- genesis before step 3 writes no mark; resync before step 3 writes none,
  and writes no head after a failed record write;
- a marker-carrying resource written at the old location after the
  cutover is kept and logged; a record's own `.acl` moves with it;
- an old-path write to an unrelocated pod with a customised collection ACL
  relocates first, and the ACL survives; so does one relocated by the pass
  (ACL written before the first record);
- after the cutover, the pass relocates (never catches up at the old
  location) a pod that is behind, and keeps post-cutover Solid data there;
- a crash between the pod mark and `relocated_at` is finished by the next
  attempt without redoing the move;
- twenty pods that fail relocation every tick don't stop the twenty-first
  from being relocated; an inactive member's pod is relocated.

**Property test:** random interleavings of Solid and XRPC creates, puts,
patches and deletes over a few collections and keys. After every step:
- the pod's `/~/at/` records equal the MST's;
- the pod head is at least the mirror;
- every commit is covered by a `#commit`, or by a later `#sync`.

**Changed tests:**
- record IRIs come from `resource_iri`; the HTTP helpers (`path_of`,
  `xrpc.rs` ≈1260) and the path literals in `xrpc.rs` ≈6027–7068 move to
  `/~/at/`;
- 4b's Decision A tests (a Solid write that "does not reach the repo") now
  assert that it does;
- "already deleted over Solid: the repo delete still succeeds" (≈6131)
  becomes "a Solid delete commits, so the later XRPC delete is a 400";
- tests that read `atproto_repos` as the truth read the current head.

## Rollout

Trunk-based. Every step's commit is green and deployable. The new write
path ships dormant behind one switch, `ONE_WRITE_PATH: bool = false` in
`server/src/record_write.rs` (Decision G), flipped once, after both
surfaces are through it.

0. **Bound the faithful layer** (H5's bound). Two live crashes, fixed
   first, on their own:
   - `decode`: a cyclic blank-node document with a lexicon marker,
     fetched as JSON, overflowed the stack and aborted the process; a long
     list cost time quadratic in its length;
   - `encode`: an array recursed once per item, so a record with an array
     of a few thousand items (allowed in any collection without a
     lexicon) overflowed a worker's stack.
1. **The head in the pod** (H1) and the current-head rule (H9). Genesis,
   resync and the old path's pod copy (`ingest_written`) write the pod
   head. `ingest_written` becomes **one** `Pod::write` for all of a
   commit's ops plus the head, in place of one write per op, so the pod
   head can never claim ops that didn't land; it writes the head only from
   the commit's base (H4's old path). If it fails, the pod head is behind,
   which is what catch-up repairs. No layout mark yet (H10). The old
   path's `open_repo` bases writes on the **current head** from here on,
   not the mirror, so turning the switch back off later can never fork the
   repo from a pod head that is ahead. (While a step-8 failure is
   unrepaired the mirror is behind, and the old path's compare-and-set
   answers 409 until the pass fixes it. That is the expected cost of a
   revert, and it lasts at most a minute.)
2. **`#sync` as a kind, the dirty table, `announced_rev`, `record_in`,
   `announce_in`, the pass and catch-up** (H4, H10). The old path keeps
   H4's books: dirty before it commits, announced through `announce_in`,
   the head moved only from its base, the row deleted only after its pod
   copy, when everything landed in order.
3. **`/~/at/` and the guard** (H0, H2, H10's relocation), still on the old
   path:
   - the old path writes and removes under `/~/at/`;
   - the guard refuses Solid writes to record positions, so nothing drifts
     from here on. Solid record writes are off until the flip in step 6,
     and 4b's Decision A tests change here, to expect the 409;
   - the pass relocates every pod, and the old path relocates a pod before
     writing to it; genesis writes the layout mark;
   - the migration records the cutover instant (H10 step 3);
   - `atproto resync` becomes a relocation.

   This is the step that changes what deployed pods hold.
4. **The sequence** (H2, H3, and catch-up inside step 6), with XRPC
   routed through it when the switch is on.
5. **Solid writes to records** (H5, H6, H7) through the sequence when the
   switch is on. Off, they stay refused by the guard (409).
6. **Flip `ONE_WRITE_PATH`** once the full suite passes with it on.
   Before the flip, on each deployment: `SELECT count(*) FROM
   atproto_dirty_repos` is 0 after a startup run of the pass, and every
   pod's head equals its mirror. A pod left behind by the old path's copy
   before it became all or nothing (`de645b5`) may hold records neither
   head names, and only the pass's full rebuild and prune clears them; the
   sequence's catch-up diffs the two heads, which assumes the
   all-or-nothing copy. _Amended 2026-12-14 (plan (a), Chunk 4's final
   review)._
7. **Delete the old path:** repo-first `perform_write`, `ingest_written`,
   catch-up, the switch. Gated on every pod being relocated and no dirty
   row being left (one Postgres query, H10).
8. **Docs:**
   - the roadmap marks part c done and part d next, and part b's row notes
     the prefix;
   - an ADR amends ADR 0022 for `/~/at/` and Decision H;
   - 4b's spec Status says Decision A is superseded by this part;
   - the Developers page's Records row says records live under `/~/at/`,
     that Solid writes there publish (checked against the lexicon), and
     that the rest of the pod is the member's own.

Implementation can run as two plans: (a) steps 1–4, then (b) steps 5–8.
Plan (a) ends deployable with the switch still off.

## Decisions

- **A. The pod holds the head** (operator, 2026-12-09). The alternatives
  were Postgres plus a repair pass for a pod that gets ahead, and
  repo-first with rollback. Only this one makes "the same write" one
  transaction.
- **B. Records live under `/~/at/{NSID}/{rkey}`** (operator, 2026-12-09).
  It supersedes the first draft's "every `/~/{NSID}/` is a collection".
  NSID syntax accepts ordinary dotted folder names (`www.example.com`), and
  website-hosting Solid apps use those. A prefix keeps the `at://` mapping
  total and lookup-free, and leaves the rest of the pod to Solid.
- **C. Refuse, never drop or retype.** Every body triple the stored
  encoding wouldn't carry exactly is a 422 naming it. JSON-LD, whose
  losses happen before any triple exists, is a 415.
- **D. JSON bodies are records,** stored as faithful RDF, so Solid and
  ATProto apps see the same resource and the same JSON.
- **E. `Slug` is a hint.** An invalid or taken one gets a TID minted under
  the lock, as LDP treats `Slug`.
- **F. XRPC writes stay owner-only.** ATProto's account model and OAuth
  scopes assume it. Solid grants are how others publish.
- **G. One dormant switch, `ONE_WRITE_PATH`,** flipped once after both
  surfaces go through the sequence, and the old path deleted after that.
- **H. The repo wins once, at relocation.** This departs from ADR 0022's
  "the pod wins and the repo is rebuilt from it", deliberately and once.
  The pod-side drift is 4b's Decision A, which the operator accepted as
  temporary. After relocation the two can't diverge, so the ADR's rule
  holds from then on.
- **I. Unannounced commits are repaired with one `#sync` at the current
  head,** from step 8 or from the pass. It is the Sync spec's reset frame,
  and emitting it at the current head can't rewind a consumer.
- **J. Append creates, never edits, a record, and creates by POST only.**
  WAC's Append on a signed, published record would let a grantee add words
  the member didn't write. PUT and PATCH need Write, as they do on any
  resource here today, so Append means the same whatever the grant's
  `default`.
- **K. Only the owner's profile writes reach the WebID.** A grantee may
  hold Write on a collection, but never gained Write on the profile
  document.
- **L. What was announced has its own record.** `announced_rev` is written
  only by the transaction that appends the event, so "unannounced" never
  depends on a head that another path moved first. The firehose log
  itself could answer the same question, but only while it is never
  pruned.

## Amendment, 2026-12-18 (plan (b))

Plan (a) shipped steps 1–4, and three later parts landed on the sequence
before plan (b): one profile (part e), media (4d), and instance moderation
(2026-12-18). These notes bring steps 5–8 up to date. None of them changes
the design.

- **A1. The WebID.** H7's "canonical-triples insert" happens through
  `ingest::ingest_profile` while one profile is on (part e, P3; in
  production since 2026-12-15), and through `ingest::ingest` when it's off.
  Either way, it applies only to the owner's `profile/self`. A Solid
  grantee is `Author::Grantee`: their `profile/self` write changes the
  record, never the WebID (Decision K, unchanged). A projected write
  (`Author::Projection`, part e) is never read back into the WebID.
  While one profile is on, a grantee's write to `profile/self` is refused
  (403, "the profile is the member's"): the next projection from the WebID
  would overwrite it, so accepting it would be a silent loss.
- **A2. Blobs.** The sequence checks the blobs a write names on every
  attempt (4d, P7), and the blob index advances inside the announcement
  transaction. A Solid record body that names a blob gets the same check;
  H8 adds a row: a blob refusal (`BlobNotFound`, `InvalidMimeType`,
  `InvalidSize`) is a 422 on Solid, with the name in the body, and the
  usual 400 on XRPC. A grantee may attach only blobs the repo already
  references (verify's case c): the owner's own uploads, published or not,
  are the owner's to attach, so a grantee can't publish a private upload
  under the member's name.
- **A3. The hold.** Moderation's hold (`/~/moderation/held/`, ADR 0028) is
  outside `/~/at/`, so the guard classifies it `Open`. Removing a record
  is an ordinary delete commit, and restoring one is a create, both through
  `commit_write`, so they go through the sequence once the switch is on.
  Solid record writes need nothing extra.
- **A4. Checking Rollout 6's preconditions.** Production Postgres has no
  public URL, and `brolly-admin` can't open member pods while the server
  holds their locks. The checks therefore run inside the server, on an
  admin-only read-only page (`/admin/checks/write-path`): the dirty count,
  unannounced and unrelocated repos, each pod head against its mirror,
  pods with no storage root, and record keys under `/~/at/` that the MST
  lacks, or MST keys the pod lacks, both measured by the pass's own rules.
  The last one catches the pre-`de645b5` leftovers that Rollout 6's
  2026-12-14 note says only the pass's rebuild clears. Since the pass never
  clears drift while the pod head equals the mirror, the page offers a
  remedy: an admin POST that marks the member dirty and drops the pod head,
  so the pass rebuilds. A scan that stops short is never Ready.
- **A5. When to flip.** `ONE_WRITE_PATH` flips in a deploy of its own,
  after the deploy that turns on media, Mastodon Tier 1 and moderation.
  Its preconditions are read on the build that's running, it opens a new
  write surface, and if it goes wrong it should be the only thing that
  changed.
- **A6. Rollout 7's pinned tests.** Five recovery-pass tests in
  `server/tests/xrpc.rs` build their setup through `harness_with_old_path`.
  They pass with the switch on, so they aren't a flip precondition. They
  are rebuilt by hand as the first task of step 7.
- **A7. Step 7's gate** adds a soak time: the flip has run in production
  for at least 7 days and the readiness page still says Ready.
