-- W3-17: tool profiles substrate (TS tool_access.ts:421-492 final
-- shape: migration 0149 + 0157 new_tools_reviewed_at, house
-- TEXT/INTEGER style). No CHECKs (TS parity — zod $type owns enums;
-- unknown selectors read as no-match). The 0159 gateway RESTRICT FK
-- is deferred until tool_mcp_gateways exists.
CREATE TABLE tool_profiles (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  profile_key TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT,
  status TEXT NOT NULL DEFAULT 'active',
  default_action TEXT NOT NULL DEFAULT 'deny',
  new_tools_reviewed_at TEXT,
  metadata TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_profiles_company_status_idx ON tool_profiles (company_id, status);
CREATE UNIQUE INDEX tool_profiles_company_key_uq ON tool_profiles (company_id, profile_key);
CREATE UNIQUE INDEX tool_profiles_company_name_uq ON tool_profiles (company_id, name);

CREATE TABLE tool_profile_entries (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  profile_id TEXT NOT NULL REFERENCES tool_profiles (id) ON DELETE CASCADE,
  selector_type TEXT NOT NULL,
  effect TEXT NOT NULL DEFAULT 'include',
  application_id TEXT REFERENCES tool_applications (id) ON DELETE CASCADE,
  connection_id TEXT REFERENCES tool_connections (id) ON DELETE CASCADE,
  catalog_entry_id TEXT REFERENCES tool_catalog_entries (id) ON DELETE CASCADE,
  tool_name TEXT,
  risk_level TEXT,
  conditions TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_profile_entries_company_profile_idx ON tool_profile_entries (company_id, profile_id);
CREATE INDEX tool_profile_entries_company_application_idx ON tool_profile_entries (company_id, application_id);
CREATE INDEX tool_profile_entries_company_connection_idx ON tool_profile_entries (company_id, connection_id);
CREATE INDEX tool_profile_entries_company_catalog_entry_idx ON tool_profile_entries (company_id, catalog_entry_id);

CREATE TABLE tool_profile_bindings (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  profile_id TEXT NOT NULL REFERENCES tool_profiles (id) ON DELETE CASCADE,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  priority INTEGER NOT NULL DEFAULT 100,
  metadata TEXT NOT NULL DEFAULT '{}',
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_profile_bindings_company_target_idx ON tool_profile_bindings (company_id, target_type, target_id);
CREATE UNIQUE INDEX tool_profile_bindings_target_profile_uq ON tool_profile_bindings (company_id, target_type, target_id, profile_id);
