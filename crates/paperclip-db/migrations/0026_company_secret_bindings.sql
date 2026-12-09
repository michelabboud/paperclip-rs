-- Company secret bindings (Phase 10 contract section S5.1):
-- plugin config -> secret projections. `required` is INTEGER
-- 0/1 (house portable encoding). Projection class/allowlist
-- columns are stored and carried only; enforcement deferred
-- loud.

CREATE TABLE IF NOT EXISTS company_secret_bindings (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  secret_id TEXT NOT NULL REFERENCES company_secrets (id) ON DELETE CASCADE,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  config_path TEXT NOT NULL,
  version_selector TEXT NOT NULL DEFAULT 'latest',
  required INTEGER NOT NULL DEFAULT 1,
  label TEXT,
  projection_class TEXT NOT NULL DEFAULT 'unclassified',
  projection_allowlist_key TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, target_type, target_id, config_path)
);
CREATE INDEX IF NOT EXISTS company_secret_bindings_company_idx
  ON company_secret_bindings (company_id);
CREATE INDEX IF NOT EXISTS company_secret_bindings_secret_idx
  ON company_secret_bindings (secret_id);
CREATE INDEX IF NOT EXISTS company_secret_bindings_target_idx
  ON company_secret_bindings (company_id, target_type, target_id);
