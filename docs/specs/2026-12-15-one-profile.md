# Stage 4c (e): one profile

<!-- doc-paths: skip -->
<!-- The spec names files this part creates (the profile sync module, the
     pending table's migration), so not every path it cites resolves until
     it lands. -->

**Status:** Drafted 2026-12-15. The operator agreed the design the same day:
- Decision A: name and bio now, avatar and banner with part (d);
- Decision B: the full bio in Brolly, a shortened copy on Bluesky;
- the rest was proposed and accepted.

Revised the same day after an adversarial review against the tree:
- Brolly's copy to Bluesky never comes back into the WebID (P2, C1);
- the write path builds the record under its own lock (P2, C2);
- a Bluesky write that only re-sends the old value leaves the WebID alone
  (P3, step 2a);
- the pass's repair applies the Bluesky edits a lost pod copy skipped (P3);
- the heal is honest about what it guesses (P6);
- the pending bookkeeping is marked before the write and cleared only if
  unchanged (P4);
- the ActivityPub `Update` moved to the federation stage, where it can have
  an effect (Decision F, revised).

## The promise

The dashboard tells every member:

> This is stored in your pod and asserted onto `…/profile#me`, the same
> node every protocol reads, so it is what people see on Solid,
> ActivityPub and Bluesky alike.

On 2026-12-15 that was not true. The test account `yves` had edited its
profile in the Bluesky app, and the WebID then held
`vcard:note "Test test test" , "Just a test clown"`. The dashboard showed
whichever value the store's index returned first, and Bluesky showed the
other. A dashboard edit never reaches Bluesky at all.

## What breaks today

1. **Bluesky → WebID inserts, never replaces.** `ingest::ingest` asserts
   the canonical triples with `w.insert`
   (`adapters/atproto/src/ingest.rs:156-162`). Each owner-authored write of
   `app.bsky.actor.profile/self` therefore adds a `foaf:name` and a
   `vcard:note` beside the old ones. `profile::read` takes the first
   literal in index order (`adapters/solid/src/profile.rs:118-131`).

   Only two places call it:
   - the old path's pod copy (`server/src/xrpc.rs`, `ingest_written`);
   - the sequence's step 6, for `PodOp::Put { canonical: true }`, which
     `own_ops` sets only for the owner writing `profile/self`.

   Catch-up, resync and relocation write records without the canonical
   step.
2. **WebID → Bluesky does not exist.** Three writers change the WebID's
   name and bio:
   - the dashboard (`server/src/account.rs`);
   - the Mastodon API's `update_credentials` (`server/src/mastodon_api.rs`);
   - Solid `PUT`/`PATCH /profile` (`server/src/profile.rs`).

   None of them writes the record the AppView shows. None of them takes
   the member lock.

## Goals

1. **One profile.** The WebID's `foaf:name` and `vcard:note` are the
   profile (ADR 0022: the pod is truth). The Bluesky record's `displayName`
   and `description` are a projection of them, kept equal by the server.
   ActivityPub and the Mastodon API already read the WebID.
2. **Every edit reaches every protocol**, whichever surface it was made
   on: the dashboard, the Mastodon API, a Solid app or a Bluesky app.
3. **Brolly never cuts down what a member wrote.**
   - A long bio stays whole in the pod.
   - The Bluesky-only fields of the record survive every Brolly-side edit:
     `avatar`, `banner`, `pinnedPost`, `labels`, `pronouns`, `website`,
     `links`, `joinedViaStarterPack`, `createdAt`, and anything else
     present.
   - If a member edits the shortened copy in a Bluesky app, that edit is
     theirs and replaces the full bio, "…" included.
4. **Profiles that have already drifted are healed once**, by a rule that
   names where it has to guess (P6).

## Non-goals

- **Avatar and banner** (Decision A). Bluesky's are blobs, which are
  part (d).
- **Other Bluesky fields.** They stay Bluesky-only and are kept as they are.
- **Grantee writes.** No grantee write path exists yet: `Author` has only
  `Owner`, and Solid writes under `/~/at/` answer 409. When plan (b) adds
  one, a grantee's write of `profile/self` must not reach the WebID
  (Decision K of stage 4c) and must mark the member pending (P4). Then the
  pass republishes the WebID's values over it.
- **The ActivityPub `Update`** (Decision F, revised). Remote delivery is
  off (`FEDERATION_ENABLED = false`). Local followers read the actor live
  through `profile::read`, so an `Update` changes nothing today. It belongs
  to the federation stage, as a requirement recorded here.

## Design

### P1. The projection

`brolly_atproto::profile::project(name: &str, bio: &str) -> Projected`,
where `Projected { display_name: Option<String>, description: Option<String> }`.
It lives in the ATProto adapter, which already depends on
`unicode-segmentation`.

- A value that is empty after trimming is `None`, and the field is omitted
  from the record, as in `profile::write`.
- A value within the lexicon's limits is passed through, trimmed:
  `displayName` 64 graphemes and 640 bytes, `description` 256 graphemes and
  2560 bytes (`vendor/lexicons/app/bsky/actor/profile.json`).
- A longer value is cut at a grapheme boundary, trailing whitespace is
  trimmed, and `…` (U+2026) is appended. The result fits both limits,
  ellipsis included. An emoji, a ZWJ sequence or a combining mark is never
  split.
- `project` is pure and total.

`is_projection_of(incoming: &str, full: &str, field: Field) -> bool` is true
when `incoming` equals what `project` makes of `full`. Within the limits
the projection is the identity, so the rule is exact equality.

### P2. Brolly → Bluesky: a projected write, built under the lock

**One entry, both paths.** `xrpc::commit_built(state, user, build)` is a
sibling of `commit_write` that takes a builder instead of a planned write:

```rust
struct Current<'a> { profile: &'a Profile, record: Option<&'a Value>, cid: Option<&'a str> }
type Build = fn(Current<'_>) -> Option<PlannedWrite>;
```

It takes the member lock exactly as `commit_write` does, and dispatches on
`AppState.one_write_path`. Everything below happens **under that lock**.

1. **Read the dirty row, once.**
   - When: on the old path after `relocate_first`; on the sequence before
     its first attempt. A `HeadMoved` retry would otherwise see the mark
     its own first attempt made.
   - If the member has one, answer `Deferred` with nothing written. Their
     pod may be missing a Bluesky edit whose pod copy failed, and a check
     made before the lock could miss a write that left the row a moment
     earlier.

   Steps 2–4 run on the old path once per `perform_write` attempt, and on
   the sequence once per attempt, after `snapshot`.
2. **Read the pending row's `marked_at`** as `seen` (P4), before reading the
   WebID.
3. **Read the WebID** (`profile::read`) and the current `profile/self`
   record and CID at the base (old path) or at the snapshot's head
   (sequence).
4. **Call `build`.**
   - `None` means unchanged: no commit, no dirty mark, nothing announced.
     The answer is `Unchanged`, a non-error outcome, so `run` never calls
     `after_refusal` for it.
   - `Some` continues as `commit_write` would, with the copy's canonical
     step off (below). The old path calls `build` again on each
     `perform_write` retry. The sequence calls it on each attempt, so a
     `HeadMoved` retry rebuilds from the new snapshot.

**No quota check.** The record is a copy of data the pod already holds,
and a member at quota must still have their profile published.

**Typed old-path errors.** `perform_write` and `signing_key` answer an XRPC
`Response` today (`server/src/xrpc.rs`). `commit_built` needs to tell a
permanent refusal (`InvalidRecord`) from a transient one, so the plan
refactors these to return a typed error, mapped to the same `Response` for
`commit_write`.

**The projected write never reaches the WebID.** A new author variant,
`Author::Projection`, makes `own_ops` set `canonical: false`. The old path's
`ingest_written` takes the same flag and skips the canonical step. So the
record Brolly writes is never re-read into the WebID, and a save racing a
publish can't be undone by it.

Loops can't happen by construction. A projected write doesn't touch the
WebID, and the WebID changing is the only thing that publishes.

**`profile_sync::publish(state, user) -> Result<Published, SyncError>`** is
in a new module, `server/src/profile_sync.rs`, where
`Published = Unchanged | Written | NoRepo | Deferred`:

- A member with no repo row, or with no signing key, answers `NoRepo`.
  Both are the same outcome everywhere, including the pass.
- Otherwise it calls `commit_built` with `profile_sync::build`:
  1. Start from the current record, or from
     `{"$type": "app.bsky.actor.profile"}` when there is none.
  2. Set or remove `displayName` and `description` from `project`.
  3. Keep every other field exactly as it was.
  4. Answer `None` if the result equals the current record, or if there is
     no current record and both projected fields are `None`, so a member
     with a blank profile is never given an empty record.
  5. Otherwise write it as a `putRecord` of `profile/self` with the
     current CID as `swapRecord`.
- On `Unchanged` or `Written`, it clears the pending row
  `WHERE marked_at = seen AND NOT heal` (P4). A heal row is cleared only by
  the pass, after it has healed (P6).
- On `NoRepo`, it deletes the row unconditionally, as the pass does (P4).
- On `Deferred` or an error, it marks the member pending again, so a
  failure never leaves an edit unrecorded, even if a racing publish
  cleared the caller's earlier mark.

**Callers.** These are the dashboard save, `update_credentials`, and
`PUT /profile` / `PATCH /profile`. Each one:
1. **Before its pod write, makes sure a pending row exists**
   (`ON CONFLICT DO NOTHING RETURNING marked_at`, P4).
   - A member with no repo has no Bluesky profile: no row is made, no
     publish starts, and the dashboard shows no Bluesky notice (review M4).
     `publish`'s own `NoRepo` stays the fallback.
   - A failed insert refuses the edit with a 500.
   - It remembers whether its own insert created the row.
2. **Does its pod write.**
3. **Compares `profile::read` before and after:**
   - **If the name or bio changed:** mark again with the upsert that moves
     `marked_at` on, then start `publish` in a detached `tokio::spawn`, so
     a client disconnecting can't cancel it. The dashboard and
     `update_credentials` replace through `profile::write`, leaving one
     value per field, so their mark also sets `heal = false` (review M2);
     the Solid `PUT` and `PATCH` can leave several, and keep it.
   - **If nothing changed:** clear the row only if its own insert created
     it (`WHERE marked_at = <its value>`). A row that was already there (a
     heal row, or an earlier failed publish) is left for the pass.
     Mastodon clients often call `update_credentials` just to change a
     flag, and that publishes nothing.

The request answers as soon as the pod write stands.

**Convergence.** Take an edit B racing a publish A:
- B ensures a row before its write and marks again after it.
- If A read the WebID before B's write landed, A read `seen` before B's
  second mark too, so A's clear matches nothing and B's mark survives.
- B's own publish, or the pass, then runs under the lock after B's write
  and publishes B.

The last write to the WebID is what Bluesky ends up showing.

### P3. Bluesky → WebID: replace, unless it re-sends what was there

The canonical step changes from insert to replace when
`AppState.profile_sync` is on. It is one function,
`brolly_atproto::ingest::land_profile(w, record, prior, webid, document)`,
where `prior` is the `profile/self` resource the write is about to replace
(`None` if there is none). Every place that lands an owner's
`profile/self` in the pod calls it, inside the same `PodWrite` as the
record, so a Bluesky edit reaches the WebID however its record arrives:

| Where the record lands | Today | With `profile_sync` |
|---|---|---|
| The old path's pod copy (`ingest_written`) | canonical insert | `land_profile`, unless the write is `Author::Projection` |
| The sequence's step 6 (`PodOp::Put { canonical: true }`) | canonical insert | `land_profile`, unless the write is `Author::Projection` |
| The sequence's step-6 catch-up (`catch_up_in`) | no canonical step | `land_profile` |
| The pass's repair (`resync::rebuild` → `reconcile_at` → `reconcile`) | no canonical step | `land_profile`, inside each record's own `in_one_write` |
| Admin resync | no canonical step | unchanged: a `replace` flag threaded through `reconcile`, `reconcile_at` and `rebuild`, false for admin |
| Relocation | no canonical step | unchanged. Instead, the flip requires zero unrelocated pods (Rollout). |

It is still for the owner's `profile/self` only. For each mapped field (`displayName` → `foaf:name`, `description` →
`vcard:note`), within the same `PodWrite`, before the resource is put:

