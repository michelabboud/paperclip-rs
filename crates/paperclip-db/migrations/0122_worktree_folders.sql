-- W2-40 E2d: whose worktree a folder is, looked up before each one is made.
CREATE INDEX execution_workspaces_folder_idx
  ON execution_workspaces (provider_ref);
