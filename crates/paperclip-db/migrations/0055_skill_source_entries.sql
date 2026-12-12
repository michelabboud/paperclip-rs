-- Phase 37 DL-A (contract section 4 E37-13/E37-14/E37-15,
-- migration 0055): the deferred entries table (0051 (c)),
-- the 5 deferred `company_skill_versions` columns, and
-- the company-sources partial uniques (0051 (b)). House
-- TEXT style (0050/0051 precedent), mirroring upstream
-- `company_skill_sources.ts:9-47,76-91` and
-- `company_skills.ts:158-196` (opened). Deliberate
-- divergences, recorded loud:
-- (a) `inspection_json` (house `_json` style, cf.
--     `file_inventory_json` 0028) instead of upstream
--     jsonb `inspection`; JSON text parsed on read.
-- (b) `selection` CHECK is house hardening over the
--     upstream `$type`-only domain (0050 precedent).
-- (c) NO timestamps on entries (upstream has none).
-- (d) E37-13 `repository_snapshot_id` /
--     `package_snapshot_id` are plain TEXT with NO FK:
--     upstream RESTRICT FKs target
--     `company_skill_repository_snapshots` (:138-156),
--     absent in Rust; SQLite REFERENCES to a missing
--     parent is unsafe. Precedent: plain-TEXT-no-FK
--     `access_source_id` (0050). Snapshots table + FKs
--     deferred DL-B/DL-D.
-- (e) E37-14 `migration_at` carries NO default: NULL =
--     not migration-pending (partial-index semantics,
--     upstream `:180`); the upstream `defaultNow` (:168)
--     would mark every legacy row pending. DL-B writers
--     stamp explicitly.
-- (f) `package_file_map` TEXT (JSON array text, house
--     style); projection parses via `opt_json_or_null`.
-- (g) The `(source_id, path)` unique is an inline table
--     UNIQUE (upstream `uniqueIndex` :89) - equivalent.
-- NOT-NULL hardening of the 0051(a) source columns needs
-- a table rebuild: explicitly DEFERRED, not in 0055.
-- Pre-existing duplicate non-NULL source rows abort the
-- partial-unique index creation loudly (correct
-- fail-closed; NULL rows are exempt in SQLite, matching
-- upstream). PG mirror sealed deferred (0051 precedent).
CREATE TABLE IF NOT EXISTS company_skill_source_entries (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_id TEXT NOT NULL REFERENCES company_skill_sources (id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT,
  inspection_json TEXT,
  skill_id TEXT REFERENCES company_skills (id) ON DELETE SET NULL,
  selection TEXT NOT NULL DEFAULT 'new'
    CHECK (selection IN ('selected','excluded','new')),
  present INTEGER NOT NULL DEFAULT 1,
  error TEXT,
  UNIQUE (source_id, path)
);
CREATE INDEX IF NOT EXISTS company_skill_source_entries_company_skill_idx
  ON company_skill_source_entries (company_id, skill_id);
ALTER TABLE company_skill_versions ADD COLUMN repository_snapshot_id TEXT;
ALTER TABLE company_skill_versions ADD COLUMN repository_skill_path TEXT;
ALTER TABLE company_skill_versions ADD COLUMN package_snapshot_id TEXT;
ALTER TABLE company_skill_versions ADD COLUMN package_file_map TEXT;
ALTER TABLE company_skill_versions ADD COLUMN migration_at TEXT;
CREATE INDEX IF NOT EXISTS company_skill_versions_repository_snapshot_idx
  ON company_skill_versions (repository_snapshot_id);
CREATE INDEX IF NOT EXISTS company_skill_versions_package_snapshot_idx
  ON company_skill_versions (package_snapshot_id);
CREATE INDEX IF NOT EXISTS company_skill_versions_migration_idx
  ON company_skill_versions (migration_at) WHERE migration_at IS NOT NULL;
DROP INDEX IF EXISTS company_skill_versions_skill_created_idx;
CREATE INDEX IF NOT EXISTS company_skill_versions_company_skill_created_idx
  ON company_skill_versions (company_id, company_skill_id, created_at);
CREATE UNIQUE INDEX IF NOT EXISTS company_skill_sources_repository_ref_idx
  ON company_skill_sources (company_id, repository_url, tracking_ref)
  WHERE removed_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS company_skill_sources_identity_ref_idx
  ON company_skill_sources (company_id, repository_id, tracking_ref)
  WHERE removed_at IS NULL;
