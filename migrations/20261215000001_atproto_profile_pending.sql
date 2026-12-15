-- One profile (stage 4c, part e, P4): members whose Bluesky profile record
-- must be republished from their WebID. Instance bookkeeping, as
-- atproto_dirty_repos is: user ids and timestamps, never member data.
--
-- marked_at moves on with every edit (clock_timestamp()), and a publish
-- clears the row only if marked_at is still the value it read before
-- reading the WebID, so an edit racing a publish survives it.
--
-- heal marks the rows this migration creates: every member with a repo is
-- healed once (P6) by the recovery pass, which alone clears a heal row.
-- Nothing reads this table while PROFILE_SYNC is off.
CREATE TABLE atproto_profile_pending (
    user_id   UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    marked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    heal      BOOLEAN NOT NULL DEFAULT false
);
INSERT INTO atproto_profile_pending (user_id, heal)
    SELECT user_id, true FROM atproto_repos;
