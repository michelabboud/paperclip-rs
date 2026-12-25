-- W2-41 T4: who chose a repository for a task from the list of what they
-- reach at GitHub. It is fetched with a sign-in they may use at that time.
ALTER TABLE execution_workspace_repositories ADD COLUMN chosen_by_user_id TEXT;
