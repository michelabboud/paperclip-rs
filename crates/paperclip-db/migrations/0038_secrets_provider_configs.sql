-- Secrets-B provider configs (Phase 13 contract T1, migration
-- 0038): mirrors upstream
-- `company_secret_provider_configs`
-- (`packages/db/src/schema/company_secret_provider_configs.ts`)
-- TEXT-adapted. `config` / `health_details` are the house
-- `*_json`-style TEXT payloads (here named after the upstream
-- columns). `created_by_agent_id` is plain TEXT, no FK
-- (0036 precedent: no agents FK is honoured for this table).
-- Partial-unique default per (company, provider) mirrors the
-- upstream `company_secret_provider_configs_default_uq`.
-- The `company_secrets` partial-unique backstop mirrors
-- upstream `company_secrets.ts`: at most one live user-scope
-- value per (company, definition, owner). NOTE (T2/0039): the
-- definitions table does not exist yet at 0038, so
-- `delete_provider_config` nulling definitions lands with the
-- store op in the same phase (contract ADJ-1); no DDL here.

CREATE TABLE IF NOT EXISTS company_secret_provider_configs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  provider TEXT NOT NULL,
  display_name TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'ready',
  is_default INTEGER NOT NULL DEFAULT 0,
  config TEXT NOT NULL DEFAULT '{}',
  health_status TEXT,
  health_checked_at TEXT,
  health_message TEXT,
  health_details TEXT,
  disabled_at TEXT,
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS company_secret_provider_configs_default_uq
  ON company_secret_provider_configs (company_id, provider)
  WHERE is_default = 1;
CREATE INDEX IF NOT EXISTS company_secret_provider_configs_company_idx
  ON company_secret_provider_configs (company_id);
CREATE INDEX IF NOT EXISTS company_secret_provider_configs_company_provider_idx
  ON company_secret_provider_configs (company_id, provider);
CREATE UNIQUE INDEX IF NOT EXISTS company_secrets_user_definition_owner_uq
  ON company_secrets (company_id, user_secret_definition_id, owner_user_id)
  WHERE scope = 'user' AND deleted_at IS NULL
    AND user_secret_definition_id IS NOT NULL;
