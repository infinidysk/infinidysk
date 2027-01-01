-- What the checks of hosted files and their cleanup look for again and again. An install
-- without torrents has none of these rows.

-- When cleanup first and last found that nothing uses the file. It goes only after two such
-- runs, far enough apart.
ALTER TABLE torrent_files ADD COLUMN unused_at BIGINT;
ALTER TABLE torrent_files ADD COLUMN unused_seen_at BIGINT;

-- The next lookup of one account's files, and the file nobody looked at for the longest.
-- A confirmed loss and a file closed without an owner get no routine lookups.
CREATE INDEX torrent_files_account_due ON torrent_files (account_id, next_check_at, item_id)
WHERE next_check_at IS NOT NULL;
CREATE INDEX torrent_files_stalest
ON torrent_files (account_id, (COALESCE(checked_at, presence_at, 0)), item_id)
WHERE handoff_state <> 3 AND presence <> 3;
-- Files with something to tell a person.
CREATE INDEX torrent_files_attention ON torrent_files (account_id, item_id)
WHERE fault IS NOT NULL OR presence > 1 OR check_reason IS NOT NULL;
-- Files whose import is open, and files no Arr has.
CREATE INDEX torrent_files_open ON torrent_files (item_id) WHERE handoff_state = 0;
CREATE INDEX torrent_files_settled ON torrent_files (item_id) WHERE handoff_state IN (2, 3);
