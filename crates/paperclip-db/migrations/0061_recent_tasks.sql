-- Personal sidebar Recents: the tasks one person opened, newest first.
CREATE TABLE IF NOT EXISTS user_recent_tasks (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  recorded_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, issue_id)
);
CREATE INDEX IF NOT EXISTS user_recent_tasks_company_user_recorded_idx
  ON user_recent_tasks (company_id, user_id, recorded_at);
CREATE INDEX IF NOT EXISTS user_recent_tasks_issue_idx
  ON user_recent_tasks (issue_id);
