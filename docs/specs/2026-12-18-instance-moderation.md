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
It moves into a part of the author's pod that only they can read, so they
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
    ADD COLUMN evidence_purge_after timestamptz;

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
    reason         text NOT NULL DEFAULT '' CHECK (char_length(reason) <= 1000),
    created_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX moderation_actions_recent ON moderation_actions (created_at DESC);
CREATE INDEX moderation_actions_target ON moderation_actions (target_id, created_at DESC);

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
- **The `checksums.txt` line and a `migrations/README.md` row**
  (`instance_moderation*` → brolly-server) come with it.

A store module, `server/src/moderation_db.rs` (instance data, so server-side
like `ratelimit`, not in `identity`), holds every query: open and resolved
report pages, one report, resolving, evidence insert and read and purge,
action insert and pages, limits set, clear and list.

### M2. Report evidence (D5)

With the switch on, `mastodon_moderation::report` captures evidence in the
same transaction as the `reports` insert. Tier 1 already validated each
status as the target's and readable by the reporter. For each one, it
stores the note's JSON-LD-as-JSON, as `collection::read_record` returns it,
in `report_evidence.object`.

- **What is stored:** text, `contentMap`, `to`/`cc`, `attachment` IRIs and
  media types, `inReplyTo`, `published`, `tag`. Media bytes are not stored.
  The attachment IRIs are, and M4 moves an attachment into the hold with the
  post, so evidence survives removal. It does not survive the author
  deleting the media.
- **Only what the reporter could already read:** a reporter can't
  snapshot anything they can't see, because Tier 1 refuses unreadable ids
  with 422.
- **Retention:** when a report is resolved or dismissed,
  `evidence_purge_after = now() + 180 days` (`EVIDENCE_RETENTION`, a
  const). The minute pass's moderation step deletes evidence rows whose
  report is past `evidence_purge_after`, a bounded batch of 100 reports a
  tick. Open reports keep their evidence. A reopened report doesn't exist:
  a second report is a new row.
- **Rendering:** the detail page shows each reported status twice:
  - **Now:** the live note through `social::can_read` as the admin, or
    "removed by a moderator" (the held copy), or "deleted by the author".
  - **When reported:** the snapshot, sanitized by the same
    `brolly_mastodon::sanitize` path as any status.

### M3. The hold: where a removed post goes (D2, D3, ADR 0028)

A removal **moves** the post from its public place into
`/~/moderation/held/` in the author's own pod, then removes it from its
public place through the ordinary delete path. Nothing is kept outside the
pod, and nothing is destroyed.

- **Layout:**
  - `/~/moderation/held/notes/<id>` for a Mastodon note (from
    `/~/notes/<id>`);
  - `/~/moderation/held/at/<nsid>/<rkey>` for a Bluesky record (from
    `/~/at/<nsid>/<rkey>`);
  - `/~/moderation/held/media/<name>` for an attachment or blob the removed
    post references and no live post of the author's still references.

  Each held resource gets a `.meta` with `brolly:heldAt`, `brolly:heldBy`
  (the action id), `brolly:heldFrom` (the original IRI) and
  `brolly:heldFor` (`remove_post`).
- **Only the owner reads it (the overlay):** `adapters/solid/src/ldp.rs`
  `check` gains one rule. When moderation is on, a non-owner subject gets
  `false` for any mode on any path under `/~/moderation/held/`, whatever
  the ACLs say. The owner short-circuit stays first.
  - The member can still read, export and delete their held posts. They
    can't publish them from there, even by writing a public ACL.
  - The rule is in the one function every Solid read and write goes
    through. The Mastodon API and XRPC never serve held paths: no status id
    or record path points there.
  - **How the flag reaches `ldp`:** `ldp` has some twenty entry points
    and no config struct, and threading a flag through all of them would
    touch every caller. So the flag is a process-wide
    `brolly_solid::ldp::HOLD_OVERLAY: AtomicBool` (default false).
    - `main.rs` sets it from `AppState::instance_moderation`, once, before
      serving.
    - The test harness sets it from `brolly_test_support::instance_moderation()`.
      That helper reads the same env var for the whole test process, so
      every test in a run agrees.
    - This is the only global in the change. It is written once and read on
      the Solid hot path (one relaxed load and a prefix test).
