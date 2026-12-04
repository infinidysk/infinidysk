-- Automatic Arr replacements we started, for the per-media replacement cap and the link
-- from a replaced file to its successor (docs/health-policy.md §7.4). No foreign key to
-- items: an attempt outlives the file it replaced. `instance_id` and `kind` are unset
-- only on a grant the user made that no repair has used yet. `awaited` is the download
-- the Arr had already queued when the attempt only tracks a replacement it did not ask
-- for; only a file from that download replaces it. `eligible_from` is when the latest
-- request of the attempt started, when it was not the first: its successor is a file
-- created after it (otherwise after `created_at`). `fallback_pending` is when a fallback
-- delete and search started whose search is not known to have reached the Arr; the next
-- repair finishes it on this attempt instead of starting a new one. `grab_wait` is when a
-- repair began waiting for the Arr's own search to grab a replacement after its
-- blocklist; while it is set, no import links the attempt, as only the grab the wait
-- finds tells which download may replace its file. When the wait finds none, the
-- successor is a file created after the delete that follows (`eligible_from`).
CREATE TABLE replacement_attempts (
    id UUID PRIMARY KEY NOT NULL,
    item_id UUID NOT NULL,
    path TEXT NOT NULL,
    instance_id UUID,
    kind TEXT,
    created_at BIGINT NOT NULL,
    requested_at BIGINT,
    successor UUID,
    reported_at BIGINT,
    awaited TEXT,
    eligible_from BIGINT,
    fallback_pending BIGINT,
    grab_wait BIGINT
);
CREATE INDEX replacement_attempts_item ON replacement_attempts (item_id);
CREATE INDEX replacement_attempts_successor ON replacement_attempts (successor);
CREATE INDEX replacement_attempts_created ON replacement_attempts (created_at);

-- The episodes, movie, album or book an attempt replaced. `charged_at` is when the
-- media first counted against the replacement limit through this attempt; unset while
-- the attempt only tracks a replacement the Arr queued by itself.
CREATE TABLE replacement_media (
    attempt_id UUID NOT NULL REFERENCES replacement_attempts (id) ON DELETE CASCADE,
    media_id BIGINT NOT NULL,
    charged_at BIGINT,
    PRIMARY KEY (attempt_id, media_id)
);
CREATE INDEX replacement_media_media ON replacement_media (media_id);

-- The first conclusive health check of a file, so an import webhook that links it as a
-- successor after the check can still report the outcome.
CREATE TABLE replacement_results (
    item_id UUID PRIMARY KEY NOT NULL REFERENCES items (id) ON DELETE CASCADE,
    result SMALLINT NOT NULL,
    checked_at BIGINT NOT NULL
);
CREATE INDEX replacement_results_checked ON replacement_results (checked_at);

-- The media each imported file covers, by the Arr and download that brought it, so a
-- replacement recorded after its successor's import webhook still finds that file.
CREATE TABLE replacement_imports (
    id UUID PRIMARY KEY NOT NULL,
    successor UUID NOT NULL,
    instance_id UUID NOT NULL,
    kind TEXT NOT NULL,
    media_id BIGINT NOT NULL,
    download TEXT NOT NULL,
    imported_at BIGINT NOT NULL,
    UNIQUE (successor, instance_id, kind, media_id)
);
CREATE INDEX replacement_imports_media ON replacement_imports (instance_id, kind, media_id);
CREATE INDEX replacement_imports_imported ON replacement_imports (imported_at);

-- The outcome of a successor reported to the history of a file it replaced, once per
-- pair however many of the file's attempts it is linked to.
CREATE TABLE replacement_reports (
    item_id UUID NOT NULL,
    successor UUID NOT NULL,
    reported_at BIGINT NOT NULL,
    PRIMARY KEY (item_id, successor)
);

-- How many times the user asked to repair the item. A health step reads it with the
-- item's state and writes its result only while it is unchanged, so a request made
-- during the step is not undone by the step's older result.
ALTER TABLE items ADD COLUMN repair_request BIGINT NOT NULL DEFAULT 0;
