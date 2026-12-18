# Mastodon Tiers 2–3, and the Bluesky account items

<!-- doc-paths: skip -->
<!-- The spec names files this part creates (the tier 2, lists, filters,
     polls, streaming, push and scheduled modules, the bluesky account
     module, two migrations, ADR 0030), so not every path it cites resolves
     until it lands. -->

**Status:** Drafted 2026-12-18. The operator's word on this item is "Just
get it all done and working with switches on", so every design decision is
taken here, numbered at the end (D1…), with no separate approval round.
The Mastodon facts come from Mastodon's API documentation
(docs.joinmastodon.org, the `methods/`, `entities/` and `methods/streaming`
pages) and the behaviour stock clients depend on (Phanpy, Elk, Ivory, the
official app). The Web Push facts come from RFC 8030, RFC 8291 and RFC 8292.
The ATProto facts come from the lexicons and the reference PDS.

**Builds on:** Mastodon Tier 1 (`docs/specs/2026-12-17-mastodon-tier-1.md`,
ADR 0027) and instance moderation (`docs/specs/2026-12-18-instance-moderation.md`,
ADR 0028), both committed locally and on test.brolly.cc. Everything here
assumes Tier 1's render path (`mastodon_api::render`, `translate::Context`),
its settings adapter (`adapters/mastodon/src/settings.rs`), its `Renderer` (`social.rs`: `readable`, `timeline_row`, `can_read`) and its notification ids (`{time}|{kind}|…`).

**Standing constraints this spec obeys:**

- The pod is the truth (ADR 0022). Every member choice (a bookmark, a list,
  a filter, a followed tag, a note on an account, a vote, a scheduled post,
  an edit's history) is a pod resource. Postgres holds only what the
  instance runs on (memory "Postgres is admin-only"): here, push
  subscriptions (bound to OAuth tokens, which are already Postgres rows), the
  instance's VAPID key, the due-queue of scheduled posts (pointers, never
  content), and a member's custom Bluesky handle (routing, like the
  username).
