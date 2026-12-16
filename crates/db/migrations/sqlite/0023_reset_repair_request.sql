-- The repair that may still return from the Arr after a patch reset.
ALTER TABLE items ADD COLUMN reset_repair_request BIGINT;
