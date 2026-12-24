-- P10: the agent run a routine was changed from (TS
-- `routine_revisions.created_by_run_id`).
ALTER TABLE routine_revisions ADD COLUMN created_by_run_id TEXT
  REFERENCES heartbeat_runs (id) ON DELETE SET NULL;
CREATE INDEX routine_revisions_run_idx ON routine_revisions (created_by_run_id)
  WHERE created_by_run_id IS NOT NULL;
