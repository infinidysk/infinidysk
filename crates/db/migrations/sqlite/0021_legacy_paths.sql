-- Maps an imported app's virtual path (no leading slash) to the infinidysk item id so
-- legacy symlinks and STRM files keep resolving while the library sweep rewrites them.
-- Keyed by SHA-256 hex of virtual_path so arbitrarily long paths stay indexable.
CREATE TABLE legacy_paths (
    path_hash TEXT PRIMARY KEY NOT NULL,
    virtual_path TEXT NOT NULL,
    item_id BLOB NOT NULL REFERENCES items (id) ON DELETE CASCADE
);
CREATE INDEX legacy_paths_item ON legacy_paths (item_id);

-- Maps an imported app's non-UUID SAB nzo_id to our internal JobId so Arr instances
-- tracking the original id keep matching queued and completed jobs.
CREATE TABLE legacy_job_ids (
    external_id_hash TEXT PRIMARY KEY NOT NULL,
    external_id TEXT NOT NULL,
    job_id BLOB NOT NULL
);
CREATE INDEX legacy_job_ids_job ON legacy_job_ids (job_id);
