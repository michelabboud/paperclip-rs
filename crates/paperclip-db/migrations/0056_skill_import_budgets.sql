-- Phase 42 (contract E42-2, migration 0056): the initial
-- import budget bucket (upstream
-- `company_skill_import_budgets`, `company_skill_sources.ts:94-98`,
-- opened; reserve/settle semantics in
-- `skill-source-import-budget.ts:8-32`). House TEXT style
-- (0050/0051 precedent), mirroring upstream: one row per
-- company, 512 MiB default capacity, RFC3339 TEXT
-- `updated_at`. The automatic bucket needs no table: its
-- columns already exist (`0051:48-49`). PG mirror sealed
-- deferred like 0047-0055 (contract section 6 standing).
CREATE TABLE IF NOT EXISTS company_skill_import_budgets (
  company_id TEXT PRIMARY KEY REFERENCES companies (id) ON DELETE CASCADE,
  available_bytes INTEGER NOT NULL DEFAULT 536870912,
  updated_at TEXT NOT NULL
);