- Protocol state is interop data: member settings are documents in
  `/~/settings/`, registered in the private type index (Tier 1's pattern).
- A Mastodon action never acts on Bluesky (memory "Favourites and likes
  separate"; ADR 0027 D3). Edits and polls are no exception (D3 here).
- Federation stays off (ADR 0016). Everything is local; AS2 shapes are the
  federated ones so turning federation on later needs no data migration.
- New behaviour ships dormant behind four switches (S1), each read only in
  `main.rs` into `AppState`, each with a `BROLLY_TEST_*` helper. With every
  switch off, production answers exactly as today.

## What exists today

Read from the tree at `a87948b` (local main, Tier 1 and moderation in).

- **Stubs** (`adapters/mastodon/src/instance.rs`, `EMPTY_READS`):
  `/api/v1/lists`, `/api/v1/filters`, `/api/v2/filters`, `/api/v1/bookmarks`,
  `/api/v1/scheduled_statuses`, plus announcements, trends and suggestions.
  `/api/v1/featured_tags` and `/api/v1/accounts/{id}/featured_tags` are routed
  by Tier 1 to `[]`. Everything else under `/api/` is the JSON 404 wildcard,
  including `PUT /statuses/{id}`, `/polls/*`, `/streaming`, `/push/*`,
  `/followed_tags`, `/tags/*`, `/endorsements` and `/accounts/{id}/note`.
- **Instance entities** advertise no `streaming` URL and no VAPID key;
  `max_featured_tags` is 0.
- **Posting** (`mastodon_api::create_status`, `outbox::deliver`) writes the
  author's activity, note and outbox entry, then delivers in-process to each
  recipient's inbox (`deliver_locally`, outbox.rs:872) and the instance index
  (public notes). There is no `Update` for notes: the processor
  (`adapters/activitypub/src/processor.rs`) handles `Create`, `Delete`,
  `Follow`, `Accept`, `Reject`, `Undo`, `Like`, `Announce`.
- **Notifications** are computed at read from the pod
  (`mastodon_api::notifications_for`, mastodon_api.rs:2832): follows and
  requests from the follows graph; mentions, favourites and boosts from
  inbox entries; moderation warnings and admin reports from Postgres
  (moderation). No event is produced anywhere when something arrives.
- **Follow** takes no options: `reblogs`, `notify` and `languages` are
  ignored; `showing_reblogs` is hardcoded true and `notifying` false.
- **Bluesky account management.** `appview::PROTECTED` lists the
  account-management methods that never forward. Of those, the server
  implements `getSession`, `createAppPassword`, `listAppPasswords` and
  `revokeAppPassword`. `identity.updateHandle`, the email methods, password
  reset, `deactivateAccount`, `activateAccount`, `requestAccountDelete`,
  `deleteAccount`, `getAccountInviteCodes` and `checkAccountStatus` answer
  501. bsky.app's Settings → Account shows a generic error for each.
- **Handles** are `username.base` (`identity/src/webid.rs`, `handle`), and
  `xrpc::member_by_handle` (xrpc.rs:920) accepts nothing else. The PLC
  operation log is `atproto_plc_operations`; `plc::rotate_signing_key` is the
  pattern for an update operation.
- **Chat.** `chat.bsky.*` calls carry `atproto-proxy:
  did:web:api.bsky.chat#bsky_chat`. The proxy (`xrpc.rs`, about line 4356)
  resolves a named service through its DID document for an authenticated
  caller, and `appview::is_privileged` requires a credential that may use
  chat (a full session, an app password created with the chat privilege, or
  OAuth with `transition:chat.bsky`). Nobody has checked it end to end
  against the real chat service.

## The promise

A member using Phanpy, Elk, Ivory or the official app finds every feature
those apps put on screen working, inside the instance:

- bookmarks; editing a post, with its history; polls, voting and results;
  lists and list timelines; content filters that warn or hide, everywhere;
  following hashtags into the home timeline; featured hashtags and featured
  accounts on a profile; private notes on accounts; muting a thread;
  following with boosts off or with notifications on; scheduling a post;
- the timeline and notifications update live, without pulling to refresh;
- the phone buzzes for a mention, a favourite, a follow, even with the app
  closed.

A member using bsky.app finds Settings → Account answering: they can switch
to a custom domain handle and back, chat works, and anything that would
change the whole account (email, password, deactivation, deletion) says
plainly where to do it.

All of it is in the member's pod except what only the server can use.

## Goals

1. Tier 2: bookmarks, edits with history and source, polls, lists, filters
   (v1 and v2), followed tags, featured tags, endorsements, account notes,
   thread mutes, follow options. (Switch `MASTODON_TIER_2`.)
2. Scheduled statuses. (`MASTODON_TIER_2`.)
3. Streaming over WebSocket, every stream stock clients open. (Switch
   `MASTODON_STREAMING`.)
4. Web Push. (Switch `MASTODON_PUSH`.)
5. bsky.app's account settings: custom handles, chat verified, clear answers
   for the rest. (Switch `BLUESKY_ACCOUNT`.)
6. With every switch off, every answer is today's, byte for byte, and no
   migration changes production behaviour.

## Non-goals

- **Trends, announcements, suggestions, translation.** Trends need a content
  index the instance deliberately doesn't keep (greenfield D5); the rest
  have nobody to produce them. Their stubs stay.
- **Server-sent-events streaming** (`/api/v1/streaming/user` as SSE). Every
  client named above uses the WebSocket; SSE is legacy (D11).
- **Push for poll endings.** Poll-ended notifications are computed at read
  (T5); nothing fires when a poll closes, so there's no push for it (D13).
- **Federation** of any of it (ADR 0016).
- **Bluesky projection** of any Mastodon action, edits and polls included
  (D3).
- **Account management from bsky.app** (email, password, deactivation,
  deletion). One account spans Solid, Mastodon and Bluesky; the dashboard is
  where the member sees all of it (D18).
- **Changing a member's brolly username** through a handle change. The
  username is the pod's host, the WebID, the Mastodon `acct`; renaming is a
  separate, much larger piece of work (D17).

## Design

### S1. The switches

```rust
// server/src/tier_2.rs
/// Mastodon Tier 2 (spec 2026-12-18): bookmarks, edits, polls, lists,
/// filters, followed and featured tags, endorsements, notes, thread mutes,
/// follow options, scheduled statuses. Only main.rs reads it, into
/// AppState::mastodon_tier_2, and only together with MASTODON_TIER_1.
pub const MASTODON_TIER_2: bool = false;

// server/src/streaming.rs
pub const MASTODON_STREAMING: bool = false;

// server/src/push.rs
pub const MASTODON_PUSH: bool = false;

// server/src/bluesky_account.rs
pub const BLUESKY_ACCOUNT: bool = false;
```

- `AppState` gains `mastodon_tier_2`, `mastodon_streaming`, `mastodon_push`,
  `bluesky_account: bool`. `main.rs` sets the three Mastodon ones to
  `CONST && MASTODON_TIER_1` (they render through Tier 1's path and filter
  through its `Filter`); `bluesky_account` stands alone.
- `brolly_test_support::{mastodon_tier_2, mastodon_streaming, mastodon_push,
  bluesky_account}()` read `BROLLY_TEST_MASTODON_TIER_2`,
  `BROLLY_TEST_MASTODON_STREAMING`, `BROLLY_TEST_MASTODON_PUSH`,
  `BROLLY_TEST_BLUESKY_ACCOUNT`; each Mastodon helper ANDs with
  `mastodon_tier_1()` so tests see what production would. Every `AppState`
  literal in the test files gains the four fields (the sweep, as for
  `mastodon_tier_1`).
- Streaming and push are separate switches because push makes outbound
  requests to third-party push services, and streaming holds long-lived
  connections: each wants its own flip and its own rollback.
- Off: every route added here answers exactly what it answers today (the
  stub or the JSON 404), the instance entities are unchanged, nothing is
  produced on the event bus (S2), no worker starts.
- Turning a switch off after it was on loses nothing: pod documents stay,
  unread; Postgres rows stay. Push subscriptions keep their rows and receive
  nothing; scheduled posts that fall due while off are published at the
  next start with the switch on (late, and the ScheduledStatus says so in
  the log).

### S2. The event bus

Live updates (streaming, T13) and push (T14) both need to know when
something arrives for a member. Today nothing says so: notifications are
computed at read.

- `AppState::events: tokio::sync::broadcast::Sender<social::Event>`,
  capacity 4096, created in `main.rs` (and in the test literals with
  `social::events()`), always present. A send with no receiver is a no-op
  (`broadcast::Sender::send` errors, and the error is ignored).
- **The bus carries pointers, never content.** Every consumer re-renders
  through the REST path, as the viewer, so access checks, blocks, mutes,
  limits and filters apply exactly as they do on a pull.

```rust
pub enum Event {
    /// An activity landed in a member's inbox (`deliver_locally`, after the
    /// pod write succeeded).
    Delivered { recipient: Uuid, activity: String, kind: Kind, received: String },
    /// A public note was indexed (`process_instance`): the public and tag
    /// streams.
    Public { note: String, author: String, tags: Vec<String>, has_media: bool },
    /// A status was deleted: `id` is the status id; recipients are the
    /// members whose inboxes held it (None: public, every stream).
    Deleted { id: String, recipients: Option<Vec<Uuid>> },
    /// A status was edited (T3).
    Edited { note: String, recipients: Option<Vec<Uuid>> },
    /// A member's filters changed (T7): `filters_changed`.
    FiltersChanged { member: Uuid },
    /// A follow or request arrived (the follows graph, not the inbox).
    Followed { recipient: Uuid, follower: String, pending: bool },
    /// A moderation warning or an admin report notification (moderation).
    Notice { recipient: Uuid, notification_id: String },
}
pub enum Kind { Create, Like, Announce, Update, Vote, Other }
```

- Producers, each gated by `state.mastodon_streaming || state.mastodon_push`
  (so the off answer is "nothing sent"):
  - `outbox::deliver_locally`, after `Ok(())`: `Delivered`, and `Followed`
    when `follow_lifecycle::on_follow` recorded an edge.
  - `outbox::deliver` after `process_instance`: `Public` for public notes.
  - the delete path (`delete_status`, the processor's `Delete` delivery,
    moderation's removal): `Deleted`.
  - the edit path (T3): `Edited`.
  - the filter writers (T7): `FiltersChanged`.
  - `moderation_db` inserts of warnings and admin-report rows: `Notice`.
- **One process.** `broadcast` is in-process. The instance runs one replica
  (Railway, one service); a second replica would see only its own events.
  Recorded in ADR 0030 with the way out (Postgres `LISTEN/NOTIFY` carrying
  the same pointer events) if it ever scales out.
- A slow consumer gets `RecvError::Lagged(n)` and carries on: it missed n
  events, as a Mastodon client that reconnects does. Streaming clients
  refetch on reconnect; push loses those pushes (logged at `warn`).

### S3. Where each new kind of member state lives

| State | Pod resource | Readable by | Why there |
|---|---|---|---|
| Bookmarks | `/~/bookmarks/{status-id}`, one per bookmark, container ACL owner-only | owner | unbounded; one resource each means no whole-document rewrite per click |
| Lists | `/~/settings/lists` (`brolly:MastodonLists`) | owner | few, small |
| Filters | `/~/settings/filters` (`brolly:MastodonFilters`) | owner | few, small |
| Followed tags, account notes, thread mutes, own poll votes | `/~/settings/mastodon` (Tier 1's `brolly:MastodonSettings`), new entry kinds | owner | Tier 1's document; small |
| Featured tags, endorsements | `/~/settings/featured` (`brolly:FeaturedOnProfile`), public-read ACL | everyone | shown on the public profile |
| Follow options | on the viewer's `Following` edge in the follows graph | owner | they qualify the edge |
| Edit history | `/~/edits/{status-id}`, ACL copied from the note | whoever may read the note | the note's own audience |
| Poll | inside the note (an AS2 `Question`) | the note's audience | the federated shape |
| Votes | the voter's `Create` in `/~/activities/`, delivered to the poll author's inbox | voter, author | the federated shape; counted at read like favourites (ADR 0027 D2) |
| Scheduled posts | `/~/scheduled/{ulid}`, owner-only | owner | the content; Postgres holds only the due time |

- Every new settings document is registered in the private type index with
  Tier 1's `brolly_store::type_index::register`; the `/~/bookmarks/`,
  `/~/edits/` and `/~/scheduled/` containers are registered as instance
  containers of `brolly:Bookmark`, `brolly:EditHistory`,
  `brolly:ScheduledStatus`.
- Writes follow Tier 1: read, change the struct, re-encode whole, `w.put`,
  under `Pod::write`.
- Caps (422 above them, T16): 50 lists, 500 accounts per list, 100 filters,
  100 keywords and 100 statuses per filter, 1000 followed tags, 10 featured
  tags, 50 endorsements, 2000 characters per account note, 300 scheduled
  posts and 25 due on any one day (Mastodon's own limits where it has them).

### T1. Bookmarks

- `POST /api/v1/statuses/{id}/bookmark`: `Renderer::readable` (Tier 1) or 404;
  write `/~/bookmarks/{status-id}` (turtle: `<#it> a brolly:Bookmark;
  brolly:status <note IRI>; dct:created "…"`); idempotent; answer the
  Status with `bookmarked: true`.
- `POST /statuses/{id}/unbookmark`: delete the resource if present; answer
  the Status (404 if the status is unreadable, as Mastodon does; the
  bookmark is removed either way).
- `GET /api/v1/bookmarks`: list the container, read each, newest `dct:created`
  first; render each through `Renderer::readable` (unreadable or deleted ones are
  skipped, not removed); paging by `max_id`/`min_id`/`since_id` over the
  created time key (`social::fixed_width(created)|status-id`), `limit`
  20/40, `Link` header as Tier 1's favourites.
- `translate::Context.flags.bookmarked` is filled for the viewer by one
  `exists` check per rendered status (a resource lookup, no listing).
- When a status is deleted, bookmarks of it stay until read (skipped); the
  owner's own Solid apps see a dangling pointer, which is what a bookmark of
  a deleted web page is.

### T2. Account notes, thread mutes, follow options

**Notes.** `POST /api/v1/accounts/{id}/note {comment}` writes or (empty
comment) removes `#note-{sha256(actor)[..16]}` (`brolly:AccountNote`,
`brolly:agent <actor>`, `brolly:comment`) in `/~/settings/mastodon`; answers
the Relationship. `Relationship.note` reads it. Over 2000 characters: 422.

**Thread mutes.** `POST /api/v1/statuses/{id}/mute` and `/unmute`: allowed
when the viewer wrote the status or a status in its thread, or is mentioned
in it (Mastodon's rule), else 422 `Validation failed: …`. Stored as
`#thread-{root status id}` (`brolly:ThreadMute`, `brolly:status <root IRI>`)
in `/~/settings/mastodon`. The thread root is found by following
`inReplyTo` up through Tier 1's reply pointers (bounded at 64 hops). Effect:
`notifications_for` drops mention, favourite, reblog, poll and update
notifications whose status is in a muted thread (the root is looked up per
status, cached per call); `Status.muted` is true for statuses in a muted
thread.

**Follow options.** `POST /api/v1/accounts/{id}/follow` reads `reblogs`
(default true), `notify` (default false) and `languages` (array). The
viewer's `Following` (or `Requested`) edge gains `brolly:showReblogs false`
(only written when false), `brolly:notify true` (only when true),
`brolly:language "xx"` (repeated). A follow request carries them over when
accepted. Posting to `follow` again when already following updates the
options only (no new `Follow` activity), as Mastodon does.
- `Relationship.showing_reblogs`, `notifying`, `languages` read them.
- Home (and lists) drop boosts by an account followed with
  `showReblogs false`; drop posts not in `languages` when the note has a
  language and the list is non-empty.
- `notify true` produces `status` notifications: `notifications_for` adds,
  for each followed-with-notify actor, their `Create`s in the viewer's inbox
  that aren't replies (kind `status`, id `{received}|status|{activity}`).

### T3. Edits

`PUT /api/v1/statuses/{id}` (`write:statuses`), body `status`,
`spoiler_text`, `sensitive`, `language`, `media_ids[]`,
`media_attributes[][id|description|focus]`, `poll[…]`.

- Only the author; the status must be a note they wrote (not a boost): else
  404 (someone else's) or 422 (a boost).
- Visibility can't change (Mastodon's rule): the audience, `to` and `cc` are
  kept; the edit's new mentions are added to `cc` for `public`, `unlisted`,
  `private`, and to `to` for `direct`, so a newly mentioned member receives
  it (Mastodon does the same).
- **Pod writes, in one `Pod::write`:**
  1. Append the current version to `/~/edits/{status-id}` (create it, with
     the note's ACL copied, on the first edit). The document holds one
     `brolly:EditVersion` per version, `#v{n}`, with `as:content`,
     `as:summary`, `as:sensitive`, the source text, `brolly:attachment`
     pointers to media, the poll options if any, and `dct:created` (the
     version's own time: `published` for the first, the previous `updated`
     after).
  2. Rewrite the note in place, same IRI, with the new content (compose runs
     again: escaping, mentions, hashtags, sanitizing), `updated` = now,
     `source` updated.
  3. Write an `Update` activity (ULID id) in `/~/activities/`, object the
     new note, embedded; add it to the outbox collection (AS2-correct;
     account statuses and every outbox reader already select by type, and
     each gets a test that it ignores `Update`).
- **Delivery.** `outbox::deliver` with the `Update`: recipients are the
  note's recipients now (followers, plus mentioned members old and new).
  Processor gains `Update` (behind `process_member_with`'s `tier_2` flag):
  if the inbox holds a `Create` whose object is the note and whose actor is
  the `Update`'s actor, replace the embedded note graph with the new one; if
  not (a newly mentioned member), store the `Update` as an inbox entry with
  the note embedded, which every reader that takes `Create` also takes
  (`collection::timeline`'s type list gains `Update`, deduplicated by object
  IRI, so one note never shows twice). The instance index updates the
  pointer's filter keys (tags) for a public note. An `Update` whose actor
  doesn't own the note is refused (`ForeignObject`), as `Delete` is.
- **Media.** Media dropped from a note but kept by a history version stay;
  the media cleanup (ADR 0026) treats a medium referenced by any
  `/~/edits/` document as referenced. Deleting the status deletes its
  `/~/edits/{id}` document, after which the cleanup removes what nothing
  references.
- **Entities.** Status gains `edited_at` (the note's `updated`).
  `GET /statuses/{id}/history`: `StatusEdit[]`, oldest first, ending with
  the current version (`content`, `spoiler_text`, `sensitive`, `created_at`,
  `account`, `media_attachments`, `emojis: []`, `poll` with option titles
  only), only if the viewer may read the status. `GET
  /statuses/{id}/source`: `{id, text, spoiler_text}` for the author only.
- **Notifications.** `update`: for each `Announce` in the viewer's own
  outbox (within the notification window) whose note's `updated` is later
  than the boost, one notification `{updated}|update|{note}`. Mastodon
  notifies those who boosted; computed at read like every other kind.
- **Bluesky.** Nothing (D3): Mastodon notes never projected.
- **Deleting a status** also deletes its edit history document, in the same
  pod write.
- **Moderation** (ADR 0028). A removal holds `/~/edits/{id}` with the note
  (copied into the hold beside it, then deleted with it), and a restore puts
  it back; the `Update` activities in the outbox are held and restored as
  the `Create` is. Without this, a removed post's earlier versions would stay
  readable by its audience.
- **Limits.** An edit counts against the posting rate limit as a post does;
  edits are refused after a status has 50 versions (422).

### T4. Polls

**Creating.** `POST /api/v1/statuses` (and `PUT` in an edit) with
`poll[options][]` (2–4, each 1–50 characters), `poll[expires_in]` (300 s to
30 days), `poll[multiple]`, `poll[hide_totals]`. A poll and `media_ids`
together: 422 (Mastodon's rule). The note is written as an AS2 `Question`:

```json
{ "type": "Question", "id": "…/~/notes/{ulid}", "content": "…",
  "oneOf": [ {"type": "Note", "name": "Yes"}, {"type": "Note", "name": "No"} ],
  "endTime": "2026-12-19T10:00:00Z",
  "brolly:hideTotals": false }
```

`anyOf` instead of `oneOf` when `multiple`. Every reader that takes a
`Note` object takes a `Question` (the type checks in `translate`, `timeline`,
search, context, account statuses gain `Question`; each gets a test).

**Voting.** `POST /api/v1/polls/{id}/votes {choices[]}`:

- the viewer must be able to read the status (`Renderer::readable`), else 404;
- expired: 422 `Validation failed: The poll has already ended`;
- already voted: 422 `Validation failed: You have already voted on this poll`;
- a choice out of range, or more than one on a single-choice poll: 422;
- the author may vote in their own poll (Mastodon allows it).

The vote is one `Create` per choice (the federated shape Mastodon sends):
activity ULID in the voter's `/~/activities/`, object
`{type: Note, name: "<option title>", inReplyTo: <question IRI>,
attributedTo: <voter>, to: [<author>]}`, ACL voter and author. It is **not**
added to the voter's outbox collection, so it never shows as a post.
Delivered to the author only (`outbox::deliver` with an explicit recipient
list). The voter's `/~/settings/mastodon` gains `#vote-{sha256(question)[..16]}`
with the chosen indexes, so `voted`/`own_votes` are one read.

**Counting.** At read, from the author's inbox (as favourites are, ADR 0027
D2): `Create`s whose object has a `name`, no `content`, and `inReplyTo` the
question; one voter counted once per option, later duplicates ignored;
votes received after `endTime` ignored. `votes_count` is the number of
votes, `voters_count` the number of distinct voters. With `hide_totals`
true, counts are `null` for everyone but the author until the poll ends.

**Vote entries never appear as statuses.** `timeline::home`, conversations,
context, search and notifications skip an inbox `Create` whose object is a
vote (`translate::is_vote`: a `Note` with `name`, no `content`, `inReplyTo`
set). A test per reader.

**Edits** (T3) that change the options reset the poll: the new `Question`
carries `brolly:pollStartedAt` = the edit time, and votes received before it
are ignored; voters' `#vote-` entries for the old version are ignored by
comparing their stored `startedAt`.

**Entities.** `Poll`: `id` (the status id), `expires_at`, `expired`,
`multiple`, `votes_count`, `voters_count`, `options[{title, votes_count}]`,
`emojis: []`, `voted`, `own_votes`. `GET /api/v1/polls/{id}` answers it
(`Renderer::readable`, else 404). The Status carries it as `poll`.

**Notifications.** `poll`, computed at read: for the author, each own
`Question` in the outbox whose `endTime` fell inside the notification
window and is past; for a voter, each `#vote-` entry whose poll ended inside
the window (the poll is read to find `endTime`). The id is
`{endTime}|poll|{question}`.

### T5. Lists

`/~/settings/lists`: `#list-{uuid}` entries (`brolly:MastodonList`,
`dct:title`, `brolly:repliesPolicy` `followed|list|none`, `brolly:exclusive`,
`brolly:member <actor>` repeated).

- `GET /api/v1/lists`, `GET /lists/{id}`, `POST /lists {title,
  replies_policy, exclusive}`, `PUT /lists/{id}`, `DELETE /lists/{id}`.
- `GET /lists/{id}/accounts` (Link paged, `limit` 40/80; `limit=0` means
  all), `POST /lists/{id}/accounts {account_ids[]}` (each must be followed
  by the viewer: 422 `Validation failed: You must follow this account
  first`; blocked: 422), `DELETE /lists/{id}/accounts`.
- `GET /api/v1/accounts/{id}/lists`: the viewer's lists holding the account.
- Unfollowing (and blocking) removes the account from every list, in the
  same pod write as the unfollow (Mastodon does the same).
- `GET /api/v1/timelines/list/{id}`: the home timeline's rows (Tier 1's
  `home_with`) kept when the row's actor is a member; boosts by members
  kept (subject to `showReblogs`); replies by policy: `followed` keeps a
  reply to anyone the viewer follows, `list` a reply to a member, `none` no
  replies. Paging as home.
- `exclusive`: home drops rows whose actor is a member of any exclusive
  list.

### T6. Followed tags, featured tags, endorsements

**Followed tags.** `#followed-tag-{tag}` (`brolly:FollowedTag`,
`brolly:tag "name"`, lower-cased NFC, Tier 1's tag key) in
`/~/settings/mastodon`.
- `GET /api/v1/followed_tags` (Link paged), `GET /api/v1/tags/{name}`
  (`Tag` with `following`, `history: []`), `POST /tags/{name}/follow`,
  `POST /tags/{name}/unfollow`. An invalid tag name (Tier 1's hashtag rule):
  404.
- Home merges public notes carrying a followed tag, from the instance
  index's tag key (Tier 1), through `Renderer::readable` and the `Filter`, deduplicated
  against inbox rows by note IRI, newest first, paged on the same time key.
  Merging reads at most the newest 400 tag hits per page request.

**Featured tags.** `/~/settings/featured`, public-read (ACL: owner full,
`foaf:Agent` read). `#featured-tag-{tag}`.
- `GET /api/v1/featured_tags` (own), `POST /featured_tags {name}`, `DELETE
  /featured_tags/{id}` (id = the tag name), `GET
  /featured_tags/suggestions` (the viewer's ten most used tags in their last
  200 outbox notes), `GET /api/v1/accounts/{id}/featured_tags` (anyone, from
  the target's public document). `FeaturedTag.statuses_count` and
  `last_status_at` are counted over the target's public and unlisted outbox
  notes with that tag (bounded to the newest 2000).
- Instance `configuration.accounts.max_featured_tags` = 10 with the switch on.
- `GET /api/v1/accounts/{id}/statuses?tagged=x` filters by tag (Tier 1's
  account statuses gain the parameter).

**Endorsements** (featured accounts). `#endorse-{sha256(actor)[..16]}` in
the same public document.
- `POST /api/v1/accounts/{id}/pin` (must follow: 422 otherwise),
  `/unpin`, `GET /api/v1/endorsements` (own, Link paged), `GET
  /api/v1/accounts/{id}/endorsements` (anyone, from the public document,
  blocks applied). `Relationship.endorsed`.
- Instance `configuration.accounts.max_pinned_accounts`: not advertised
  (Mastodon doesn't); 50 is enforced.

### T7. Filters

`/~/settings/filters`: `#filter-{uuid}` (`brolly:MastodonFilter`,
`dct:title`, `brolly:context` repeated (`home`, `notifications`, `public`,
`thread`, `account`), `brolly:action` `warn|hide|blur`, `brolly:expiresAt`),
each with `#keyword-{uuid}` (`brolly:keyword`, `brolly:wholeWord`) and
`#status-{uuid}` (`brolly:status <note IRI>`) entries pointing at it.

- v2: `GET/POST /api/v2/filters`, `GET/PUT/DELETE /api/v2/filters/{id}`
  (PUT takes `keywords_attributes[][id|keyword|whole_word|_destroy]`),
  `GET/POST /api/v2/filters/{id}/keywords`, `GET/PUT/DELETE
  /api/v2/filters/keywords/{id}`, `GET/POST /api/v2/filters/{id}/statuses`,
  `GET/DELETE /api/v2/filters/statuses/{id}`.
- v1 (deprecated, still read by some clients): `GET /api/v1/filters` lists
  one v1 `Filter` per keyword (Mastodon 4's mapping); `POST`, `PUT`,
  `DELETE /api/v1/filters/{id}` create, change or remove a v2 filter with
  that one keyword (the v1 id is the keyword id). `irreversible: true` maps
  to `hide`.
- **Matching** (`brolly_mastodon::filter`, pure): the status's text is its
  `content` with tags stripped and entities decoded, plus `spoiler_text`,
  media descriptions and poll option titles, joined by newlines.
  Case-insensitive (Unicode simple case folding). `whole_word`: the keyword
  must sit between non-word characters or the text's ends, where a word
  character is alphanumeric or `_` (Mastodon's `\b` behaviour); a keyword
  that starts or ends with a non-word character skips that boundary check
  (also Mastodon's). Status filters match the status or, for a boost, the
  boosted status. Expired filters match nothing.
- **Applying.** `render` takes the context (`home` for home and lists,
  `public` for public and tag, `thread` for context and status by id,
  `account` for account statuses, `notifications`). A match with `hide`
  drops the status (and its notification); `warn` and `blur` add
  `filtered: [FilterResult{filter, keyword_matches, status_matches}]` to the
  Status. A boost is matched on the boosted status. The viewer's own
  statuses are never filtered (Mastodon's rule).
- Each filter change produces `FiltersChanged` (S2), which streaming sends as
  `filters_changed`.

### T8. Scheduled statuses

`POST /api/v1/statuses` with `scheduled_at` at least 5 minutes ahead (else
422 `Validation failed: Scheduled at The scheduled date must be in the
future`, Mastodon's wording) answers a `ScheduledStatus` instead of
posting.

- **Pod.** `/~/scheduled/{ulid}` (owner-only; turtle with
  `brolly:ScheduledStatus`, `brolly:scheduledAt`, `brolly:params` as the JSON
  of the original request's params, `brolly:attachment <medium>` for each
  `media_ids` medium).
- **Postgres.** `scheduled_statuses (id text PK /*the ulid*/, user_id uuid
  NOT NULL REFERENCES users ON DELETE CASCADE, due_at timestamptz NOT NULL,
  attempts int NOT NULL DEFAULT 0, last_error text, created_at timestamptz
  NOT NULL DEFAULT now())`, index on `due_at`. Only the pointer and the due
  time: the queue the instance runs on.
- **Publishing.** The minute pass (`recovery.rs`) gains `publish_due`: rows
  with `due_at <= now()`, oldest first, at most 50 per pass; for each, read
  the pod resource, call the same function `create_status` calls
  (`mastodon_api::post_status(state, user, params, now)`, extracted), then
  delete the resource and the row in that order. A failure increments
  `attempts` and records `last_error`; after 5 attempts the row and resource
  stay and the member sees it in the list with no further tries (the
  ScheduledStatus is still listed; the dashboard notice says it failed). An
  inactive member's rows are skipped, not failed.
- **Resource without a row** (crash between the writes): the minute pass
  doesn't see it; `GET /scheduled_statuses` lists from the pod and re-inserts
  a missing row (pod is the truth). **Row without a resource:** the pass
  deletes the row.
- **Endpoints.** `GET /api/v1/scheduled_statuses` (from the pod, Link paged
  by id), `GET /scheduled_statuses/{id}`, `PUT /scheduled_statuses/{id}
  {scheduled_at}` (pod and row in that order), `DELETE` (resource, then row).
  Limits: 300 scheduled, 25 due on the same UTC day: 422 with Mastodon's
  messages.
- **Media.** The media cleanup (ADR 0026) treats a medium named by any
  `/~/scheduled/` resource as referenced.

### T9. Notifications, extended

The notification kinds added (`status`, `update`, `poll`) are computed at
read inside `notifications_for`, like Tier 1's, with ids
`{time}|{kind}|{pointer}` so paging, markers and unread counts stay
ordered. The `types[]` and `exclude_types[]` parameters and the push alerts
use Mastodon's names. Thread mutes (T2) and `hide` filters (T7) drop
notifications there, so the list, `GET /notifications/{id}`, unread count,
streaming and push agree.

### T10. Instance and entity changes (switch on)

- v1 instance: `urls.streaming_api` = `wss://{base}` (streaming on);
  v2: `configuration.urls.streaming` the same; `configuration.vapid.public_key`
  (push on); `configuration.accounts.max_featured_tags` 10;
  `configuration.polls` = `{max_options: 4, max_characters_per_option: 50,
  min_expiration: 300, max_expiration: 2629746}` (Tier 2 on).
- `Application` entities (app registration and `verify_credentials`) gain
  `vapid_key` (push on).
- Status: `edited_at`, `bookmarked`, `muted` (thread), `poll`, `filtered`.
- Relationship: `showing_reblogs`, `notifying`, `languages`, `note`,
  `endorsed`.

### T11. Routes added

| Route | Switch | Scope |
|---|---|---|
| `POST /statuses/{id}/bookmark`, `/unbookmark`, `GET /bookmarks` | tier 2 | `write:bookmarks`, `read:bookmarks` |
| `PUT /statuses/{id}`, `GET /statuses/{id}/history`, `/source` | tier 2 | `write:statuses`, `read:statuses` |
| `GET /polls/{id}`, `POST /polls/{id}/votes` | tier 2 | `read:statuses`, `write:statuses` |
| `/lists…`, `/timelines/list/{id}`, `/accounts/{id}/lists` | tier 2 | `read:lists`, `write:lists` |
| `/api/v1/filters…`, `/api/v2/filters…` | tier 2 | `read:filters`, `write:filters` |
| `/followed_tags`, `/tags/{name}`, `/tags/{name}/follow`, `/unfollow` | tier 2 | `read:follows`, `write:follows` |
| `/featured_tags…` (write), `/featured_tags/suggestions` | tier 2 | `write:accounts`, `read:accounts` |
| `/endorsements`, `/accounts/{id}/pin`, `/unpin`, `/accounts/{id}/endorsements` | tier 2 | `read:accounts`, `write:accounts` |
| `POST /accounts/{id}/note` | tier 2 | `write:accounts` |
| `POST /statuses/{id}/mute`, `/unmute` | tier 2 | `write:mutes` |
| `/scheduled_statuses…` | tier 2 | `read:statuses`, `write:statuses` |
| `GET /api/v1/streaming` (WebSocket), `GET /api/v1/streaming/health` | streaming | `read`, `read:statuses`, `read:notifications` |
| `/api/v1/push/subscription` (GET, POST, PUT, DELETE) | push | `push` |

- Paths in `EMPTY_READS` that become routes (`lists`, `filters` v1 and v2,
  `bookmarks`, `scheduled_statuses`) leave it; their off answers become
  named consts (`LISTS_OFF = "[]"`, …), served by the routed handler after
  the same auth check, as Tier 1 did for favourites.
- Off: each new route answers what the wildcard answers today (JSON 404),
  except the formerly stubbed reads, which answer their stub. Each test file
  has an `off` test per route group.
- Scopes: the existing `scope_ok` with Mastodon's granular names. `push` is
  already an accepted scope (`SOLID_SCOPES`, `consent.rs`; registration
  doesn't validate scopes); a token without it gets 403 on push routes.

### T12. Status rendering under the new state

`mastodon_api::render` (Tier 1) gains `RenderContext { filters, context,
bookmarks: bool, thread_mutes }`, built once per request
(`social::ViewerState::load(state, viewer, now)`: the viewer's filters,
thread mutes, followed tags, lists, follow options, read in one pod read),
so a timeline page costs one settings read plus one bookmark existence check
per status.

### T13. Streaming

**Connecting.** `GET /api/v1/streaming` (any host the API answers on) with
`Upgrade: websocket`. Token from `Authorization: Bearer`, the
`Sec-WebSocket-Protocol` header (echoed back), or `access_token` in the
query (all three are used by real clients). A missing or bad token: 401
before the upgrade. Scope `read`, `read:statuses` or `read:notifications`
(the latter only for `user:notification`).

**Streams** (query `stream`, or messages `{"type":"subscribe","stream":…,
"tag"|"list":…}` and `unsubscribe`, on one connection):

| Stream | Events |
|---|---|
| `user` | `update` (home rows, lists ignored), `notification`, `delete`, `status.update`, `filters_changed`, `conversation` |
| `user:notification` | `notification` |
| `public`, `public:local`, `public:remote` | `update`, `delete`, `status.update` for public notes (remote = local: federation off) |
| `public:media`, `public:local:media`, `public:remote:media` | the same, notes with media only |
| `hashtag`, `hashtag:local` | public notes carrying `tag` |
| `list` | rows the list timeline would show (T5); `list` must be the viewer's |
| `direct` | `conversation` |

Frames are Mastodon's: `{"stream":["user"],"event":"update","payload":"<JSON
string>"}`; `delete`'s payload is the bare status id.

**Producing frames.** Each connection holds a `broadcast::Receiver` and the
viewer's `ViewerState` (refreshed on `FiltersChanged` for that viewer, and
every 60 s). For each event:

- `Delivered { recipient = viewer }`: read the inbox entry, and send what the
  REST path would: an `update` if `home_with` would show the row (and the
  matching `list` streams' updates), a `notification` if `notifications_for`
  would list it (one id lookup), a `conversation` for a direct note.
- `Followed { recipient = viewer }`: a `notification` (`follow` or
  `follow_request`).
- `Public`: for public streams, `Renderer::readable` + `Filter` + `public` filters;
  for `hashtag` streams, tag match; for the `user` stream, a followed-tag
  match (T6).
- `Deleted`: `delete` to every stream the viewer may have seen it on (for
  `None` recipients, every public subscriber; otherwise the listed
  recipients' `user` streams).
- `Edited`: `status.update` with the re-rendered status.
- `Notice { recipient = viewer }`: a `notification`.

Rendering happens on the connection's task, with no pod read held across an
`.await` (Tier 1's rule).

**Health and limits.** `GET /api/v1/streaming/health` answers `OK`
(`text/plain`) with the switch on. Ping every 30 s; close on a missed pong
after 60 s. The token is re-checked every 60 s; a revoked or expired token
closes the socket (code 4001). At most 16 connections per member and 2000
in all: the 17th gets 429 before the upgrade. Messages larger than 4 KB from
the client close the socket.

**Instance.** `urls.streaming_api`/`configuration.urls.streaming` =
`wss://{base}` (T10), so clients connect to the API host.

### T14. Web Push

**Subscription.** `POST /api/v1/push/subscription` with
`subscription[endpoint]`, `subscription[keys][p256dh]`,
`subscription[keys][auth]`, `subscription[standard]` (ignored: we always
send RFC 8291 `aes128gcm`, which is what `standard: true` means), and
`data[alerts][mention|status|reblog|follow|follow_request|favourite|poll|update|admin.sign_up|admin.report]`,
`data[policy]` (`all|followed|follower|none`). One subscription per access
token (Mastodon's model); a second POST replaces it. `GET` answers it or
404; `PUT` changes `data` only; `DELETE` removes it and answers `{}`.
Answer: `WebPushSubscription{id, endpoint, standard: true, alerts,
server_key, policy}`.

- **Validation.** The endpoint is `https`, a host name (not an IP literal),
  at most 2048 bytes; `p256dh` decodes (base64url) to a 65-byte uncompressed
  P-256 point on the curve; `auth` decodes to 16 bytes. Else 422.
- **Storage** (Postgres, D14): `push_subscriptions (token_hash text PK
  REFERENCES mastodon_tokens (token_hash) ON DELETE CASCADE, user_id uuid NOT NULL
  REFERENCES users ON DELETE CASCADE, endpoint text NOT NULL, p256dh bytea
  NOT NULL, auth bytea NOT NULL, alerts jsonb NOT NULL, policy text NOT
  NULL CHECK (policy IN ('all','followed','follower','none')), failures int
  NOT NULL DEFAULT 0, created_at, updated_at)`, index on `user_id`. A
  token is revoked by setting `revoked_at`, never deleted (`revoke_token`,
  `revoke_all_for_user`, the suspension sweep), so the cascade alone never
  fires: each of those also deletes the token's `push_subscriptions` rows
  (R7).
- **The VAPID key** (D15): one P-256 key pair, created on first start with
  the push switch on, in `instance_vapid_key (id smallint PK CHECK (id = 1),
  private_key bytea NOT NULL, public_key bytea NOT NULL, created_at)`, loaded
  like the DPoP nonce secret. Never rotated (rotating would orphan every
  subscription). `server_key` and `vapid_key` are its public key, base64url
  uncompressed.

**Sending.** A push worker (`push::run`, spawned in `main.rs` when the
switch is on) subscribes to the bus:

1. For `Delivered`, `Followed` and `Notice` events, load the recipient's
   subscriptions (one query); none: done.
2. Resolve the notification as the recipient would see it:
   `notifications_for` with a filter on the single id the event names (the
   same function the REST list uses, so mutes, blocks, thread mutes, limits
   and `hide` filters apply). Nothing: done.
3. For each subscription, check `alerts[type]` and `policy` (`followed`:
   the actor is someone the recipient follows; `follower`: someone who
   follows the recipient; `none`: nothing).
4. Payload (JSON, Mastodon's shape): `{access_token, preferred_locale: "en",
   notification_id, notification_type, icon, title, body}`. Mastodon puts
   the subscription's token in `access_token` so the app can fetch the
   notification; ours are stored hashed (`mastodon_tokens.token_hash`), so
   the server can't, and sends `""` (D16). `title` is Mastodon's English
   phrasing ("alice mentioned you", "alice favourited your post", …); `body`
   is the status text, tags stripped, at most 140 characters; `icon` the
   actor's avatar URL. The whole payload is at most 3 KB (the body is
   truncated further if needed).
5. Encrypt per RFC 8291 (`aes128gcm`, one record, ECDH with an ephemeral
   P-256 key, HKDF-SHA-256, the auth secret), sign a VAPID JWT per RFC 8292
   (ES256, `aud` = the endpoint's origin, `exp` = now + 12 h, `sub` =
   `mailto:{admin email}` or `https://{base}` when none), and POST through
   `client_metadata::hardened_http` (public addresses only, no redirects,
   10 s timeout) with `TTL: 172800`, `Urgency: normal`, `Content-Encoding:
   aes128gcm`, `Authorization: vapid t=…, k=…`.
6. `201`/`202`: reset `failures`. `404`/`410`: delete the subscription.
   `413`: log, drop. `429`/`5xx`/network: `failures += 1`, one retry after 30
   s for that one push; after 50 consecutive failures, delete.

- At most 8 pushes in flight; a per-endpoint-origin limit of 20 per second.
  A member's pushes are sent in event order.
- Crates: `aes-gcm` 0.11 and `hkdf` 0.13 (matching `sha2` 0.11 and `p256`
  0.14); `p256` moves from server dev-dependencies to dependencies with
  `ecdh`. `deny.toml` is checked for duplicate versions, `hickory-resolver`'s
  included. No web-push crate (they pull OpenSSL).

### T15. The Bluesky account items

All behind `BLUESKY_ACCOUNT`; off, each answers today's 501.

**Chat (verify, and fix what fails).**
- A test drives `chat.bsky.convo.listConvos` with
  `atproto-proxy: did:web:api.bsky.chat#bsky_chat` against a fake resolver
  and fake chat service, and asserts: the DID document is resolved; the
  forwarded request carries a service-auth JWT with `aud =
  did:web:api.bsky.chat`, `lxm = chat.bsky.convo.listConvos`, signed by the
  member's key; the credential's chat privilege is required (an app password
  without it: 400 `InvalidToken`, already so). If any assertion fails today,
  the fix is in this task.
- Live check on test.brolly.cc (Rollout): open Messages in bsky.app, send a
  message to another account, receive one; set "Allow new messages from" (a
  `chat.bsky.actor.declaration` record through `putRecord`).
- Not a switch matter: if it works today, nothing changes. The switch gates
  only the new methods below.

**Custom handles: `com.atproto.identity.updateHandle {handle}`.**
Allowed (D17):
- the member's own default `username.base`: clears a custom handle;
- a domain not under `base` that resolves to the member's DID, by DNS TXT
  `_atproto.{handle}` = `did={did}` or by HTTPS
  `https://{handle}/.well-known/atproto-did` = `{did}` (either is enough;
  DNS is tried first; both through public-address-only resolution, 5 s
  each).

Refused:
- any other name under `base` (it would be another member's subdomain, or
  a username change): 400 `InvalidHandle` `Handle must be your default
  handle or a domain you control`;
- a handle another member holds: 400 `HandleNotAvailable`;
- a syntactically invalid handle (the ATProto handle syntax): 400
  `InvalidHandle`;
- a domain that doesn't resolve to the DID: 400 `InvalidHandle` `Handle
  does not resolve to your DID; check the DNS record or the
  .well-known/atproto-did file`;
- a member on the derived `did:web` (no PLC identity yet): 400
  `InvalidRequest` `Your identity can't change handles yet`;
- any caller but a primary-password session or the dashboard cookie (the
  rule `CallerKind::may_manage_app_passwords` already applies: OAuth's
  `transition:generic` excludes account management, and app passwords may
  not manage the account): 400 `InvalidToken` `Bad token method`.

Steps, under the member lock (PLC operations chain on `prev`):
1. Verify as above.
2. Build the PLC update: the previous operation from
   `atproto_plc_operations`, `alsoKnownAs = ["at://{handle}"]`, signed with
   the member's rotation key (`plc::update_handle`, shaped like
   `rotate_signing_key`); submit when `BROLLY_PLC_SUBMIT` is on; log it.
3. Store `users.atproto_handle` (new nullable column, lower-cased, unique;
   `NULL` = the default handle).
4. Emit `#identity` with the new handle (the firehose path provisioning
   uses).
5. Answer `200 {}`.

A failure at 2 changes nothing; at 3 (after the PLC accepted) the minute
pass's reconciliation reads the latest PLC operation's `alsoKnownAs` for
members whose stored handle differs and repairs the column (the PLC
directory is the truth for the handle, as the pod is for content).

Effects of a custom handle:
- `resolveHandle`, `createSession`'s identifier, `describeRepo`,
  `getSession` and every `handle` field the PDS writes use it
  (`xrpc::member_by_handle` also matches `users.atproto_handle`).
- Unchanged: the username, the member's subdomain and pod URLs, the WebID,
  the Mastodon `acct`, the `did:web` document's `alsoKnownAs` (which names
  the subdomain, a separate identity).
- The dashboard shows "Bluesky handle: {handle}" (read-only).
- Rate limit: `Gate::HandleChange`, 10 per day per member.

**The other account methods.** Answered, not forwarded, never 501:
- `com.atproto.server.requestEmailUpdate`, `updateEmail`,
  `requestEmailConfirmation`, `confirmEmail`, `requestPasswordReset`,
  `resetPassword`, `deactivateAccount`, `activateAccount`,
  `requestAccountDelete`, `deleteAccount`: 400 `InvalidRequest` with
  `Manage this from your account page: https://{base}/account` (the
  dashboard URL; bsky.app shows the message).
- `getAccountInviteCodes`: `{codes: []}`.
- `checkAccountStatus`: `{activated, validDid, repoCommit, repoRev,
  repoBlocks, indexedRecords, privateStateValues: 0, expectedBlobs,
  importedBlobs}` read from the books (the reference's meaning; read-only).
- `getSession` already returns `email` and `emailConfirmed` for a full
  session (checked by test; `emailConfirmed` is `true` when the dashboard
  verified it, else `false`).

### T16. Errors, all in one place

| Condition | Answer |
|---|---|
| status not readable, not found | 404 `Record not found` |
| edit of someone else's status | 404 `Record not found` |
| edit of a boost | 422 `Validation failed: …` |
| 51st version | 422 `Validation failed: Status has been edited too many times` |
| poll with media | 422 `Validation failed: Cannot attach files to a status with a poll` |
| poll options out of range | 422 `Validation failed: Poll options must have between 2 and 4 items` |
| poll expiry out of range | 422 `Validation failed: Poll expires in must be between 5 minutes and a month` |
| vote on ended poll | 422 `Validation failed: The poll has already ended` |
| second vote | 422 `Validation failed: You have already voted on this poll` |
| bad choice | 422 `Validation failed: Choices are invalid` |
| list member not followed | 422 `Validation failed: You must follow this account first` |
| endorse without following | 422 `Validation failed: You must be following this account to endorse it` |
| cap exceeded (S3) | 422 `Validation failed: Limit reached` |
| note over 2000 | 422 `Validation failed: Comment is too long (maximum is 2000 characters)` |
| thread mute not involved | 422 `Validation failed: You are not part of this conversation` |
| scheduled too soon | 422 `Validation failed: Scheduled at The scheduled date must be in the future` |
| scheduled caps | 422 `Validation failed: Scheduled at You have exceeded the limit of …` |
| bad push subscription | 422 `Validation failed: …` naming the field |
| streaming: bad token | 401 `The access token is invalid` (before upgrade) |
| streaming: too many | 429 |
| missing scope | 403 `This action requires {scope} scope` (existing wording) |
| pod write fails | 500 `Something went wrong. Try again.` |

## Data flow (switches on)

**alice edits a post bob boosted.** Elk `PUT /statuses/{id}` → handler
checks authorship → one `Pod::write` on alice's pod: history version, note
rewritten, `Update` activity and outbox entry → `outbox::deliver` → bob's
inbox: the processor swaps the embedded note → `Event::Edited` and
`Delivered{kind: Update}` → bob's streaming connection sends `status.update`;
bob's next notifications read finds his `Announce` older than `updated` and
lists `update`; the push worker resolves that same notification and pushes
"alice edited a post you boosted".

**bob votes.** Ivory `POST /polls/{id}/votes {choices: [1]}` → `Renderer::readable` →
bob's pod: `Create` (not in the outbox), `#vote-` entry → delivered to
alice's inbox only → alice's `GET /polls/{id}` counts it; bob's shows
`voted: true, own_votes: [1]`; nobody's home shows the vote.

**alice's scheduled post falls due.** Minute pass → `publish_due` → reads
`/~/scheduled/{ulid}` → `post_status` (same as the composer) → delete the
resource and the row → followers' streams get `update`.

## Testing

- Every behaviour above has a named test in the plan, in new files
  `server/tests/mastodon_tier_2.rs` (bookmarks, notes, thread mutes, follow
  options, followed/featured tags, endorsements), `mastodon_edits_polls.rs`,
  `mastodon_lists_filters.rs`, `mastodon_scheduled.rs`,
  `mastodon_streaming.rs` (a `tokio-tungstenite` client against the test
  server), `mastodon_push.rs` (a local HTTPS-less fake push service: the
  test harness lets `push` use a plain client through a test seam,
  `push::seam`, and decrypts what arrives with the subscription's private
  key to assert the plaintext), `bluesky_account.rs` (fake DNS and HTTPS
  handle resolvers via seams, a fake PLC directory, a fake chat service).
- Pure tests in `adapters/mastodon` for filter matching, poll counting and
  the AS2 shapes; RFC 8291's appendix A test vector for the encryption; RFC
  8292's JWT shape.
- Every switch's off answer is tested per route group (the
  byte-for-byte-today rule).
- **The final gate** runs the whole workspace suite in these combinations of
  `ONE_WRITE_PATH PROFILE_SYNC MEDIA_SYNC TIER_1 MODERATION TIER_2 STREAMING
  PUSH BLUESKY_ACCOUNT`: `0 1 0 0 0 0 0 0 0` (production today), `0 1 1 1 1
  0 0 0 0` (after the big deploy), `0 1 1 1 1 1 1 1 1` (these switches on),
  `1 1 1 1 1 1 1 1 1` (everything on).

## Rollout

1. Build dormant on local main; the gate above.
2. Deploy to test.brolly.cc with every switch flipped in a worktree copy (as
   for media, Tier 1, moderation).
3. Live check with the operator: in Elk and Ivory between two test members,
   bookmark, edit (the history view), a poll and votes from both sides, a
   list and its timeline, a filter that warns and one that hides, follow a
   tag, feature a tag, a note on an account, a scheduled post (5 minutes),
   the timeline updating live, a push notification on a phone (Ivory or the
   official app, app closed). In bsky.app: change the handle to a test
   domain and back, open Messages and send one, open each Account setting
   and read the message.
4. With the operator's go-ahead, after the big deploy: back up, push main
   (switches off), then one flip commit per switch, `MASTODON_TIER_2` first,
   then `MASTODON_STREAMING`, `MASTODON_PUSH`, `BLUESKY_ACCOUNT`.

## Decisions

- **D1. Four switches** (S1): tier 2 (one feature set clients present
  together), streaming and push (each holds long-lived or outbound
  connections and wants its own rollback), Bluesky account (another
  protocol). The Mastodon three need Tier 1.
- **D2. Live events are an in-process bus of pointers** (S2). Content is
  re-rendered per viewer through the REST path, so access rules have one
  implementation. One replica is assumed and recorded (ADR 0030).
- **D3. No Bluesky projection of edits or polls.** Mastodon notes never
  became Bluesky posts (ADR 0027 D3), so there is nothing to project. A
  Bluesky post a Solid app edits through `/~/at/` is a record update, which
  ATProto already has.
- **D4. Edits rewrite the note in place and keep history beside it**, in
  `/~/edits/{id}` with the note's ACL, so the note's IRI never changes and
  whoever may read the note may read how it changed (Mastodon's rule).
- **D5. An `Update` reaches inboxes and replaces the embedded copy**; it's
  added to the outbox (AS2), and every outbox reader selects by type.
- **D6. Polls are AS2 `Question`s and votes are the federated `Create`s**,
  counted at read from the author's inbox like favourites; votes never sit
  in an outbox and never render as statuses.
- **D7. Bookmarks are one resource each** in `/~/bookmarks/`; the other
  Tier 2 settings are documents, like Tier 1's.
- **D8. Featured tags and endorsements are public pod data**, in a separate
  public document, so a private settings document never needs a public ACL.
- **D9. Filters apply server-side, in every context**, with Mastodon's
  `filtered` annotation; the viewer's own posts are never filtered.
- **D10. Scheduled posts: the content in the pod, the due time in
  Postgres.** The minute pass needs to find what's due without opening every
  pod; the pod stays the truth (a missing row is re-created from it).
- **D11. WebSocket streaming only**, no SSE (non-goals).
- **D12. Follow options live on the follow edge**, so they leave and return
  with it.
- **D13. No push for computed-at-read kinds that have no arrival** (poll
  endings). Every other kind has an event.
- **D14. Push subscriptions live in Postgres.** A subscription is a delivery
  address for one OAuth token (itself a Postgres row), encrypted to this
  server's VAPID key, useless off this server, and read by the instance on
  every notification: what the instance runs on, not what the member owns.
  Deleting the token deletes it.
- **D15. The VAPID key is one Postgres row, created on first use**, like the
  instance actor key and the DPoP nonce secret; never rotated.
- **D16. Push payloads carry an empty `access_token`.** Tokens are stored
  hashed; the clients fetch with their own.
- **D17. Handles: custom domains, or back to the default; nothing else under
  the base domain.** A handle change never renames the account. The custom
  handle is a Postgres column (routing, like the username); the PLC
  directory is its truth, and the minute pass repairs the column from it.
- **D18. Account management stays on the dashboard.** bsky.app's email,
  password, deactivation and deletion settings answer with where to go,
  because each would act on the Solid pod and the Mastodon account too.
- **D19. Caps match Mastodon's where it has them** (lists 50, featured tags
  10, scheduled 300/25 a day, poll 2–4 options of 50 characters, 5 minutes
  to a month).

## Where this has to guess

- **Mastodon's exact 422 wording** for a few cases (thread mute, caps) isn't
  documented; clients show the text, none parse it.
- **Own-poll voting**: Mastodon accepts it; nothing depends on it.
- **`access_token: ""` in push payloads**: Ivory, Elk (web push), Phanpy and
  the official app fetch the notification with their stored token; a client
  that used the payload's token would fail to fetch and show the payload's
  title and body anyway.
- **Ping and limits** (30 s, 16 per member, 2000 total) are sized for one
  small instance; constants.

## What this changes in the code

- New: `server/src/tier_2.rs` (switch, `ViewerState`), `server/src/mastodon_tier_2.rs`
  (bookmarks, notes, thread mutes, followed/featured tags, endorsements),
  `server/src/mastodon_edits.rs`, `server/src/mastodon_polls.rs`,
  `server/src/mastodon_lists.rs`, `server/src/mastodon_filters.rs`,
  `server/src/mastodon_scheduled.rs`, `server/src/streaming.rs`,
  `server/src/push.rs`, `server/src/bluesky_account.rs`,
  `adapters/mastodon/src/{filter,poll,lists,edits}.rs` (pure),
  `migrations/20261219000001_mastodon_tiers_2_3.sql`,
  `migrations/20261219000002_atproto_custom_handles.sql`, ADR 0030.
- Changed: `social.rs` (the bus, `Event`), `outbox.rs` (producers, `Update`,
  explicit recipients for votes), `processor.rs` (`Update`), `mastodon_api.rs`
  (routes, `render` context, `post_status` extracted, `notifications_for`
  kinds, follow options, Relationship fields, `create_status` with polls and
  `scheduled_at`), `mastodon_social.rs` (account statuses `tagged`, type
  lists), `adapters/mastodon/src/{translate,timeline,compose,instance,settings}.rs`,
  `media.rs` (cleanup references), `recovery.rs` (`publish_due`, handle
  repair), `xrpc.rs` (`member_by_handle`, the account methods),
  `adapters/atproto/src/plc.rs` (`update_handle`), `appview.rs` (nothing:
  the methods stay protected), `mastodon_oauth.rs` (`push` scope),
  `main.rs`, `lib.rs`, `test-support`, every `AppState` literal.

## Review revisions (binding, 2026-12-18)

An independent review checked this spec against the code. Every item held;
these revisions override the sections above where they differ.

- **R1 (T3, critical). An `Update` reaches only who already holds the note,
  or a newly mentioned member.** Home rows render the inbox's embedded copy
  with no access check (`Renderer::timeline_row`), and read ACLs are a
  snapshot taken at compose (`outbox::grant_access`). So the processor
  replaces the embedded copy only where a `Create` of the note by the same
  actor is already stored. A standalone `Update` is stored only for a
  recipient newly named in the edit's `to`/`cc`; for everyone else it's
  dropped (Mastodon does the same). Before each `deliver_locally`, the note is
  re-read in the author's pod and delivery stops if it's gone, so a Delete
  racing an Update leaves no text behind. Edits run under `member_locks`.
  Tests: `a_follower_since_compose_does_not_receive_the_edit`,
  `an_update_after_a_delete_stores_nothing`.
- **R2 (T3). Edits have their own delivery entry point.** `outbox::authored`
  refuses an embedded object on anything but `Create`, and stays so: Solid's
  `publish` (`POST /outbox`) keeps refusing `Update`. A new internal
  `outbox::deliver_update`, called only by `PUT /statuses/{id}`, writes the
  author's copy and delivers. The processor keeps the stored `Create`'s
  `to`/`cc` and replaces only content fields (`content`, `summary`,
  `sensitive`, `attachment`, `tag`, `updated`, `source`, the poll). Test:
  `a_c2s_update_is_refused`.
- **R3 (T3). Edits re-run the grants.** `grant_access` returns early for
  anything but `Create`/`Announce`, so `deliver_update` calls the grant step
  for the note, `/~/edits/{id}` and every current attachment, adding the new
  mentions, and runs the `MEDIA_GONE` check.
- **R4 (T3, S2). Boosters hear about edits live.** The local members whose
  `Announce` of the note sits in the author's inbox
  (`collection::by_object(author_inbox, ["Announce"], note)`) get a
  `Delivered { kind: Update }` event, with no pod write.
- **R5 (T4). Votes stay out of the outbox and the reply index.**
  `deliver_to` with a vote skips the author-side outbox append and the
  instance processing, and `process_instance_with` ignores anything
  `is_vote`. Tests: `a_vote_does_not_change_replies_count`,
  `a_vote_is_not_a_reply_pointer`.
- **R6 (T4). Votes can't be forged or over-counted.**
  - `publish` refuses vote-shaped `Create`s (a `Note` with `name`, no
    `content` and an `inReplyTo`).
  - A vote whose object's `attributedTo` isn't the activity's actor is
    ignored.
  - For `oneOf`, only each voter's earliest vote counts, on one option.
  - The already-voted check and the vote's write happen in one `Pod::write`.
  - Counting uses a quad-pattern lookup on `as:inReplyTo` = the question in
    the author's pod, not an inbox scan.
- **R7 (T14). Push needs a Mastodon token, and revocation deletes it.**
  Solid DPoP callers (`Via::SolidDpop`) have no `mastodon_tokens` row: push
  routes answer them 422 `Validation failed: Push needs a Mastodon app
  token`. Revocation sets `revoked_at`, so `revoke_token`,
  `revoke_all_for_user` and the suspension sweep also delete the
  `push_subscriptions` rows. For streaming, a DPoP caller's connection is
  re-checked against the token's expiry, not by replaying the proof.
- **R8 (T14). The push worker never blocks its receiver.** The receive loop
  does no network I/O. It hands each event to a bounded per-member queue
  (keeping order), and a pool of senders drains the queues. A retry is
  scheduled, not slept on while holding a permit. A 429's `Retry-After` is
  honoured, and the VAPID JWT is cached per origin until shortly before it
  expires.
- **R9 (T13, T14). Resolving an event costs one entry, not a window.**
  `notification_from_entry(state, viewer, activity)` builds one notification
  from one inbox entry with the same checks (blocks, mutes, thread mutes,
  limits, filters). The list's loop and the event path both call it. Public
  stream payloads are rendered once, anonymously, then checked per viewer
  for blocks, mutes and filters.
- **R10 (T6). Featured-tag counts are cheap.** `statuses_count` and
  `last_status_at` come from the instance index's tag keys filtered by
  author: public notes only, unlisted not counted, which is Mastodon's own
  count for an anonymous viewer.
- **R11 (T8). Scheduled posts publish once.**
  - Rows are claimed with `UPDATE … SET claimed_until = now() + 5 min …
    FOR UPDATE SKIP LOCKED RETURNING`, the media cleanup's precedent. The
    table gains `claimed_until timestamptz`.
  - The note's id is derived from the scheduled ULID, so a retry after a
    crash finds the note already posted and only cleans up.
  - `publish_due` has its own time budget in the sequential minute pass
    (20 s).
  - Railway's deploy overlap (two processes for a moment) is covered by the
    claim.
- **R12 (T15). Handle changes are ordered so a failure leaves nothing.**
  1. Verify DNS or HTTPS first, outside the member lock.
  2. Reserve the column with a conditional `UPDATE users SET
     atproto_handle_pending = $h WHERE no other row holds $h`, which needs a
     new `atproto_handle_pending` column with its own unique index. A losing
     race gets `HandleNotAvailable`.
  3. Under the member lock, build and submit the PLC operation.
     `record_operation` runs only after the PLC accepts, so a failed
     submission never becomes the chain head (`identity::head`).
  4. Move pending to `atproto_handle` and emit `#identity`.

  The repair reads the local `atproto_plc_operations` head for every member
  in one SQL query (not the PLC directory per member), fixes any mismatch,
  and emits `#identity` when it changes something.
- **R13 (T15). Only `updateHandle` is gated.** Every read path always honours
  `users.atproto_handle`, so turning `BLUESKY_ACCOUNT` off keeps a member's
  custom handle working. One helper, `handle_for(user, state)`, replaces
  every place the handle is derived from the username: `getSession`,
  `createSession`, `refreshSession`, `describeRepo`, `resolveHandle`,
  `#identity` emission, the ATProto OAuth token response, and
  `member_by_handle`'s reverse lookup. There is a test per surface.
- **R14 (Testing).** The gate adds `0 1 1 1 1 1 0 0 0` (Tier 2 alone, the
  first rollout state).
- **Minor:**
  - **Moderation holds:** the hold copies every history version's
    `brolly:attachment` as well as the current note's. A `PUT` on a held note
    is 404. Edits take the member lock.
  - **History access:** `/~/edits/{id}` gets its grants from `read_grants`
    over the note, refreshed on every edit, because pre-ADR-0017 notes have
    no ACL of their own to copy. REST access to history is decided by
    `can_read` on the note.
  - **Streaming scopes:** checked per event. A `read:statuses`-only token
    gets no `notification` frames, which need `read:notifications`.
  - **Streaming host:** apex only, as `wrong_host` is for the API.
  - **`public:remote`:** empty while federation is off.
  - **`SettingsChanged`:** `FiltersChanged` becomes `SettingsChanged { member
    }`, emitted by the filter, mute, block, list and follow-option writers.
    The connection reloads its `ViewerState`, and only filter changes send
    `filters_changed`.
  - **Push endpoint checks:** the endpoint is parsed per WHATWG, and must be
    a `url::Host::Domain` that is not the base domain or any subdomain of it.
    The check runs again at send time, so a row stored before the rule is
    refused then.
  - **RFC 8291:** `rs` = 4096 and the final-record padding delimiter `0x02`
    are set explicitly, and tested against the Appendix A vector.
  - **Handle syntax:** the ATProto handle syntax, plus refusing the
    disallowed TLDs `.local .arpa .internal .onion .alt .invalid .localhost
    .test .example`. The HTTPS method can't work for a domain CNAMEd to this
    server, because `member_of_host` only answers member subdomains; the
    error message says to use the DNS record.
  - **Names:** process flags are a struct (`processor::Flags { undo, update
    }`) passed to `process_member_with`, which today takes `undo: bool`.
  - **Wiring:** every new `AppState` field (`events`, `push_client`,
    `handle_resolver`, `streaming::Connections`) goes in the one Task 1.1
    sweep. The two seams are compiled only with the `test-hooks` feature.
  - **The VAPID row:** `INSERT … ON CONFLICT DO NOTHING`, then `SELECT`.
  - **Bookmarks:** the listing reads at most the newest 5000 bookmark
    resources by name (ULID-ordered names: `{created ULID}-{status id}`).
    Older ones are kept but not listed; that cap is recorded here.
  - **Home deduplication:** not needed beyond R1. A note is in an inbox once
    (`Create`), or once as a new mention's `Update`, never both.
