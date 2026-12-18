-- Every PAR2 set a full discovery pass found in one NZB generation, recorded before any
-- of its indexes upload. An index proves one set; this lists which sets exist, so a
-- partial copy cannot look complete. Rows are only added while the generation is live.
CREATE TABLE repair_bucket_inventory (
    id BLOB PRIMARY KEY NOT NULL,
    nzb_blob BLOB NOT NULL REFERENCES blobs (id) ON DELETE CASCADE,
    generation BIGINT NOT NULL CHECK (generation >= 0),
    set_id BLOB NOT NULL CHECK (length(set_id) = 16),
    UNIQUE (nzb_blob, generation, set_id)
);
