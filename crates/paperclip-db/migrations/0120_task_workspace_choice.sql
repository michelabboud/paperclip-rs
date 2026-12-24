-- W2-40 E2b: where somebody wants a task to be worked on.
ALTER TABLE issues ADD COLUMN execution_workspace_preference TEXT;
ALTER TABLE issues ADD COLUMN execution_workspace_settings TEXT;
