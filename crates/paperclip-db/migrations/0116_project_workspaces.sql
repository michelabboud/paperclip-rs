-- P12 S1: workspaces that a provider keeps somewhere else, and the name
-- under which projects share one.
ALTER TABLE project_workspaces ADD COLUMN remote_provider TEXT;
ALTER TABLE project_workspaces ADD COLUMN remote_workspace_ref TEXT;
ALTER TABLE project_workspaces ADD COLUMN shared_workspace_key TEXT;
CREATE INDEX workspace_runtime_services_project_idx
  ON workspace_runtime_services (company_id, project_workspace_id, updated_at)
  WHERE project_workspace_id IS NOT NULL;
