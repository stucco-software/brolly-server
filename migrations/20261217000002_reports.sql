-- Mastodon Tier 1 (spec 2026-12-17, T12): members' reports to the
-- instance. Moderation data the instance runs on, not member content, so it
-- lives here rather than in a pod, and survives either member's deletion.
-- gen_random_uuid() is not available on every Postgres the tests run
-- against, so the server mints the id.
CREATE TABLE reports (
    id           uuid PRIMARY KEY,
    reporter_id  uuid REFERENCES users(id) ON DELETE SET NULL,
    target_id    uuid REFERENCES users(id) ON DELETE SET NULL,
    target_actor text NOT NULL,
    status_iris  text[] NOT NULL DEFAULT '{}',
    category     text NOT NULL CHECK (category IN ('spam','legal','violation','other')),
    comment      text NOT NULL DEFAULT '' CHECK (char_length(comment) <= 1000),
    forward      boolean NOT NULL DEFAULT false,
    created_at   timestamptz NOT NULL DEFAULT now(),
    resolved_at  timestamptz
);
CREATE INDEX reports_open ON reports (created_at) WHERE resolved_at IS NULL;
