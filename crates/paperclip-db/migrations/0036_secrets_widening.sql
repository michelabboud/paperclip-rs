-- Secrets-A widening (Phase 12 contract S3, migration 0036):
-- `company_secrets` gains the upstream catalog columns
-- (`packages/db/src/schema/company_secrets.ts`) TEXT-style plus
-- the `company_secret_versions` table
-- (`company_secret_versions.ts`). Recorded divergences:
-- - `provider_config_id` / `user_secret_definition_id` /
--   `owner_plugin_id` are plain TEXT: the Rust store has no
--   `company_secret_provider_configs` / `user_secret_definitions`
--   / `plugins` tables (0006 precedent); the store validates
--   owner references it can check (agents/projects) itself.
-- - Composite (company, owner) FKs and the upstream scope-shape
--   CHECK are RESERVED, not enforced by DDL (SQLite cannot add
--   a CHECK via ALTER; the store enforces the company/user
--   owner shapes on insert). Upstream `system_purpose`,
--   `ai_session_epoch`, `latest_version`, `provider_metadata`,
--   and `created_by_agent_id` are NOT adopted this phase.
-- - Existing rows backfill `key = name` (upstream key is
--   NOT NULL; the catalog reads by key after this migration).
-- The pre-existing UNIQUE (company_id, name, scope) is kept;
-- upstream partial uniques over (company, key) land as plain
-- indexes (a rebuild to swap the unique is deferred loud).

ALTER TABLE company_secrets ADD COLUMN key TEXT NOT NULL DEFAULT '';
ALTER TABLE company_secrets ADD COLUMN provider TEXT NOT NULL DEFAULT 'local_encrypted';
ALTER TABLE company_secrets ADD COLUMN status TEXT NOT NULL DEFAULT 'active';
ALTER TABLE company_secrets ADD COLUMN managed_mode TEXT NOT NULL DEFAULT 'paperclip_managed';
ALTER TABLE company_secrets ADD COLUMN external_ref TEXT;
ALTER TABLE company_secrets ADD COLUMN provider_config_id TEXT;
ALTER TABLE company_secrets ADD COLUMN description TEXT;
ALTER TABLE company_secrets ADD COLUMN owner_user_id TEXT;
ALTER TABLE company_secrets ADD COLUMN user_secret_definition_id TEXT;
ALTER TABLE company_secrets ADD COLUMN owner_agent_id TEXT;
ALTER TABLE company_secrets ADD COLUMN owner_project_id TEXT;
ALTER TABLE company_secrets ADD COLUMN owner_plugin_id TEXT;
ALTER TABLE company_secrets ADD COLUMN last_resolved_at TEXT;
ALTER TABLE company_secrets ADD COLUMN last_rotated_at TEXT;
ALTER TABLE company_secrets ADD COLUMN deleted_at TEXT;

UPDATE company_secrets SET key = name WHERE key = '';

CREATE INDEX IF NOT EXISTS company_secrets_company_key_idx
  ON company_secrets (company_id, key);
CREATE INDEX IF NOT EXISTS company_secrets_company_owner_idx
  ON company_secrets (company_id, owner_user_id);
CREATE INDEX IF NOT EXISTS company_secrets_company_provider_idx
  ON company_secrets (company_id, provider);
CREATE INDEX IF NOT EXISTS company_secrets_provider_config_idx
  ON company_secrets (provider_config_id);

CREATE TABLE IF NOT EXISTS company_secret_versions (
  id TEXT PRIMARY KEY,
  secret_id TEXT NOT NULL REFERENCES company_secrets (id) ON DELETE CASCADE,
  version INTEGER NOT NULL,
  material TEXT NOT NULL,
  value_sha256 TEXT NOT NULL,
  provider_version_ref TEXT,
  status TEXT NOT NULL DEFAULT 'current',
  fingerprint_sha256 TEXT NOT NULL,
  rotation_job_id TEXT,
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  revoked_at TEXT,
  UNIQUE (secret_id, version)
);
CREATE INDEX IF NOT EXISTS company_secret_versions_secret_idx
  ON company_secret_versions (secret_id, created_at);
CREATE INDEX IF NOT EXISTS company_secret_versions_value_sha256_idx
  ON company_secret_versions (value_sha256);
CREATE INDEX IF NOT EXISTS company_secret_versions_fingerprint_idx
  ON company_secret_versions (fingerprint_sha256);