- **The container is created on first use** inside the instance's write,
  with an owner-only `.acl`. That means `/~/moderation/` and its ACL are
  created the way `/~/at/` is (`layout::ensure`).

  Pods are plain Solid (memory) and this is a new protocol-made folder. It
  exists only in pods that have had a post removed, so most pods never get
  it.
- **A pod may already have its own `/~/moderation/`:** at the flip, the
  startup step logs each member pod with a non-empty `/~/moderation/held/`
  that no held `.meta` marks (D12). It doesn't change them. The overlay
  then hides that container from everyone but the owner, so a member who
  happened to publish something there loses that publication.

  The chance is small, the log names them, and the alternative (a dotted
  or random name) is worse for Solid apps. Recorded in "Where this has to
  guess".

### M4. Removing a post

`moderation::remove_post(state, moderator, target_user, iri, reason,
report_id)` runs under the member's lock (`member_locks`), as record writes
do.

1. **Classify the IRI:**
   - `https://<user>.<base>/~/notes/<id>` → a note;
   - `https://<user>.<base>/~/at/<nsid>/<rkey>` → a record;
   - `at://<did>/<nsid>/<rkey>` → a record, resolved to the member by DID;
   - anything else → refused ("this isn't a post the instance can
     remove").
2. **Copy into the hold:** read the resource and its `.acl` (notes) and
   write `held/...` with the `.meta`.
   - **Attachments:** for each attachment IRI under `/~/media/` (Mastodon
     notes) or each blob CID the record references (ATProto, resolved to
     `/~/media/` by `brolly:blobDigest`), check that no other live
     note or record of the author's references it:
     - ATProto: `blob_index::referenced_any` minus this record;
     - notes: a `quads_for_pattern` on `as:attachment` over `/~/notes/`.

     If nothing else references it, move it into `held/media/` too. Moving
     it also takes it out of media cleanup's reach (ADR 0026), because held
     media carries no `uploadedVia` mark.
3. **Delete the original through the ordinary path:**
   - **Note:** the same code `DELETE /api/v1/statuses/{id}` runs, factored
     out as `mastodon_api::delete_note(state, author, note_iri)`. It
     delivers a `Delete` to the original audience, so followers' inbox
     copies, index pointers and reply pointers go, plus Tier 1's
     `inbox::remove_with_object` for boosts' embedded copies.
   - **Record:** a `PlannedWrite::delete(collection, rkey)` through
     `xrpc::commit_write`, made `pub(crate)` and given an `Author::Instance`
     marker for the log. The repo deletes the record in a signed commit and
     the firehose carries the delete, so relays and the AppView drop it.
     This is the Bluesky takedown for a record (D4).
4. **Write the audit row** with `subject_iri` and `held_iri`, and the
   member notice (M7).

**Failure order:** the hold is written before the delete. If the delete
fails, the held copy stays and the action row is written with an error
note. The console shows "removal failed; the post is still public; try
again". A retry finds the held copy already present (same path, compared
by content) and goes straight to the delete. A held copy is never removed
by a failure.

**Removing a removed post** finds nothing at the original IRI and refuses
with "already removed". Removing a post its author deleted refuses the same
way, and the evidence snapshot is what remains.

### M5. Restoring a post

`moderation::restore_post(state, moderator, action_id)`, from the audit log
or the report page:

- **Note:** move `held/notes/<id>` (and its `.acl`) back to
  `/~/notes/<id>`, and held media back to `/~/media/`. The note is
  re-indexed the way a new public note is (its index and reply pointers).
  - It is **not redelivered**. Inbox copies removed by the `Delete` don't
    come back, and followers see it again only on the author's profile, in
    threads and on public timelines. The console says so on the
    confirmation page.
  - The status id is the same, because the note id is unchanged.
- **Record:** a `PlannedWrite::create(collection, rkey, record)` through
  `commit_write`. It's the same at-uri with a new CID, as a fresh commit.
  Blobs move back first, so the write path's blob verification finds them.
