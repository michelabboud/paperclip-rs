-- Up to when a run was told what others said on its task. Nothing when its
-- program never got the whole prompt, so that the next run is told it too.
-- Runs from before were not, but had their agent read the task itself.

ALTER TABLE heartbeat_runs ADD COLUMN told_at TEXT;

UPDATE heartbeat_runs SET told_at = started_at
WHERE issue_id IS NOT NULL AND started_at IS NOT NULL;
