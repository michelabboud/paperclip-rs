-- W3-31 skill repository snapshots (closes the 0055 DL-B/DL-D deferral).
-- TS schema/company_skills.ts companySkillRepositorySnapshots, created
-- 0334 + extended 0415 (storage/upload/restore receipts). Immutable
-- repository bytes shared by every skill version from the same package;
-- BOTH company_skill_versions snapshot columns FK to this one table
-- ON DELETE RESTRICT (TS has no separate package-snapshots table).
-- migration_at/maintenance_at carry NO default (explicit-stamp house
-- rule per 0055(e): a DEFAULT would mark legacy rows pending).
-- company_skill_versions is rebuilt create-new/drop-old/rename-new
-- (SQLite cannot ADD FK via ALTER; rename-old would rewrite child
-- FKs such as company_skill_test_runs.skill_version_id onto the
-- dropped table). Version rows whose snapshot ids were plain TEXT
-- stamps (0055) get legacy placeholder snapshot rows ('legacy:'||id
-- content hash) so the backfill satisfies the new FKs.
-- skill_package_deletions + PG trigger semantics defer to the
-- package-storage lane (W3-31b).

CREATE TABLE company_skill_repository_snapshots (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  content_hash TEXT NOT NULL,
  file_inventory_json TEXT NOT NULL DEFAULT '[]',
  storage_json TEXT,
  upload_json TEXT,
  restore_json TEXT,
  migration_at TEXT,
  maintenance_at TEXT,
  restore_retry_at TEXT,
  created_at TEXT NOT NULL
);

CREATE UNIQUE INDEX company_skill_repository_snapshots_content_idx
  ON company_skill_repository_snapshots (company_id, content_hash);
CREATE INDEX company_skill_snapshots_migration_idx
  ON company_skill_repository_snapshots (migration_at)
  WHERE migration_at IS NOT NULL;
CREATE INDEX company_skill_snapshots_maintenance_idx
  ON company_skill_repository_snapshots (maintenance_at)
  WHERE maintenance_at IS NOT NULL;

INSERT OR IGNORE INTO company_skill_repository_snapshots
  (id, company_id, content_hash, file_inventory_json, created_at)
SELECT DISTINCT repository_snapshot_id, company_id,
  'legacy:' || repository_snapshot_id, '[]', created_at
FROM company_skill_versions
WHERE repository_snapshot_id IS NOT NULL;

INSERT OR IGNORE INTO company_skill_repository_snapshots
  (id, company_id, content_hash, file_inventory_json, created_at)
SELECT DISTINCT package_snapshot_id, company_id,
  'legacy:' || package_snapshot_id, '[]', created_at
FROM company_skill_versions
WHERE package_snapshot_id IS NOT NULL;

CREATE TABLE company_skill_versions_rebuilt (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  company_skill_id TEXT NOT NULL REFERENCES company_skills (id) ON DELETE CASCADE,
  repository_snapshot_id TEXT REFERENCES company_skill_repository_snapshots (id) ON DELETE RESTRICT,
  repository_skill_path TEXT,
  package_snapshot_id TEXT REFERENCES company_skill_repository_snapshots (id) ON DELETE RESTRICT,
  package_file_map TEXT,
  migration_at TEXT,
  revision_number INTEGER NOT NULL,
  label TEXT,
  release_id TEXT,
  release_name TEXT,
  released_at TEXT,
  file_inventory_json TEXT NOT NULL DEFAULT '[]',
  author_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  author_user_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (company_skill_id, revision_number)
);

INSERT INTO company_skill_versions_rebuilt
  (id, company_id, company_skill_id, repository_snapshot_id,
   repository_skill_path, package_snapshot_id, package_file_map,
   migration_at, revision_number, label, release_id, release_name,
   released_at, file_inventory_json, author_agent_id, author_user_id,
   created_at)
SELECT id, company_id, company_skill_id, repository_snapshot_id,
   repository_skill_path, package_snapshot_id, package_file_map,
   migration_at, revision_number, label, release_id, release_name,
   released_at, file_inventory_json, author_agent_id, author_user_id,
   created_at
FROM company_skill_versions;

DROP TABLE company_skill_versions;
ALTER TABLE company_skill_versions_rebuilt RENAME TO company_skill_versions;

CREATE UNIQUE INDEX company_skill_versions_skill_release_uq
  ON company_skill_versions (company_skill_id, release_id)
  WHERE release_id IS NOT NULL;
CREATE INDEX company_skill_versions_company_skill_created_idx
  ON company_skill_versions (company_id, company_skill_id, created_at);
CREATE INDEX company_skill_versions_repository_snapshot_idx
  ON company_skill_versions (repository_snapshot_id);
CREATE INDEX company_skill_versions_package_snapshot_idx
  ON company_skill_versions (package_snapshot_id);
CREATE INDEX company_skill_versions_migration_idx
  ON company_skill_versions (migration_at) WHERE migration_at IS NOT NULL;
