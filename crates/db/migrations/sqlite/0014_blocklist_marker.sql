-- A repairing item whose release its Arr has blocklisted, waiting for the Arr's grab:
-- the Arr instance and the newest grab id read before the blocklist. NULL otherwise.
ALTER TABLE items ADD COLUMN blocklist_arr BLOB;
ALTER TABLE items ADD COLUMN blocklist_since BIGINT;
