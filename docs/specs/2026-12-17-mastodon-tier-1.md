# Mastodon Tier 1 and moderation basics

<!-- doc-paths: skip -->
<!-- The spec names files this part creates (the social, moderation, search
     and state modules, the settings and mention adapters, the reports
     migration, ADR 0027), so not every path it cites resolves until it
     lands. -->

**Status:** Drafted 2026-12-17. The operator approved the work order on
2026-12-16 (item 2: "Mastodon round-out, Tier 1 plus moderation basics")
and asked that the design be settled here without a separate approval
round: "assume I accept and just spec, review, plan, review, build." The
decisions are numbered at the end (D1…). The Mastodon facts come from
Mastodon's API documentation (docs.joinmastodon.org, the `methods/` and
`entities/` pages) and the behaviour stock clients depend on (Phanpy, Elk,
Ivory, the official app).

**Standing constraints this spec obeys:**

- The pod is the truth (ADR 0022). Every member choice (a favourite, a
  boost, a block, a mute, a pin, a marker, a preference) is a pod resource or
  pod triples. Postgres holds only what the instance runs on (memory
  "Postgres is admin-only"), and the one new table here, `reports`, is that.
- Protocol state is interop data: member settings are documents in
  `/~/settings/`, registered in the private type index, readable by the
  member's Solid apps, leaving with the export (the Bluesky preferences
  precedent, `adapters/atproto/src/preferences.rs`).
- A Mastodon favourite is not a Bluesky like, and nothing in this spec takes
  an action on the other network (memory "Favourites and likes separate",
  2026-12-16).
- Federation stays off (ADR 0016). Everything here is local: mentions of
  remote accounts are left as text, and blocks of remote domains are stored
  but have nothing to act on yet.
- Behaviour that changes for existing members ships dormant behind one new
  switch, `MASTODON_TIER_1` (T15). Three defect fixes ship unconditionally
  (U1–U5), each with its reason.

## What exists today

Read from the tree at `f817129`.

- **Routes** (`server/src/mastodon_api.rs`, `routes`): instance v1/v2,
  `verify_credentials`, account, relationships, lookup, followers, following,
  follow, unfollow, home and public timelines, status get and delete, create
  status, media upload/get/update, `update_credentials`, profile avatar and
  header delete, follow requests (list, authorize, reject), notifications
  (follow and follow_request only). `EMPTY_READS` stubs `lists`, `filters`,
  `announcements`, `bookmarks`, `favourites`, `trends/*`, `conversations`,
  `suggestions`, `scheduled_statuses` and `markers`. Everything else under
  `/api/` is the JSON 404 wildcard.
- **Posting** goes through `outbox::deliver`: the author's copy (activity
  under `/~/activities/`, note under `/~/notes/`, outbox entry), the ACLs the
  audience maps to (ADR 0017), then in-process delivery to each recipient's
  inbox (`processor::process_member`) and the instance index
  (`process_instance`, public notes only).
