CREATE TABLE IF NOT EXISTS issue_recovery_actions (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  source_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  recovery_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  kind TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'active',
  owner_type TEXT NOT NULL DEFAULT 'agent',
  owner_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  owner_user_id TEXT,
  previous_owner_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  return_owner_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  cause TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  evidence TEXT NOT NULL DEFAULT '{}',
  next_action TEXT NOT NULL,
  wake_policy TEXT,
  monitor_policy TEXT,
  attempt_count INTEGER NOT NULL DEFAULT 0,
  max_attempts INTEGER,
  timeout_at TEXT,
  last_attempt_at TEXT,
  outcome TEXT,
  resolution_note TEXT,
  resolved_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS issue_recovery_actions_company_source_status_idx
  ON issue_recovery_actions (company_id, source_issue_id, status);
CREATE INDEX IF NOT EXISTS issue_recovery_actions_company_owner_status_idx
  ON issue_recovery_actions (company_id, owner_agent_id, status);
CREATE INDEX IF NOT EXISTS issue_recovery_actions_company_recovery_issue_idx
  ON issue_recovery_actions (company_id, recovery_issue_id);
CREATE UNIQUE INDEX IF NOT EXISTS issue_recovery_actions_active_source_uq
  ON issue_recovery_actions (company_id, source_issue_id)
  WHERE status IN ('active', 'escalated');
CREATE UNIQUE INDEX IF NOT EXISTS issue_recovery_actions_active_fingerprint_uq
  ON issue_recovery_actions (company_id, source_issue_id, cause, fingerprint)
  WHERE status IN ('active', 'escalated');
