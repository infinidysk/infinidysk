-- Automatic Arr replacements we started, for the per-media replacement cap and the link
-- from a replaced file to its successor (docs/health-policy.md §7.4). No foreign key to
-- items: an attempt outlives the file it replaced. `instance_id` and `kind` are unset
-- only on a grant the user made that no repair has used yet.
CREATE TABLE replacement_attempts (
    id BLOB PRIMARY KEY NOT NULL,
    item_id BLOB NOT NULL,
    path TEXT NOT NULL,
    instance_id BLOB,
    kind TEXT,
    created_at BIGINT NOT NULL,
    requested_at BIGINT,
    successor BLOB,
    reported_at BIGINT
);
CREATE INDEX replacement_attempts_item ON replacement_attempts (item_id);
CREATE INDEX replacement_attempts_successor ON replacement_attempts (successor);
CREATE INDEX replacement_attempts_created ON replacement_attempts (created_at);

-- The episodes, movie, album or book an attempt replaced.
CREATE TABLE replacement_media (
    attempt_id BLOB NOT NULL REFERENCES replacement_attempts (id) ON DELETE CASCADE,
    media_id BIGINT NOT NULL,
    PRIMARY KEY (attempt_id, media_id)
);
CREATE INDEX replacement_media_media ON replacement_media (media_id);
