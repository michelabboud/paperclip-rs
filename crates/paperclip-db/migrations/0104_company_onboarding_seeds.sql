-- W4-34 onboarding seed applied-revision record.
-- TS schema/company_onboarding_seeds.ts:18-39, DDL
-- 0216_company_onboarding_seeds.sql. One row per company (inline
-- UNIQUE); absent row = seed never applied. Snapshot columns are
-- the trimmed seed content of the last applied revision; goal_id /
-- agent_id / issue_id are back-references (SET NULL on delete).
-- revision is an opaque Cloud content hash compared verbatim.
-- No DB defaults (explicit-stamp house rule): the app mints ids via
-- new_id() and stamps fmt_time(now()).

CREATE TABLE company_onboarding_seeds (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  revision TEXT NOT NULL,
  mission TEXT,
  agent_name TEXT,
  agent_role TEXT,
  first_task_title TEXT,
  first_task_details TEXT,
  goal_id TEXT REFERENCES goals (id) ON DELETE SET NULL,
  agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  applied_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id)
);
