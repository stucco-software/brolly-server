-- Instance moderation (spec 2026-12-18): the queue's resolution, report
-- evidence, the audit log and account limits. Moderation data the instance
-- runs on (memory "Postgres is admin-only").
ALTER TABLE reports
    ADD COLUMN resolved_by   uuid REFERENCES users(id) ON DELETE SET NULL,
    ADD COLUMN resolution    text CHECK (resolution IN ('dismissed', 'actioned')),
    ADD COLUMN evidence_purge_after timestamptz,
    ADD CONSTRAINT reports_resolution_with_time
        CHECK ((resolved_at IS NULL) = (resolution IS NULL));

CREATE TABLE report_evidence (
    report_id   uuid NOT NULL REFERENCES reports(id) ON DELETE CASCADE,
    iri         text NOT NULL,
    object      jsonb NOT NULL,
    captured_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (report_id, iri)
);

CREATE TABLE moderation_actions (
    id             uuid PRIMARY KEY,
    moderator_id   uuid REFERENCES users(id) ON DELETE SET NULL,
    moderator_name text NOT NULL,
    action         text NOT NULL CHECK (action IN (
        'remove_post', 'restore_post', 'limit', 'unlimit',
        'suspend', 'unsuspend', 'delete_account',
        'dismiss_report', 'resolve_report')),
    target_id      uuid REFERENCES users(id) ON DELETE SET NULL,
    target_name    text,
    subject_iri    text,
    held_iri       text,
    report_id      uuid REFERENCES reports(id) ON DELETE SET NULL,
    reverses       uuid REFERENCES moderation_actions(id) ON DELETE SET NULL,
    reason         text NOT NULL DEFAULT '' CHECK (char_length(reason) <= 1000),
    outcome        text NOT NULL DEFAULT 'done'
                   CHECK (outcome IN ('pending', 'done', 'failed')),
    error          text,
    created_at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX moderation_actions_recent ON moderation_actions (created_at DESC);
CREATE INDEX moderation_actions_target ON moderation_actions (target_id, created_at DESC);
-- One live reversal per action: a restore that failed doesn't count.
CREATE UNIQUE INDEX moderation_actions_one_reversal
    ON moderation_actions (reverses) WHERE reverses IS NOT NULL AND outcome <> 'failed';

CREATE TABLE account_limits (
    user_id      uuid PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    limited_at   timestamptz NOT NULL DEFAULT now(),
    moderator_id uuid REFERENCES users(id) ON DELETE SET NULL
);
