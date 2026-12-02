-- Names folded in Rust (`infinidysk_core::name::fold`), so searches and the
-- case-insensitive sibling-name check behave the same on SQLite and PostgreSQL. SQL
-- `LOWER` is not used: SQLite folds only ASCII and PostgreSQL folds by the database
-- locale. The columns stay NULL until `Db::connect` folds the existing rows in Rust.
ALTER TABLE items ADD COLUMN name_folded TEXT;
ALTER TABLE items ADD COLUMN path_folded TEXT;
ALTER TABLE history ADD COLUMN job_name_folded TEXT;
ALTER TABLE history ADD COLUMN file_name_folded TEXT;
ALTER TABLE health_checks ADD COLUMN path_folded TEXT;

-- A new job folder's name is checked against its siblings one candidate at a time.
CREATE INDEX items_parent_folded ON items (parent_id, name_folded);

-- Rows still to fold, so the check at each start reads no table. Empty once folded.
CREATE INDEX items_unfolded ON items (id) WHERE name_folded IS NULL;
CREATE INDEX history_unfolded ON history (id) WHERE job_name_folded IS NULL;
CREATE INDEX health_checks_unfolded ON health_checks (id) WHERE path_folded IS NULL;
