-- The one-time passes that ran after an import from 1.x are retired. Their state
-- becomes data the remaining code reads, then their keys go.

-- An import that skipped files, or never finished bringing them back, can leave library
-- links to them. Remove dead links holds those for review instead of removing them.
-- Imports write the retry key with their done state even when they skip files, so the
-- saved report's skipped-files line counts too (case-sensitive, unlike LIKE in SQLite).
INSERT INTO config (key, value)
SELECT 'maintenance.dead_links_review', 'true'
WHERE EXISTS (SELECT 1 FROM config WHERE key = 'upgrade.state' AND value = '"done"')
  AND (NOT EXISTS (SELECT 1 FROM config WHERE key = 'upgrade.skipped_retried.5')
       OR EXISTS (SELECT 1 FROM config
                  WHERE key = 'upgrade.report' AND strpos(value, 'Files not carried over: ') > 0));

-- An import that never switched broken unowned files to Needs attention gets that now.
UPDATE config SET value = (value::jsonb || '{"unowned_action":"action_needed"}')::text
WHERE key = 'health'
  AND EXISTS (SELECT 1 FROM config WHERE key = 'upgrade.state' AND value = '"done"')
  AND NOT EXISTS (SELECT 1 FROM config WHERE key = 'upgrade.unowned_kept');
INSERT INTO config (key, value)
SELECT 'health', '{"unowned_action":"action_needed"}'
WHERE EXISTS (SELECT 1 FROM config WHERE key = 'upgrade.state' AND value = '"done"')
  AND NOT EXISTS (SELECT 1 FROM config WHERE key = 'upgrade.unowned_kept')
  AND NOT EXISTS (SELECT 1 FROM config WHERE key = 'health');

DELETE FROM config
WHERE key IN ('upgrade.download_ids', 'upgrade.unowned_kept')
   OR key LIKE 'upgrade.skipped\_retried.%' ESCAPE '\';
