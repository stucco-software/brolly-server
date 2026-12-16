-- Stage 4d, P7: the record → blob index (the reference PDS's record_blob),
-- owned by brolly-atproto. Machinery, not member data: rebuildable from the
-- repo at any head (`brolly-admin atproto blob-index`).
CREATE TABLE atproto_record_blobs (
    user_id     UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    record_path TEXT NOT NULL,                 -- {collection}/{rkey}
    cid         TEXT COLLATE "C" NOT NULL,
    rev         TEXT COLLATE "C" NOT NULL,     -- the commit that wrote it
    PRIMARY KEY (user_id, record_path, cid)
);
CREATE INDEX atproto_record_blobs_cid ON atproto_record_blobs (user_id, cid);

-- The commit a member's rows are exact for. No row: never built.
CREATE TABLE atproto_record_blob_heads (
    user_id UUID PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    rev     TEXT COLLATE "C" NOT NULL
);
