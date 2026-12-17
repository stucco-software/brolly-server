# Instance moderation

<!-- doc-paths: skip -->
<!-- The spec names files this part creates (the moderation module and its
     store half, the admin templates, the migration, ADR 0028), so not every
     path it cites resolves until it lands. -->

**Status:** Drafted 2026-12-18. This is item 3 of the work order the operator
approved on 2026-12-16 ("Instance moderation: a reports queue in the admin
console, removing posts, suspending accounts, Bluesky takedowns"). They asked
for the design to be settled here without a separate approval round ("assume
I accept and just spec, review, plan, review, build"). Decisions are numbered
at the end (D1…).

**Standing constraints this spec obeys:**

- The pod is the truth (ADR 0022). A moderator's removal is a pod write by
  the instance, not a hidden overlay kept beside the pod, and the ATProto
  repo stays an exact projection of `/~/at/`.
- Postgres is admin-only. What lands there (the queue, the audit log, report
  evidence, account limits) is the instance's moderation data. None of it is
  member content kept for the member.
- Federation stays off (ADR 0016). Nothing here talks to another server,
  apart from what the firehose already tells relays.
- New behaviour ships dormant behind one switch, `INSTANCE_MODERATION`
  (D1), following `MEDIA_SYNC` and `MASTODON_TIER_1`. Migrations that are
  already on `origin/main` are not edited. Tier 1's
  `20261217000002_reports.sql` isn't on `origin/main`, but test.brolly.cc has
  applied it, so it isn't edited either; this spec adds a new migration.

## What exists today

- **Reports (Tier 1, T12, dormant):** `POST /api/v1/reports` writes a
  `reports` row, `migrations/20261217000002_reports.sql`:
  - who reported whom (`reporter_id`, `target_id`, both `SET NULL` on
    deletion, and `target_actor` as a snapshot);
  - which posts (`status_iris text[]`, IRIs only);
  - `category`, `comment`, `forward`;
  - `created_at`, and `resolved_at`, which nothing sets yet.

  Nothing reads the table. The handler is `mastodon_moderation::report`.
- **Disable, enable, delete (the console):** `admin::disable`, `enable` and
  `delete` go through `provision::disable_account` / `enable_account` /
  `delete_account`.
  - Disable sets `users.status = 'disabled'`, revokes every credential, and
    records a firehose `#account` event with `active: false, status:
    "takendown"` (`provision::set_status`).
  - Every surface already treats a disabled member as gone: the pod
    (`pod.rs` refuses an inactive owner), XRPC (`AccountTakedown` on the
    repo surfaces, `takendown` in `getRepoStatus` and `listRepos`), and the
    Mastodon API (`local_author` filters `is_active`).

  So **account suspension and the Bluesky account takedown already exist**.
  They aren't linked to reports, carry no reason, and leave no audit trail
  beyond a log line.
- **Removing a post:** only its author can, through `DELETE
  /api/v1/statuses/{id}` (a `Delete` delivered through `outbox::deliver`) or
  XRPC `deleteRecord` (a commit through `xrpc::commit_write`, which picks
  the old path or the one write path). An admin has no way to remove a
  post.
- **The console** (`server/src/admin.rs`, Askama templates in
  `server/templates/admin/`):
  - tabs for overview, users, invites, agents and integrations;
  - confirmation pages for destructive actions (`ConfirmPage`);
  - the same-origin guard on every form POST (`SAME_ORIGIN_FORMS` in
    `lib.rs`);
  - `guard` refuses acting on yourself or on the last active admin.

  There is one role, `admin`, and no moderator role.
- **Member-level moderation (Tier 1):** blocks, mutes and domain blocks are
  in `/~/settings/moderation.ttl`. They're the member's own choices and
  this spec doesn't touch them.

## The promise

A member who reports something has it reach a person who can act on it. The
admins of a small community see one queue. Each report shows what was
reported as it was when it was filed, even if the author has since deleted
it. From the report they can:

- remove the posts;
- limit the account, which keeps it off public places;
- suspend it;
- dismiss the report.

Every action is written down: who did it, when, why, and to what.

The member whose post was removed or whose account was limited is told,
in their Mastodon app and on their dashboard. A removed post is not destroyed.
It is copied into a part of the author's pod that only they can read, then deleted from its public place, so they
keep their data and an admin can put it back. Bluesky's network is told the
ordinary way: the record is deleted from the repo, and a suspended account
is marked taken down.

## Goals

1. A reports queue in the console: open and resolved lists, a detail page,
   and an open-report count on the overview and the tab.
2. Actions from a report or from a member's row: remove posts (Mastodon
   notes and Bluesky records), restore a removed post, limit and unlimit an
   account, suspend and unsuspend it, dismiss a report, resolve a report.
3. An audit log of every moderator action, on a console page, kept in
   Postgres.
4. Report evidence: a snapshot of each reported post, taken when the report
   is filed.
5. Takedowns reach Bluesky:
   - a removed record leaves the repo in a signed delete commit;
   - a suspended account is announced `takendown`, as today.
6. The affected member is told, through a Mastodon `moderation_warning`
   notification and a notice on their dashboard. Admins get Mastodon
   `admin.report` notifications.
7. With the switch off, nothing anyone can observe changes. The only
   exception is the one migration, which adds tables and columns that
   nothing reads.

## Non-goals

- **Instance domain blocks:** deferred (D9). Federation is off, so there
  is no remote domain to block. Member domain blocks (Tier 1) stay.
- **A labeler of our own:** deferred (D10). It's a separate ATProto
  service with its own DID and moderation semantics, and it belongs with
  Spaces or with federation.
- **Accepting takedowns from Bluesky's moderation service**
  (`com.atproto.admin.*` with admin auth): deferred (D11).
- **Reports filed from bsky.app:** they go to Bluesky's moderation service,
  not to us. The `com.atproto.moderation.createReport` proxy is unchanged.
- **Appeals,** a separate moderator role, the Mastodon admin API
  (`/api/v1/admin/*`, which stock clients other than the official app's
  admin views don't use), and marking content sensitive: all deferred.
- **Moderating a member's Solid resources outside `/~/notes/` and
  `/~/at/`,** such as a public document someone reports: deferred. Reports
  name statuses, and statuses live in those two places.

## Design

### M1. The data model (one migration)

`migrations/20261218000001_instance_moderation.sql`:

```sql
-- Instance moderation (spec 2026-12-18): the queue's resolution, report
-- evidence, the audit log and account limits. Moderation data the instance
-- runs on (memory "Postgres is admin-only").
ALTER TABLE reports
    ADD COLUMN resolved_by   uuid REFERENCES users(id) ON DELETE SET NULL,
    ADD COLUMN resolution    text CHECK (resolution IN ('dismissed', 'actioned')),
    ADD COLUMN evidence_purge_after timestamptz,
    ADD CONSTRAINT reports_resolution_with_time
        CHECK ((resolved_at IS NULL) = (resolution IS NULL));

CREATE TABLE report_evidence (
    report_id   uuid NOT NULL REFERENCES reports(id) ON DELETE CASCADE,
    iri         text NOT NULL,
    object      jsonb NOT NULL,
    captured_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (report_id, iri)
);

CREATE TABLE moderation_actions (
    id             uuid PRIMARY KEY,
    moderator_id   uuid REFERENCES users(id) ON DELETE SET NULL,
    moderator_name text NOT NULL,
    action         text NOT NULL CHECK (action IN (
        'remove_post', 'restore_post', 'limit', 'unlimit',
        'suspend', 'unsuspend', 'delete_account',
        'dismiss_report', 'resolve_report')),
    target_id      uuid REFERENCES users(id) ON DELETE SET NULL,
    target_name    text,
    subject_iri    text,
    held_iri       text,
    report_id      uuid REFERENCES reports(id) ON DELETE SET NULL,
    reverses       uuid REFERENCES moderation_actions(id) ON DELETE SET NULL,
    reason         text NOT NULL DEFAULT '' CHECK (char_length(reason) <= 1000),
    outcome        text NOT NULL DEFAULT 'done'
                   CHECK (outcome IN ('pending', 'done', 'failed')),
    error          text,
    created_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX moderation_actions_recent ON moderation_actions (created_at DESC);
CREATE INDEX moderation_actions_target ON moderation_actions (target_id, created_at DESC);
-- One live reversal per action: a restore that failed doesn't count.
CREATE UNIQUE INDEX moderation_actions_one_reversal
    ON moderation_actions (reverses) WHERE reverses IS NOT NULL AND outcome <> 'failed';

CREATE TABLE account_limits (
    user_id      uuid PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    limited_at   timestamptz NOT NULL DEFAULT now(),
    moderator_id uuid REFERENCES users(id) ON DELETE SET NULL
);
```

- **Ids are minted by the server** (`Uuid::new_v4()`), as for `reports`,
  because the test Postgres lacks `gen_random_uuid()`.
- **`account_limits` is its own table**, not a `users` column. The users
  table belongs to the identity crate (migrations README), and a limit is
  moderation, not identity. Deleting the member deletes their limit row.
- **`moderator_name` and `target_name` are snapshots** (usernames at the
  time), so the log still reads after either account is deleted.
- **`outcome`, `error`, `reverses`:** an action that touches the pod
  (`remove_post`, `restore_post`) or deletes an account (`delete_account`)
  is inserted `pending` *before* it starts, and set `done` or `failed`
  (with `error`, which is not length-limited) when it ends.
  - A crash between the two leaves a `pending` row. The console shows a
    pending row older than 15 minutes as "interrupted" with a Retry
    button, so a held copy is never orphaned without a record.
  - `reverses` links a `restore_post` to the `remove_post` it undoes, and
    an `unlimit`/`unsuspend` to the action it lifts (when there is one).
  - Every other action is inserted `done` in the transaction that does it.
- **The `checksums.txt` line and a `migrations/README.md` row**
  (`instance_moderation*` → brolly-server) come with it.

A store module, `server/src/moderation_db.rs` (instance data, so server-side
like `ratelimit`, not in `identity`), holds every query: open and resolved
report pages, one report, resolving, evidence insert and read and purge,
action insert, outcome update and pages, limits set, clear and list.

### M2. Report evidence (D5)

With the switch on, `mastodon_moderation::report` captures evidence in the
same transaction as the `reports` insert. Tier 1 already validated each
status as the target's and readable by the reporter
(`mastodon_moderation.rs`, `renderer.readable`). For each one, it stores the
note's JSON-LD-as-JSON, as `collection::read_record` returns it, in
`report_evidence.object`. A note that fails to read stores
`{"unavailable": true}` rather than failing the report.

- **What is stored:** text, `contentMap`, `to`/`cc`, `attachment` IRIs and
  media types, `inReplyTo`, `published`, `tag`. Media bytes are not
  stored.
- **Media:** an admin sees a reported attachment through
  `GET /admin/reports/{id}/media?iri=` (M8). It streams the attachment by a
  server-side read, from its live place or from the hold, only for an IRI
  that appears in that report's evidence, and logs the admin and the IRI.
  An attachment survives removal (M4 copies it into the hold). It does not
  survive the author deleting it, and the page then says "the author
  deleted this attachment".
- **Only what the reporter could already read:** a reporter can't
  snapshot anything they can't see, because Tier 1 refuses unreadable ids
  with 422.
- **Retention:** `evidence_purge_after` is set to `now() + 180 days`
  (`EVIDENCE_RETENTION`, a const):
  - when a report is resolved or dismissed;
  - by the pass, for a report whose target has been deleted
    (`target_id IS NULL AND evidence_purge_after IS NULL`). Such a report
    stays open and is shown as "account deleted", so an admin still sees
    it, but its evidence no longer lives for ever.

  The minute pass's moderation step deletes evidence rows whose report is
  past `evidence_purge_after`, open or not, in a bounded batch of 100
  reports a tick. A reopened report doesn't exist: a second report is a new
  row.
- **Rendering:** the detail page shows each reported status twice:
  - **Now:** a state, found by a server-side read of the member's pod, not
    by `can_read` as the admin. (An admin who isn't addressed by a
    followers-only or direct post would otherwise see "deleted".) The
    states are: "live", "live, edited since the report" (the live
    object's JSON differs from the snapshot), "removed by a moderator"
    (with the action), and "deleted by the author". The live content isn't
    shown; the snapshot is what the reporter saw.
  - **When reported:** the snapshot, sanitized by the same
    `brolly_mastodon::sanitize` path as any status.

### M3. The hold: where a removed post goes (D2, D3, ADR 0028)

A removal **copies** the post into `/~/moderation/held/` in the author's
own pod, then removes the original through the ordinary delete path.
Nothing is kept outside the pod, and nothing is destroyed.

- **Layout:**
  - `/~/moderation/held/notes/<id>` for a Mastodon note (from
    `/~/notes/<id>`), with its `.acl`;
  - `/~/moderation/held/activities/<id>` for the `Create` that carried the
    note (from `/~/activities/<id>`), so restore can put the outbox back
    (M5);
  - `/~/moderation/held/at/<nsid>/<rkey>` for a Bluesky record (from
    `/~/at/<nsid>/<rkey>`);
  - `/~/moderation/held/media/<name>` for each attachment or blob the
    removed post references, with its `.acl` and `.meta`. The store keeps
    blobs by digest, so the copy adds no bytes.
- **Each held resource's `.meta`** carries:
  - `brolly:heldAt`;
  - `brolly:heldBy` (the action id);
  - `brolly:heldFrom` (the original IRI);
  - `brolly:heldFor` (`remove_post`);
  - for the carrier, `brolly:heldReceived`, the outbox entry's received
    time;
  - for media, the original upload mark under held predicates
    (`brolly:heldUploadedAt`, `brolly:heldUploadedVia`). The live
    predicates aren't used, so media cleanup (ADR 0026) never sees held
    media as a pending upload.
- **Only the owner reads it (the overlay):** a held resource is one under
  `/~/moderation/held/` whose `.meta` carries `brolly:heldFor` (D3, D12).
  - **The check:** `brolly_solid::hold::is_held(store, base, path) ->
    bool` is a pure store read with no flag. Callers that know the switch
    check `state.instance_moderation` first.
  - **Where it's enforced.** A per-instance flag, not a global:
    - **`server/src/pod.rs`,** which has `AppState` and sees every Solid
      HTTP request. For a held path and any subject but the owner, every
      method answers 404 before `ldp` runs. For the owner, the response's
      `WAC-Allow` drops `public=` modes, because nobody but them can use
      them.
    - **`social::can_read`** returns false for a held path. No status id
      points there, but this guards a future one.
    - **`profile.rs`'s eligibility probe** (the `granted_modes` call)
      refuses a held image.
    - **The ATProto avatar check** (`adapters/atproto/src/profile.rs`, the
      anonymous `authorize`) gains a `held: &dyn Fn(&str) -> bool`
      predicate from the server, so a held blob can't become an avatar.

    `ldp::check` and `granted_modes` are not changed; the rule sits at
    the layers that have `AppState`.
  - **What the member can do:** read, export and delete their held posts.
    They can't re-publish them **in place**, even by writing a public ACL.
    They can always copy the content elsewhere: it's their data.
- **The containers are created on first use** inside the instance's write,
  with an owner-only `.acl`. That means `/~/moderation/`, `held/` and its
  subcontainers are created the way `/~/at/` is (`layout::ensure`). A
  container the instance creates gets `brolly:heldFor "container"` in its
  `.meta`, so a non-owner's listing of it is refused like a held resource.

  Pods are plain Solid (memory) and this is a new protocol-made folder. It
  exists only in pods that have had a post removed.
- **A pod may already have its own `/~/moderation/held/`.** The instance
  writes into it and marks only what it writes. The member's own resources
  there carry no mark and stay exactly as public as their ACLs make them.
  An existing container isn't marked, so if the member had made it
  publicly listable, the listing shows held resource names (ULIDs and
  rkeys), never their content. There's no startup check (D12).

### M4. Removing a post

`moderation::remove_post(state, moderator, target_user, iri, reason,
report_id)`. The handler runs it in a `tokio::spawn`ed task and awaits the
join handle, so closing the admin's tab can't cancel it halfway.

1. **Classify the IRI:**
   - `https://<user>.<base>/~/notes/<id>` → a note;
   - `https://<user>.<base>/~/at/<nsid>/<rkey>` → a record;
   - `at://<did>/<nsid>/<rkey>` → a record, resolved to the member by DID;
   - anything else → refused ("this isn't a post the instance can
     remove").

   Missing at the original IRI → "already removed" if a `done`
   `remove_post` row names it, else "deleted by the author".
2. **Insert the action row, `pending`,** with `subject_iri` and the
   planned `held_iri`.
3. **Write the hold,** under the member's lock: `member_locks.lock(user)`
   and `member_locks::finish_holding`, as `record_write` does, for this one
   pod write only. The lock is a non-reentrant tokio mutex, and both delete
   paths below take it themselves, so it's **released before step 4**. The
   write copies:
   - the note and its `.acl`, and the carrier `Create` (found the way the
     Delete finds it, `processor::carriers` on the author's outbox), with
     its received time;
   - or the record;
   - and each referenced media resource (attachment IRIs under `/~/media/`
     for notes; for records, each blob CID resolved to `/~/media/` by
     `brolly:blobDigest`), with its `.acl` and `.meta`.

   **Media is copied, never moved,** so a failed delete leaves the live
   post whole.
4. **Delete the original through the ordinary path.** It runs as the
   author, so it works for a disabled author too (I9 below):
   - **Note:** the same code `DELETE /api/v1/statuses/{id}` runs, factored
     out as `mastodon_api::delete_note(state, author, note_iri)`. It
     delivers a `Delete` to the original audience, so followers' inbox
     copies, the outbox entry and carrier, index pointers and reply
     pointers all go, plus Tier 1's `inbox::remove_with_object` for boosts'
     embedded copies. The Delete also removes composer-minted media
     (`outbox::media_of`).

     **Then re-read the note IRI.** A note a Solid client `PUT` straight
     into `/~/notes/` has no carrier, so the Delete removes nothing. If the
     note is still there, remove it directly: one pod write removes the
     note and its `.acl`, and the instance processor is run on a
     synthesized `Delete` (not delivered) to drop the index and reply
     pointers. If it's still there after that, the action fails.
   - **Record:** a `PlannedWrite::delete(collection, rkey)` through
     `xrpc::commit_write` (made `pub(crate)`; it takes no author argument).
     The repo deletes the record in a signed commit and the firehose
     carries the delete, so relays and the AppView drop it. This is the
     Bluesky takedown for a record (D4).

     **Blobs, only with `state.media_sync` and an exact index:** for each
     blob, if `blob_index::referenced_any` says no other record references
     it, the original `/~/media/` file is removed in the same follow-up
     write, so `getBlob` 404s at once. With `media_sync` off nothing
     consults the index. The original blob stays in `/~/media/`
     (unreferenced, as after any author delete today), and `getBlob` may
     still serve it by CID. That gap is today's behaviour for every
     deleted record, not new to moderation.
5. **Set the row `done`,** resolve the report if asked (M8), and the
   member's notice follows from the row (M7).

**Disabled authors:** `delete_note`, `outbox::deliver`, `commit_write` and
`record_write::write` take a `User` and don't check `is_active`. The checks
at `outbox.rs` (recipient delivery) and on the XRPC surfaces (the caller's
session) are elsewhere. A test removes a post by a suspended member on both
paths, so a later refactor can't break this.

**Failure order:** the hold is written before the delete. If the delete
fails, the held copy stays and the row becomes `failed` with `error`. The
console shows "removal failed; the post is still public; try again". A
retry (a new `remove_post` row) finds the held copy already present (same
path, compared by content) and goes straight to the delete. A held copy is
never removed by a failure.

### M5. Restoring a post

`moderation::restore_post(state, moderator, action_id, reason)`, from the
audit log or the report page. It's spawned like M4.

**Refusals:**

- The action isn't a `done` `remove_post`.
- It already has a live reversal (the unique index).
- The held `.meta`'s `brolly:heldBy` isn't this action id.
- The member deleted the held copy: "the member deleted the held copy;
  nothing to restore".

If the member edited the held copy, what is there now is restored; it's
their content. The confirmation page shows it.

**Steps:** insert a `pending` `restore_post` row with `reverses` set, then:

- **Note:** one pod write under the member's lock:
  1. refuse if `/~/notes/<id>` exists;
  2. copy held media back to `/~/media/`, re-marking it from
     `heldUploadedAt`/`heldUploadedVia`;
  3. put the note and its `.acl` back;
  4. put the carrier `Create` back at `/~/activities/<id>`;
  5. `inbox::deliver(w, outbox, create, received)` with the held received
     time, which re-inserts the outbox entry, delivering to no one;
  6. run the instance processor on the `Create` for its index and reply
     pointers;
  7. remove the held copies.

  **Effect:** `account_statuses` (which reads the outbox) lists it again,
  and the author's own later `DELETE` finds its carrier. The status id is
  the same, because the note id is unchanged. It isn't redelivered (D13):
  inbox copies removed by the `Delete` don't come back, and the console
  says so.
- **Record:**
  1. refuse if the path exists;
  2. copy blobs back (re-marked);
  3. `PlannedWrite::create(collection, rkey, record)` through
     `commit_write`;
  4. remove the held copies.

  **Effect:** the same at-uri with a new CID, as a fresh commit. Likes and
  replies elsewhere hold strongRefs to the old CID, so they don't
  re-attach on Bluesky's side; the confirmation page says so.

  **Failures:** a quota refusal answers "the member's pod is over quota;
  nothing was restored". `Outcome::Deferred` (or any refusal) answers
  "restore failed; try again". Either way the held copy stays and the row
  becomes `failed`.
- **Afterwards:** the row is set `done`. The original row isn't edited;
  `reverses` links them.

### M6. Limiting an account (D6)

A limited account (Mastodon calls it "silenced", later "limited") is kept off
the instance's public places but not cut off from people who follow it.
With moderation on and the target in `account_limits`:

- **Public and tag timelines:** their posts are excluded, unless the
  viewer follows them (`mastodon_api::public_timeline` and
  `mastodon_social::tag_timeline`, filtering rows by author).
- **Directory and search:** excluded from `/api/v1/directory`, and from
  `/api/v2/search` accounts and statuses for viewers who don't follow them.
  An exact `acct` lookup (`/api/v1/accounts/lookup`, and resolve with an
  exact handle) still finds them, as Mastodon does.
- **Notifications:** a mention, favourite or boost from a limited account
  to someone who doesn't follow them is dropped. The filter sits inside
  `mastodon_api::notifications_for`, so the list,
  `GET /notifications/{id}`, the unread count and the marker all agree.
  It's applied when read, so lifting the limit brings them back.
- **The Account entity:** `limited: true` for everyone but the account
  itself. Mastodon's clients show "this account has been limited by the
  moderators".
- **Unchanged:** their own timelines, posting, following, DMs to people
  who follow them, and the Solid pod.
- **Bluesky:** nothing. The PDS has no limit concept; that would be a
  label, and the labeler is deferred (D10).

**The cache:** `moderation::limited(state) -> Arc<HashSet<Uuid>>`. No such
cache exists today, so it's defined here.

- `AppState::limited_cache: Arc<tokio::sync::Mutex<Option<(Instant,
  Arc<HashSet<Uuid>>)>>>`.
- On a read: lock, and if the entry is younger than 30 seconds, clone the
  `Arc` and return. Otherwise query `moderation_db::limited_ids` while
  holding the lock (so concurrent misses wait for one query:
  single-flight), store, and return.
- `limit_account` and `unlimit_account` set it to `None` after their
  transaction commits.
- The set is small (limited accounts) and the lock is held only for one
  indexed query.

### M7. Telling people

Moderation notices are merged **inside
`mastodon_api::notifications_for`**, so the list, `GET
/api/v1/notifications/{id}`, `unread_count` and the notifications marker
all see the same entries. Ids sort as text against the existing
`{time}|…` ids, so they're minted in the same shape:

- `{created_at}|moderation_warning|{action id}`;
- `{created_at}|admin.report|{report id}`.

`{created_at}` uses the existing ids' time format. Dismissing either kind
goes into Tier 1's `dismissed` set as usual.

- **The member acted on:**
  - A Mastodon `moderation_warning` notification (Mastodon 4.3's type) with
    an `AccountWarning` entity:
    - `id` = the action id;
    - `action`: `delete_statuses` for a removal, `silence` for a limit,
      `none` for a restore, unlimit or unsuspend (as an informational
      note);
    - `text` = the reason;
    - `status_ids` (removal);
    - `created_at`;
    - `target_account` (themselves);
    - `appeal: null`.
  - **Which rows:** only `remove_post`, `restore_post`, `limit`, `unlimit`
    and `unsuspend` rows whose `target_id` is the viewer and whose
    `outcome` is `done`, newest 50. Never `dismiss_report` or
    `resolve_report`, never a `pending` or `failed` action.
  - The dashboard (`/account`) shows the same list as "Moderation notices",
    with the reason and the date. The held posts are named by their
    original IRI and the place in the pod where they are now.
  - Suspension isn't notified while it lasts: the member can't sign in.
    The `unsuspend` note says what happened.
- **Admins:** an `admin.report` notification for each open report, newest
  50 (`reports WHERE resolved_at IS NULL`).
  - The notification's `account` is the **reporter**. Its `report` is the
    Mastodon `Report` entity: `id`, `action_taken`, `category`, `comment`,
    `forwarded`, `created_at`, `status_ids`, and `target_account`.
  - **A report whose reporter has been deleted** (`reporter_id` NULL) has
    no account to show, and Mastodon requires one, so it gets no
    notification. It stays in the console queue, which is the record.
  - A report whose target has been deleted has no `target_account`, so it
    gets no notification either; the queue shows it as "account deleted".
  - Shown only to members with the `admin` role. It's ephemeral: it
    disappears from the list once the report is resolved, like Mastodon's
    filter.

### M8. The console

New routes, each answering 404 with moderation off. They're registered
always and gated in the handler, so the router shape doesn't change. Admin
only, through `require_admin`.

| Route | What |
|---|---|
| `GET /admin/reports` | Open reports, newest first, 50 a page (`?resolved=1` for resolved). Each row: target, reporter, category, how many posts, age. |
| `GET /admin/reports/{id}` | Detail: who and when, the comment, each status (now and when reported, M2), the target's prior actions (the last 10 audit rows for them), and the action forms. |
| `GET /admin/reports/{id}/media?iri=` | Streams a reported attachment, from its live place or the hold (M2). Only IRIs in the report's evidence; logged. |
| `POST /admin/reports/{id}/remove` | `iri[]` (a subset of the report's statuses) and `reason`, then M4 for each. Resolves the report `actioned` when every reported status is removed or gone. |
| `POST /admin/reports/{id}/dismiss` | `reason`. Resolves `dismissed`. |
| `POST /admin/reports/{id}/resolve` | `reason`. Resolves `actioned` without a further action (for when the action was taken elsewhere). |
| `GET/POST /admin/users/{username}/remove` | Remove any one post of a member by IRI: an at-uri, or a pod URL under `/~/notes/` or `/~/at/`, plus `reason` and optional `?report=`. This is how an admin removes a **Bluesky record**: reports only ever name Mastodon notes, so the report page can't reach one. |
| `GET/POST /admin/users/{username}/limit`, `POST .../unlimit` | Confirmation page and action. A report id is optional (`?report=`). |
| `GET/POST /admin/users/{username}/disable` | **Existing.** With moderation on, the confirmation page gains a reason field and an optional report id; the action writes `suspend` to the log. Enable writes `unsuspend`, delete writes `delete_account` (`pending` first, M1). |
| `GET /admin/moderation` | The audit log, newest first, 100 a page, filterable by member (`?member=`). Rows link to the report. A `done`, unreversed `remove_post` has a Restore button; an interrupted or failed `remove_post` has Retry. |
| `GET/POST /admin/moderation/{action_id}/restore` | Confirmation page (showing the held content, and the no-redelivery and strongRef notes), then M5. |

- **Forms:** disable and enable take no `Form` today. They gain
  `Result<Form<ModerationForm>, FormRejection>` (all fields optional), so a
  POST with no body still works and isn't a 415.
- **Guards:**
  - The same-origin list gains `/admin/reports/` and `/admin/moderation/`.
    `/admin/users/` is already a prefix.
  - **Switch-off parity exception:** a *cross-origin* POST to one of the
    new prefixes answers 403 instead of 404 with the switch off. This is
    accepted: the guard is a const list, and only a forged request sees the
    difference.
  - `guard` applies to limit and disable: not yourself, not the last
    active admin.
  - A post can be removed from any member, admins included. An admin
    removing their own post is allowed and logged.
- **Tabs:** a "Reports" tab (with the open count, e.g. "Reports (3)") and a
  "Moderation log" tab appear only with moderation on. The overview gains
  an "Open reports" figure.
- **Templates:**
  - new: `admin/reports.html`, `admin/report.html`, `admin/moderation.html`,
    `admin/remove.html`;
  - `admin/confirm.html` gains optional `reason` and `report` fields,
    rendered only when `reason_field` is true.

  No inline script (the console's CSP), plain forms.

### M9. Bluesky, in one place (D4)

| Action | What Bluesky's network sees |
|---|---|
| Remove a record | A signed commit deleting it. Relays and the AppView drop it. `getRecord` answers not found, and `getRepo` no longer contains it. With `MEDIA_SYNC`, `getBlob` 404s for blobs no other record references; without it, `getBlob` behaves as after any author delete. |
| Restore a record | A commit creating it again at the same at-uri, with a new CID (strongRefs elsewhere don't re-attach). |
| Remove a Mastodon note | Nothing. Notes aren't in the repo (favourites and likes separate; notes are `/~/notes/`). |
| Suspend | `#account active:false status:takendown` (existing). Every repo surface answers `AccountTakedown` or `RepoTakendown` (existing). |
| Unsuspend | `#account active:true` (existing). |
| Limit | Nothing (D6). |
| Delete account | `#account status:deleted` (existing). |

There's no new firehose event kind and no new XRPC surface.

### M10. The switch

`pub const INSTANCE_MODERATION: bool = false;` in a new
`server/src/moderation.rs`, documented like `MASTODON_TIER_1`. Only
`main.rs` reads it, into `AppState::instance_moderation`. There's no
global: every check reads the flag from `AppState` (M3). There's a
`brolly_test_support::instance_moderation()` env helper
(`BROLLY_TEST_INSTANCE_MODERATION`). The AppState-literal sweep is done as
for `mastodon_tier_1`. A test that needs the switch on or off regardless
of the env sets the field in its own literal; nothing is process-wide, so
on and off tests can share a process.

With it **off**:

- the routes in M8 answer 404 (cross-origin POSTs aside, M8), and the
  existing disable/enable/delete confirmation pages render exactly as
  today;
- no evidence is captured, and Tier 1 reports insert exactly as today;
- `pod.rs` and the other checks never consult `is_held`;
- notifications have no new types, the Account has no `limited`, and no
  list is filtered.

It is useful with `MASTODON_TIER_1` off too: the queue shows reports filed
earlier, and the admin actions work. Without Tier 1 nobody can file a new
report, but removal, limit and suspend work from the member pages. The spec
doesn't couple the two switches; the flip order is Tier 1 first, then this
switch.

### M11. Errors

| Case | Answer |
|---|---|
| Any M8 route with moderation off | 404 (403 for a cross-origin POST, M8) |
| A non-admin | as today's console (redirect to login, or 404 for a member) |
| Unknown report or action id | 404 |
| Remove: IRI not in the report | 400, re-render with "that post isn't part of this report" |
| Remove: not a note or record IRI, or not this member's | 400, "this isn't a post the instance can remove" |
| Remove: already removed, or deleted by the author | 400, "already removed" or "deleted by the author"; the report stays open |
| Remove: delete step failed | 500 page, "removal failed; the post is still public; try again"; the row is `failed` with `error` |
| Restore: not a done removal, or already restored | 400, "this can't be restored" |
| Restore: held copy gone | 400, "the member deleted the held copy; nothing to restore" |
| Restore: original path occupied | 400, "the author has a post there now; nothing was restored" |
| Restore: over quota | 400, "the member's pod is over quota; nothing was restored" |
| Restore: deferred or refused | 500 page, "restore failed; try again" |
| Media: IRI not in the report's evidence, or gone | 404 |
| Limit or disable: yourself or the last admin | 400 (existing `guard` wording) |
| Reason over 1000 characters | 400, "a reason is at most 1000 characters" |

## Data flow (switch on)

1. **Filing:** a member files a report (Tier 1). The row, the evidence and
   an `admin.report` notification appear for admins.
2. **Removing:** an admin opens the report and removes two posts. For
   each, a `pending` row is written and the post is copied into the
   author's hold. Then it's deleted through the author's own delete path:
   - the note's followers lose their inbox copies;
   - the record leaves the repo in a commit and relays drop it.

   Each row becomes `done`, the report resolves `actioned`, and the author
   gets a `moderation_warning`.
3. **Purging:** 180 days later, the pass purges the evidence.
4. **Restoring:** later, an admin restores one post from the log. It's
   copied back and re-indexed (the note, with its outbox entry) or
   re-committed (the record). The log gets a `restore_post` row that
   reverses the removal, and the author gets a note.

## Testing

New binary `server/tests/instance_moderation.rs`, plus additions to the
existing ones. Every test runs with the switch on unless it says off, set
in its own `AppState` literal where it matters.

**Queue and evidence**

- A filed report appears on `/admin/reports` for an admin, and is 404 for a
  member and with the switch off.
- Evidence is captured at filing. Then the author deletes the post: the
  detail page shows "deleted by the author" and the snapshot.
- A reported followers-only post the admin isn't addressed by shows "live"
  (the server-side read), not "deleted".
- Evidence snapshots are sanitized when rendered (a `<script>` in a note
  posted by a Solid client doesn't render).
- **The media route:** streams a reported attachment, live and held; 404s
  for an IRI outside the evidence; 404s for a member.
- After resolution, `evidence_purge_after` is 180 days out. The purge step
  deletes evidence past it and leaves an open report's evidence alone.
- When the target's account is deleted, the pass sets the report's purge
  time; the report stays open, shown as "account deleted".
- With the switch off, reports insert with no evidence (the Tier 1 path).

**Removal and the hold**

- **Removing a note:**
  - it is at `held/notes/<id>` with its `.meta`, and its carrier at
    `held/activities/<id>` with `heldReceived`;
  - `GET /api/v1/statuses/{id}` is 404 for everyone;
  - a follower's home timeline no longer has it;
  - the public timeline and the author's account statuses don't list it.
- **A carrierless note** (PUT into `/~/notes/` by a Solid client) is
  removed directly, leaves the public timeline, and is held.
- **Removing a record:**
  - `getRecord` is not found and the record is gone from `getRepo`;
  - the firehose carries a commit with a delete op for that path;
  - the record is at `held/at/<nsid>/<rkey>`;
  - `ONE_WRITE_PATH` on and off.
- **A suspended author's post:** a note and a record are each removed.
- **Media:**
  - a removed note's attachment is copied to `held/media/`, and the
    original is gone after the Delete;
  - a removed record's sole blob 404s on `getBlob` with `MEDIA_SYNC` on;
  - with `MEDIA_SYNC` off, removal works and never consults the index;
  - media cleanup never deletes held media (it carries only held
    predicates).
- **The overlay:**
  - an anonymous `GET`, another member, and a Solid app with public grants
    on the held resource are all 404;
  - `OPTIONS` and `HEAD` are 404 for them too;
  - for the owner, `WAC-Allow` on a held resource carries no `public=`
    modes;
  - the owner reads it and can delete it;
  - a public ACL the owner writes onto a held resource doesn't open it;
  - a resource the member wrote into a pre-existing `/~/moderation/held/`
    (no mark) stays as public as its ACL;
  - a held image can't become a profile image or a Bluesky avatar;
  - with the switch off, nothing is refused.
- **Removal failure:** with the delete step forced to fail (a refused
  firehose insert, as in the xrpc tests), the held copy exists, the row is
  `failed` with `error` (a long error doesn't break the reason CHECK), the
  live post still has its media, and a retry completes.
- A `pending` row older than 15 minutes shows as interrupted with Retry.
- Removing an already-removed or author-deleted post answers "already
  removed" or "deleted by the author".

**Restore**

- **A restored note:**
  - answers by the same status id;
  - is back on the public timeline and in account statuses;
  - isn't redelivered (the follower's inbox doesn't get it back);
  - the author's later `DELETE` removes it again.
- A restored record is back in `getRecord` with a new CID, and the firehose
  has the create.
- **Refused restores:** one whose path is occupied (the held copy stays);
  one of an action already restored; one of a `failed` removal; one whose
  held copy the member deleted.
- A held copy the member edited restores as edited.
- A restore refused for quota leaves the hold and a `failed` row.

**Limit**

- **Who sees a limited account's posts:**
  - they're excluded from the public and tag timelines for a non-follower;
  - a follower still sees them there;
  - a non-follower's directory and search leave them out;
  - an exact lookup still finds them.
- **Notifications:**
  - a limited account's mention of a non-follower doesn't notify (neither
    in the list, by id, nor in the unread count); their mention of a
    follower does;
  - unlimit brings the hidden notification back.
- **The Account entity:** `limited: true` for others; the account itself
  doesn't see it.
- The cache is cleared on change: limit, then the very next public timeline
  excludes them.

**Suspend and the log**

- **Suspending from a report:**
  - the report resolves;
  - the log has a `suspend` row with the reason;
  - the firehose has `takendown` (existing behaviour, asserted again).
- Enable writes `unsuspend`, and delete writes `delete_account`
  (`pending`, then `done`). Its row survives the deletion, with
  `target_name` kept.
- A disable or enable POST with no body works (no 415).
- With the switch off, disable, enable and delete write no log rows and
  their confirmation pages are unchanged (snapshot of the rendered HTML
  against today's).

**Notifications**

- The author gets `moderation_warning` with `action: delete_statuses` and
  the status ids. A limit gives `silence`.
- **No warning** for a dismiss or resolve, nor for a `failed` or `pending`
  removal.
- **`admin.report`:** an admin gets one while the report is open, with the
  reporter as `account`, and not after it is resolved. A non-admin never
  does. A report whose reporter was deleted gives none.
- **Ids:** the new ids sort by time among the existing ones (a warning
  newer than a mention comes first, and an older one after it).
  `GET /notifications/{id}` finds them, and `unread_count` against the
  marker counts them.
- Both kinds can be dismissed, raw and percent-encoded.

**Console and guards**

- Every new POST is refused cross-origin (the same-origin guard).
- **The member remove page:** removes a record by at-uri and by pod URL;
  refuses an IRI belonging to another member.
- Limiting or disabling yourself or the last admin is refused.
- Reason length is limited to 1000 characters.

**Invariants**

- `architecture` tests: the Mastodon crate still never writes. Moderation
  writes live in `server`.
- `storage_invariants`: held resources are ordinary LDP resources in the
  member's pod, with no new graphs outside `/~/`.

**Final gate:** the full suite in `ONE_WRITE_PATH / PROFILE_SYNC /
MEDIA_SYNC / MASTODON_TIER_1 / INSTANCE_MODERATION` =

- `0 1 0 0 0` (production today);
- `0 1 1 1 1` (after the big deploy);
- `0 1 0 0 1` (moderation without Tier 1 or media);
- `1 1 1 1 1`.

## Rollout

Part of the big deploy (memory "Big deploy batch").

1. **Push with the switch off:** the migration runs, and nothing else
   changes.
2. **Flip `MASTODON_TIER_1`.**
3. **Flip `INSTANCE_MODERATION`.**
4. **Check on test.brolly.cc first**, with every switch flipped:
   - file a report from a second account;
   - remove a post and a Bluesky record (from the member remove page), and
     watch the record vanish from bsky.app;
   - restore it;
   - limit, suspend and unsuspend.

## Decisions

- **D1. One switch, `INSTANCE_MODERATION`,** independent of
  `MASTODON_TIER_1` and flipped after it. Per instance, on `AppState`;
  never a global.
- **D2. Removal copies into a hold, then deletes. It doesn't hide or
  destroy.**
  - An overlay (a takedown list consulted at every read surface) would make
    the repo diverge from the pod, would need a check on every surface, and
    would make the recovery pass "heal" taken-down records back in.
  - A deletion would destroy member data on a moderator's judgment.
  - A copy into the member's own hold, then the ordinary delete, keeps ADR
    0022's invariants (the repo is a projection of `/~/at/`, the pod holds
    everything). It reuses the delete paths, which already tell every
    surface and the network.
  - The hold keeps the carrier `Create` so restore puts the outbox back.

  Recorded in ADR 0028.
- **D3. The hold is owner-only by rule, not by ACL.** Marked resources
  under `/~/moderation/held/` are refused to everyone but the owner in
  `pod.rs` and the other `AppState`-aware checks. A member can't re-publish
  removed content in place by editing an ACL, and can still read, export,
  delete or copy it.
- **D4. The Bluesky takedown of a record is a delete commit,** not a PDS
  `takedownRef`. Our PDS has no admin API and Bluesky's AppView honours
  deletes. The account takedown stays the existing `#account takendown`.
- **D5. Report evidence is snapshotted at filing** and purged 180 days
  after resolution, or after the target's deletion. Evidence is moderation
  data (admin-only, Postgres). The reporter could already read it. Without
  it, an author deleting a post erases the case.
- **D6. Limit exists, and has no Bluesky effect.** It covers Mastodon's
  "silence"; on the ATProto side it would need a label (D10).
- **D7. Suspension is the existing disable,** now with a reason, a report
  link and an audit row. There's no separate suspend state.
- **D8. Admins are the moderators.** There's no separate role yet, and the
  audit log names the person.
- **D9. Instance domain blocks are deferred** until federation. Member
  domain blocks (Tier 1) are enough while every account is local.
- **D10. No labeler yet.** It's a separate service with its own DID,
  signing key and subscription model, and it belongs with Spaces or
  federation.
- **D11. No inbound takedowns from Bluesky's moderation service.**
  `com.atproto.admin.*` needs an admin-auth model we don't have. Bluesky's
  AppView already moderates what it shows.
- **D12. Only marked resources are held.** A member's own
  `/~/moderation/held/` content carries no mark and is untouched, so no
  startup check is needed.
- **D13. Restore doesn't redeliver.** Re-sending a `Create` would notify
  people again for an old post. A restored post comes back where it lives
  (profile, threads, public timelines), not into home timelines.
- **D14. Pod-touching actions are recorded before they start** (`pending`,
  then `done` or `failed`), so nothing in a pod is ever unexplained by the
  log.

## Where this has to guess

1. **Mastodon 4.3's `moderation_warning` and `admin.report` notification
   shapes** are taken from the API docs. Stock clients that don't know the
   types drop them, which is harmless.
2. **The `/~/moderation/` name could collide** with a member's own folder
   (M3, D12). Only the instance's marked resources are held, so the cost
   of a collision is the member seeing instance-made items in their
   folder.
3. **180 days of evidence retention** is a judgment, not a legal reading.
   It's one const, `EVIDENCE_RETENTION`, to change if the operator's
   jurisdiction says otherwise.

## What this changes in the code

- **New:**
  - `server/src/moderation.rs`: the switch, `remove_post`,
    `restore_post`, limit and unlimit, the cache, notices, and the pass
    step;
  - `server/src/moderation_db.rs`;
  - `adapters/solid/src/hold.rs`: `is_held` and the hold vocabulary;
  - `server/templates/admin/{reports,report,moderation,remove}.html`;
  - `migrations/20261218000001_instance_moderation.sql`;
  - `docs/architecture/adr/0028-a-removal-moves-into-the-members-hold.md`;
  - `server/tests/instance_moderation.rs`.
- **Changed:**
  - `server/src/admin.rs`: the pages, actions, tabs and overview figure,
    the confirmation page's reason, the `Form` extractors, and the media
    route;
  - `server/src/lib.rs`: AppState, routes, and the same-origin entries;
  - `server/src/main.rs`;
  - `server/src/pod.rs`: the held-path refusal and `WAC-Allow`;
  - `server/src/social.rs`: `can_read`;
  - `server/src/profile.rs` and `adapters/atproto/src/profile.rs`: the
    held checks;
  - `server/src/mastodon_api.rs`: `delete_note` factored out, the
    `limited` filters, the Account's `limited`, and notices in
    `notifications_for`;
  - `server/src/mastodon_social.rs`: the tag timeline filter;
  - `server/src/mastodon_moderation.rs`: evidence at filing;
  - `server/src/mastodon_search.rs`: the limited filter;
  - `server/src/xrpc.rs`: `commit_write` made `pub(crate)`;
  - `server/src/recovery.rs`: the moderation step;
  - `server/src/account.rs`: the dashboard notices;
  - `test-support`, and the AppState sweep;
  - `migrations/checksums.txt` and `migrations/README.md`;
  - `docs/social-api.md`: limited accounts and the notification types.
