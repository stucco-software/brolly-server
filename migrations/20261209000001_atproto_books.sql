-- The books (stage 4c, H1, H4): what the firehose has announced for each
-- repo, and which members may have an announcement or a pod copy undone.
--
-- `#sync` becomes a logged kind. Stage 1 defined its frame with no row and
-- no emitter (1, E). From here a `#sync` is appended whenever commits landed
-- that no `#commit` announced — by a write whose base is past what was
-- announced, or by the recovery pass — always at the current head, so it
-- cannot rewind a consumer (Decision I). A sync row names the commit it
-- lands on and that commit's rev; the frame's blocks are that commit's block,
-- read from the member's blocks when the frame is built (D5). It carries
-- none of a commit's pointers to its predecessor, which
-- atproto_firehose_only_commits_carry_commit_pointers_check already says.
ALTER TABLE atproto_firehose
    DROP CONSTRAINT atproto_firehose_kind_values_check;
ALTER TABLE atproto_firehose
    ADD CONSTRAINT atproto_firehose_kind_values_check
        CHECK (kind IN ('commit', 'identity', 'account', 'sync'));

ALTER TABLE atproto_firehose
    DROP CONSTRAINT atproto_firehose_commit_is_a_commit_check;
ALTER TABLE atproto_firehose
    ADD CONSTRAINT atproto_firehose_commit_is_a_commit_check
        CHECK ((kind IN ('commit', 'sync')) = (commit_cid IS NOT NULL AND rev IS NOT NULL));

-- One row per member whose last write may have left something undone. A
-- write inserts it before it commits and deletes it only when its
-- announcement and its pod copy both landed in order; the recovery pass
-- resolves every other row. It goes with the member.
CREATE TABLE atproto_dirty_repos (
    user_id   UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    -- The first mark since the row was last cleared: the pass takes the
    -- oldest first.
    marked_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Three columns on the mirror that are not the head (H1):
--
--   announced_rev            the rev of the last #commit or #sync the log
--                            holds for this repo. Only the transaction that
--                            appends that event moves it, so it can't claim
--                            an announcement that rolled back (Decision L).
--                            "Is anything unannounced" is `head rev >
--                            announced_rev`, never a comparison against
--                            `rev`, which the old path moves before it
--                            announces. TIDs, so COLLATE "C", as `rev`.
--                            The default is the zero TID, below every rev:
--                            a row inserted without it (an older image's
--                            genesis, after a rollback) reads as
--                            unannounced, and costs one #sync to heal.
--   relocated_at             set once the relocation has written the layout
--                            mark into the pod (Rollout 3);
--   relocation_attempted_at  set on every attempt, so pods that keep failing
--                            can't starve the rest.
ALTER TABLE atproto_repos
    ADD COLUMN announced_rev TEXT COLLATE "C" NOT NULL DEFAULT '2222222222222',
    ADD COLUMN relocated_at TIMESTAMPTZ,
    ADD COLUMN relocation_attempted_at TIMESTAMPTZ;

-- The backfill never errs high. Where the log can't vouch for a head, the
-- head is treated as unannounced, which costs one #sync at that head (always
-- safe: it can't rewind a consumer, Decision I). An announced_rev too high
-- would hide an unannounced commit for good.
--
-- So every repo starts at the zero TID above, unannounced, except one that
-- provably never moved past genesis, which no event announces: the genesis
-- insert sets created_at and updated_at from one now(), and every head
-- update since the first (state::advance, and the counter before it) has
-- set updated_at = now() in a later transaction.
UPDATE atproto_repos SET announced_rev = rev WHERE updated_at = created_at;

-- Then each repo whose member the log names takes its latest #commit there,
-- never past its head. The log is keyed by DID and the mirror by member, and
-- the base domain is not in the database, so a member is matched by their
-- did:plc exactly, and by the did:web their username forms
-- (`did:web:{username}.{base}`, whose first host label is the username —
-- usernames are single DNS labels, [a-z0-9-]). A did:plc member's did:web
-- rows count too: they are the same member's announcements from before the
-- PLC era, and the latest by seq across both wins. A deleted member's
-- did:web rows under a reused username can only lower the result.
--
-- Never past the head: nothing announced is later than the commit it
-- announced, but the TID conversion (20261007000001) derived event revs and
-- head revs from separate timestamps and raised only did:plc heads to their
-- events, so a did:web member's last derived event rev can sit just past
-- their derived head. That event announced that head.
--
-- One pass over the log: each DID's latest commit once, then equality joins.
WITH latest AS (
    SELECT DISTINCT ON (did)
           did,
           seq,
           rev,
           CASE WHEN left(did, 8) = 'did:web:' AND position('.' IN substr(did, 9)) > 0
                THEN split_part(substr(did, 9), '.', 1) END AS web_label
      FROM atproto_firehose
     WHERE kind = 'commit'
     ORDER BY did, seq DESC
),
candidates AS (
    SELECT u.id AS user_id, l.seq, l.rev
      FROM users u JOIN latest l ON l.did = u.did_plc
    UNION ALL
    SELECT u.id AS user_id, l.seq, l.rev
      FROM users u JOIN latest l ON l.web_label = u.username
),
best AS (
    SELECT DISTINCT ON (user_id) user_id, rev
      FROM candidates
     ORDER BY user_id, seq DESC
)
UPDATE atproto_repos r
   SET announced_rev = LEAST(b.rev, r.rev)
  FROM best b
 WHERE b.user_id = r.user_id;

-- A trailing gap from before this part — a head whose last announcement
-- failed, or that the log can't vouch for — is the pass's to announce, with
-- one #sync at the head. Interior gaps are already visible to consumers
-- through each event's `since`.
INSERT INTO atproto_dirty_repos (user_id)
SELECT user_id FROM atproto_repos WHERE announced_rev < rev;
