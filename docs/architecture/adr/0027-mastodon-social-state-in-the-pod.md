# 0027 — Mastodon social state lives in the pod

**Status:** Accepted (2026-12-17), landed dormant behind `MASTODON_TIER_1`
(`docs/specs/2026-12-17-mastodon-tier-1.md`,
`docs/plans/2026-12-17-mastodon-tier-1.md`). Builds on the one write path
(ADR 0005), status ids (ADR 0015) and the media model (ADR 0017); nothing
earlier is reversed.

## Context

Stock Mastodon apps expect favourites, boosts, pins, mentions, direct
messages, notifications, blocks, mutes, markers and reports. A Mastodon
server keeps all of these in its own tables. Here the member's pod is the
source of truth and Postgres holds only what the instance runs on, so each
piece of state needs a home that a Solid app can read, that leaves with the
member's export, and that the server can count without a second copy.

## Decision

**Social actions are activities in the actor's pod (D1, D2).** A favourite
is a `Like` and a boost an `Announce`, written to the actor's outbox
through the one delivery path, whichever client made them. A `Like` is
delivered to the note's owner only; an `Announce` to the owner and the
booster's followers. Counts and the viewer's flags are read back by query
over the owner's inbox and the viewer's outbox: there is no counter table.
Unfavourite and unreblog remove the activity and deliver an `Undo` that
removes the recipient's copy (D4). A boost gets a ULID id, so ADR 0015's
status id names it (D5).

**Replies are indexed as pointers (D6).** A separate instance-store graph
records `inReplyTo` and audience for every local reply, never content.
Threads read it only through the access check, so a followers-only reply is
not published by being indexed. It is backfilled once at the cutover.

**Member choices are settings documents (D8, D14).** Blocks, mutes and
domain blocks live in `/~/settings/moderation.ttl`; pins, markers, posting
defaults, conversation marks and notification dismissals in
`/~/settings/mastodon.ttl`. Both are mapped RDF, one node per entry, owner
only by the inherited ACL, and registered in the private type index under
`brolly:ModerationSettings` and `brolly:MastodonSettings`. The mapping is
pure (`adapters/mastodon/src/settings.rs`); the server writes them whole
under the pod lock.

**Reports live in Postgres (D7).** A report is the instance's moderation
data, for its admins, and must outlive the reporter's pod. It holds the
target's actor IRI and status IRIs, not copies of content.

**The directory is opt-in by its own predicate (D10, D17).**
`brolly:listedInDirectory` on the WebID is written only by an explicit
choice. The legacy `toot:discoverable` is not consent. The directory reads
pods through a 60-second in-process cache that is never persisted.

**No Bluesky projection (D3).** A favourite is not a like and a boost is
not a repost. Blocks stay private, where a Bluesky block would be a public
record.

## Consequences

- Every Mastodon choice a member makes is in their pod, readable by their
  Solid apps, and goes with them on export.
- A count costs one query over one inbox per rendered status; a timeline
  page resolves each author once.
- Turning the switch off loses nothing: the activities, documents and
  pointers stay, unread, and the next start with it on rebuilds the reply
  index.
- A block purges both home timelines but does not rewrite past ACLs: a
  former follower keeps the WAC grant a followers-only post gave them, and
  only the Mastodon surface refuses it (D9).
- Postgres gains one table, `reports`, whose rows survive either member's
  deletion.
