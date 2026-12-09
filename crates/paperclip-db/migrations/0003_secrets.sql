-- Company secrets: encrypted-at-rest values (ciphertext only; the
-- encryption key never touches the database). One row per
-- (company, name, scope); rotation bumps `version` in place.

CREATE TABLE IF NOT EXISTS company_secrets (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  scope TEXT NOT NULL DEFAULT 'company',
  ciphertext TEXT NOT NULL,
  version INTEGER NOT NULL DEFAULT 1,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, name, scope)
);
CREATE INDEX IF NOT EXISTS company_secrets_company_idx
  ON company_secrets (company_id);
