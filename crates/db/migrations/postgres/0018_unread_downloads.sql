-- When a file was last read through FUSE or WebDAV, Unix milliseconds: at most once a day
-- per file, and only for a read that served 10 MB or 1% of the file. NULL means no read
-- was recorded since this column exists, not that the file was never played. Remove
-- unread downloads keeps any download with a file read within its window.
ALTER TABLE items ADD COLUMN last_read_at BIGINT;
