-- How a responsibility stands, as an agent or a person wrote it (W4-27, W4-09;
-- TS `responsibility_status_reports`). The newest one is current.

CREATE TABLE IF NOT EXISTS responsibility_status_reports (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  responsibility_id TEXT NOT NULL REFERENCES responsibilities (id) ON DELETE CASCADE,
  agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  user_id TEXT,
  status TEXT NOT NULL CHECK (status IN ('behind', 'at_risk', 'on_track', 'unknown')),
  message TEXT NOT NULL,
  detail TEXT,
  created_at TEXT NOT NULL,
  CHECK (agent_id IS NULL OR user_id IS NULL)
);
CREATE INDEX IF NOT EXISTS responsibility_status_reports_newest_idx
  ON responsibility_status_reports (responsibility_id, created_at, id);

-- The one person that a task is for, with the agent it is given to. Nobody
-- else reads it, administrators included.
ALTER TABLE issues ADD COLUMN personal_to TEXT;
UPDATE issues SET personal_to = origin_id WHERE origin_kind = 'responsibility_dashboard';

CREATE INDEX IF NOT EXISTS issues_status_requests_idx
  ON issues (company_id, origin_id, created_at)
  WHERE origin_kind = 'responsibility_status_update';