1. Read the WebID's current literal values for the predicate, by lexical
   form, whatever their datatype or language. A drifted profile may have
   several.
2. **Leave the WebID alone if the incoming value is not news:**
   - **(a) It re-sends the record's own value.** The incoming field equals
     that field in the resource this write replaces. That resource is
     still in the pod, at the commit's base on both paths. This is a
     Bluesky app writing back what it read, for example an avatar-only
     edit while Brolly's newer edit is still pending.
   - **(b) It is our shortened copy.** `is_projection_of(incoming,
     current)` holds for some current value. This is what keeps a full bio
     safe.
3. Otherwise remove every literal for the predicate and assert the
   incoming value, trimmed. An absent field, or one empty after trimming,
   leaves the predicate with no value: the member cleared it in Bluesky.

`land_profile` lives beside the canonical step in `brolly-atproto`. `profile::write` in the Solid adapter keeps its own replace.
The two share only the predicate list from `brolly_domain::vocab`, so
neither adapter depends on the other.

With no `prior` (a headless rebuild, or the first record ever),
step 2a has nothing to compare against. Step 2b still applies, and then
step 3.

**A deleted record leaves the WebID alone**, because the WebID is the
truth. If the owner deletes it, it stays deleted until their next
Brolly-side edit publishes a new one. Brolly doesn't fight the delete. The
one exception is the flip's heal (P6): every migrated member is pending
once, so a member who had deleted their record gets one published from
their WebID.

