-- Sign-in links (ADR 0024). The app in front of the instance mints one through
-- the service API right after it creates an account, so the new member's first
-- login needs no second password: the browser opens the link, brolly starts a
-- session, and the flow carries on to `next`. Only the token's hash is stored,
-- like sessions and reset links. A minute, single use, and only for an account
-- made in the last few minutes (the minting query checks). Deleting the member
-- deletes their links.
CREATE TABLE sign_in_links (
    token_hash  TEXT PRIMARY KEY,
    user_id     UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    next        TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ NOT NULL,
    used_at     TIMESTAMPTZ
);

CREATE INDEX sign_in_links_user_idx ON sign_in_links (user_id);
