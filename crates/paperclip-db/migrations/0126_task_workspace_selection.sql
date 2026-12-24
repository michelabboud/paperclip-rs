-- W2-41 T1: which workspace was chosen for a task, and which one its next run
-- takes over. The revision counts each change of what the task is tied to.
ALTER TABLE issues ADD COLUMN workspace_binding_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issues ADD COLUMN workspace_selection TEXT;
ALTER TABLE issues ADD COLUMN workspace_pending_selection TEXT;
