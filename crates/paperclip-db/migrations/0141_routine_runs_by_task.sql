-- Which routine made a task (W4-08): the runs under a responsibility ask for
-- it by the task.
CREATE INDEX IF NOT EXISTS routine_runs_linked_issue_idx
  ON routine_runs (linked_issue_id);
