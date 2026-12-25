-- An agent that looks at a task once nothing goes on with it any more (P51).

CREATE TABLE IF NOT EXISTS issue_watchdogs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL UNIQUE REFERENCES issues (id) ON DELETE CASCADE,
  watchdog_agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  instructions TEXT,
  -- active or disabled.
  status TEXT NOT NULL,
  -- For whom it looks: whoever set it, or whom the agent that did worked for.
  for_user_id TEXT,
  -- The task in which it looks, below the one it watches.
  watchdog_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  last_observed_fingerprint TEXT,
  last_observed_stop_snapshot TEXT,
  last_reviewed_fingerprint TEXT,
  last_reviewed_stop_snapshot TEXT,
  last_triggered_at TEXT,
  last_completed_at TEXT,
  trigger_count BIGINT NOT NULL DEFAULT 0,
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  created_by_run_id TEXT,
  updated_by_agent_id TEXT,
  updated_by_user_id TEXT,
  updated_by_run_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS issue_watchdogs_active_idx
  ON issue_watchdogs (status) WHERE status = 'active';

-- What is about to begin on a task is asked for every task that is watched.
CREATE INDEX IF NOT EXISTS agent_wakeup_requests_open_idx
  ON agent_wakeup_requests (company_id)
  WHERE status IN ('queued', 'deferred_issue_execution');
