-- W2-41 T2: the run that works in a worktree. Several tasks can share one,
-- and one run works there at a time.
ALTER TABLE execution_workspaces
  ADD COLUMN working_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL;
