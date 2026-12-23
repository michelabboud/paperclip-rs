-- W2-17 (D65/D66): task access grants and privacy ancestry. Mirrors
-- TS 0313_private_task_access.sql and issue_access_grants.ts. The
-- partial unique index gives at most one active grant per task and
-- subject (TS serializes the same check with an advisory lock).
-- The private-channel columns of the TS migration are not created.
CREATE TABLE issue_access_grants (
  id TEXT PRIMARY KEY,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  subject_type TEXT NOT NULL CHECK (subject_type IN ('user', 'agent')),
  subject_id TEXT NOT NULL,
  source TEXT NOT NULL CHECK (source IN ('explicit', 'assignment', 'project')),
  granted_by_user_id TEXT,
  granted_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_at TEXT NOT NULL,
  revoked_at TEXT
);
CREATE UNIQUE INDEX issue_access_grants_active_uq
  ON issue_access_grants (issue_id, subject_type, subject_id)
  WHERE revoked_at IS NULL;
CREATE INDEX issue_access_grants_subject_active_issue_idx
  ON issue_access_grants (subject_type, subject_id, revoked_at, issue_id);
CREATE INDEX issue_access_grants_issue_idx
  ON issue_access_grants (issue_id, created_at);

ALTER TABLE issues ADD COLUMN privacy_root_issue_id TEXT
  REFERENCES issues (id) ON DELETE SET NULL;
ALTER TABLE issues ADD COLUMN privacy_parent_issue_id TEXT
  REFERENCES issues (id) ON DELETE SET NULL;
CREATE INDEX issues_company_privacy_root_idx
  ON issues (company_id, privacy_root_issue_id);
CREATE INDEX issues_company_privacy_parent_idx
  ON issues (company_id, privacy_parent_issue_id);

ALTER TABLE projects ADD COLUMN privacy_owner_user_id TEXT;
ALTER TABLE projects ADD COLUMN personal_owner_user_id TEXT;
CREATE UNIQUE INDEX projects_company_personal_owner_uq
  ON projects (company_id, personal_owner_user_id)
  WHERE personal_owner_user_id IS NOT NULL;

-- Existing children inherit downward; no visibility changes.
UPDATE issues SET privacy_parent_issue_id = parent_id
  WHERE parent_id IS NOT NULL;
UPDATE issues SET privacy_root_issue_id = id
  WHERE visibility = 'private';
