-- Find the first file per health state and recheck reason, including files with no due date.
-- Match the file predicate and order in NEXT_HEALTH_WORK. Directory is 1.
CREATE INDEX items_health_work ON items (
    health_state, recheck_requested,
    (COALESCE(next_health_check, 0)),
    (COALESCE(release_date, created_at)) DESC,
    id
) WHERE kind <> 1 AND meta_blob IS NOT NULL;
