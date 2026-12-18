-- Mastodon Tiers 2–3 (spec 2026-12-18): what the instance runs on and
-- nothing a member owns (memory "Postgres is admin-only"). The content of a
-- scheduled post waits in the member's pod; this is only its due time.

-- T8, R11: the due-queue of scheduled posts. `id` is the ULID naming
-- `/~/scheduled/{id}` in the member's pod.
CREATE TABLE scheduled_statuses (
    id            text PRIMARY KEY,
    user_id       uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    due_at        timestamptz NOT NULL,
    attempts      int NOT NULL DEFAULT 0,
    last_error    text,
    claimed_until timestamptz,
    created_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX scheduled_statuses_due_idx ON scheduled_statuses (due_at);
CREATE INDEX scheduled_statuses_user_idx ON scheduled_statuses (user_id);

-- T14, D14: one Web Push subscription per Mastodon access token.
CREATE TABLE push_subscriptions (
    token_hash text PRIMARY KEY REFERENCES mastodon_tokens(token_hash) ON DELETE CASCADE,
    user_id    uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    endpoint   text NOT NULL,
    p256dh     bytea NOT NULL,
    auth       bytea NOT NULL,
    alerts     jsonb NOT NULL,
    policy     text NOT NULL CHECK (policy IN ('all', 'followed', 'follower', 'none')),
    failures   int NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX push_subscriptions_user_idx ON push_subscriptions (user_id);

-- T14, D15: the instance's one VAPID key pair, made on first use, never
-- rotated.
CREATE TABLE instance_vapid_key (
    id          smallint PRIMARY KEY CHECK (id = 1),
    private_key bytea NOT NULL,
    public_key  bytea NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now()
);
