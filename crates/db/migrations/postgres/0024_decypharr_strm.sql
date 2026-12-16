-- Bound to the same imported item as its symlink. No signing key or usable URL.
ALTER TABLE legacy_paths ADD COLUMN strm_identity TEXT;
ALTER TABLE legacy_paths ADD COLUMN strm_verifier TEXT;
