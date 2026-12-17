-- Routine and skill folders, plus nullable folder attachment on routines and skills.
CREATE TABLE IF NOT EXISTS folders (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN ('routine', 'skill')),
  parent_id TEXT REFERENCES folders (id) ON DELETE RESTRICT,
  name TEXT NOT NULL,
  slug TEXT NOT NULL,
  system_key TEXT,
  color TEXT,
  position INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS folders_company_kind_position_idx
  ON folders (company_id, kind, position, name);
CREATE INDEX IF NOT EXISTS folders_company_kind_parent_position_idx
  ON folders (company_id, kind, parent_id, position, name);
CREATE UNIQUE INDEX IF NOT EXISTS folders_company_kind_root_slug_uq
  ON folders (company_id, kind, slug) WHERE parent_id IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS folders_company_kind_parent_slug_uq
  ON folders (company_id, kind, parent_id, slug) WHERE parent_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS folders_company_kind_system_key_uq
  ON folders (company_id, kind, system_key) WHERE system_key IS NOT NULL;

ALTER TABLE routines ADD COLUMN folder_id TEXT REFERENCES folders (id) ON DELETE SET NULL;
ALTER TABLE company_skills ADD COLUMN folder_id TEXT REFERENCES folders (id) ON DELETE SET NULL;
CREATE INDEX IF NOT EXISTS routines_company_folder_idx ON routines (company_id, folder_id);
CREATE INDEX IF NOT EXISTS company_skills_company_folder_idx ON company_skills (company_id, folder_id);
