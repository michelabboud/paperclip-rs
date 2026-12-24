-- W2-41 T2: the run that works in a worktree. Several tasks can share one,
-- and one run works there at a time.
ALTER TABLE execution_workspaces
  ADD COLUMN working_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL;

CREATE INDEX execution_workspaces_working_run_idx
  ON execution_workspaces (working_run_id) WHERE working_run_id IS NOT NULL;
-- Each run that begins looks for the worktree of its task.
CREATE INDEX execution_workspaces_source_issue_idx
  ON execution_workspaces (source_issue_id) WHERE source_issue_id IS NOT NULL;
