-- P12 S1: workspaces that a provider keeps somewhere else, and the name
-- under which projects share one.
ALTER TABLE project_workspaces ADD COLUMN remote_provider TEXT;
ALTER TABLE project_workspaces ADD COLUMN remote_workspace_ref TEXT;
ALTER TABLE project_workspaces ADD COLUMN shared_workspace_key TEXT;
CREATE INDEX workspace_runtime_services_project_idx
  ON workspace_runtime_services (company_id, project_workspace_id, updated_at)
  WHERE project_workspace_id IS NOT NULL;
-- An import saved what its file said, so a project may have no primary
-- workspace, or several.
UPDATE project_workspaces SET is_primary = CASE WHEN id =
    (SELECT o.id FROM project_workspaces o WHERE o.project_id = project_workspaces.project_id
     ORDER BY o.is_primary DESC, o.created_at, o.id LIMIT 1) THEN 1 ELSE 0 END
  WHERE project_id IN (SELECT project_id FROM project_workspaces
    GROUP BY project_id HAVING SUM(CASE WHEN is_primary <> 0 THEN 1 ELSE 0 END) <> 1);
