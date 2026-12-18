-- A member's custom Bluesky handle (spec 2026-12-18, T15, D17, R12):
-- routing, like the username. NULL is the default `username.base`. The PLC
-- directory is the truth; the minute pass repairs this column from it.
-- `atproto_handle_pending` reserves a handle while its PLC operation is in
-- flight, so two members racing for one domain can't both win.
ALTER TABLE users ADD COLUMN atproto_handle text;
ALTER TABLE users ADD COLUMN atproto_handle_pending text;
CREATE UNIQUE INDEX users_atproto_handle_idx
    ON users (lower(atproto_handle)) WHERE atproto_handle IS NOT NULL;
CREATE UNIQUE INDEX users_atproto_handle_pending_idx
    ON users (lower(atproto_handle_pending)) WHERE atproto_handle_pending IS NOT NULL;
