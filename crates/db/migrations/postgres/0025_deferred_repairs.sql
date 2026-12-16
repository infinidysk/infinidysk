-- Only the repair that paused before dispatch can return its search slots.
ALTER TABLE search_reservations ADD COLUMN reservation_id UUID;
-- The repair revision whose accepted request playback kept visible.
ALTER TABLE replacement_attempts ADD COLUMN deferred_request BIGINT;
