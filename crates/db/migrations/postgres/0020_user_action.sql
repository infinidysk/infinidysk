-- What the user last asked for a file that needed action, and when (Unix milliseconds):
-- 1 = re-check, 2 = another replacement. Set by the Health page actions, cleared when a
-- check finds the file healthy or degraded or it is ignored, and kept when the file needs
-- action again, so the list can show what was tried.
ALTER TABLE items ADD COLUMN user_action SMALLINT;
ALTER TABLE items ADD COLUMN user_action_at BIGINT;
-- The files still waiting for such a request.
CREATE INDEX items_user_action ON items (health_state) WHERE user_action IS NOT NULL;
