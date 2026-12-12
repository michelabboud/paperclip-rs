-- Phase 34 (contract E34-13): project_access_members
-- substrate for the project-privacy overlay in the
-- authorization decide() tranche. Mirrors upstream
-- packages/db/src/schema/project_access_members.ts:7-33
-- (id, company cascade, project cascade, subject_type
-- CHECK user|agent, subject_id, created_at,
-- UNIQUE(project, type, subject), subject lookup
-- index) in house TEXT style. Rows arrive via the
-- idempotent seed op only this phase; NO write route.
-- DEFERRED LOUD: PG mirror sealed deferred (standing
-- PG proof register, now 0006-0053).
CREATE TABLE IF NOT EXISTS project_access_members (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  subject_type TEXT NOT NULL CHECK (subject_type IN ('user', 'agent')),
  subject_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (project_id, subject_type, subject_id)
);
CREATE INDEX IF NOT EXISTS project_access_members_subject_lookup_idx
  ON project_access_members (company_id, subject_type, subject_id, project_id);
