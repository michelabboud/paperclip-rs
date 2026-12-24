-- W2-40 E2b: where somebody wants a task to be worked on.
ALTER TABLE issues ADD COLUMN execution_workspace_preference TEXT;
ALTER TABLE issues ADD COLUMN execution_workspace_settings TEXT;
-- Until now nobody was asked for the right to name a command here, and none
-- of them ran.
UPDATE projects
  SET execution_workspace_policy = json_remove(execution_workspace_policy,
    '$.workspaceRuntime', '$.workspaceStrategy.provisionCommand',
    '$.workspaceStrategy.runtimeProvisionCommand', '$.workspaceStrategy.teardownCommand',
    '$.workspaceStrategy.worktreeParentDir')
  WHERE json_valid(execution_workspace_policy);
