-- Phase 27 P1 (contract section 12 E27-5, migration 0050):
-- skills-provenance substrate. `access_source_id` on
-- company_skills plus the company/project skill-source
-- tables; the import gate's provenance scan reads them
-- (no producers this phase - rows arrive only via raw-SQL
-- seeding / deferred source-granting arms, E27-3).
-- House TEXT style (0047 precedent). Deliberate divergences
-- from upstream (`company_skill_sources.ts`, plain nullable
-- uuid on company_skills), recorded loud:
-- (a) NO FK on `access_source_id` - upstream carries a
--     plain nullable uuid there too; orphan/cross-company
--     ids fail closed (invisible) in the gate, parity.
-- (b) Upstream partial uniques NOT ported: they need
--     `repository_url`/`repository_id`/`tracking_ref`/
--     `removed_at` (company) and `workspace_id`/
--     `repository_url`/`tracking_ref` (project), all
--     omitted with the producer columns (deferred loud);
--     `project_skill_sources` is unread this phase.
-- (c) Single `created_at`, no `updated_at` (upstream has
--     none).
-- (d) `access_scope` CHECK is house hardening over
--     upstream's un-checked `$type` (0047 CHECK precedent).
-- (e) `UNIQUE (company_id, id)` mirrors 0047.
-- PG mirror sealed deferred like 0047-0049 (contract
-- section 6 standing); FK targets exist (0001).
ALTER TABLE company_skills ADD COLUMN access_source_id TEXT;
CREATE TABLE IF NOT EXISTS company_skill_sources (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  access_scope TEXT NOT NULL DEFAULT 'company' CHECK (access_scope IN ('company', 'projects')),
  created_at TEXT NOT NULL,
  UNIQUE (company_id, id)
);
CREATE TABLE IF NOT EXISTS project_skill_sources (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  source_id TEXT REFERENCES company_skill_sources (id) ON DELETE SET NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS project_skill_sources_source_project_idx
  ON project_skill_sources (company_id, source_id, project_id);
