-- Which routine made a task (W4-08): the runs under a responsibility ask for
-- it by the task.
CREATE INDEX IF NOT EXISTS routine_runs_linked_issue_idx
  ON routine_runs (linked_issue_id);

-- Whether the local operator made it with their own hand. They have no account
-- that could be named as the creator, and nobody is named either on what comes
-- from a package or a message of somebody outside.
ALTER TABLE issues ADD COLUMN made_by_operator INTEGER NOT NULL DEFAULT 0;

-- The tasks of an approval are asked for with each entry about one in the
-- activity feed.
CREATE INDEX IF NOT EXISTS issue_approvals_approval_idx
  ON issue_approvals (approval_id);
