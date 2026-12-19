-- W3-33: skill test inputs + test run templates final TS shape
-- (packages/db/src/schema/company_skills.ts:243-293; TS migrations
-- 0137 inputs / 0139 templates, house TEXT style). No uniques and
-- no CHECKs (TS parity; duplicate names are storable). The runs
-- table and its snapshot columns are W3-34 — not here.
CREATE TABLE company_skill_test_inputs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  skill_id TEXT NOT NULL REFERENCES company_skills (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  content TEXT NOT NULL,
  created_by TEXT,
  deleted_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX company_skill_test_inputs_company_skill_name_idx
  ON company_skill_test_inputs (company_id, skill_id, name);
CREATE INDEX company_skill_test_inputs_company_skill_active_idx
  ON company_skill_test_inputs (company_id, skill_id, deleted_at);

CREATE TABLE company_skill_test_run_templates (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  description TEXT,
  body TEXT NOT NULL,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  updated_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  updated_by_user_id TEXT,
  deleted_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX company_skill_test_run_templates_company_active_idx
  ON company_skill_test_run_templates (company_id, deleted_at, name);
