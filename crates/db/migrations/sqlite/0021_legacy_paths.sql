-- Maps an imported app's virtual path (no leading slash) to the infinidysk item id so
-- legacy symlinks and STRM files keep resolving while the library sweep rewrites them.
CREATE TABLE legacy_paths (
    virtual_path TEXT PRIMARY KEY NOT NULL,
    item_id BLOB NOT NULL REFERENCES items (id) ON DELETE CASCADE
);
CREATE INDEX legacy_paths_item ON legacy_paths (item_id);
