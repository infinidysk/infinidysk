-- One request per file and automation. The disk index owns the actual bytes.
CREATE TABLE cache_pins (
    item_id BLOB NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    source TEXT NOT NULL,
    expires_at BIGINT,
    -- The file revision a permanent failure applies to. A later revision is active.
    failed_blob BLOB,
    failed_generation BIGINT,
    PRIMARY KEY (item_id, source)
);
CREATE INDEX cache_pins_expiry ON cache_pins (expires_at) WHERE expires_at IS NOT NULL;
