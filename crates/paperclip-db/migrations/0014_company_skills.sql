-- Company skills catalog (Phase 8 contract section 3.3, slice S1-F1):
-- minimal catalog only. Rows arrive through the store op
-- (`insert_company_skill`), never a public POST route this phase.
-- Portable TEXT style after 0010; categories are TEXT JSON.

CREATE TABLE IF NOT EXISTS company_skills (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  slug TEXT NOT NULL DEFAULT '',
  name TEXT NOT NULL,
  description TEXT,
  markdown TEXT NOT NULL DEFAULT '',
  categories_json TEXT NOT NULL DEFAULT '[]',
  sharing_scope TEXT NOT NULL DEFAULT 'company',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, key)
);
CREATE INDEX IF NOT EXISTS company_skills_company_key_idx
  ON company_skills (company_id, key);
