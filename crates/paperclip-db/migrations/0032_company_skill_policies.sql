-- Company skill policy (Phase 11 contract S6.2, migration 0032):
-- one row per company, mirrors upstream
-- `company_skill_policies` (company_skill_policies.ts)
-- TEXT-style. No row = upstream open default (revision 0,
-- default allow), reported honestly by the store; no gate
-- wiring this phase (decision D7).

CREATE TABLE IF NOT EXISTS company_skill_policies (
  company_id TEXT PRIMARY KEY REFERENCES companies (id) ON DELETE CASCADE,
  schema_version INTEGER NOT NULL DEFAULT 1,
  revision INTEGER NOT NULL,
  default_effect TEXT NOT NULL CHECK (default_effect IN ('allow', 'deny')),
  rules_json TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
