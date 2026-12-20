-- W3-19: tool policies, access audit events, rate-limit
-- counters (TS tool_access.ts final shapes, house TEXT
-- style, no CHECKs). Gateway FKs carry no REFERENCES until
-- tool_mcp_gateways lands (W3-21; 0079 precedent).
CREATE TABLE tool_policies (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  description TEXT,
  policy_type TEXT NOT NULL,
  priority INTEGER NOT NULL DEFAULT 100,
  enabled INTEGER NOT NULL DEFAULT 1,
  selectors TEXT NOT NULL DEFAULT '{}',
  conditions TEXT,
  config TEXT,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_policies_company_enabled_idx
  ON tool_policies (company_id, enabled);
CREATE INDEX tool_policies_company_type_idx
  ON tool_policies (company_id, policy_type);
CREATE UNIQUE INDEX tool_policies_company_name_uq
  ON tool_policies (company_id, name);
CREATE TABLE tool_access_audit_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  gateway_id TEXT,
  gateway_token_id TEXT,
  gateway_public_id TEXT,
  client_name TEXT,
  correlation_id TEXT,
  connection_id TEXT REFERENCES tool_connections (id) ON DELETE SET NULL,
  catalog_entry_id TEXT REFERENCES tool_catalog_entries (id) ON DELETE SET NULL,
  actor_type TEXT NOT NULL DEFAULT 'system',
  actor_id TEXT,
  action TEXT NOT NULL,
  outcome TEXT NOT NULL,
  reason_code TEXT,
  details TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL
);
CREATE INDEX tool_access_audit_company_created_idx
  ON tool_access_audit_events (company_id, created_at);
CREATE INDEX tool_access_audit_connection_idx
  ON tool_access_audit_events (connection_id);
CREATE INDEX tool_access_audit_gateway_idx
  ON tool_access_audit_events (company_id, gateway_id);
CREATE TABLE tool_rate_limit_counters (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  policy_id TEXT NOT NULL REFERENCES tool_policies (id) ON DELETE CASCADE,
  counter_key TEXT NOT NULL,
  scope_type TEXT NOT NULL,
  scope_id TEXT NOT NULL,
  window_kind TEXT NOT NULL,
  window_start_at TEXT NOT NULL,
  "limit" INTEGER NOT NULL,
  remaining INTEGER NOT NULL,
  reset_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_rate_limit_counters_company_idx
  ON tool_rate_limit_counters (company_id);
CREATE UNIQUE INDEX tool_rate_limit_counters_window_uq
  ON tool_rate_limit_counters
  (company_id, policy_id, counter_key, window_kind, window_start_at);
