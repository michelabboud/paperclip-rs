CREATE TABLE IF NOT EXISTS environment_leases (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  environment_id TEXT REFERENCES environments (id) ON DELETE SET NULL,
  execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  heartbeat_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  status TEXT NOT NULL DEFAULT 'active'
    CHECK (status IN ('active', 'released', 'expired', 'failed', 'retained', 'pending_cleanup')),
  lease_policy TEXT NOT NULL DEFAULT 'ephemeral'
    CHECK (lease_policy IN ('ephemeral', 'reuse_by_environment', 'reuse_by_execution_workspace', 'retain_on_failure')),
  provider TEXT,
  provider_lease_id TEXT,
  acquired_at TEXT NOT NULL,
  last_used_at TEXT NOT NULL,
  expires_at TEXT,
  released_at TEXT,
  failure_reason TEXT,
  cleanup_status TEXT CHECK (cleanup_status IN ('pending', 'success', 'failed')),
  metadata_json TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS environment_leases_env_status_idx
  ON environment_leases (environment_id, status);
CREATE INDEX IF NOT EXISTS environment_leases_env_order_idx
  ON environment_leases (environment_id, last_used_at, created_at, id);
CREATE INDEX IF NOT EXISTS environment_leases_company_env_idx
  ON environment_leases (company_id, environment_id);
CREATE INDEX IF NOT EXISTS environment_leases_run_idx
  ON environment_leases (heartbeat_run_id);