**Why `publish` defers for a dirty member.** On the old path, the pod copy
is best effort. A Bluesky edit whose copy failed reaches the pod later,
through the pass's repair or the sequence's catch-up, and `land_profile`
applies it there. Until then, publishing would overwrite it with the
WebID. The dirty row is exactly the window in which that can happen, which
is why P2 checks it under the lock.

**Where this has to guess.** Both cases are old path only, and both end
when the old path is deleted (stage 4c, Rollout 7):
- **A newer Brolly edit during the window.** A member is dirty after a
  failed copy, and they then edit their profile in Brolly. When the repair
  later lands the older Bluesky edit, step 3 replaces the newer Brolly
  value. The record's arrival order is the only order the pod can see.
- **A projected write whose own pod copy failed with a store error.** The
  pass's repair, or a later sequence write's catch-up, lands it without
  knowing it was a projection. Step 2b
  leaves the WebID alone if the WebID still holds that value. If it has
  changed since, step 3 replaces the newer value with the older, shortened
  copy.

### P4. Pending, and the recovery pass

The migration is `migrations/20261215000001_atproto_profile_pending.sql`,
with its sha384 line appended to `migrations/checksums.txt`:

```sql
CREATE TABLE atproto_profile_pending (
    user_id   UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    marked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    heal      BOOLEAN NOT NULL DEFAULT false
);
INSERT INTO atproto_profile_pending (user_id, heal)
    SELECT user_id, true FROM atproto_repos;
```

