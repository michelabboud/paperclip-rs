-- P12 S2: what the server did in a workspace, and how it ended.
CREATE TABLE workspace_operations (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_workspace_id TEXT REFERENCES project_workspaces (id) ON DELETE SET NULL,
  execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE SET NULL,
  heartbeat_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  phase TEXT NOT NULL,
  command TEXT,
  cwd TEXT,
  status TEXT NOT NULL DEFAULT 'running',
  exit_code BIGINT,
  log_text TEXT,
  log_bytes BIGINT,
  log_sha256 TEXT,
  stdout_excerpt TEXT,
  stderr_excerpt TEXT,
  metadata TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX workspace_operations_company_run_started_idx
  ON workspace_operations (company_id, heartbeat_run_id, started_at);
CREATE INDEX workspace_operations_company_workspace_started_idx
  ON workspace_operations (company_id, execution_workspace_id, started_at);
-- One at a time in the folder of a project.
CREATE UNIQUE INDEX workspace_operations_one_running_idx
  ON workspace_operations (project_workspace_id)
  WHERE status = 'running' AND project_workspace_id IS NOT NULL;
