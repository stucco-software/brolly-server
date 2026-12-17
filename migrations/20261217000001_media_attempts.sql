-- Stage 4d, P7/P10 fixes: when the backfill and the index step last took a
-- member, owned by brolly-server. Both steps take the least recently tried
-- first, so members that keep failing go to the back rather than hold the
-- front of every tick. Times only.
ALTER TABLE media_backfill ADD COLUMN attempted_at TIMESTAMPTZ;

CREATE TABLE media_index_attempts (
    user_id      UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    attempted_at TIMESTAMPTZ NOT NULL
);
