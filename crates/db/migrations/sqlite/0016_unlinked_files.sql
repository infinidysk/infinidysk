-- When remove unlinked files first and last saw each file unlinked (maintenance
-- policy). A file goes only after two runs far enough apart both saw it unlinked.
CREATE TABLE unlinked_files (
    item_id BLOB PRIMARY KEY NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    first_seen_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
);
