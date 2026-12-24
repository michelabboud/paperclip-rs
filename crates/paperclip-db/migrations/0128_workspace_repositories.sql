-- W2-41 T3: further repositories in the place a task is worked on in: a
-- worktree, or the folder the task has for itself.
CREATE TABLE execution_workspace_repositories (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE CASCADE,
  task_id TEXT REFERENCES issues (id) ON DELETE CASCADE,
  requested_by_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  repository_identity TEXT NOT NULL,
  catalog_repository_id TEXT,
  repo_url TEXT NOT NULL,
  relative_path TEXT NOT NULL,
  requested_ref TEXT NOT NULL DEFAULT 'HEAD',
  pinned_commit TEXT,
  branch_name TEXT,
  request_keys TEXT NOT NULL DEFAULT '[]',
  state TEXT NOT NULL DEFAULT 'pending'
    CHECK (state IN ('pending', 'preparing', 'ready', 'needs_repair')),
  failure_code TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CHECK ((execution_workspace_id IS NULL) <> (task_id IS NULL))
);

CREATE UNIQUE INDEX execution_workspace_repositories_identity_idx
  ON execution_workspace_repositories (execution_workspace_id, repository_identity);
CREATE UNIQUE INDEX execution_workspace_repositories_task_idx
  ON execution_workspace_repositories (task_id, repository_identity);
CREATE INDEX execution_workspace_repositories_requested_by_idx
  ON execution_workspace_repositories (requested_by_issue_id);
CREATE INDEX execution_workspace_repositories_company_idx
  ON execution_workspace_repositories (company_id);
