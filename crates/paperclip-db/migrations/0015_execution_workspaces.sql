-- Execution workspaces + runtime services (Phase 8 contract
-- section 3.4, slice S1-G3): minimal compact-mirror columns after
-- the upstream execution_workspaces / workspace_runtime_services
-- schemas (read tier only this phase; no runtime command execution).
-- issues.execution_workspace_id is nullable (no domain projection
-- this phase, contract section 2 recorded deviation).

CREATE TABLE IF NOT EXISTS execution_workspaces (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  project_workspace_id TEXT REFERENCES project_workspaces (id) ON DELETE SET NULL,
  source_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  mode TEXT NOT NULL DEFAULT 'standard',
  strategy_type TEXT NOT NULL DEFAULT 'shared',
  name TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'active',
  cwd TEXT,
  repo_url TEXT,
  base_ref TEXT,
  branch_name TEXT,
  provider_type TEXT NOT NULL DEFAULT 'local_fs',
  provider_ref TEXT,
  derived_from_execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE SET NULL,
  last_used_at TEXT,
  opened_at TEXT,
  closed_at TEXT,
  cleanup_eligible_at TEXT,
  cleanup_reason TEXT,
  metadata_json TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS execution_workspaces_company_idx
  ON execution_workspaces (company_id, created_at, id);

CREATE TABLE IF NOT EXISTS workspace_runtime_services (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  project_workspace_id TEXT REFERENCES project_workspaces (id) ON DELETE SET NULL,
  execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  scope_type TEXT NOT NULL,
  scope_id TEXT,
  service_name TEXT NOT NULL,
  status TEXT NOT NULL,
  lifecycle TEXT NOT NULL,
  reuse_key TEXT,
  command TEXT,
  cwd TEXT,
  port INTEGER,
  url TEXT,
  provider TEXT NOT NULL DEFAULT 'local',
  provider_ref TEXT,
  owner_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  started_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  last_used_at TEXT,
  started_at TEXT,
  stopped_at TEXT,
  stop_policy_json TEXT,
  exposure_json TEXT,
  exposure_handle TEXT,
  backend_url TEXT,
  health_status TEXT NOT NULL DEFAULT 'unknown',
  config_index INTEGER,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS workspace_runtime_services_workspace_idx
  ON workspace_runtime_services (company_id, execution_workspace_id, status);

ALTER TABLE issues ADD COLUMN execution_workspace_id TEXT
  REFERENCES execution_workspaces (id) ON DELETE SET NULL;
