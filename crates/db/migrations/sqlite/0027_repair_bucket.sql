-- The one bucket this install writes repairs and recovery data to. Credentials stay in
-- settings. Every change bumps the revision, so a reply from an older one cannot commit.
-- Detaching clears the destination but keeps the row, so revisions never repeat.
CREATE TABLE repair_bucket (
    id SMALLINT PRIMARY KEY NOT NULL CHECK (id = 1),
    -- SHA-256 of the normalized endpoint, bucket and prefix. Never a secret.
    destination BLOB CHECK (length(destination) = 32),
    marker_key TEXT CHECK (length(marker_key) BETWEEN 1 AND 1024),
    marker_sha256 BLOB CHECK (length(marker_sha256) = 32),
    -- 0 off (no bucket I/O), 1 paused (reads only), 2 active (uploads and eviction).
    mode SMALLINT NOT NULL CHECK (mode BETWEEN 0 AND 2),
    revision BIGINT NOT NULL CHECK (typeof(revision) = 'integer' AND revision >= 0),
    bound_at BIGINT,
    CHECK ((destination IS NULL) = (marker_key IS NULL)
        AND (destination IS NULL) = (marker_sha256 IS NULL)
        AND (destination IS NULL) = (bound_at IS NULL)),
    CHECK (destination IS NOT NULL OR mode = 0)
);

-- One bucket copy per immutable repair. The key, digest and size never change at a
-- destination. A row is either still on disk or verified in the bucket, or both.
CREATE TABLE repair_patch_copies (
    patch_id BLOB PRIMARY KEY NOT NULL REFERENCES repair_patches (id) ON DELETE CASCADE,
    destination BLOB NOT NULL CHECK (length(destination) = 32),
    object_key TEXT NOT NULL CHECK (length(object_key) BETWEEN 1 AND 1024),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    encoded_bytes BIGINT NOT NULL CHECK (encoded_bytes > 0),
    verified_at BIGINT,
    on_disk BOOLEAN NOT NULL DEFAULT TRUE,
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    retry_at BIGINT,
    error TEXT CHECK (error IS NULL OR length(error) BETWEEN 1 AND 32),
    CHECK (on_disk OR verified_at IS NOT NULL)
);
CREATE INDEX repair_patch_copies_bucket_only ON repair_patch_copies (patch_id) WHERE NOT on_disk;

-- A verified private index of one PAR2 set, per NZB blob and generation.
CREATE TABLE repair_bucket_sets (
    id BLOB PRIMARY KEY NOT NULL,
    nzb_blob BLOB NOT NULL REFERENCES blobs (id) ON DELETE CASCADE,
    generation BIGINT NOT NULL CHECK (generation >= 0),
    set_id BLOB NOT NULL CHECK (length(set_id) = 16),
    slice_size BIGINT NOT NULL CHECK (slice_size > 0 AND slice_size % 4 = 0),
    destination BLOB NOT NULL CHECK (length(destination) = 32),
    object_key TEXT NOT NULL CHECK (length(object_key) BETWEEN 1 AND 1024),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    encoded_bytes BIGINT NOT NULL CHECK (encoded_bytes > 0),
    verified_at BIGINT NOT NULL,
    UNIQUE (nzb_blob, generation, set_id)
);

-- Verified recovery packets of an indexed set, one row per exponent.
CREATE TABLE repair_bucket_recovery (
    set_ref BLOB NOT NULL REFERENCES repair_bucket_sets (id) ON DELETE CASCADE,
    exponent BIGINT NOT NULL CHECK (exponent BETWEEN 0 AND 4294967295),
    destination BLOB NOT NULL CHECK (length(destination) = 32),
    object_key TEXT NOT NULL CHECK (length(object_key) BETWEEN 1 AND 1024),
    sha256 BLOB NOT NULL CHECK (length(sha256) = 32),
    encoded_bytes BIGINT NOT NULL CHECK (encoded_bytes > 0),
    verified_at BIGINT NOT NULL,
    PRIMARY KEY (set_ref, exponent)
);
