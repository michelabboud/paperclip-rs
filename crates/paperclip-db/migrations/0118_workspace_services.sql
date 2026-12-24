-- W2-40 S3a: which configured service a row is, and which process of the
-- host runs it.
ALTER TABLE workspace_runtime_services ADD COLUMN command_id TEXT;
ALTER TABLE workspace_runtime_services ADD COLUMN process_identity TEXT;
-- One row for each service that is configured in the folder of a project.
CREATE UNIQUE INDEX workspace_runtime_services_command_idx
  ON workspace_runtime_services (project_workspace_id, command_id)
  WHERE command_id IS NOT NULL AND project_workspace_id IS NOT NULL
    AND execution_workspace_id IS NULL;
