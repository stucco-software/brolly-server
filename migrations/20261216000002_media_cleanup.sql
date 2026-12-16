-- Stage 4d, P9–P10: the protocol-upload cleanup queue and its one-time
-- cutover, owned by brolly-server. Digests and times only; rebuildable from
-- the marks in the pods (`brolly-admin media requeue`).
CREATE TABLE media_cleanup (
    user_id   UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    digest    TEXT NOT NULL CHECK (digest ~ '^[0-9a-f]{64}$'),
    due_at    TIMESTAMPTZ NOT NULL,
    legacy    BOOLEAN NOT NULL DEFAULT false,
    logged_at TIMESTAMPTZ,
    PRIMARY KEY (user_id, digest)
);
CREATE INDEX media_cleanup_due ON media_cleanup (due_at);

CREATE TABLE media_cutover (
    singleton  BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    cutover_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE media_backfill (
    user_id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE
);
