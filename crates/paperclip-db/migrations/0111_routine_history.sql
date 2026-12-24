-- P10: the agent run a routine was changed from (TS
-- `routine_revisions.created_by_run_id`).
ALTER TABLE routine_revisions ADD COLUMN created_by_run_id TEXT
  REFERENCES heartbeat_runs (id) ON DELETE SET NULL;
CREATE INDEX routine_revisions_run_idx ON routine_revisions (created_by_run_id)
  WHERE created_by_run_id IS NOT NULL;

-- Whether the trigger's secret was made for it. Only then is it rotated or
-- removed with the trigger: a trigger can also name a company secret.
ALTER TABLE routine_triggers ADD COLUMN owns_secret INTEGER NOT NULL DEFAULT 0;
