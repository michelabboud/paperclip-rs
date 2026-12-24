-- W2-40 E4b: services in the working copy of a task. One row for each that is
-- set up there.
CREATE UNIQUE INDEX workspace_runtime_services_task_command_idx
  ON workspace_runtime_services (execution_workspace_id, command_id)
  WHERE command_id IS NOT NULL AND execution_workspace_id IS NOT NULL;
-- For whose work agents may start and stop them at the moment.
CREATE TABLE execution_workspace_runtime_leases (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  execution_workspace_id TEXT NOT NULL UNIQUE
    REFERENCES execution_workspaces (id) ON DELETE CASCADE,
  owner_key TEXT NOT NULL,
  owner_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  owner_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  owner_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  last_action TEXT NOT NULL,
  claimed_at TEXT NOT NULL,
  renewed_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
