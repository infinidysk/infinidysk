-- Torrent jobs and the files a debrid account serves for them. Usenet jobs keep `queue`
-- and `history`; nothing here changes a row of theirs.

-- One debrid login. `id` is its id in the settings and `identity` the hex SHA-256 of the
-- service and its user id. The row outlives the settings entry: adding the same user again
-- finds the id its files name, and a token of another user cannot take them over.
CREATE TABLE debrid_accounts (
    id UUID PRIMARY KEY,
    service TEXT NOT NULL CHECK (length(service) > 0),
    identity TEXT NOT NULL UNIQUE CHECK (length(identity) = 64),
    verified_at BIGINT NOT NULL,
    -- Hex SHA-256 of the token that was last confirmed as this user's. Any other token in the
    -- settings has to be confirmed before the account serves.
    token_digest TEXT CHECK (length(token_digest) = 64),
    state SMALLINT NOT NULL DEFAULT 0,
    state_reason TEXT,
    state_at BIGINT NOT NULL,
    retry_at BIGINT,
    -- When the last complete listing of the account ended, and the one under way.
    listed_at BIGINT,
    listing_started_at BIGINT,
    listing_cursor TEXT
);

-- A torrent's validated file layout, as a blob that carries its own version.
CREATE TABLE torrent_manifests (
    id UUID PRIMARY KEY,
    info_hash TEXT NOT NULL CHECK (length(info_hash) = 40),
    data BYTEA NOT NULL
);
CREATE INDEX torrent_manifests_hash ON torrent_manifests (info_hash);

-- A finished job stays while one of its files exists: it says who the files belong to.
-- `client_visible`: its handoff is still offered. `history_visible`: history lists it.
-- `generation` grows with every remote change, retry and cancel, so a late reply is told
-- apart.
CREATE TABLE torrent_jobs (
    id UUID PRIMARY KEY,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    finished_at BIGINT,
    origin SMALLINT NOT NULL,
    client_id UUID,
    arr_instance UUID,
    info_hash TEXT NOT NULL CHECK (length(info_hash) = 40),
    generation BIGINT NOT NULL CHECK (generation > 0),
    account_id UUID NOT NULL,
    downloads BOOLEAN NOT NULL,
    category TEXT NOT NULL,
    submitted_category TEXT NOT NULL,
    name TEXT NOT NULL,
    name_folded TEXT NOT NULL,
    state SMALLINT NOT NULL CHECK (state BETWEEN 0 AND 8),
    paused BOOLEAN NOT NULL DEFAULT FALSE,
    -- The remote change that was sent and not yet answered. It outlives a cancel: what the
    -- service made of it is still unknown.
    intent SMALLINT,
    intent_at BIGINT,
    -- Before an add: the account's items with this torrent, one id per line.
    intent_known TEXT,
    remote_id TEXT,
    manifest_id UUID REFERENCES torrent_manifests (id),
    total_bytes BIGINT NOT NULL DEFAULT 0,
    done_bytes BIGINT NOT NULL DEFAULT 0,
    progress_at BIGINT,
    retry_at BIGINT,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    download_dir UUID REFERENCES items (id) ON DELETE SET NULL,
    storage TEXT,
    client_visible BOOLEAN NOT NULL,
    history_visible BOOLEAN NOT NULL,
    -- The folder a publication may be writing: its category folder and folded name, until
    -- the commit makes it an item.
    reserved_parent UUID REFERENCES items (id),
    reserved_name_folded TEXT,
    -- Wanted file indexes, ascending and comma-separated; NULL leaves it to the rules.
    selection TEXT,
    -- The outputs of the publication, as a blob that carries its own version. Kept after
    -- the commit, so cleanup can tell our files from others.
    reservation BYTEA,
    CHECK ((finished_at IS NOT NULL) = (state >= 6)),
    CHECK ((intent IS NULL) = (intent_at IS NULL)),
    CHECK (intent_known IS NULL OR intent IS NOT NULL),
    CHECK ((reserved_parent IS NULL) = (reserved_name_folded IS NULL)),
    CHECK (reserved_parent IS NULL
        OR (reservation IS NOT NULL AND download_dir IS NULL AND state IN (5, 7, 8)))
);
-- One offered job per client and torrent; hand-added jobs share the nil client.
CREATE UNIQUE INDEX torrent_jobs_offered
ON torrent_jobs (COALESCE(client_id, '00000000-0000-0000-0000-000000000000'::uuid), info_hash)
WHERE client_visible;
-- One job at a time may change a torrent on an account.
CREATE UNIQUE INDEX torrent_jobs_claim ON torrent_jobs (account_id, info_hash)
WHERE intent IS NOT NULL;
CREATE UNIQUE INDEX torrent_jobs_reserved ON torrent_jobs (reserved_parent, reserved_name_folded)
WHERE reserved_parent IS NOT NULL;
CREATE INDEX torrent_jobs_hash ON torrent_jobs (info_hash, client_id, generation);
CREATE INDEX torrent_jobs_client ON torrent_jobs (client_id, created_at) WHERE client_visible;
CREATE INDEX torrent_jobs_active ON torrent_jobs (created_at) WHERE state < 6;
CREATE INDEX torrent_jobs_finished ON torrent_jobs (finished_at) WHERE history_visible;
CREATE INDEX torrent_jobs_remote ON torrent_jobs (account_id, remote_id);
-- Reference checks run when a folder or a manifest goes away.
CREATE INDEX torrent_jobs_download_dir ON torrent_jobs (download_dir);
CREATE INDEX torrent_jobs_manifest ON torrent_jobs (manifest_id);

