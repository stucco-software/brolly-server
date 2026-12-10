-- Stage 4c, H10: when this instance moved ATProto records under /~/at/.
--
-- One row, written by the first server start of Rollout 3 from the app
-- host's clock (the clock that stamps a resource's `modified`), and read by
-- every start after. Relocation keeps an old-location record copy modified
-- within a minute of it, or after it: by then the old location is ordinary
-- storage, and what a Solid app wrote there is the member's. Created empty,
-- so no deploy before Rollout 3 records one.
CREATE TABLE atproto_layout (
    singleton  BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    cutover_ms BIGINT  NOT NULL
);
