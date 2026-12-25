-- When an agent looks again at something outside that its task waits for (P41).

CREATE TABLE IF NOT EXISTS task_monitors (
  issue_id TEXT PRIMARY KEY REFERENCES issues (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  -- scheduled, triggered or cleared.
  status TEXT NOT NULL,
  -- Only while it is scheduled.
  next_check_at TEXT,
  -- Not before then, after it could not wake its agent.
  retry_at TEXT,
  deferred_count BIGINT NOT NULL DEFAULT 0,
  notes TEXT,
  -- assignee or board.
  scheduled_by TEXT NOT NULL,
  -- The run of the agent that scheduled it, if one did.
  set_by_run_id TEXT,
  kind TEXT,
  service_name TEXT,
  has_external_ref BIGINT NOT NULL DEFAULT 0,
  timeout_at TEXT,
  max_attempts BIGINT,
  recovery_policy TEXT,
  attempt_count BIGINT NOT NULL DEFAULT 0,
  last_triggered_at TEXT,
  cleared_at TEXT,
  clear_reason TEXT
);

CREATE INDEX IF NOT EXISTS task_monitors_due_idx
  ON task_monitors (next_check_at) WHERE next_check_at IS NOT NULL;
