-- Issue tree hold snapshots and durable pause resume bookkeeping.
-- Portable TEXT fields mirror the issue and heartbeat tables.
CREATE TABLE IF NOT EXISTS issue_tree_holds (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  root_issue_id TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('pause', 'resume', 'cancel', 'restore')),
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'released')),
  reason TEXT,
  release_policy TEXT,
  created_by_actor_type TEXT NOT NULL DEFAULT 'system',
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  released_at TEXT,
  released_by_actor_type TEXT,
  released_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  released_by_user_id TEXT,
  released_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  release_reason TEXT,
  release_metadata TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id),
  FOREIGN KEY (company_id, root_issue_id) REFERENCES issues (company_id, id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS issue_tree_holds_company_root_status_idx
  ON issue_tree_holds (company_id, root_issue_id, status, mode);
CREATE INDEX IF NOT EXISTS issue_tree_holds_company_status_mode_idx
  ON issue_tree_holds (company_id, status, mode);

CREATE TABLE IF NOT EXISTS issue_tree_hold_members (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  hold_id TEXT NOT NULL,
  issue_id TEXT NOT NULL,
  parent_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  depth INTEGER NOT NULL DEFAULT 0 CHECK (depth >= 0),
  issue_identifier TEXT,
  issue_title TEXT NOT NULL,
  issue_status TEXT NOT NULL,
  assignee_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  assignee_user_id TEXT,
  active_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  active_run_status TEXT,
  skipped INTEGER NOT NULL DEFAULT 0 CHECK (skipped IN (0, 1)),
  skip_reason TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (hold_id, issue_id),
  FOREIGN KEY (company_id, hold_id) REFERENCES issue_tree_holds (company_id, id) ON DELETE CASCADE,
  FOREIGN KEY (company_id, issue_id) REFERENCES issues (company_id, id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS issue_tree_hold_members_company_issue_idx
  ON issue_tree_hold_members (company_id, issue_id);
CREATE INDEX IF NOT EXISTS issue_tree_hold_members_hold_depth_idx
  ON issue_tree_hold_members (hold_id, depth);

ALTER TABLE heartbeat_runs ADD COLUMN tree_pause_hold_id TEXT
  REFERENCES issue_tree_holds (id) ON DELETE SET NULL;
ALTER TABLE heartbeat_runs ADD COLUMN tree_pause_resumed_at TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_boot_id TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_lease_until BIGINT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_scope TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_group INTEGER;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_group_start_time BIGINT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_reply_only INTEGER NOT NULL DEFAULT 0
  CHECK (tree_reply_only IN (0, 1));
ALTER TABLE issues ADD COLUMN tree_released_execution_run_id TEXT
  REFERENCES heartbeat_runs (id) ON DELETE SET NULL;
CREATE INDEX IF NOT EXISTS agent_wakeup_requests_company_run_idx
  ON agent_wakeup_requests (company_id, run_id);
CREATE INDEX IF NOT EXISTS heartbeat_runs_tree_pause_idx
  ON heartbeat_runs (company_id, tree_pause_hold_id)
  WHERE tree_pause_hold_id IS NOT NULL AND tree_pause_resumed_at IS NULL;
CREATE INDEX IF NOT EXISTS heartbeat_runs_tree_issue_latest_idx
  ON heartbeat_runs (company_id, issue_id, created_at DESC, id DESC) WHERE issue_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS heartbeat_runs_tree_legacy_latest_idx
  ON heartbeat_runs (company_id, created_at DESC, id DESC)
  WHERE issue_id IS NULL AND scope_kind = 'issue';
CREATE INDEX IF NOT EXISTS heartbeat_runs_watchdog_running_idx
  ON heartbeat_runs (started_at) WHERE status = 'running' AND tree_executor_boot_id IS NULL;
CREATE INDEX IF NOT EXISTS heartbeat_runs_executor_lease_idx
  ON heartbeat_runs (tree_executor_lease_until) WHERE tree_executor_boot_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS issues_tree_checkout_owner_idx
  ON issues (company_id, checkout_run_id, created_at, id) WHERE checkout_run_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS issues_tree_execution_owner_idx
  ON issues (company_id, execution_run_id, created_at, id) WHERE execution_run_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS issues_tree_released_execution_owner_idx
  ON issues (company_id, tree_released_execution_run_id) WHERE tree_released_execution_run_id IS NOT NULL;