- **Recipients** (`outbox::recipients`): the author's followers, plus the
  owner of a string `object` (a Follow's, Like's or Delete's target). A
  `Create`'s object is embedded, so a reply never reaches the parent's author
  unless they follow the replier, and `direct` addresses nobody (no mention
  parsing, `compose.rs`).
- **Solid clients can already POST `Like` and `Announce`** to `/outbox`
  (`as_activity`'s `ACTIVITY_TYPES`). They are stored and delivered to the
  liker's followers and the note's owner. Nothing reads them back: counts are
  hardcoded to 0, `favourited`/`reblogged` to false, and `timeline::home`
  drops an `Announce` because its object is a string.
- **Account entity** (`translate::account`): `followers_count`,
  `following_count` and `statuses_count` are hardcoded 0, `last_status_at`
  null, `discoverable` reads the pod flag with absent meaning true.
- **Status entity** (`translate::try_status`): counts 0, `mentions` and `tags`
  empty, `in_reply_to_account_id` is the *author's own* id whatever the parent
  (defect, U2), `content` is the raw compose text, unescaped (defect, U3).
- **`GET /api/v1/statuses/{id}` checks no access** (defect, U1): it reads the
  note out of the owner's pod with the server's own handle and returns it to
  anyone, so a followers-only or direct status is readable by id,
  unauthenticated. The Solid GET of the same note is WAC-guarded; this path
  is not.
- **Relationship**: `blocking`, `blocked_by`, `muting`,
  `muting_notifications`, `domain_blocking` are hardcoded false.
- **The instance index** (`store/src/index.rs`) holds pointers and filter keys
  (author, published, audience, inReplyTo) for public notes, never content
  (D5 of the greenfield plan).

## The promise

A member signs in to Phanpy, Elk, Ivory or the official app and the app
works the way it does on any Mastodon server, for everything that happens
inside the instance:

- profiles show their posts, pinned posts, real follower, following and post
  counts;
- a post opens into its thread, with the replies the viewer may see;
- favourites and boosts work, are counted, notify the author and show up in
  home timelines;
- `@alice` in a post links to alice, notifies her, and a direct message to her
  reaches her and only her, listed under Conversations;
- `#tags` link and have a timeline;
- search finds members, tags and the viewer's own posts;
- the directory lists members who asked to be listed;
- the app remembers where the member stopped reading, and their posting
  defaults;
- blocking someone means neither sees the other; muting hides someone
  quietly, for a while or for good; reporting sends the instance's admins a
  report they can act on in item 3.

All of it is stored in the member's pod, where their Solid apps can read it,
and none of it touches Bluesky.

## Goals

1. Account statuses, status context, favourites, boosts, pins, mentions,
   direct messages and conversations, hashtags and the tag timeline, search,
   directory, markers, preferences, complete entities.
2. Blocks, mutes (with expiry and the notifications flag), reports, domain
   blocks (stored), and the relationship fields that report them.
3. Notifications for mentions, favourites and boosts, with dismiss and
   clear.
4. The five access, indexing and paging defects closed (U1–U5).
5. One switch; with it off, production answers exactly as today except U1–U5.

## Non-goals

- **Tier 2–3**: bookmarks, edits, polls, lists, filters, streaming, push,
  scheduled statuses, featured tags, endorsements, follow `reblogs=false` and
  `notify=true`, conversation-thread muting (`/statuses/:id/mute`), translation.
  Their stubs stay.
- **Instance moderation** (item 3): the admin reports queue, removing posts,
  suspending accounts, takedowns. This spec stores reports so item 3 has
  something to queue.
- **Federation** (ADR 0016): remote mentions, remote search resolution
  (`resolve=true` resolves local URLs only), enforcing domain blocks.
- **Bluesky projection** of any of it (D3, D8): no `app.bsky.feed.like`, no
  `repost`, no `graph.block`, no mute list writes.
- **Full-text search over other members' posts.** The instance index never
  holds content (D5 of the greenfield plan); search over statuses covers what
  is in the viewer's own pod (T10).

## Design

### U1. `GET /api/v1/statuses/{id}` answers only what the viewer may read (unconditional)

**The defect.** The handler reads the note with the server's handle and
returns it. Mastodon answers 404 for a status the viewer may not see.

**The fix.** One read check, `social::can_read(state, owner, pod, viewer,
iri) -> bool`, used here and (wrapped by T11's `social::visible`) by every
path that renders a note it did not find in the viewer's own inbox:

1. The owner is resolved from the IRI's host with `extract::subdomain_user`
   (which checks the base domain; `fetch_note`'s first-label split does not,
   and is fixed to use it) and must be active.
2. The viewer is the owner: allowed (ADR 0019).
3. **A note under `/~/notes/` with no ACL of its own is decided by its
   addressing.** ADR 0017 (2026-10-05) wrote per-note ACLs from then on and
   migrated nothing, so older notes inherit the owner-only `/~/` default:
   WAC alone would hide every public post made before October. For such a
   note (`effective_acl(...).direct == false`): public or unlisted (any of
   the four `as:Public` spellings in `to` or `cc`, `translate::is_public`'s
   set) → allowed; otherwise allowed only to a viewer whose actor or WebID is
   addressed in `to`/`cc` (a follower of a pre-October followers-only post
   was never granted and stays refused, the safe side).
4. Otherwise WAC decides, exactly as the pod's GET would, mirroring
   `ldp::check` (`adapters/solid/src/ldp.rs`): `brolly_authz::wac::effective_acl`
   for the path, `authorize` with `Agent::Authenticated(webid)` for a viewer
   or `Agent::Anonymous`, `AccessMode::Read`.
5. A note with a direct ACL that grants nothing public, but whose addressing
   is public (a Solid client wrote `as:Public` or `Public`, which
   `compose::read_grants` matches only in its full IRI form, so no public
   grant was written), is treated as public: the addressing is the author's
   stated intent and the missing grant was our bug. U1 also makes
   `read_grants` accept all four spellings, so new notes get the grant.

The endpoint becomes optionally authenticated: no credential is anonymous; a
credential that fails is a 401; a valid credential lacking `read:statuses`
is treated as anonymous (Mastodon does not require a scope to read a public
status). A refusal is `404 Record not found`, never 403.

**Why unconditional.** It is a privacy defect in production today. With the
fix, every status a client can open by id is one WAC already lets the viewer
read through Solid; nothing an honest client relied on changes.

### U2. `in_reply_to_account_id` names the parent's author (unconditional)

`try_status` encodes the parent's status id with `author.user_id` and sets
`in_reply_to_account_id` to the author's account. Both are wrong for a reply
to someone else: the parent's status id names the wrong owner, so opening it
404s, and clients render "replying to yourself".

**The fix.** `translate::try_status` takes a resolver for the parent's owner:
the parent IRI's host is the owner's subdomain (`status_id` needs the owner
uuid, so the server passes `parent_owner: Option<Uuid>` resolved by
username). With no local owner, both fields are null, as for a remote parent.

### U3. Content is escaped on compose and sanitized on render (unconditional)

**The defect.** `compose::note` stores the compose text as `content`
verbatim, and `translate` returns `content` verbatim. Mastodon's `content` is
HTML. A post containing `<img src=x onerror=…>` reaches every client as
markup; a client that trusts the server's HTML (Mastodon's own contract)
runs it. A Solid client can also POST a Note with any `content` to
`/outbox`.

**The fix, two halves.**

- **Compose** turns text into HTML: escape `& < > " '`; split on blank lines
  into `<p>`; single newlines become `<br>`; with the switch on, T6's
  linkification runs on the escaped text. The original text is kept as AS2
  `source` (`{"content": text, "mediaType": "text/plain"}`), which Tier 2's
  edit will need and which costs nothing now.
- **Render** sanitizes: `translate` passes `content` (and each `contentMap`
  value) through `ammonia` with Mastodon 4.2's allowlist: tags `p br span a
  del pre code em strong b i u ul ol li blockquote`; on `a` only `href`
  (schemes http, https, mailto) as an allowed attribute; classes restricted
  through `allowed_classes` to Mastodon's set (`h-card`, `u-url`, `mention`,
  `hashtag`, `ellipsis`, `invisible` on `a` and `span`); `rel` and `target`
  are *not* allowed attributes but are set by the builder (`link_rel`
  `"nofollow noopener noreferrer"`, `set_tag_attribute_value("a", "target",
  "_blank")`), since ammonia panics when an attribute is both allowed and
  forced, or when `class` is both a tag attribute and in `allowed_classes`. Notes composed before U3 hold plain text,
  which renders unchanged except that `<` and `&` now arrive escaped; a raw
  newline stays a raw newline (no rewrite of stored notes).

**Why unconditional.** A stored-markup hole is not a feature to flip. The
compose half changes stored `content` from text to HTML for new posts, which
is what every Mastodon client expects. `ammonia` is the standard Rust HTML
sanitizer (html5ever-based); it is a new dependency (D16).

### U4. Unlisted posts stay off the public index (unconditional)

**The defect.** `processor::addressed_publicly` checks `to`, `cc`,
`audience`, `bto` and `bcc`, and `index_note` records the audience as
Public, so an unlisted post (Public in `cc`) is on the public timeline,
which is exactly what unlisted means not to do.

**The fix.** `index_note` runs only when `as:Public` is in `to` (or
`audience`). An unlisted note is not indexed. Existing unlisted rows are
removed once, at start, by `index::forget_unlisted` (dereferences each
pointer's note from its owner's pod and forgets the ones whose `to` lacks
Public; idempotent, guarded by a marker triple). Tag keys (T6) inherit the
fix: only indexed notes carry them.

### U5. Home timeline paging works (unconditional)

**The defect.** `home_timeline` translates `max_id` by encoding every row's
note with the *viewer's* uuid (`status_id::encode(note, user.id)`), so a
status by anyone else never matches, the cursor is `None`, and the next
page is the first page again: infinite scroll loops.

**The fix.** Compare by the ULID alone: `status_id::decode(max_id)` gives
`(ulid, _)`, and the row whose note (or, for a boost, activity) id ends in
that ULID gives the cursor. The same helper serves T7's account statuses
and T6's tag timeline.

**All five U-fixes are independently shippable**: they touch no switch,
need no migration, and form the plan's Chunk 1, which can go to production
as a hotfix ahead of the rest.

### T1. One read model for social activities

Every social action is an AS2 activity in the actor's pod, published through
`outbox::deliver`, so Mastodon and Solid clients see one set of facts (the
`/outbox` path already accepts `Like` and `Announce`):

| Mastodon | AS2, in the actor's pod | Delivered to |
|---|---|---|
| favourite | `Like`, `object` = note IRI | the note's owner only (T3) |
| unfavourite | the `Like` removed; `Undo{Like}` delivered | the note's owner |
| reblog | `Announce`, `object` = note IRI, ULID id | the booster's followers and the note's owner |
| unreblog | the `Announce` removed; `Undo{Announce}` delivered | the same |
| status with mentions | `Create{Note}` with `tag` `Mention` entries, mentioned actors addressed | followers (by visibility) and every addressed local actor (T6) |
| pin | an entry in the member's `/~/settings/mastodon.ttl` (T13) | nobody |
| block, mute | entries in `/~/settings/moderation.ttl` (T11) | nobody |
| report | a `reports` row (T12) | the instance |

**Reading them back**, with no new index of content:

- *Did the viewer favourite or boost note N?* A query of the viewer's own
  outbox for a `Like`/`Announce` whose `object` is N.
- *How many favourites and boosts does N have?* A query of N's owner's inbox
  for `Like`/`Announce` activities whose `object` is N. Every one is delivered
  there (T3), including the owner's own (a self-favourite is delivered to the
  owner's inbox like any other).
- *How many replies?* The reply pointers in the instance index (T5).
- *Who favourited/boosted?* The same owner-inbox query, returning actors.

The queries go through a new `brolly_store::collection::by_object(store,
collection, types, object) -> Vec<Entry>`. The faithful layer stores a JSON
string as a simple literal (`domain/src/faithful.rs`), so it matches
`quads_for_pattern(None, at://as2#object, Literal(object), None)`, then keeps
subjects that are members of `collection` with a type in `types`, so a page of 20 statuses costs 20 owner-pod queries
and 20 viewer-pod queries, each one SPARQL pattern over a pod. Counts and
flags for one page are computed once per (note) and reused for every row
that renders it (a boost and its original on one page).

### T2. Status ids for boosts

ADR 0015 makes a status id from a note's ULID and its owner's uuid, so lookup
is a decode plus a pod read. A boost is a status too (Mastodon renders it as
one, with `reblog` set). With the switch on:

- `outbox::as_activity` mints an `Announce`'s id as a ULID under
  `/~/activities/` (`status_id::mint_note_id`, which `minted_under` already
  accepts) instead of a UUIDv4. Other activities keep UUIDv4.
- `GET /api/v1/statuses/{id}` decodes `(ulid, owner)` and reads
  `/~/notes/{ulid}`; on a miss, `/~/activities/{ulid}`, which must be an
  `Announce`. A boost is readable when its activity is (U1's check applies to
  both the boost and its target).
- **A boost's access follows its addressing**, as a post's does (ADR 0017).
  Today `outbox::grant_access` writes ACLs for a `Create` only, so an
  `Announce` resource inherits the pod's owner-only default and nobody but
  the booster could read it through Solid or through U1's check. With the
  switch on, `grant_access` also handles an `Announce`: the same
  `compose::read_grants` over the activity's `to`/`cc` (public, follower
  snapshot, addressed actors), written for the activity resource only. A
  `Like` keeps no ACL of its own: it is the liker's record, and who
  favourited is answered from the owner's inbox copy (T3).
- A boost's status: `id` = encode(ulid, booster), `uri` = the activity IRI,
  `account` = the booster, `created_at` = the activity's `published`,
  `visibility` from its addressing, `content` empty, `reblog` = the target's
  full status as the viewer sees it, counts zero, `favourited`/`reblogged`
  false. A boost whose target the viewer may not read, or which no longer
  exists, is not rendered (skipped in lists, 404 by id).

### T3. Favourites and boosts

**Endpoints** (all with the switch on; off, the wildcard 404 or today's stub
answers):

- `POST /api/v1/statuses/{id}/favourite` (`write:favourites`): the viewer must
  be able to read the status (U1). If the viewer's outbox already holds a
  `Like` of it, answer the status as is (idempotent, Mastodon's behaviour).
  Otherwise publish `{"type":"Like","object":note_iri,"to":[owner_actor]}`
  through `outbox::deliver`. Answer the status, `favourited: true`, counts
  re-read.
- `POST /api/v1/statuses/{id}/unfavourite`: if no `Like`, answer the status.
  Otherwise publish `Undo{Like}` (T4). Answer the status.
- `POST /api/v1/statuses/{id}/reblog` (`write:statuses`): the status must be
  readable and `public` or `unlisted`; the author may boost their own
  `private` status (Mastodon's rule); `direct` never. Otherwise `422
  Validation failed: Reblog of private status is not allowed` (Mastodon's
  wording). Optional `visibility` (`public`, `unlisted`, `private`; default
  `public`) addresses the `Announce` as compose would (followers in `cc` or
  `to`). Idempotent like favourite. Answers the *boost's* status (T2), as
  Mastodon does.
- `POST /api/v1/statuses/{id}/unreblog`: `id` is the original's. Removes the
  viewer's `Announce` of it, if any (T4). Answers the original.
- `GET /api/v1/statuses/{id}/favourited_by`, `/reblogged_by` (public for a
  public status, like the status itself): Accounts, from the owner-inbox
  query, newest first, active local members only, minus accounts the viewer
  blocks or is blocked by. `limit` (default 40, max 80), `max_id`/`since_id`
  over the activity's receipt time; `Link` headers.
- `GET /api/v1/favourites` (`read:favourites`): the viewer's `Like`s from
  their outbox, newest first, each target resolved and read-checked;
  unreadable or gone targets skipped. Pages by the Like's receipt time:
  `Link: <…?max_id={time}>; rel="next"`, where the cursor is opaque to
  clients (Mastodon's favourites paginate by Link only).

**Boosts in the home timeline** (switch on). `timeline::home` drops an
`Announce` today because its object is a string. It gains a
`Row::boost_of: Option<String>` (the target IRI) and keeps `Announce` rows
with a string object; the server resolves the target from its owner's pod,
applies U1's check and the viewer's filter, and renders T2's boost status.
A target that fails is skipped, as a missing note is. The public and tag
timelines carry no boosts (Mastodon's public timeline doesn't either).

**Delivery change** (switch on): `outbox::recipients` sends a `Like` and an
`Undo{Like}` to the object's owner **only**, not to the liker's followers. A
favourite is between the two of them; delivering it to every follower writes
noise into every follower's pod. An `Announce` keeps followers plus owner.
This applies to `/outbox` posts from Solid clients too; it is one path.

### T4. Undo of a favourite or boost

Today `process_member` handles only `Delete`, and `recipients` routes an
`Undo` by its object's host, which for a Like is the liker's own. With the
switch on:

- **Author side** (`outbox::deliver`): an `Undo` whose `object` is one of the
  author's own `Like`/`Announce` activities (an IRI under their
  `/~/activities/`, of that type, in their outbox) removes that activity's
  resource, its outbox entry and, for a self-favourite or self-boost, the
  copy delivered to the author's own inbox, in the same `Pod::write`, and
  stores nothing else: unfavourite leaves no trace, as on Mastodon. The undone activity's
  `object` (the note) is read *before* the write, so `recipients` can route
  the `Undo` to the note's owner (and, for an `Announce`, to the booster's
  followers, who hold the boost in their home timelines).
- **Recipient side** (`process_member`): an `Undo` whose actor owns the
  undone activity (same origin, as for `Delete`) and whose undone activity is
  carried in this inbox removes that carried copy. The `Undo` itself is not
  stored.
- An `Undo` that names nothing carried is a no-op, not an error.
- `Undo{Follow}` keeps today's path unchanged (`follow_lifecycle`).

A deleted note leaves its `Like`s and `Announce`s dangling in other pods.
They render as nothing (T2, T3: unreadable targets are skipped), the same
steady state the public index already accepts for deleted notes.

### T5. Threads: replies and context

**The reply index.** The public index records `inReplyTo` for public notes
only. Context needs every local reply the viewer may read, so with the
switch on `process_instance` also records, for every `Create` whose note has
a local `inReplyTo`, whatever its audience, a pointer in a separate graph:

- graph `https://brolly.id/index/replies`, triples
  `<reply> brolly:inReplyTo <parent>` and `<reply> brolly:audience <…>` (each
  `to`/`cc` entry, as the public graph records it), so counts can tell public
  from private;
- pointers only, never content (D5 of the greenfield plan holds);
- the public timeline never reads this graph (its queries name the public
  graph), so a followers-only reply is not published by being indexed; every
  read of it goes through U1's check;
- `Delete` forgets the reply's pointer (`index::forget_reply`), as
  `forget_note` does today;
- new functions `index::record_reply`, `forget_reply`, `replies_of(parent)`,
  `reply_count(parent)`, added to `ALLOWED_PREDICATES`'s companion list for
  this graph.

**The cutover backfill.** Replies composed before the flip are not in the
graph. At the first start with the switch on, `social::backfill_replies`
walks every active member's outbox (`Create` activities whose note has a
local `inReplyTo`) and records the pointers, then writes a marker triple
(`<https://brolly.id/index/replies> brolly:builtAt "time"`) into the instance
store. It runs once, inline before the server listens, as the media cutover
does; it is idempotent (recording a pointer twice is one triple), so a crash
mid-way reruns cleanly.

**`GET /api/v1/statuses/{id}/context`** (optional auth, as U1):

- the status itself must be readable, or 404;
- **ancestors**: follow `inReplyTo` up, at most 40 steps, reading each parent
  from its owner's pod; stop at the first missing, remote or unreadable
  parent (Mastodon stops at a gap too); oldest first;
- **descendants**: breadth-first over `replies_of`, at most 200 statuses and
  depth 20, each read-checked and block-filtered (T11); ordered depth-first
  by thread then by `published`, as Mastodon orders them (each reply directly
  after its parent's subtree begins);
- mutes do not hide context (Mastodon shows muted accounts in threads).

**`replies_count`** is `reply_count(note)`: local replies addressed publicly
(public or unlisted), as Mastodon counts. Private replies and DMs are not
counted, so the number leaks nothing. The storage invariants
(`store/tests/storage_invariants.rs`, the predicate allowlist) and the
processor's index guard extend to the replies graph; `brolly:builtAt` joins
the allowlist for the marker triple.

**Reply delivery.** A reply reaches its parent's author only when it
addresses them, which T6's mention handling does when the text names them
(clients prefill `@parent`). This is Mastodon's rule: a followers-only reply
with the mention deleted is invisible to the parent's author.

### T6. Mentions, hashtags and addressing

**Parsing** (`adapters/mastodon/src/mention.rs`, pure): on the compose text,
before HTML conversion:

- a mention is `@` preceded by start-of-text or a character that is not a
  word character, `/`, `@` or `.`, then a username matching our username rule
  (`[a-z0-9](?:[a-z0-9-]{0,30}[a-z0-9])?`, case-insensitive, lowercased),
  optionally followed by `@` and a domain (`[a-z0-9.-]+[a-z0-9]`);
- it is **local** when it has no domain, or the domain equals
  `base_domain` (case-insensitive), and the username is an active member
  (one Postgres query for all candidates);
- anything else (a remote domain, an unknown name) stays as text: no tag, no
  link, no address. Federation is off; a link to nowhere would mislead;
- a hashtag is `#` preceded by start or a non-word character, then
  `[\p{L}\p{N}_]*[\p{L}_][\p{L}\p{N}_]*` (Mastodon's: at least one non-digit),
  at most 100 characters; the tag's name is NFKC-normalised and lowercased for
  matching, the text keeps the author's casing;
- URLs (`https?://` up to whitespace, trailing punctuation `.,;:!?)` trimmed)
  are linkified too, since compose now produces HTML.

**Rendering into the note** (switch on):

- each local mention becomes
  `<span class="h-card"><a href="https://{u}.{base}/" class="u-url mention">@<span>{u}</span></a></span>`
  and a `tag` entry `{"type":"Mention","href":actor_iri,"name":"@{u}@{base}"}`;
- each hashtag becomes
  `<a href="https://{base}/tags/{name}" class="mention hashtag" rel="tag">#<span>{text}</span></a>`
  and `{"type":"Hashtag","href":…,"name":"#{name}"}`;
- each URL becomes `<a href="{url}" rel="nofollow noopener noreferrer" target="_blank">{url}</a>`.

`https://{base}/tags/{name}` is a link target only; this spec builds no HTML
page for it (the apex answers its existing 404). Clients route `#tag` links
to their own tag view through the `tags` array.

**Addressing** (switch on), extending `compose::audience`:

| visibility | to | cc |
|---|---|---|
| public | Public | followers, mentioned actors |
| unlisted | followers | Public, mentioned actors |
| private | followers, mentioned actors | — |
| direct | mentioned actors | — |

`direct` with no local mention is refused, `422 Validation failed: Direct
messages need at least one recipient` (rather than today's
note-for-the-author-alone, which a client presents as sent). `read_grants`
needs no change: it already maps an addressed actor to an `Agent` grant on
their WebID, so a mentioned member can read a private or direct status that
names them.

**Recipients** (switch on): `outbox::recipients` adds every local actor named
in the activity's `to` or `cc` (other than `Public` and the followers
collection) to the inbox list, so a mention reaches its target whether or
not they follow the author.

**Render** (`translate`, switch on): `mentions` lists each `Mention` tag whose
`href` is a local actor, as `{id, username, acct, url}`; `tags` lists each
`Hashtag` as `{name, url}`. Off, both stay empty.

**The tag index and timeline.** `process_instance` records, for a public
note, one `brolly:tag "{name}"` filter key per hashtag (a new predicate in
`ALLOWED_PREDICATES`; a filter key, not content).
`GET /api/v1/timelines/tag/{hashtag}` (public, as the public timeline):
public notes carrying the normalised tag, newest first, `limit`, `max_id`
(a status id, resolved to the note's `published` as the cursor), `local` and
`only_media` accepted (`only_media` filters on `attachment`), `any[]`,
`all[]`, `none[]` ignored. Block and mute filters apply when authenticated.

### T7. Account statuses and complete accounts

**`GET /api/v1/accounts/{id}/statuses`** (optional auth): the member's
outbox `Create`s and `Announce`s, newest first by receipt time, each
read-checked for the viewer (so an anonymous viewer sees public and unlisted
posts; a follower also sees followers-only posts granted to them).

- `limit` (default 20, max 40), `max_id`, `since_id`, `min_id` (status ids,
  translated to the row's receipt time by lookup in the same outbox, as the
  home timeline does);
- `exclude_replies=true`: drops notes with `inReplyTo`, except self-replies
  (Mastodon keeps a member's own threads);
- `exclude_reblogs=true`: drops `Announce`s;
- `only_media=true`: notes with at least one attachment;
- `pinned=true`: the member's pins (T13) in pin order, newest pin first,
  read-checked, ignoring the other filters and paging (Mastodon returns all
  pins in one page);
- `tagged={name}`: notes with that hashtag;
- a viewer the member blocks, or who blocks the member, gets `[]` (T11);
- `Link` headers with `max_id`/`min_id`.

**Account entity** (switch on), filled from the member's pod in the same
read `author_for` already makes:

- `followers_count`, `following_count`: the member's `#social` edges
  (`follows::followers`/`following`, local and active only);
- `statuses_count`: `Create` entries in their outbox;
- `last_status_at`: the newest outbox `Create`'s date (`YYYY-MM-DD`, as
  Mastodon);
- `discoverable`: the directory opt-in (T10), `true` or `null`. The
  existing `toot:discoverable` triple cannot say whether anyone chose it:
  `profile::write` writes all three flags on every save, and both the
  dashboard's profile edit and `update_credentials` read-then-write, so a
  member who only ever changed their display name holds an explicit
  `discoverable true` they never picked. Mastodon's field is nullable, and
  null is the honest answer for a member who never opted in (D10). The
  ActivityPub actor keeps emitting the legacy flag unchanged (federation is
  off; nothing reads it);
- `fields`: `[]` (Tier 2);
- `indexable: false`, `hide_collections: false`, `noindex: false`, present
  because clients read them.

`translate::Author` gains the counts and `last_status_at`; the server fills
them. `statuses_count` and `last_status_at` exclude direct posts (Mastodon
counts only what a profile shows) and come from one SPARQL `COUNT`/`MAX`
over the outbox, not an entry scan. `created_at` is filled from
`users.created_at` (today it is `""`). A page resolves each distinct author
once: `RenderCache` memoises `Author` by actor, as it does counts and flags
by note. The directory rebuild uses the same queries.

**`verify_credentials`** (switch on) adds to `source`:
`privacy`/`sensitive`/`language` from the member's preferences (T13),
`follow_requests_count` (pending edges), `fields: []`, `note` (the bio as
text), and `role: null`. Today's fixed `privacy: "public"` stays when the
switch is off.

### T8. Direct messages and conversations

A direct status is a `Create` addressed to mentioned actors only (T6). It
reaches each recipient's inbox (T6's recipients rule), and the author's
outbox holds their copy.

**A conversation** is the set of direct statuses that share a thread root:
the topmost ancestor reachable by `inReplyTo` among direct statuses (at most
40 steps; a gap ends the walk). Its id is the root's status id.

**`GET /api/v1/conversations`** (`read:statuses`): from the viewer's inbox
and outbox, the direct `Create`s, grouped by root, newest group first by its
latest status. Each Conversation:

- `id`: the root's status id;
- `accounts`: every actor in the group's `to`/`cc` and authors, minus the
  viewer, as Accounts (active local only);
- `last_status`: the newest status in the group;
- `unread`: the newest status's receipt time is later than the viewer's read
  mark for that conversation, and its author is not the viewer.

`limit` (default 20, max 40), `max_id`/`since_id`/`min_id` over the latest
status's receipt time, `Link` headers.

- `POST /api/v1/conversations/{id}/read`: stores a read mark (the latest
  receipt time) in `/~/settings/mastodon.ttl`; answers the Conversation.
- `DELETE /api/v1/conversations/{id}`: stores a hidden mark (the latest
  receipt time); the conversation is omitted until a newer status arrives.
  Answers `{}`. Mastodon's delete is the same "remove from my list".

The scan is over the viewer's own inbox and outbox, the same order of cost
as the home timeline (`collection::timeline` reads every entry then sorts).

### T9. Notifications

With the switch on, `GET /api/v1/notifications` adds three kinds, from the
viewer's inbox:

- `mention`: a `Create` whose note carries a `Mention` tag naming the viewer's
  actor, by someone else; `status` = that note;
- `favourite`: a `Like` whose object is one of the viewer's notes, by someone
  else; `status` = the viewer's note;
- `reblog`: an `Announce` whose object is one of the viewer's notes, by
  someone else; `status` = the viewer's note (the original, as Mastodon).

A notification whose status is gone or unreadable is dropped.

**Bound.** The inbox scan covers the newest 2,000 entries (a notification
older than that is not shown, as Mastodon trims too). A `Like`/`Announce`
is considered only when its `object` starts with the viewer's own
`https://{u}.{base}/~/notes/` prefix, checked on the string before any
decode or pod read. `unread_count` uses the same bounded list.

**Ids.** Today's are `"{time}|{kind}|{account id}"`, with `time` the edge's
fixed-width stamp. Activity kinds use
`"{time}|{kind}|{account id}|{activity local id}"`, where `time` is the
activity's receipt time normalised to the same fixed width (nine fraction
digits, `outbox::edge_now`'s format: inbox receipt stamps trim trailing
zeros, which breaks text order). Follow ids keep their shape, so ids a client
already holds stay valid and everything still sorts as text by time.

**Filters.** `types[]`/`exclude_types[]` as today. Accounts the viewer blocks
are dropped always; accounts the viewer mutes with `notifications=true` are
dropped (T11).

**New endpoints** (switch on):

- `GET /api/v1/notifications/{id}`: the one notification, or 404.
- `POST /api/v1/notifications/{id}/dismiss`: adds the id to the dismissed set
  in `/~/settings/mastodon.ttl`. `{}`.
- `POST /api/v1/notifications/clear`: stores `clearedBefore` = now; every
  notification at or before it is omitted, and the dismissed set is emptied
  (it is subsumed). `{}`.
- `GET /api/v1/notifications/unread_count` (Mastodon 4.3): the count of
  notifications newer than the `notifications` marker (T13), capped at 100.

### T10. Search and the directory

**`GET /api/v2/search`** (`read:search`; Mastodon requires auth for
statuses and offset; we require auth for all, D12). `q`, `type`
(`accounts`/`hashtags`/`statuses`, default all three), `limit` (default 20,
max 40), `offset` (accounts and statuses), `resolve`, `following`,
`account_id`, `exclude_unreviewed` (ignored).

- **A URL or handle resolves first.** `q` that is a local status URL or URI
  (`https://{u}.{base}/~/notes/{ulid}`) answers that status if readable;
  a local actor URL, profile URL, `@u`, `u@{base}` or `@u@{base}` answers that
  account. Remote ones answer nothing (federation off; `resolve` changes
  nothing).
- **accounts**: active members whose username starts with the query
  (lowercased, leading `@` stripped), from Postgres, plus members whose
  display name contains it, from the directory cache below (so only members
  who are discoverable can be found by display name). `following=true` keeps
  only accounts the viewer follows. Blocked either way: dropped. Exact
  username match first, then by username.
- **hashtags**: distinct tag names in the tag index (T6) starting with the
  normalised query, at most `limit`, as Tag entities
  `{name, url, history: []}`.
- **statuses**: a case-insensitive substring match on the text of notes in
  the viewer's own pod: their outbox notes and the notes carried in their
  inbox (what they wrote and what was delivered to them), newest first,
  scanning at most the newest 2,000 entries. `account_id` limits to one
  author. Mastodon without its search engine searches only what the viewer
  wrote, favourited, or was mentioned in; ours is the same idea from the
  pod's side (D11).

`GET /api/v1/accounts/search` (`read:accounts`): the accounts half, with
`q`, `limit`, `offset`, `following`, `resolve`.

**The opt-in signal.** A new predicate, `brolly:listedInDirectory`
(`xsd:boolean`) on the WebID in the profile document, written **only** when a
member explicitly sends `discoverable` through `update_credentials` with the
switch on (`true` writes true, `false` writes false; the legacy
`toot:discoverable` is still written as today). `profile::write` and the
dashboard never touch it, so no save can consent for anyone. Absent means
not listed. A member's Solid app may set it too: it is their profile.

**The directory.** `GET /api/v1/directory` (public, as Mastodon): active
members whose profile asserts `brolly:listedInDirectory true` (D10). `offset`, `limit` (default 40, max 80), `order` (`active`: by
`last_status_at` desc, then created; `new`: by account creation desc),
`local` accepted (all are local).

The flag lives in each member's pod, so finding the listed members means
reading every active member's profile. A **directory cache** in `AppState`
(`social::Directory`) holds, per active member, `(discoverable, display
name, last_status_at, created_at)`, rebuilt when older than 60 seconds
(single-flight: one rebuild at a time, the pod reads under `spawn_blocking`,
no lock guard held across an `.await`), in-process only, never persisted: it is a cache of pod reads, not a source of
truth (memory "Postgres is admin-only"; the architecture test's rule about
projections that write). A member's own `update_credentials` invalidates it.

`update_credentials` already writes `discoverable` to the pod; nothing else
changes there.

### T11. Blocks and mutes

**Storage.** One document per member, `/~/settings/moderation.ttl`, created
on first write and registered in the private type index under
`brolly:ModerationSettings` (the preferences precedent: not provisioned, the
member's to read and break). Owner-only by the pod's inherited ACL. Mapped
RDF, one node per entry, so a hand edit can never make the whole document
undecodable:

```turtle
<#block-{uuid}> a brolly:Block ;
    brolly:agent <https://bob.example/actor> ;
    dct:created "2026-12-17T10:00:00.000000000Z" .
<#mute-{uuid}> a brolly:Mute ;
    brolly:agent <https://carol.example/actor> ;
    dct:created "…" ;
    brolly:expiresAt "…" ;          # absent: indefinite
    brolly:hideNotifications true .
<#domain-{uuid}> a brolly:DomainBlock ;
    brolly:domain "spam.example" ;
    dct:created "…" .
```

The agent is the actor IRI, the identity follows already use. The name is
not Mastodon-specific on purpose: a later Solid or Bluesky surface can honour
the same choices (D8 keeps Bluesky out for now).

A read is lenient: entries missing an agent are ignored, and an expired mute
is treated as absent. A write rewrites the document whole under the pod lock,
dropping expired mutes as it goes.

**Endpoints** (switch on):

- `POST /api/v1/accounts/{id}/block` (`write:blocks`): adds the block (once),
  then, as Mastodon does:
  - removes every follow edge between the two in both pods (following,
    follower, pending, requested; `follows::remove` in each pod's own
    write), with no `Undo` or `Reject` delivered;
  - removes from the blocker's inbox every activity whose actor is the
    blocked member, and from the blocked member's inbox every activity whose
    actor is the blocker (with the embedded note graphs `inbox::deliver`
    stored for them, through the removal `Delete` processing uses), so neither home timeline nor notifications show the
    other (the inbox is the home timeline, D6). This writes into the blocked
    member's pod, as delivery and `Delete` processing already do.
  Answers the Relationship.
- `POST /api/v1/accounts/{id}/unblock`: removes it. Nothing removed is
  restored. Relationship.
- `POST /api/v1/accounts/{id}/mute` (`write:mutes`): `notifications`
  (default true), `duration` (seconds, 0 = indefinite). Replaces an existing
  mute of the same account. Relationship.
- `POST /api/v1/accounts/{id}/unmute`. Relationship.
- `GET /api/v1/blocks` (`read:blocks`), `GET /api/v1/mutes` (`read:mutes`):
  Accounts, newest first, `limit` (40/80) and `max_id` (the entry's created
  time), `Link` headers. Mutes add `mute_expires_at`.
- `GET /api/v1/domain_blocks` (`read:blocks`): the domains, as strings.
  `POST` and `DELETE` with `domain` (`write:blocks`) add and remove. Stored,
  listed, and enforced by nothing until federation exists; local members are
  never affected (the instance's own domain is refused, `422`).

**Relationship fields** (switch on): `blocking` (viewer's document names
them), `blocked_by` (theirs names the viewer: a server-side read of the other
member's document, never exposed beyond the boolean), `muting`,
`muting_notifications`, `domain_blocking` (always false: every account is
local).

**Enforcement**, one entry point `social::visible(state, filter, viewer,
iri) -> Option<(User, Value)>`: U1's `can_read` plus the block check, used by
every path that renders a note from someone else's pod (status by id,
context, favourited_by, account statuses, conversations, notification
rendering, search resolution, report validation, boosts). `social::Filter`
is built per request from the viewer's document (and, lazily, per author: "does this author block the
viewer?", cached for the request):

| Surface | Blocked (either way) | Muted |
|---|---|---|
| Delivery (`deliver_locally`) | not delivered, in either direction, except `Delete` and `Undo` (which only remove) | delivered |
| Follow | `POST follow` answers `403 This action is not allowed`; an arriving `Follow` from someone the recipient blocks is answered with a `Reject` and no edge | allowed |
| Home timeline | hidden (and purged at block time) | hidden, including their boosts and boosts of their posts |
| Public and tag timelines | hidden when authenticated | hidden when authenticated |
| Account statuses | `[]` | shown |
| Status by id, context, favourite, reblog | 404 (U1's check) | shown |
| Notifications | dropped | dropped when `hideNotifications` |
| Conversations | hidden | hidden |
| Search, directory, favourited_by, reblogged_by | dropped | shown |

**Past posts.** A block does not rewrite the ACLs of posts already
published: a former follower keeps the WAC grant a followers-only post gave
them at compose time (ADR 0017's snapshot), so a Solid client could still
read it by IRI. Through the Mastodon API they cannot (U1's block check). This
matches Mastodon, where delivered posts already sit on the other server.

### T12. Reports

**Storage: Postgres** (D7). A report is the instance's moderation data, not
the member's content: it exists for the admins, item 3 queues and resolves
it, and it must survive the reporter deleting their pod. New migration
`migrations/20261217000002_reports.sql`:

```sql
CREATE TABLE reports (
    id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    reporter_id  uuid REFERENCES users(id) ON DELETE SET NULL,
    target_id    uuid REFERENCES users(id) ON DELETE SET NULL,
    target_actor text NOT NULL,
    status_iris  text[] NOT NULL DEFAULT '{}',
    category     text NOT NULL CHECK (category IN ('spam','legal','violation','other')),
    comment      text NOT NULL DEFAULT '' CHECK (char_length(comment) <= 1000),
    forward      boolean NOT NULL DEFAULT false,
    created_at   timestamptz NOT NULL DEFAULT now(),
    resolved_at  timestamptz
);
CREATE INDEX reports_open ON reports (created_at) WHERE resolved_at IS NULL;
```

Members are hard-deleted (`identity::db::delete_user`), so both references
are `SET NULL`: a report survives the reported account's deletion, and
`target_actor` (the actor IRI at report time) says whom it was about.
`migrations/checksums.txt` gains its line (the migrations pin test).

**`POST /api/v1/reports`** (`write:reports`): `account_id` (required, an
active local member, not the reporter: `422` otherwise), `status_ids[]`
(each must belong to the target and be readable by the reporter, else `422
Validation failed: Statuses …`; stored as IRIs), `comment` (≤1000),
`category` (default `other`; `violation` requires `rule_ids[]` in Mastodon,
but the instance has no rules, so `violation` is accepted without them and
`rule_ids` is ignored), `forward` (stored, meaningless until federation).
Rate-limited by a new `ratelimit::Gate::Report`, 10 per hour per member.
Answers the Report entity: `id`, `action_taken: false`,
`action_taken_at: null`, `category`, `comment`, `forwarded: false`,
`created_at`, `status_ids`, `rule_ids: []`, `target_account`.

The report stores IRIs, not copies. A reported status deleted before an
admin looks is gone; whether item 3 snapshots evidence is item 3's decision
(Where this has to guess, 3).

### T13. Markers, preferences and pins

**Storage.** One document per member, `/~/settings/mastodon.ttl`, registered
under `brolly:MastodonSettings`, created on first write, mapped RDF:

```turtle
<#preferences> brolly:defaultVisibility "public" ;
    brolly:defaultSensitive false ;
    brolly:defaultLanguage "en" .
<#marker-home> brolly:timeline "home" ; brolly:lastReadId "…" ;
    brolly:version 3 ; dct:modified "…" .
<#marker-notifications> brolly:timeline "notifications" ; … .
<#pin-{ulid}> a brolly:Pin ; brolly:status <https://alice.example/~/notes/…> ;
    dct:created "…" .
<#conversation-{root ulid}> brolly:readThrough "…" ; brolly:hiddenThrough "…" .
<#notifications> brolly:clearedBefore "…" ; brolly:dismissed "id1", "id2" .
```

These are the member's reading and posting habits; Solid apps can read them,
and nothing here is a fact about anyone else. The module that maps them is
`adapters/mastodon/src/settings.rs`: pure, quads in and out, no store access
(the architecture test keeps `brolly-mastodon` write-free); the server does
the `Pod::write`.

**Markers.** `GET /api/v1/markers?timeline[]=home&timeline[]=notifications`
(`read:statuses`): an object keyed by timeline with `last_read_id`,
`version`, `updated_at`; unknown timelines omitted. `POST /api/v1/markers`
(`write:statuses`), form (`home[last_read_id]=…`) or JSON: sets each given
timeline, bumping `version`. Off, today's `{}` stub answers.

**Preferences.** `GET /api/v1/preferences` (`read:accounts`):
`posting:default:visibility`, `posting:default:sensitive`,
`posting:default:language`, `reading:expand:media: "default"`,
`reading:expand:spoilers: false`. Written by `update_credentials`'
`source[privacy]`, `source[sensitive]`, `source[language]` (form, JSON
nested `source`, or multipart). With the switch on, compose without
`visibility` uses `defaultVisibility` (Mastodon's behaviour), and without
`sensitive` uses `defaultSensitive`.

**Pins.** `POST /api/v1/statuses/{id}/pin` (`write:accounts`): the viewer's
own status, not `direct`, at most 5 pins (`422 Validation failed: You have
already pinned the maximum number of posts`), idempotent. `…/unpin` removes
it. Both answer the status with `pinned` set. `pinned` in a Status is true
only for the viewer's own pinned status. A deleted note's pin is dropped
lazily on the next pin write and skipped on read. The instance's
`configuration.accounts.max_pinned_statuses` is 5 with the switch on.

### T14. Routes, scopes and what the switch-off answers

All new routes are registered always, and every method a new path doesn't
serve is chained to `unmatched` (the `/api/v1/profile/avatar` pattern), so
the off switch, and the wrong method, answer the wildcard's 404, never
axum's 405. Each handler starts with
`if !state.mastodon_tier_1 { return <off answer> }` where the off answer is
exactly today's (`POST /api/v1/markers` off: 404; `GET` off: the stub): the wildcard's JSON 404, or for the three paths that are
stubbed today (`/api/v1/favourites`, `/api/v1/conversations`,
`/api/v1/markers`), the stub body. Those three leave
`EMPTY_READS` (a path cannot be routed twice) and their handlers return the
stub when off.

| Route | Scope | Auth |
|---|---|---|
| `GET /api/v1/accounts/{id}/statuses` | read:statuses | optional |
| `POST /api/v1/accounts/{id}/block`, `/unblock` | write:blocks | required |
| `POST /api/v1/accounts/{id}/mute`, `/unmute` | write:mutes | required |
| `GET /api/v1/accounts/search` | read:accounts | required |
| `GET /api/v1/blocks` | read:blocks | required |
| `GET /api/v1/mutes` | read:mutes | required |
| `GET/POST/DELETE /api/v1/domain_blocks` | read/write:blocks | required |
| `GET /api/v1/statuses/{id}/context` | read:statuses | optional |
| `POST /api/v1/statuses/{id}/favourite`, `/unfavourite` | write:favourites | required |
| `POST /api/v1/statuses/{id}/reblog`, `/unreblog` | write:statuses | required |
| `POST /api/v1/statuses/{id}/pin`, `/unpin` | write:accounts | required |
| `GET /api/v1/statuses/{id}/favourited_by`, `/reblogged_by` | — | optional |
| `GET /api/v1/favourites` | read:favourites | required |
| `GET /api/v1/timelines/tag/{hashtag}` | — | optional |
| `GET /api/v1/conversations` | read:statuses | required |
| `POST /api/v1/conversations/{id}/read` | write:conversations | required |
| `DELETE /api/v1/conversations/{id}` | write:conversations | required |
| `GET /api/v1/notifications/{id}` | read:notifications | required |
| `POST /api/v1/notifications/{id}/dismiss`, `/clear` | write:notifications | required |
| `GET /api/v1/notifications/unread_count` | read:notifications | required |
| `GET /api/v2/search` | read:search | required |
| `GET /api/v1/directory` | — | none |
| `GET/POST /api/v1/markers` | read/write:statuses | required |
| `GET /api/v1/preferences` | read:accounts | required |
| `POST /api/v1/reports` | write:reports | required |

"Optional" auth: no credential is anonymous; a credential that fails is the
usual 401 (a client that sent a token expects to be told it is bad). The
`follow` legacy scope already covers blocks and mutes (`oauth::has_scope`).
`GET /api/v1/featured_tags` and `GET /api/v1/accounts/{id}/featured_tags`
answer `[]` with the switch on (clients call both on profile load) and the
wildcard 404 off. `configuration.accounts.max_pinned_statuses` (absent from
`instance::configuration` today) is emitted only with the switch on.

**Optional-auth endpoints** treat a valid token that lacks the listed scope
as anonymous, not 403 (Mastodon reads public data without a scope).

New handlers live in new server modules, keeping `mastodon_api.rs` from
growing past its 2,500 lines: `social.rs` (the switch, `can_read`, `Filter`,
the directory cache, the reply backfill), `mastodon_social.rs`
(favourite, reblog, pin, context, account statuses, favourites, tag
timeline), `mastodon_moderation.rs` (blocks, mutes, domain blocks,
reports), `mastodon_state.rs` (markers, preferences, conversations,
notification dismissals), `mastodon_search.rs` (search, directory). Shared
helpers (`authenticated`, `error`, `author_for`, `relationship`,
`page_limit`, `repeated`) become `pub(crate)` in `mastodon_api.rs`.

### T15. The switch

```rust
// server/src/social.rs
/// Mastodon Tier 1 and moderation basics (spec 2026-12-17). As with
/// `ONE_WRITE_PATH`, `PROFILE_SYNC` and `MEDIA_SYNC`, only `main.rs` reads
/// it, into `AppState::mastodon_tier_1`. Flip once verified on
/// test.brolly.cc with Phanpy, Elk and Ivory.
pub const MASTODON_TIER_1: bool = false;
```

- `AppState::mastodon_tier_1: bool`; `brolly_test_support::mastodon_tier_1()`
  reads `BROLLY_TEST_MASTODON_TIER_1=1`; the 20 `AppState` literals in test
  files gain the field (the same sweep as `media_sync`).
- With it on, at startup before listening: `social::backfill_replies` (T5),
  once.
- Off: every behaviour in T1–T14 is absent; U1–U5 apply.
- Turning it off after it was on loses nothing: the pod documents, the
  `Like`s, `Announce`s and reply pointers stay, unread. Turning it on again
  finds them. Reply pointers recorded while it was off are missing until the
  next backfill, so the marker is cleared when the server starts with the
  switch off (`social::forget_backfill_marker`), and the next start with it on
  rebuilds (idempotent and cheap: one outbox scan per member).

### T16. Errors, all in one place

| Condition | Answer |
|---|---|
| status not readable, not found, owner inactive | 404 `Record not found` |
| account not found or inactive | 404 `Record not found` |
| reblog of private/direct status (not own private) | 422 `Validation failed: Reblog of private status is not allowed` |
| direct with no local recipient | 422 `Validation failed: Direct messages need at least one recipient` |
| pin of someone else's status | 422 `Validation failed: Someone else's post cannot be pinned` |
| pin of direct | 422 `Validation failed: Direct posts cannot be pinned` |
| sixth pin | 422 `Validation failed: You have already pinned the maximum number of posts` |
| follow across a block | 403 `This action is not allowed` |
| report of self, missing or inactive account | 422 `Validation failed: Account is invalid` |
| report statuses not the target's or unreadable | 422 `Validation failed: Statuses are invalid` |
| report comment over 1000 | 422 `Validation failed: Comment is too long (maximum is 1000 characters)` |
| report rate limit | 429 with `Retry-After` |
| domain block of the instance's own domain | 422 `Validation failed: Domain is invalid` |
| missing scope | 403 `This action requires {read,write} scope` (existing wording) |
| pod write fails | 500 `Something went wrong. Try again.` |

## Data flow (switch on)

**alice favourites bob's post.** Phanpy `POST /statuses/{id}/favourite` →
U1 check (bob's note ACL grants alice) → `outbox::deliver(Like)` writes the
Like into alice's `/~/activities/` and outbox → recipients = bob's inbox
only → bob's processor stores it → bob's `GET /notifications` sees a `Like`
of his note → `favourite` notification; any status render of the note
counts it from bob's inbox.

**alice blocks bob.** `POST /accounts/{bob}/block` → alice's
`moderation.ttl` gains the entry → follow edges removed in both pods → each
inbox purged of the other's activities → from now on `deliver_locally` drops
anything either sends the other, and every read path filters.

**alice DMs bob.** `@bob hi`, `visibility=direct` → mention parsed, bob
active → note `to: [bob actor]`, `tag: [Mention]` → ACL grants bob's WebID
read → recipients = bob's inbox → bob's `GET /conversations` groups it under
its root, unread; bob's notifications show a `mention`.

## Testing

All new tests run in every switch combination the suite already uses,
plus `BROLLY_TEST_MASTODON_TIER_1` 0 and 1. With 0, each new route's test
asserts the off answer (404 or stub) and nothing else.

- **Unit (pure)**: `mention.rs` (local vs remote vs unknown, hyphenated
  usernames, `@u@base` case, email addresses not mentions, URL linkify and
  trailing punctuation, hashtag digit rule, NFKC lowercasing, HTML escaping
  of everything else); `settings.rs` round trips and lenient reads; the
  `ammonia` policy (script, `onerror`, `javascript:` stripped; mention markup
  kept); `translate` mentions/tags/counts/reblog shape; `compose::audience`
  table for all four visibilities with mentions.
- **U1–U5** (both switch values): a public note with no ACL of its own
  (pre-ADR 0017) reads anonymously; a pre-0017 followers-only note does not;
  an `as:Public`-addressed Solid note reads anonymously; an unlisted post is
  not on the public timeline and the start-up sweep removes an old unlisted
  row; home `max_id` paging over other authors' posts reaches page two and
  never repeats; a followers-only status 404s
  anonymously and for a non-follower, 200s for a granted follower and the
  owner; a direct status 404s for everyone but the addressed and the author;
  a reply to bob's post renders bob's account id and a parent id that opens;
  a `<script>` post renders escaped; a Solid `/outbox` Note with
  `onerror` renders stripped.
- **Integration, `server/tests/mastodon_social.rs`**: favourite/unfavourite
  round trip (counts, flag, notification appears and disappears, the Like
  gone from alice's pod, not delivered to her followers); reblog shows in a
  follower's home with `reblog` set; reblog of a private status refused;
  unreblog removes it from the follower's home; boost status id opens by
  `GET /statuses/{id}`; context with ancestors/descendants, a followers-only
  reply visible to a follower and hidden from a non-follower; `replies_count`;
  mentions notify a non-follower; direct reaches only the mentioned;
  conversations list, read and delete; account statuses with every filter;
  pins (limit, order, `pinned=true`); tag timeline; the reply backfill
  indexes a pre-existing reply exactly once.
- **`server/tests/mastodon_moderation.rs`**: block removes edges both ways
  and purges inboxes; delivery dropped both ways; follow across block 403
  and arriving Follow rejected; every surface in T11's table (one test per
  row); mute with duration expires (time injected through a `now` parameter
  on the settings reader, not a sleep); `notifications=false` keeps
  notifications; relationships show all five fields; domain blocks store and
  refuse the own domain; reports store a row, refuse self and foreign
  statuses, rate-limit at 11.
- **`server/tests/mastodon_search.rs`**: username prefix, display name only
  for discoverable members, local URL resolve for status and account, a
  remote handle resolves nothing, statuses only from the viewer's pod,
  hashtags by prefix, directory lists explicit opt-in only (a member who only
  edited their display name, through the dashboard or `update_credentials`,
  is not listed despite holding `toot:discoverable true`), `order=new`,
  `order=active`.
- **State**: markers round trip and version bump; preferences via
  `update_credentials` `source[…]` in form, JSON and multipart; compose uses
  the default visibility; notifications dismiss, clear, by id, unread count.
- **Interop**: a Solid client reading `/~/settings/moderation.ttl` and
  `/~/settings/mastodon.ttl` through the pod gets Turtle with the entries; a
  Solid `/outbox` `Like` counts in Mastodon's `favourites_count`.
- **Architecture**: `brolly-mastodon` stays write-free (the existing lint
  covers the new adapter files).

## Rollout

1. Build dormant on main locally (switch off), the full suite in the five
   existing combinations plus `MASTODON_TIER_1=1` with production's other
   switches.
2. Deploy to test.brolly.cc with the switch flipped in a worktree copy, not
   committed (as for media). Check the logs for the reply backfill line.
3. Live check with the operator on test: Phanpy, Elk, Ivory (and the
   official app if at hand) between two test members: profile pages and
   counts, a thread, favourite and boost both ways, `@mention`, a DM and the
   Conversations tab, `#tag`, search, the directory after opting in, markers
   across two clients, block and mute, a report (then a row in `reports`).
4. With the operator's go-ahead: back up the production app volume and
   Postgres, push main (switch off: only U1–U5 and the migration change
   production), then the one-line flip.

## Decisions

- **D1. Social actions are AS2 activities in the actor's pod, through the one
  delivery path.** Mastodon and Solid clients share them; counts and flags
  are read back by query, with no counter table.
- **D2. Favourites and boosts are counted from the owner's inbox**, where
  every one is delivered; a `Like` goes to the owner only.
- **D3. No Bluesky projection.** A favourite is not a like (operator,
  2026-12-16), a boost is not a repost, and no Mastodon action writes to the
  repo.
- **D4. Unfavourite and unreblog remove the activity**, and deliver an `Undo`
  that removes the recipient's copy. Nothing records that a favourite once
  existed.
- **D5. Boosts get ULID activity ids** so ADR 0015's status id covers them
  with no new routing.
- **D6. A reply index in its own instance-store graph**, pointers only, for
  every local reply, read only through the access check; backfilled once at
  the cutover.
- **D7. Reports live in Postgres.** They are the instance's moderation data,
  for admins, and outlive the reporter's pod; they hold IRIs, not content.
- **D8. Blocks and mutes are a pod document, `/~/settings/moderation.ttl`**,
  owner-only, registered in the private type index, named so other
  protocols can honour it later. Mastodon blocks are not projected to
  Bluesky: Bluesky blocks are public records, a Mastodon block is private,
  and publishing it would be the instance making a privacy decision for the
  member.
- **D9. A block is symmetric in effect and purges both home timelines**, as
  Mastodon; it does not rewrite past ACLs.
- **D10. The directory is opt-in through its own predicate,
  `brolly:listedInDirectory`**, written only by an explicit choice. The legacy
  `toot:discoverable true` is on most pods without anyone choosing it, so it
  is not consent. The Account reports `true` or `null`.
- **D11. Status search covers the viewer's own pod**, never other members'
  content; the instance index stays content-free.
- **D12. Search requires auth for every type**, simpler than Mastodon's
  split, and nothing a stock client sends before login needs it.
- **D13. Mentions and hashtags are local-only**; remote mentions stay text.
- **D14. Mastodon state is `/~/settings/mastodon.ttl`**, mapped RDF, pure
  mapping in the adapter, writes in the server.
- **D15. One switch, `MASTODON_TIER_1`.** U1–U5 are fixes and ship
  unconditionally, as a separable first chunk.
- **D16. `ammonia` for render-time sanitizing**, Mastodon's allowlist.
- **D17. Directory and display-name search read pods through a 60-second
  in-process cache**, never persisted.
- **D18. `direct` with no recipient is refused** instead of silently
  becoming a note to oneself.

## Where this has to guess

1. **Scale.** Counts, notifications and conversations are queries over the
   relevant pod's inbox or outbox on every request, like today's home
   timeline. Fine at tens to hundreds of members and thousands of posts each;
   a large inbox will want a per-pod derived counter later, which would be a
   cache inside the pod, not Postgres.
2. **Descendant ordering** follows Mastodon's visible order (depth-first by
   thread, then by time) rather than its exact algorithm.
3. **Report evidence.** IRIs only; item 3 decides whether to snapshot.
4. **`replies_count` counts public and unlisted replies only**, as Mastodon.
5. **Old notes keep plain-text `content`**: raw newlines in pre-U3 posts
   still render on one line in some clients. Rewriting stored notes is not
   worth the risk.
6. **Display-name search only finds directory-listed members**, a privacy
   choice: a member who did not opt in can be found by their exact username,
   which they gave out, but not by browsing names.

7. **Boosts made by Solid clients before the flip have UUIDv4 ids** and so
   no status id; they don't render in Mastodon. Accepted: there are next to
   none, and the original post is unaffected.
8. **Notification ids contain `|`, `:` and `.`**; clients send them back in
   paths, so the server accepts them raw and percent-encoded (tested).
9. **Receipt stamps with no fraction** (`now()` emits `…:00Z`) are padded to
   `.000000000Z` by `fixed_width`.

## What this changes in the code

- `server/src/social.rs` (new): `MASTODON_TIER_1`, `can_read`, `Filter`,
  `Directory`, `backfill_replies`, `forget_backfill_marker`.
- `server/src/mastodon_social.rs`, `mastodon_moderation.rs`,
  `mastodon_state.rs`, `mastodon_search.rs` (new).
- `server/src/mastodon_api.rs`: U1, routes, shared helpers `pub(crate)`,
  notifications kinds and ids, `verify_credentials` source, compose uses
  preferences and mentions, relationship fields.
- `server/src/outbox.rs`: Announce ULIDs, Like routing, Undo handling,
  addressed-actor recipients, block drop in `deliver_locally`.
- `server/src/follow_lifecycle.rs`: Reject a Follow across a block.
- `server/src/lib.rs`, `main.rs`: `AppState::mastodon_tier_1`, directory
  cache, backfill at start.
- `server/src/ratelimit.rs`: `Gate::Report`.
- `adapters/activitypub/src/processor.rs`: Undo removal; reply pointers and
  tag keys in `process_instance`.
- `adapters/mastodon/src/mention.rs`, `settings.rs`, `sanitize.rs` (new);
  `compose.rs` (escaping, `source`, audience with mentions, linkify);
  `translate.rs` (U2, U3, mentions, tags, counts, reblog, nullable
  `discoverable`); `instance.rs` (stubs, `max_pinned_statuses`).
- `store/src/index.rs`: `P_TAG`, the replies graph and its functions.
- `store/src/collection.rs`: `by_object`.
- `migrations/20261217000002_reports.sql`, `migrations/checksums.txt`.
- `test-support/src/lib.rs`: `mastodon_tier_1()`; the 20 `AppState`
  literals.
- `docs/architecture/adr/0027-mastodon-social-state-in-the-pod.md` (new):
  D1, D7, D8, D14 recorded.
- `docs/social-api.md`: the directory replaces the `listRepos` stopgap;
  favourites, boosts, mentions, blocks.
- `Cargo.toml` (server or mastodon adapter): `ammonia`.