- **Restoring when the original path is occupied** (the author posted at
  that rkey, or the note id was reused, which can't happen with ULIDs) is
  refused, and the held copy stays.
- **Audit:** a `restore_post` row pointing at the original action. The
  original row isn't edited.

### M6. Limiting an account (D6)

A limited account (Mastodon calls it "silenced", later "limited") is kept off
the instance's public places but not cut off from people who follow it.
With moderation on and the target in `account_limits`:

- **Public and tag timelines:** their posts are excluded, unless the
  viewer follows them (`mastodon_api::public_timeline` and Tier 1's tag
  timeline, filtering rows by author).
- **Directory and search:** excluded from `/api/v1/directory`, and from
  `/api/v2/search` accounts and statuses for viewers who don't follow them.
  An exact `acct` lookup (`/api/v1/accounts/lookup`, and resolve with an
  exact handle) still finds them, as Mastodon does.
- **Notifications:** a mention, favourite or boost from a limited account
  to someone who doesn't follow them is dropped from that person's
  notifications and the unread count. It's filtered when notifications are
  rendered, so lifting the limit brings them back.
- **The Account entity:** `limited: true` for everyone but the account
  itself. Mastodon's clients show "this account has been limited by the
  moderators".
- **Unchanged:** their own timelines, posting, following, DMs to people
  who follow them, and the Solid pod.
- **Bluesky:** nothing. The PDS has no limit concept; that would be a
  label, and the labeler is deferred (D10).

**Cost:** `moderation_db::limited_ids(pool)` is one query of a small table
per request that renders a public list. It's cached for 30 seconds in
`AppState` (an `RwLock<(Instant, HashSet<Uuid>)>`, single-flight like
Tier 1's directory cache) and cleared on every limit or unlimit.

### M7. Telling people

- **The member acted on:**
  - A Mastodon `moderation_warning` notification (Mastodon 4.3's type) with
    an `AccountWarning` entity:
    - `id` = the action id;
    - `action`: `delete_statuses` for a removal, `silence` for a limit,
      `none` for a restore or unlimit (as an informational note);
    - `text` = the reason;
    - `status_ids` (removal);
    - `created_at`;
    - `target_account` (themselves);
    - `appeal: null`.
  - Notifications come from the audit log (`moderation_actions WHERE
    target_id = viewer`, newest 50), merged into Tier 1's notification list
    by time. Dismissing one goes into Tier 1's `dismissed` set as usual. Ids
    are `w|<action id>`.
  - The dashboard (`/account`) shows the same list as "Moderation notices",
    with the reason and the date. The held posts are named by their
    original IRI and the place in the pod where they are now.
  - Suspension isn't notified: the member can't sign in. Mastodon's
    `suspend` warning is shown when they're unsuspended, as a `none` note
    that says what happened.
- **Admins:** an `admin.report` notification for each open report, newest
  50 (`reports WHERE resolved_at IS NULL`).
  - The notification carries the Mastodon `Report` entity: `id`,
    `action_taken`, `category`, `comment`, `forwarded`, `created_at`,
    `status_ids`, and `target_account`.
  - It's shown only to members with the `admin` role. It's ephemeral: it
    disappears from the list once the report is resolved, like Mastodon's
    filter.
  - Ids are `r|<report id>`.

### M8. The console

New routes, each answering 404 with moderation off. They're registered
always and gated in the handler, so the router shape doesn't change. Admin
only, through `require_admin`.

| Route | What |
|---|---|
| `GET /admin/reports` | Open reports, newest first, 50 a page (`?resolved=1` for resolved). Each row: target, reporter, category, how many posts, age. |
| `GET /admin/reports/{id}` | Detail: who and when, the comment, each status (now and when reported, M2), the target's prior actions (the last 10 audit rows for them), and the action forms. |
| `POST /admin/reports/{id}/remove` | `iri[]` (a subset of the report's statuses) and `reason`, then M4 for each. Resolves the report `actioned` when every reported status is removed or gone. |
| `POST /admin/reports/{id}/dismiss` | `reason`. Resolves `dismissed`. |
| `POST /admin/reports/{id}/resolve` | `reason`. Resolves `actioned` without a further action (for when the action was taken elsewhere). |
| `GET/POST /admin/users/{username}/limit`, `POST .../unlimit` | Confirmation page and action. A report id is optional (`?report=`). |
| `GET/POST /admin/users/{username}/disable` | **Existing.** With moderation on, the confirmation page gains a reason field and an optional report id; the action writes `suspend` to the log. Enable writes `unsuspend`, delete writes `delete_account`. |
| `GET /admin/moderation` | The audit log, newest first, 100 a page, filterable by member (`?member=`). Rows link to the report, and `remove_post` rows have a Restore button. |
| `POST /admin/moderation/{action_id}/restore` | M5 (with a confirmation page at the GET). |

- **Guards:**
  - The same-origin list gains `/admin/reports/`, `/admin/moderation/` and
    `/admin/users/` (already a prefix).
  - `guard` applies to limit and disable: not yourself, not the last
    active admin.
  - A post can be removed from any member, admins included. An admin
    removing their own post is allowed and logged.
- **Tabs:** a "Reports" tab (with the open count, e.g. "Reports (3)") and a
  "Moderation log" tab appear only with moderation on. The overview gains
  an "Open reports" figure.
- **Templates:**
  - new: `admin/reports.html`, `admin/report.html`, `admin/moderation.html`;
  - `admin/confirm.html` gains optional `reason` and `report` fields.

  No inline script (the console's CSP), plain forms.

### M9. Bluesky, in one place (D4)

| Action | What Bluesky's network sees |
|---|---|
| Remove a record | A signed commit deleting it. Relays and the AppView drop it. `getRecord` answers not found, `getRepo` no longer contains it, and `getBlob` 404s for blobs no other record references (Tier 1/4d's index). |
| Restore a record | A commit creating it again at the same at-uri. |
| Remove a Mastodon note | Nothing. Notes aren't in the repo (favourites and likes separate; notes are `/~/notes/`). |
| Suspend | `#account active:false status:takendown` (existing). Every repo surface answers `AccountTakedown` or `RepoTakendown` (existing). |
| Unsuspend | `#account active:true` (existing). |
| Limit | Nothing (D6). |
| Delete account | `#account status:deleted` (existing). |

There's no new firehose event kind and no new XRPC surface.

### M10. The switch

`pub const INSTANCE_MODERATION: bool = false;` in a new
`server/src/moderation.rs`, documented like `MASTODON_TIER_1`. Only
`main.rs` reads it, into `AppState::instance_moderation` (and
`brolly-admin` where it builds an `AppState`). There's a
`brolly_test_support::instance_moderation()` env helper
(`BROLLY_TEST_INSTANCE_MODERATION`), and the AppState-literal sweep is done
as for `mastodon_tier_1`.

With it **off**:

- the routes in M8 answer 404, and the existing disable/enable/delete
  confirmation pages render exactly as today;
- no evidence is captured, and Tier 1 reports insert exactly as today;
- the `ldp` overlay is inert;
- notifications have no new types, the Account has no `limited`, and no
  list is filtered.

It is useful with `MASTODON_TIER_1` off too: the queue shows reports filed
earlier, and the admin actions work. Without Tier 1 nobody can file a new
report, but removal, limit and suspend work from the member list. The spec
doesn't couple the two switches; the flip order is Tier 1 first, then this
switch.

### M11. Errors

| Case | Answer |
|---|---|
| Any M8 route with moderation off | 404 |
| A non-admin | as today's console (redirect to login, or 404 for a member) |
| Unknown report or action id | 404 |
| Remove: IRI not in the report | 400, re-render with "that post isn't part of this report" |
| Remove: not a note or record IRI | 400, "this isn't a post the instance can remove" |
| Remove: already removed, or deleted by the author | 400, "already removed" or "deleted by the author", and the report stays open |
| Remove: delete step failed | 500 page, "removal failed; the post is still public; try again"; the action row records the failure |
| Restore: original path occupied | 400, "the author has a post there now; nothing was restored" |
| Limit or disable: yourself or the last admin | 400 (existing `guard` wording) |
| Reason over 1000 characters | 400, "a reason is at most 1000 characters" |

## Data flow (switch on)

1. **Filing:** a member files a report (Tier 1). The row, the evidence and
   an `admin.report` notification appear for admins.
2. **Removing:** an admin opens the report and removes two posts. Each is
   copied into the author's hold, then deleted through the author's own
   delete path:
   - the note's followers lose their inbox copies;
   - the record leaves the repo in a commit and relays drop it.

   The audit log gets two rows, the report resolves `actioned`, and the
   author gets a `moderation_warning`.
3. **Purging:** 180 days later, the pass purges the evidence.
4. **Restoring:** later, an admin restores one post from the log. It moves
   back and is re-indexed (the note) or re-committed (the record), the log
   gets a `restore_post` row, and the author gets a note.

## Testing

New binary `server/tests/instance_moderation.rs`, plus additions to the
existing ones. Every test runs with the switch on unless it says off.

**Queue and evidence**

- A filed report appears on `/admin/reports` for an admin, and is 404 for a
  member and with the switch off.
- Evidence is captured at filing. Then the author deletes the post: the
  detail page shows "deleted by the author" and the snapshot.
- Evidence snapshots are sanitized when rendered (a `<script>` in a note
  posted by a Solid client doesn't render).
- After resolution, `evidence_purge_after` is 180 days out. The purge step
  deletes evidence past it and leaves an open report's evidence alone.
- With the switch off, reports insert with no evidence (the Tier 1 path).

**Removal and the hold**

- **Removing a note:**
  - it is at `held/notes/<id>` with its `.meta`;
  - `GET /api/v1/statuses/{id}` is 404 for everyone;
  - a follower's home timeline no longer has it;
  - the public timeline doesn't list it.
- **Removing a record:**
  - `getRecord` is not found and the record is gone from `getRepo`;
  - the firehose carries a commit with a delete op for that path;
  - the record is at `held/at/<nsid>/<rkey>`;
  - `ONE_WRITE_PATH` on and off.
- **Attachments:**
  - a removed note's sole attachment moves to `held/media/` and is 404
    over HTTP for others;
  - an attachment also used by another live note stays put.
- **A removed record's blob:**
  - it moves to `held/media/`;
  - `getBlob` 404s;
  - media cleanup never deletes it (held media is unmarked).
- **The overlay:**
  - an anonymous `GET`, another member, and a Solid app with public grants
    on the held resource are all refused;
  - the owner reads it and can delete it;
  - a public ACL the owner writes onto `held/` doesn't open it;
  - with the switch off, the overlay is inert.
- **Removal failure:** with the delete step forced to fail (a refused
  firehose insert, as in the xrpc tests), the held copy exists, the action
  row records the failure, and a retry completes.
- Removing an already-removed or author-deleted post answers "already
  removed".

**Restore**

- A restored note answers by the same status id, is back on the public
  timeline and isn't redelivered (the follower's inbox doesn't get it back).
- A restored record is back in `getRecord` with a new CID, and the firehose
  has the create.
- A restore whose path is occupied is refused, and the held copy stays.

**Limit**

- **Who sees a limited account's posts:**
  - they're excluded from the public and tag timelines for a non-follower;
  - a follower still sees them there;
  - a non-follower's directory and search leave them out;
  - an exact lookup still finds them.
- **Notifications:** a limited account's mention of a non-follower doesn't
  notify; their mention of a follower does. Unlimit brings the hidden
  notification back.
- **The Account entity:** `limited: true` for others; the account itself
  doesn't see it.
- The cache is cleared on change: limit, then the very next public timeline
  excludes them.

**Suspend and the log**

- **Suspending from a report:**
  - the report resolves;
  - the log has a `suspend` row with the reason;
  - the firehose has `takendown` (existing behaviour, asserted again).
- Enable writes `unsuspend`, and delete writes `delete_account`. Its row
  survives the deletion, with `target_name` kept.
- With the switch off, disable, enable and delete write no log rows and
  their confirmation pages are unchanged (snapshot of the rendered HTML
  against today's).

**Notifications**

- The author gets `moderation_warning` with `action: delete_statuses` and
  the status ids. A limit gives `silence`.
- An admin gets `admin.report` while the report is open, and not after it
  is resolved. A non-admin never does.
- Both id forms, `w|` and `r|`, can be dismissed, raw and percent-encoded.

**Console and guards**

- Every new POST is refused cross-origin (the same-origin guard).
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
- `0 1 0 0 1` (moderation without Tier 1);
- `1 1 1 1 1`.

## Rollout

Part of the big deploy (memory "Big deploy batch").

1. **Push with the switch off:** the migration runs, and nothing else
   changes.
2. **Flip `MASTODON_TIER_1`.**
3. **Flip `INSTANCE_MODERATION`.** At startup with it on, the server logs
   any pod with an unmarked `/~/moderation/held/` (M3).
4. **Check on test.brolly.cc first**, with every switch flipped:
   - file a report from a second account;
   - remove a post and a Bluesky record, and watch the record vanish from
     bsky.app;
   - restore it;
   - limit, suspend and unsuspend.

## Decisions

- **D1. One switch, `INSTANCE_MODERATION`,** independent of
  `MASTODON_TIER_1` and flipped after it.
- **D2. Removal moves, it doesn't hide or destroy.** An overlay (a
  takedown list consulted at every read surface) would make the repo
  diverge from the pod, would need a check on every surface, and would make
  the recovery pass "heal" taken-down records back in. A deletion would
  destroy member data on a moderator's judgment. A move into the member's
  own hold keeps ADR 0022's invariants (the repo is a projection of
  `/~/at/`, the pod holds everything) and reuses the delete paths, which
  already tell every surface and the network. Recorded in ADR 0028.
- **D3. The hold is owner-only by rule, not by ACL.** It's one check in
  `ldp::check`, so a member can't re-publish removed content by editing an
  ACL, and can still read, export and delete it.
- **D4. The Bluesky takedown of a record is a delete commit,** not a PDS
  `takedownRef`. Our PDS has no admin API and Bluesky's AppView honours
  deletes. The account takedown stays the existing `#account takendown`.
- **D5. Report evidence is snapshotted at filing** and purged 180 days
  after resolution. Evidence is moderation data (admin-only, Postgres). The
  reporter could already read it. Without it, an author deleting a post
  erases the case.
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
- **D12. An existing, unmarked `/~/moderation/held/` is logged, not
  moved.**
- **D13. Restore doesn't redeliver.** Re-sending a `Create` would notify
  people again for an old post. A restored post comes back where it lives,
  not into timelines.

## Where this has to guess

1. **Mastodon 4.3's `moderation_warning` and `admin.report` notification
   shapes** are taken from the API docs. Stock clients that don't know the
   types drop them, which is harmless.
2. **The `/~/moderation/` name could collide** with a member's own folder
   (M3, D12). We judge that a small risk, and it's logged at the flip.
3. **180 days of evidence retention** is a judgment, not a legal reading.
   It's one const, `EVIDENCE_RETENTION`, to change if the operator's
   jurisdiction says otherwise.

## What this changes in the code

- **New:**
  - `server/src/moderation.rs`: the switch, `remove_post`,
    `restore_post`, limit and unlimit, the startup check, and the pass
    step;
  - `server/src/moderation_db.rs`;
  - `server/templates/admin/{reports,report,moderation}.html`;
  - `migrations/20261218000001_instance_moderation.sql`;
  - `docs/architecture/adr/0028-a-removal-moves-into-the-members-hold.md`;
  - `server/tests/instance_moderation.rs`.
- **Changed:**
  - `server/src/admin.rs`: the pages, actions, tabs and overview figure,
    and the confirmation page's reason;
  - `server/src/lib.rs`: AppState, routes, and the same-origin entries;
  - `server/src/main.rs`;
  - `adapters/solid/src/ldp.rs`: the overlay;
  - `server/src/mastodon_api.rs`: `delete_note` factored out, the
    `limited` filters, the Account's `limited`, and notification merging;
  - `server/src/mastodon_moderation.rs`: evidence at filing;
  - `server/src/mastodon_search.rs`: the limited filter;
  - `server/src/xrpc.rs`: `commit_write` made `pub(crate)`;
  - `server/src/recovery.rs`: the moderation step;
  - `server/src/account.rs`: the dashboard notices;
  - `test-support`, and the AppState sweep;
  - `migrations/checksums.txt` and `migrations/README.md`;
  - `docs/social-api.md`: limited accounts and the notification types.
