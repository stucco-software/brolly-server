# 0030 — Live events, push and scheduled posts: pointers in process, device state in Postgres

**Status:** Accepted (2026-12-18), landed dormant behind `MASTODON_TIER_2`,
`MASTODON_STREAMING`, `MASTODON_PUSH` and `BLUESKY_ACCOUNT`
(`docs/specs/2026-12-18-mastodon-tiers-2-3.md`,
`docs/plans/2026-12-18-mastodon-tiers-2-3.md`). Builds on Mastodon social
state in the pod (ADR 0027) and the rule that Postgres holds only what the
instance runs on; nothing earlier is reversed.

## Context

Stock Mastodon clients expect a timeline that updates live, a phone that
buzzes with the app closed, and posts that publish later. bsky.app expects
a member to be able to take a custom domain as their handle. Each needs
state that isn't member content: who is connected, where a device wants
its pushes, when something is due, which handle routes to whom. The pod
stays the truth for content; this ADR records where the rest lives and why.

## Decision

**Live events are an in-process broadcast bus of pointers (D2).** Writers
announce what happened (`Delivered`, `Public`, `Deleted`, `Edited`,
`SettingsChanged`, `Followed`, `Notice`) with ids, never content. Each
consumer (a streaming connection, the push worker) re-renders the content
for its viewer through the same REST rendering, so access rules, filters,
mutes and blocks have one implementation. Public payloads are rendered once,
anonymously, and cached briefly. One replica is assumed: a second replica
would see only its own writers' events. The way out is to put the same
pointer events on Postgres `LISTEN/NOTIFY` (the firehose already does), with
no change to the consumers.

**Scheduled posts keep their content in the pod and their due time in
Postgres (D10).** `/~/scheduled/{id}` holds the parameters and links the
attachments; `scheduled_statuses` holds the due time so the minute pass
finds what's due without opening every pod. The pod is the truth: a missing
row is re-created from it on list. A claim (`FOR UPDATE SKIP LOCKED` with
`claimed_until`) and a note id derived from the scheduled id make
publishing idempotent across a crash or a deploy overlap.

**Push subscriptions and the VAPID key live in Postgres (D14, D15).** A
subscription is a delivery address for one OAuth token (itself a Postgres
row), encrypted to this server's key and useless anywhere else; revoking the
token, all tokens, or disabling the member deletes it. The VAPID key is one
row, created on first use with `ON CONFLICT DO NOTHING`, never rotated.
Payloads carry an empty `access_token`; clients fetch with their own.

**A custom Bluesky handle is a Postgres column with the PLC directory as its
truth (D17).** The column routes (like the username). A change verifies the
domain, reserves `atproto_handle_pending`, submits the chained PLC operation
under the member lock, logs it only once accepted, then sets the column and
emits `#identity`. The minute pass repairs the column from the local PLC
head. Every surface that names a handle reads one helper, whatever the
switch says, so turning the switch off never strands a member's handle.

## Alternatives rejected

- **Content on the bus:** every consumer would need its own access checks,
  and a payload rendered for one viewer could reach another.
- **Postgres `LISTEN/NOTIFY` now:** one replica is what runs; the in-process
  bus is simpler and its events are already the shape a notify would carry.
- **Scheduled posts entirely in Postgres:** content a member wrote would
  live outside their pod and their export.
- **Push subscriptions in the pod:** they're useless off this server, tied
  to a server-side token, and read on every notification.
- **The handle in the pod or derived from the PLC directory on read:** a
  network call per resolution, and the directory can be down.
