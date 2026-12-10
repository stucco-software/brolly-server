-- The books' backfill, done again so it never errs high (stage 4c, H4).
--
-- 20261209000001 shipped once (id.stucco.software applied it) with a
-- backfill that fell back to a repo's own rev when the log named no commit
-- for it: a head whose announcement failed, or whose log rows were pruned,
-- read as announced, with no dirty row, so nothing would ever announce it.
-- That migration stays as it applied (sqlx checks each file's checksum);
-- this one redoes the backfill over the same rows.
--
-- Safe to recompute here: until this migration, nothing but genesis wrote
-- announced_rev. The binaries that ran 20261209000001 announced through
-- firehose::record, which never touches it, and the books (which do) first
-- run in the binary that carries this migration. So the log is still the
-- whole truth about what was announced.
--
-- announced_rev also gets a default, the zero TID (below every rev, so
-- "nothing is known to be announced"): an older image's genesis insert,
-- after a rollback, still works and heals with one #sync.
ALTER TABLE atproto_repos
    ALTER COLUMN announced_rev SET DEFAULT '2222222222222';

-- Where the log can't vouch for a head, the head is unannounced: the zero
-- TID, which costs one #sync at the head (always safe, Decision I). A repo
-- that never left genesis (one insert, so created_at = updated_at; only
-- state::advance moves updated_at) was never announced by any event and
-- needs none: it starts level.
UPDATE atproto_repos
   SET announced_rev = CASE WHEN updated_at = created_at THEN rev
                            ELSE '2222222222222' END;

-- Then each repo the log names takes its latest #commit (or #sync), capped
-- at its head. A did:plc member is matched by their did:plc and by their
-- did:web rows from before PLC; a did:web member by the DID's first host
-- label, compared for equality (usernames are single DNS labels, so `bob`
-- never matches `bobby`). Each DID's latest event is computed once. A wrong
-- match — a deleted member's rows under a reused username — can only be
-- older than the newcomer's own, so it errs low, never high.
WITH latest AS (
    SELECT DISTINCT ON (did)
           did,
           seq,
           rev,
           CASE WHEN left(did, 8) = 'did:web:' AND position('.' IN substr(did, 9)) > 0
                THEN split_part(substr(did, 9), '.', 1) END AS web_label
      FROM atproto_firehose
     WHERE kind IN ('commit', 'sync')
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

-- Every repo now behind on its announcements is the pass's to announce. Any
-- row 20261209000001 marked stays; one the pass then finds level, it clears.
INSERT INTO atproto_dirty_repos (user_id)
SELECT user_id FROM atproto_repos WHERE announced_rev < rev
ON CONFLICT (user_id) DO NOTHING;
