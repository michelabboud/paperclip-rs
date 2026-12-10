-- Secrets-C user secret definitions (Phase 13 contract T2,
-- migration 0039): mirrors upstream `user_secret_definitions`
-- (`packages/db/src/schema/user_secret_definitions.ts`)
-- TEXT-adapted. `provider_config_id` is plain TEXT with no FK
-- (0036 precedent; the store nulls it in the
-- `delete_provider_config` transaction, contract ADJ-1).
-- `provider_metadata` is the house JSON TEXT payload.
-- Partial-unique (company, key) where not deleted mirrors the
-- upstream `user_secret_definitions_company_key_uq`; soft
-- delete renames the key (store op) so a deleted key frees the
-- live slot.

CREATE TABLE IF NOT EXISTS user_secret_definitions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT,
  status TEXT NOT NULL DEFAULT 'active',
  provider TEXT NOT NULL DEFAULT 'local_encrypted',
  managed_mode TEXT NOT NULL DEFAULT 'paperclip_managed',
  provider_config_id TEXT,
  provider_metadata TEXT,
  usage_guidance TEXT,
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  updated_by_agent_id TEXT,
  updated_by_user_id TEXT,
  deleted_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS user_secret_definitions_company_key_uq
  ON user_secret_definitions (company_id, key)
  WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS user_secret_definitions_company_status_idx
  ON user_secret_definitions (company_id, status);
CREATE INDEX IF NOT EXISTS user_secret_definitions_company_provider_idx
  ON user_secret_definitions (company_id, provider);
CREATE INDEX IF NOT EXISTS user_secret_definitions_provider_config_idx
  ON user_secret_definitions (provider_config_id);
