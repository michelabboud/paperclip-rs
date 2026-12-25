-- What a run did, which is counted each time it changes or makes a task.

CREATE INDEX IF NOT EXISTS activity_log_run_idx
  ON activity_log (run_id) WHERE run_id IS NOT NULL;