The table holds user ids and timestamps, which is instance bookkeeping, as
`atproto_dirty_repos` is.

- **Ensuring** (a caller, before its pod write): `INSERT … ON CONFLICT
  (user_id) DO NOTHING RETURNING marked_at`. A failed insert refuses the
  edit with a 500 before anything is written, as a failed dirty mark does.
- **Marking** (after a change, and after a publish that didn't succeed):
  `INSERT … ON CONFLICT (user_id) DO UPDATE SET marked_at =
  clock_timestamp()`. The update keeps `heal`, except after a write that
  replaced each field (the dashboard, `update_credentials`), which also
  sets `heal = false`.
  - If marking fails after a change, the failure is logged, naming the
    member.
  - The edit then reaches Bluesky only if its own publish succeeds. A
    racing publish may already have cleared the row the caller ensured, so
    the earlier row can't be relied on.
- **Clearing after a publish:** `DELETE … WHERE user_id = $1 AND marked_at
  = $seen AND NOT heal`, where `$seen` is read under the member lock before
  the WebID is read (`commit_built`, step 2). A mark made after that
  survives the clear.

The recovery pass (`server/src/recovery.rs`) gains a step on its minute
ticks, not in `startup_run`: up to 50 pending members per tick, oldest
`marked_at` first. It skips:
- members who aren't active (`!user.is_active()`);
- members who have been deleted;
- members with a dirty row, so the repair goes first.

For each remaining member, under `REPAIR_TIMEOUT`, and only while the
step's own wall time is under `PROFILE_BUDGET` (45 s, as the relocation
half's budget; review M1); past it, the rows left stay pending for a later
tick:

1. If `heal`, run the heal (P6) under the member lock, as its own pod
   write. If the heal fails, log once, naming the member, skip `publish`,
   and requeue, so a heal row is never cleared unhealed.
2. Run `publish`, then act on the result:

   | Result | What the pass does |
   |---|---|
   | `Unchanged` or `Written` | Delete the row `WHERE marked_at = $seen`. The pass has healed, so `heal` doesn't block this clear. |
   | `NoRepo` | Delete the row unconditionally. No `seen` was read, and a member has no repo only from signup. |
   | A permanent refusal: the record no longer validates (`InvalidRecord`) | Clear the row and log an error once, naming the member and saying their Bluesky profile is out of date until it's fixed. |
   | `Deferred`, or a transient error | Requeue: set `marked_at = now()`, so permanently failing members can't starve the queue (as `books::requeue` does). Log once, naming the member. |

### P5. (Moved.)

The ActivityPub `Update` is now a requirement for the federation stage
(Decision F, revised). When remote delivery turns on, any change to the
WebID's name or bio sends `Update{actor}` to followers. Today that would
need its own activity id, an exemption from `authored()`'s embedded-object
refusal (`server/src/outbox.rs`), and no pod write of the embedded actor.

### P6. The one-time heal

The heal runs only for rows the migration created (`heal = true`). For each
mapped field, `values` are the WebID's current literals and `incoming` is
the record's value. The record is read as `publish` reads it, from the repo
at its current head, under the member lock, never from the pod's `/~/at/`
copy, which an unrelocated or lagging pod lacks (review I1). A member with
no repo isn't healed. Every guess is logged with the value kept and any
values dropped.

| WebID values | Record | Rule | Certain? |
|---|---|---|---|
| several, `incoming` (or its projection) among them | has a value | keep only that one | A guess: a Bluesky edit is the likely source of the extra value, but a Solid PATCH could also add one. |
| several, none is `incoming` | any | keep the first, as `profile::read` shows today, so the member sees no change | A guess. |
| one | any | keep it | Certain when the record agrees. Otherwise a guess: a later Brolly edit, or a Bluesky clear (which leaves no trace) or a skipped copy. |
| none | has a value | assert `incoming` | A guess. The WebID may never have received it (a record from before stage 4b's canonical step), or the member cleared it in Brolly. Keeping data beats resurrecting a cleared field. |
| none | none | nothing | Certain. |

`publish` then makes the record match. For `yves` today, "Just a test
clown" is kept, and the record already says it.

Any dashboard save or `update_credentials` call before the flip collapses
duplicates to `profile::read`'s first value (`profile::write` replaces).
So the flip should follow the dormant landing closely. The `yves` live
check must run before anyone saves that profile in Brolly.

### P7. The switch

`pub const PROFILE_SYNC: bool = false;` in `server/src/profile_sync.rs`.
As with `ONE_WRITE_PATH`, only `main.rs` reads it, into
`AppState.profile_sync`, and everything else reads the field.

**With the switch on:**
- callers mark pending and publish;
- the pass's pending step runs;
- every place in P3's table calls `land_profile` (projected writes and admin resync excepted).

**With the switch off:** today's behaviour, exactly. The migration still
runs and fills the table, and nothing reads it.

**Tests:**
- `brolly_test_support::profile_sync()` reads `BROLLY_TEST_PROFILE_SYNC`;
- every `AppState` literal under `server/tests/` (19 files) gains
  `profile_sync: brolly_test_support::profile_sync()`;
- `harness_with_profile_sync()` pins the switch on.

**Cost:** each changed `PATCH /profile` now also costs a repo commit and a
firehose event, the same as a `putRecord`. The profile routes have no rate
limit of their own. Their existing auth and same-origin checks apply.

## Testing

Each item is test-first. Items marked † run under both
`BROLLY_TEST_ONE_WRITE_PATH` modes.

- **The projection:**
  - values within the limits pass through, trimmed;
  - cut at 256 graphemes, with `…`;
  - the 2560-byte limit with multi-byte text;
  - never splits an emoji, a ZWJ sequence or a combining mark;
  - empty or whitespace-only values become `None`;
  - `is_projection_of` holds for its own output and fails for an edited
    one.
- **Bluesky → WebID †:**
  - a `putRecord` replaces name and bio, leaving no duplicates;
  - an avatar-only rewrite carrying the shortened bio keeps a 400-character
    WebID bio;
  - an avatar-only rewrite carrying the record's old bio, while a newer
    Brolly edit is pending, keeps the newer edit (step 2a);
  - a blank `description` clears `vcard:note`;
  - deleting the record leaves the WebID alone;
  - with the switch off, the old insert.
- **A skipped copy:**
  - a Bluesky edit whose old-path pod copy failed is applied to the WebID
    by the pass's repair;
  - † the same edit is applied by a later sequence write's catch-up;
  - `publish` answers `Deferred` while the member is dirty, decided under
    the lock: a dirty row left by a write that held the lock just before
    defers it;
  - admin resync never touches the WebID.
- **Brolly → Bluesky †:** each of the dashboard save, `update_credentials`,
  `PUT /profile` and `PATCH /profile`:
  - rewrites the record;
  - keeps its other fields;
  - appears on the firehose;
  - leaves the WebID exactly as the writer left it.

  Also:
  - a flag-only `update_credentials` publishes nothing;
  - a member with no repo is unaffected;
  - a member at quota still gets their profile published.
- **The race †:** a save that lands between a publish's read and its commit
  ends up on Bluesky, and the WebID keeps it. The sequence has
  `seam::before_pod_write`. The old path needs an equivalent seam under
  `test-hooks`, between `build` and `perform_write`.
- **Marks:**
  - a caller whose write changed nothing deletes the row only if it
    created it;
  - a flag-only edit leaves an existing heal or pending row in place;
  - a second mark made during a publish survives that publish's clear;
  - a caller's publish never clears a heal row;
  - a publish that doesn't succeed marks again.
- **No loop:** after a publish, a second `publish` answers `Unchanged`.
- **Pending †:**
  - a publish refused by the write path leaves the row, and the next tick
    publishes and clears it;
  - the sequence never defers itself after a `HeadMoved` retry;
  - a permanently refused member is cleared and logged;
  - a failing member doesn't starve the queue.
- **The heal:**
  - every row of P6's table;
  - `yves`'s exact state;
  - a row added later by a failed publish doesn't heal.
- **Live, on test.brolly.cc, after the flip:**
  - `yves`'s duplicate collapses to "Just a test clown";
  - a dashboard bio edit shows on the Bluesky app;
  - a Bluesky edit shows as one bio in the dashboard;
  - a 300-character bio shows in full in the dashboard and shortened on
    Bluesky.

## Rollout

1. **Land it dormant,** with `PROFILE_SYNC = false`. The migration fills
   the pending table, and nothing reads it. Deployable as is.
2. **Flip on test.brolly.cc** (`railway up` with the constant true) and run
   the live checks, `yves` first. **Before flipping, on each instance,**
   confirm that no pod is unrelocated (`atproto_repos.relocated_at IS
   NULL` matches nothing), because relocation lands records without
   `land_profile`.
   A member who signs up between step 1 and the flip gets no heal row. If
   they edit their profile in a Bluesky app in that window, the old insert
   still gives them duplicate values. Their next edit after the flip, from
   either side, fixes it, because both sides then replace.
3. **Flip in production** soon after step 1 (see P6): a one-line commit,
   with the operator's go-ahead, backups first, and the same relocation
   check. Afterwards:
   - the pending table drains, except rows of inactive members, which the
     pass skips until they are active again;
   - the AppView shows each member's Brolly profile.

## Decisions

- **A. Name and bio now; avatar and banner with part (d).** (Operator.)
- **B. The full text in Brolly, a shortened copy on Bluesky.** (Operator.)
- **C. The WebID is the truth; the record is a projection.** This follows
  ADR 0022. A deleted record leaves the WebID alone. Every publish, by a
  caller or the pass, builds the record from the WebID.
- **D. Brolly's copy never flows back.** Projected writes skip the
  canonical step (P2). A Bluesky write that re-sends the old value or the
  shortened copy leaves the WebID alone (P3, step 2).
- **E. The heal keeps data and names its guesses** (P6).
- **F. The ActivityPub `Update`, revised.** The operator agreed to it
  on 2026-12-15. Review found that it has no effect while federation is
  off, so it moves to the federation stage as a requirement (P5).
- **G. It ships dormant behind `PROFILE_SYNC`** and is flipped on test
  first (P7).
