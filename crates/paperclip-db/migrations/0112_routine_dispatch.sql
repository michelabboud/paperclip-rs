-- P10 S5a: runs whose task may still change them are looked at on every
-- scheduler tick (`settle_routine_runs`).
CREATE INDEX routine_runs_unsettled_idx ON routine_runs (status, linked_issue_id)
  WHERE status IN ('issue_created', 'failed') AND linked_issue_id IS NOT NULL;
