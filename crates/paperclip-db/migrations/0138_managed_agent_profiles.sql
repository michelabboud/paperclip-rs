-- Claude managed agents that a company set up at Anthropic (W4-31). Mirrors
-- TS `schema/managed_agent_profiles.ts`. The API key stays among the secrets,
-- and cannot be deleted while a profile names it.
CREATE TABLE managed_agent_profiles (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  profile_key TEXT NOT NULL,
  display_name TEXT NOT NULL,
  service TEXT NOT NULL DEFAULT 'anthropic_managed_agents'
    CHECK (service = 'anthropic_managed_agents'),
  anthropic_agent_id TEXT NOT NULL,
  agent_version TEXT NOT NULL,
  environment_id TEXT NOT NULL,
  beta_version TEXT NOT NULL CHECK (beta_version = 'managed-agents-2026-04-01'),
  default_model TEXT NOT NULL,
  default_max_list_cost_cents INTEGER NOT NULL CHECK (default_max_list_cost_cents > 0),
  api_key_secret_id TEXT NOT NULL REFERENCES company_secrets (id),
  enabled INTEGER NOT NULL DEFAULT 0,
  retention_acknowledged INTEGER NOT NULL DEFAULT 0,
  qualification TEXT NOT NULL DEFAULT '{}',
  qualified_at TEXT,
  qualified_revision TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, profile_key),
  UNIQUE (company_id, anthropic_agent_id, agent_version, environment_id),
  CHECK ((qualified_at IS NULL) = (qualified_revision IS NULL))
);
CREATE INDEX managed_agent_profiles_secret_idx ON managed_agent_profiles (api_key_secret_id);