-- What was submitted: the magnet and the sanitized torrent, as a blob that carries its own
-- version. Up to 10 MB, so it stays out of the row that progress updates rewrite.
CREATE TABLE torrent_sources (
    job_id UUID PRIMARY KEY REFERENCES torrent_jobs (id) ON DELETE CASCADE,
    data BYTEA NOT NULL
);

-- Which bytes a hosted item serves, and what is known about access to them. `info_hash` is
-- the one the account shows for its item; a service can file a torrent under another.
CREATE TABLE torrent_files (
    item_id UUID PRIMARY KEY REFERENCES items (id) ON DELETE CASCADE,
    job_id UUID NOT NULL REFERENCES torrent_jobs (id),
    manifest_id UUID NOT NULL REFERENCES torrent_manifests (id),
    account_id UUID NOT NULL,
    info_hash TEXT NOT NULL CHECK (length(info_hash) = 40),
    generation BIGINT NOT NULL,
    file_index INTEGER,
    path TEXT NOT NULL,
    size BIGINT NOT NULL CHECK (size >= 0),
    remote_id TEXT NOT NULL,
    remote_file_id TEXT NOT NULL,
    -- Whether an Arr took it: pending, imported, released or closed as unowned. Written
    -- with the owner it follows from.
    handoff_state SMALLINT NOT NULL DEFAULT 0,
    -- Account evidence. `listed_at` is the last listing that named the file; only a
    -- lookup of this file changes a suspected or confirmed absence.
    presence SMALLINT NOT NULL DEFAULT 0,
    presence_at BIGINT,
    listed_at BIGINT,
    missed_at BIGINT,
    -- Since when every lookup has said that the service cannot serve the file now.
    unavailable_at BIGINT,
    checked_at BIGINT,
    check_reason TEXT,
    next_check_at BIGINT,
    -- Byte evidence. `proof` is the validator of the last verified read. A fault keeps the
    -- ranges that failed and those not read since; reads under another `fault_proof` do
    -- not add up.
    read_ok_at BIGINT,
    proof TEXT,
    fault SMALLINT,
    fault_reason TEXT,
    fault_at BIGINT,
    fault_seen_at BIGINT,
    fault_found TEXT,
    fault_ranges TEXT,
    fault_proof TEXT,
    CHECK ((fault IS NULL) = (fault_at IS NULL))
);
-- A job publishes each member once.
CREATE UNIQUE INDEX torrent_files_member ON torrent_files (job_id, path);
CREATE INDEX torrent_files_remote ON torrent_files (account_id, remote_id, item_id);
CREATE INDEX torrent_files_manifest ON torrent_files (manifest_id);
CREATE INDEX torrent_files_due ON torrent_files (next_check_at, item_id)
WHERE next_check_at IS NOT NULL;
CREATE INDEX torrent_files_trouble ON torrent_files (item_id) WHERE fault IS NOT NULL OR presence > 1;

-- Ids of hosted files that are gone. A library pointer to one is not a dead Usenet link.
CREATE TABLE retired_hosted_items (
    item_id UUID PRIMARY KEY,
    retired_at BIGINT NOT NULL
);
-- A trigger, so no delete can skip it, also not one that cascades from a folder.
CREATE FUNCTION retire_hosted_item() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO retired_hosted_items (item_id, retired_at)
    VALUES (OLD.id, CAST(EXTRACT(EPOCH FROM clock_timestamp()) * 1000 AS BIGINT))
    ON CONFLICT (item_id) DO NOTHING;
    RETURN NULL;
END;
$$;
CREATE TRIGGER items_retire_hosted AFTER DELETE ON items
FOR EACH ROW WHEN (OLD.kind = 4) EXECUTE FUNCTION retire_hosted_item();

-- An item an Arr no longer uses, kept until its replacement is proved. `file_id` and `path`
-- are the Arr's file, `job_id` its download, `kind` and `media_ids` the media it served.
CREATE TABLE replacement_holds (
    id UUID PRIMARY KEY,
    instance_id UUID NOT NULL,
    item_id UUID NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    file_id BIGINT,
    path TEXT NOT NULL,
    job_id UUID,
    kind TEXT NOT NULL,
    media_ids TEXT NOT NULL,
    reason TEXT NOT NULL,
    created_at BIGINT NOT NULL
);
CREATE INDEX replacement_holds_item ON replacement_holds (item_id);
CREATE INDEX replacement_holds_instance ON replacement_holds (instance_id, path);

-- Generations of one torrent share the download id an Arr sends, so an attempt and an import
-- of a torrent also name the job. NULL for NZB downloads, whose id is their job.
ALTER TABLE replacement_attempts ADD COLUMN awaited_job UUID;
ALTER TABLE replacement_imports ADD COLUMN job_id UUID;
