-- W2-40 E4: commands that prepare a workspace and tear it down.
-- Until now no cleanup command ran, and a package could bring one along. One
-- runs once somebody here has said it.
ALTER TABLE project_workspaces ADD COLUMN cleanup_command_confirmed INTEGER NOT NULL DEFAULT 0;
-- The same for the branch that worktrees are made from, when the project has
-- commands: somebody who may name commands has to have said it.
ALTER TABLE project_workspaces ADD COLUMN refs_unconfirmed INTEGER NOT NULL DEFAULT 1;
-- And for the base and the names of branches in the settings of a project.
ALTER TABLE projects ADD COLUMN workspace_refs_unconfirmed INTEGER NOT NULL DEFAULT 1;
-- Somebody without the right to name commands said what branch a task works
-- on. No command runs there until somebody with that right agrees.
ALTER TABLE issues ADD COLUMN workspace_refs_unconfirmed INTEGER NOT NULL DEFAULT 0;
UPDATE issues SET workspace_refs_unconfirmed = 1
  WHERE CASE WHEN json_valid(execution_workspace_settings) THEN COALESCE(
    json_extract(execution_workspace_settings, '$.workspaceStrategy.baseRef'),
    json_extract(execution_workspace_settings, '$.workspaceStrategy.branchTemplate')
  ) END IS NOT NULL;
-- One at a time in the working copy of a task.
CREATE UNIQUE INDEX workspace_operations_one_running_there_idx
  ON workspace_operations (execution_workspace_id)
  WHERE status = 'running' AND execution_workspace_id IS NOT NULL;
