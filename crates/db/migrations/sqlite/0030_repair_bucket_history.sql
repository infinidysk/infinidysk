-- Bucket objects this install has verified, once per destination and key. No foreign
-- key: a row outlives the repairs, sets and NZBs that referenced the object. A record of
-- the past only. It never proves that an object still exists or that nothing needs it.
CREATE TABLE repair_bucket_history (
    destination BLOB NOT NULL CHECK (length(destination) = 32),
    -- Ends in the object's SHA-256, so one key is one content.
    object_key TEXT NOT NULL CHECK (length(object_key) BETWEEN 1 AND 1024),
    encoded_bytes BIGINT NOT NULL CHECK (encoded_bytes > 0),
    PRIMARY KEY (destination, object_key)
) WITHOUT ROWID;

-- References removed before this migration left no trace and cannot be recovered.
INSERT INTO repair_bucket_history (destination, object_key, encoded_bytes)
SELECT destination, object_key, MAX(encoded_bytes) FROM (
    SELECT destination, object_key, encoded_bytes FROM repair_patch_copies WHERE verified_at IS NOT NULL
    UNION ALL SELECT destination, object_key, encoded_bytes FROM repair_bucket_sets
    UNION ALL SELECT destination, object_key, encoded_bytes FROM repair_bucket_recovery
) verified GROUP BY destination, object_key;
