# 0028 — A removal moves into the member's hold

**Status:** Accepted (2026-12-18), landed dormant behind
`INSTANCE_MODERATION` (`docs/specs/2026-12-18-instance-moderation.md`,
`docs/plans/2026-12-18-instance-moderation.md`). Builds on the one write path
(ADR 0005), the owner's reach into their own pod (ADR 0019), the repo as a
projection of `/~/at/` (ADR 0022) and Mastodon social state in the pod (ADR
0027); nothing earlier is reversed.

## Context

An instance's admins must be able to take a post down: a Mastodon note, or a
Bluesky record. Here the member's pod is the source of truth, every read
surface (LDP, Mastodon, ActivityPub, XRPC, the firehose) is a projection of
it, and the recovery pass heals projections back towards the pod. A takedown
has to leave every surface consistent, survive the pass, and not destroy a
member's data on a moderator's judgment.

## Decision

**A removal copies the post into the member's hold, then deletes it through
the author's own delete path (D2).** The hold is `/~/moderation/held/` in the
member's pod. The note and its outbox `Create` (or the record, with its
blobs' bytes, and a note's attachments) are copied there and marked with
`brolly:heldBy` (the audit row), `brolly:heldFrom` and `brolly:heldAt`. Then
the ordinary delete runs: a note's `Delete` reaches its followers, a record
leaves the repo in a signed commit. Restore copies the held content back and
re-indexes or re-commits it, without redelivering (D13).

**The hold is owner-only by rule, not by ACL (D3).** A resource carrying the
mark is refused to everyone but the pod's owner in `pod.rs` (404), in the
Mastodon access check, and in the avatar and media checks, whatever its ACL
says. The member can read, export, delete or copy what is held, but can't
re-publish it in place by editing an ACL.

**Only marked resources are held (D12).** Content a member writes under
`/~/moderation/held/` themselves carries no mark and is ordinary.

**A Bluesky takedown is a delete commit (D4),** not a PDS `takedownRef`. The
account takedown stays the existing `#account` `takendown`.

**Every pod-touching action is logged before it starts (D14):** a `pending`
row in `moderation_actions`, then `done` or `failed`. The hold write is
idempotent, so a retry after a crash finds it in place.

**The switch is per instance (D1).** `INSTANCE_MODERATION` is read once, in
`main.rs`, into `AppState`; nothing reads a process-wide flag.

## Alternatives rejected

- **An overlay:** a takedown list consulted on every read. Every surface
  would need the check, the repo would diverge from the pod, and the
  recovery pass would heal taken-down records back in.
- **Deletion:** destroys member data on a moderator's judgment, and leaves
  nothing to restore when the judgment was wrong.
- **A PDS `takedownRef`:** our PDS has no admin API, and Bluesky's AppView
  already honours deletes.
- **A process-wide flag** for the switch: tests run instances side by side
  with different switches, and a global leaks between them.

## Consequences

- Removed content stays the member's: it is in their pod and their export.
- Every surface sees a removal exactly as it sees an author's delete,
  because it is one. Restore is the reverse and is logged as reversing it.
- A restored record has a fresh commit; replies and quotes that pointed at
  it by strongRef don't re-attach.
- Postgres gains `report_evidence`, `moderation_actions` and
  `account_limits`, all moderation data for admins; none of it is member
  content except the evidence, which is purged 180 days after resolution.
