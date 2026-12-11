-- Phase 31 S2 (contract section 12 E31-6, migration 0051):
-- producer columns for the 0050 skill-source tables, ADD
-- COLUMN only (existing 0050 columns untouched). House
-- TEXT/INTEGER style (0050 precedent), mirroring upstream
-- `company_skill_sources.ts` / `project_skill_sources`
-- (`@paperclipai/db` schema, opened). Deliberate
-- divergences, recorded loud:
-- (a) Upstream NOT NULL `repository_url`/`full_name`/
--     `tracking_ref`/`next_sync_at`/`automatic_budget_at`
--     (company) and `repository_url`/`tracking_ref`/
--     `next_sync_at` (project) stay nullable here: SQLite
--     ADD COLUMN has no NOT NULL-without-default equivalent
--     for pre-existing 0050 rows.
-- (b) Company partial uniques (upstream `:45-46`) NOT in
--     0051: deferred with the source-creating producer
--     (the deferred sync worker creates source rows).
-- (c) `company_skill_source_entries` table NOT created:
--     deferred; detail answers `entries: []` loud (E31-9).
-- (d) `package_mode`/`status` CHECKs are house hardening
--     (0050 access_scope precedent).
-- (e) No `updated_at` (upstream has none); timestamps are
--     RFC3339 TEXT (house style).
-- PG mirror sealed deferred like 0047-0050 (contract
-- section 6 standing).
ALTER TABLE company_skill_sources ADD COLUMN repository_id TEXT;
ALTER TABLE company_skill_sources ADD COLUMN repository_url TEXT;
ALTER TABLE company_skill_sources ADD COLUMN full_name TEXT;
ALTER TABLE company_skill_sources ADD COLUMN tracking_ref TEXT;
ALTER TABLE company_skill_sources ADD COLUMN connection_id TEXT;
ALTER TABLE company_skill_sources ADD COLUMN package_mode TEXT NOT NULL DEFAULT 'skills' CHECK (package_mode IN ('skills', 'repository'));
ALTER TABLE company_skill_sources ADD COLUMN repository_package TEXT;
ALTER TABLE company_skill_sources ADD COLUMN excluded_folders TEXT NOT NULL DEFAULT '[]';
ALTER TABLE company_skill_sources ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1;
ALTER TABLE company_skill_sources ADD COLUMN removed_at TEXT;
ALTER TABLE company_skill_sources ADD COLUMN automatic_updates INTEGER NOT NULL DEFAULT 1;
ALTER TABLE company_skill_sources ADD COLUMN import_new_skills INTEGER NOT NULL DEFAULT 0;
ALTER TABLE company_skill_sources ADD COLUMN refresh_user_id TEXT;
ALTER TABLE company_skill_sources ADD COLUMN refresh_agent_id TEXT;
ALTER TABLE company_skill_sources ADD COLUMN refresh_local_trusted INTEGER NOT NULL DEFAULT 0;
ALTER TABLE company_skill_sources ADD COLUMN refresh_grant_id TEXT;
ALTER TABLE company_skill_sources ADD COLUMN next_sync_at TEXT;
ALTER TABLE company_skill_sources ADD COLUMN failure_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE company_skill_sources ADD COLUMN revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE company_skill_sources ADD COLUMN last_attempt_at TEXT;
ALTER TABLE company_skill_sources ADD COLUMN last_success_at TEXT;
ALTER TABLE company_skill_sources ADD COLUMN last_scan_commit TEXT;
ALTER TABLE company_skill_sources ADD COLUMN last_scan_tree_sha TEXT;
ALTER TABLE company_skill_sources ADD COLUMN automatic_budget_bytes INTEGER NOT NULL DEFAULT 536870912;
ALTER TABLE company_skill_sources ADD COLUMN automatic_budget_at TEXT;
ALTER TABLE company_skill_sources ADD COLUMN last_error TEXT;
ALTER TABLE company_skill_sources ADD COLUMN lease_token TEXT;
ALTER TABLE company_skill_sources ADD COLUMN lease_expires_at TEXT;
ALTER TABLE project_skill_sources ADD COLUMN workspace_id TEXT REFERENCES project_workspaces (id) ON DELETE SET NULL;
ALTER TABLE project_skill_sources ADD COLUMN repository_url TEXT;
ALTER TABLE project_skill_sources ADD COLUMN tracking_ref TEXT;
ALTER TABLE project_skill_sources ADD COLUMN active INTEGER NOT NULL DEFAULT 1;
ALTER TABLE project_skill_sources ADD COLUMN status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'ready', 'error'));
ALTER TABLE project_skill_sources ADD COLUMN refresh_user_id TEXT;
ALTER TABLE project_skill_sources ADD COLUMN refresh_agent_id TEXT;
ALTER TABLE project_skill_sources ADD COLUMN refresh_local_trusted INTEGER NOT NULL DEFAULT 0;
ALTER TABLE project_skill_sources ADD COLUMN connection_id TEXT;
ALTER TABLE project_skill_sources ADD COLUMN refresh_grant_id TEXT;
ALTER TABLE project_skill_sources ADD COLUMN next_sync_at TEXT;
ALTER TABLE project_skill_sources ADD COLUMN failure_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE project_skill_sources ADD COLUMN last_error TEXT;
ALTER TABLE project_skill_sources ADD COLUMN lease_token TEXT;
ALTER TABLE project_skill_sources ADD COLUMN lease_expires_at TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS project_skill_sources_workspace_repo_ref_idx
  ON project_skill_sources (workspace_id, repository_url, tracking_ref);
CREATE INDEX IF NOT EXISTS project_skill_sources_sync_idx
  ON project_skill_sources (active, status, next_sync_at);
