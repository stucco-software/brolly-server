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
--   relocated_at             set once the relocation has written the layout
--                            mark into the pod (Rollout 3);
--   relocation_attempted_at  set on every attempt, so pods that keep failing
--                            can't starve the rest.
ALTER TABLE atproto_repos
    ADD COLUMN announced_rev TEXT COLLATE "C",
    ADD COLUMN relocated_at TIMESTAMPTZ,
    ADD COLUMN relocation_attempted_at TIMESTAMPTZ;

-- The backfill: each repo's latest #commit in the log, or its own rev where
-- the log has none (genesis is announced by no event, and the log may have
-- been pruned). The log is keyed by DID and the mirror by member, and the
-- base domain is not in the database, so a did:plc member is matched exactly
-- (through the log's (did, seq) index) and a did:web member by the prefix
-- `did:web:{username}.` — compared as a prefix, not with LIKE, so no
-- character of a username is a wildcard, and the trailing dot keeps `bob`
-- from matching `bobby`.
--
-- Never past the head: nothing announced can be later than the commit it
-- announced, but the TID conversion (20261007000001) derived event revs and
-- head revs from separate timestamps and raised only did:plc heads to their
-- events, so a did:web member's last derived event rev can sit just past
-- their derived head. Such a head was announced; it starts clean.
--
-- Where the match is wrong, it errs low, never high: a deleted member's
-- did:web rows under a reused username can only lower announced_rev, which
-- costs one #sync at the head (always safe, Decision I); a too-high value
-- would hide an unannounced commit for good.
UPDATE atproto_repos r
SET announced_rev = LEAST(
    COALESCE(
        CASE
            WHEN u.did_plc IS NOT NULL THEN
                (SELECT f.rev
                   FROM atproto_firehose f
                  WHERE f.did = u.did_plc
                    AND f.kind = 'commit'
                  ORDER BY f.seq DESC
                  LIMIT 1)
            ELSE
                (SELECT f.rev
                   FROM atproto_firehose f
                  WHERE left(f.did, length('did:web:' || u.username || '.'))
                          = 'did:web:' || u.username || '.'
                    AND f.kind = 'commit'
                  ORDER BY f.seq DESC
                  LIMIT 1)
        END,
        r.rev),
    r.rev)
FROM users u
WHERE u.id = r.user_id;

ALTER TABLE atproto_repos ALTER COLUMN announced_rev SET NOT NULL;

-- A trailing gap from before this part — a head whose last announcement
-- failed — is the pass's to announce, with one #sync at the head. Interior
-- gaps are already visible to consumers through each event's `since`.
INSERT INTO atproto_dirty_repos (user_id)
SELECT user_id FROM atproto_repos WHERE announced_rev < rev;
