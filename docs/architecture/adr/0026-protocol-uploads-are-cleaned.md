# 0026 — Protocol uploads are cleaned, member files never

**Status:** Accepted (2026-12-17), landed dormant behind `MEDIA_SYNC`
(`docs/specs/2026-12-16-media.md`, `docs/plans/2026-12-16-media.md`).
Extends the one media model (ADR 0017) to Bluesky and Mastodon uploads;
nothing earlier is reversed.

## Context

Bluesky apps upload a blob first and reference it later, and many never do:
a draft is abandoned, or an image is replaced before posting. Mastodon apps
work the same way with `/api/v1/media`. The reference PDS deletes a blob no
record names after a grace period. Our blobs are files in the member's pod,
and the pod is the member's: a server that deletes pod files needs a rule
that can never touch a file the member made or kept. The rule must also
hold when the record-to-blob index is behind, when a member is mid-repair,
and when the switch was off for a while.

## Decision

**The mark (D3).** A protocol upload is a minted file directly in
`/~/media/` whose `.meta` carries `brolly:uploadedVia` (`brolly:ATProto` or
`brolly:Mastodon`) and `brolly:uploadedAt`. Only marked files are ever
cleaned. The mark is member-writable on purpose. Removing it makes the file
theirs, and it is then never cleaned. A Solid app with Write can add the
mark to a member's file and so get it cleaned, but that app could delete the
file anyway. Every description write keeps the mark
(`brolly_store::media::description`, in `store/src/media.rs`).

**What marking can publish (P3).** Writing a `.meta` needs Write, not
Control, so an app without Control can mark a file, and a record naming its
digest then makes it public (D12). To get that record written, the app
needs the member's ATProto credential and the file's bytes. With both it
could already publish those bytes through `uploadBlob` and a post. Marking
discloses nothing the app couldn't disclose without it.

**One rule (D17).** A marked upload is deleted when no record references
it and it was uploaded at least 24 hours ago. There is no other path to
deletion. The cleanup runs on the recovery pass, from a queue of digests
(`media_cleanup`) whose due times are hints, never verdicts. It judges a
member only under the member lock, only when they aren't dirty, and only
when their record-to-blob index is exact: stamped at the commit the pod and
the mirror agree on. The mark, the time and the links are re-read inside the
deleting write (`server/src/media.rs`).

**Publication on reference (D12).** When a record that names a marked
upload lands, the file gets a public-read ACL if it has none. An existing
`.acl` is never rewritten, and an unmarked file is never granted. This
happens in `put_resource` (`adapters/atproto/src/ingest.rs`), so every
landing path does it. It is behind the switch, because the mark is
member-writable.

**Conservative references (D16).** A file is kept if a record in the index
names its CID, if any quad in the pod names its IRI (a note's attachment, a
Solid document's link, the WebID's depiction), or if its `uploadedAt`
doesn't parse. A reference whose removal can't be observed, such as a link
in a Solid document, keeps the file for good. `ldp:contains`, its `.acl` and
its `.meta` don't count.

**Legacy uploads (D18).** Mastodon uploads from before the switch carry no
mark. The first start with the switch on records the cutover and schedules
a backfill per member. The backfill marks the files in `/~/media/` whose
names are minted note ids, with `uploadedAt` set to their modified time,
and queues them as legacy. A legacy deletion is logged first, and the file
is deleted no sooner than 24 hours after that log line. A requeue can't
bring it forward.

## Consequences

- A member's own files are never deleted by the server, whatever their
  path: an unmarked file in `/~/media/` and a marked file elsewhere are
  both out of reach.
- Abandoned uploads stop costing quota a day after upload, or a day after
  the warning for a legacy one.
- A member whose index is behind (a lost index step, a switch flipped off
  and on) keeps everything until the pass rebuilds the index. The cost is
  slower cleanup, never a wrong delete.
- The queue and the index are machinery, rebuildable from the pod:
  `brolly-admin media requeue` refills the queue from the marks, and
  `brolly-admin atproto blob-index` rebuilds the index from the repo.
- A Solid app can opt a file into cleanup by marking it, and a member can
  opt it out by removing the mark.
- With `MEDIA_SYNC` off, no mark is written, no grant is made and nothing is
  cleaned.
