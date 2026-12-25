-- What a person's dashboard was (W4-22, TS migration 0497): saved before and
-- after an agent changes it and when it is put back, so that each change can
-- be undone.

CREATE TABLE IF NOT EXISTS responsibility_dashboard_versions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  owner_user_id TEXT NOT NULL,
  cause TEXT NOT NULL CHECK (cause IN ('change_set', 'person', 'restore')),
  summary TEXT NOT NULL,
  snapshot TEXT NOT NULL,
  actor_user_id TEXT,
  actor_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  interaction_id TEXT,
  previous_version_id TEXT REFERENCES responsibility_dashboard_versions (id) ON DELETE SET NULL,
  restored_from_version_id TEXT REFERENCES responsibility_dashboard_versions (id) ON DELETE SET NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS responsibility_dashboard_versions_newest_idx
  ON responsibility_dashboard_versions (company_id, owner_user_id, created_at, id);
CREATE INDEX IF NOT EXISTS responsibility_dashboard_versions_previous_idx
  ON responsibility_dashboard_versions (previous_version_id);
CREATE INDEX IF NOT EXISTS responsibility_dashboard_versions_restored_idx
  ON responsibility_dashboard_versions (restored_from_version_id);
