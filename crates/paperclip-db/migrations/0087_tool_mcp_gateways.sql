-- W3-21: named MCP gateways, gateway tokens, gateway
-- protocol rate-limit counters (TS tool_access.ts:494-606,
-- :739-761 final shapes, house TEXT style). No
-- tool_mcp_gateway_bindings table exists upstream: gateway
-- bindings are tool_profile_bindings rows (target_type
-- 'gateway', priority 10). Also rebuilds
-- tool_access_audit_events adding the gateway FKs
-- (0086 deferred them here): rename-old / create-new /
-- backfill / drop-old, one tx (0054 precedent).
CREATE TABLE tool_mcp_gateways (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  gateway_public_id TEXT NOT NULL
    DEFAULT ('gw_' || lower(hex(randomblob(16)))),
  name TEXT NOT NULL,
  slug TEXT NOT NULL,
  display_slug TEXT NOT NULL DEFAULT '',
  description TEXT,
  status TEXT NOT NULL DEFAULT 'active',
  profile_id TEXT NOT NULL REFERENCES tool_profiles (id) ON DELETE RESTRICT,
  default_profile_mode TEXT NOT NULL DEFAULT 'gateway_only',
  context_scope_type TEXT NOT NULL DEFAULT 'none',
  context_scope_id TEXT,
  agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  approval_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  auth_config TEXT NOT NULL DEFAULT '{"version":1,"bearer":{"enabled":true,"tokenPrefix":"pcgw","defaultTtlSeconds":7776000,"requireFiniteExpiry":true,"longLivedTokenRequiresOverride":true},"oauth":{"enabled":false,"reservedFor":"v1_5","dynamicClientRegistration":false,"authorizationCodePkce":false}}',
  header_policy TEXT NOT NULL DEFAULT '{"version":1,"callerPassthrough":{"enabled":false,"allowedHeaders":[]},"staticHeaders":[],"generatedMetadata":{"enabled":false,"allowedHeaders":[]},"responseHeaders":{"forwardMcpRequiredHeaders":true,"forwardSafeCacheHeaders":true}}',
  metadata_policy TEXT NOT NULL DEFAULT '{"version":1,"forwardCompanyId":false,"forwardGatewayId":false,"forwardProjectId":false,"forwardIssueId":false,"forwardAgentId":false,"forwardRunId":false,"forwardCorrelationId":true}',
  on_demand_tools_config TEXT NOT NULL DEFAULT '{"enabled":false,"searchToolName":"search_tools","runToolName":"run_tool"}',
  metadata TEXT NOT NULL DEFAULT '{}',
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  archived_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_mcp_gateways_company_idx
  ON tool_mcp_gateways (company_id);
CREATE INDEX tool_mcp_gateways_company_status_idx
  ON tool_mcp_gateways (company_id, status);
CREATE INDEX tool_mcp_gateways_company_profile_idx
  ON tool_mcp_gateways (company_id, profile_id);
CREATE UNIQUE INDEX tool_mcp_gateways_public_id_uq
  ON tool_mcp_gateways (gateway_public_id);
CREATE UNIQUE INDEX tool_mcp_gateways_company_slug_uq
  ON tool_mcp_gateways (company_id, slug);
CREATE UNIQUE INDEX tool_mcp_gateways_company_name_uq
  ON tool_mcp_gateways (company_id, name);
CREATE TABLE tool_mcp_gateway_tokens (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  gateway_id TEXT NOT NULL REFERENCES tool_mcp_gateways (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  token_hash TEXT NOT NULL,
  token_prefix TEXT NOT NULL DEFAULT '',
  subject_type TEXT NOT NULL DEFAULT 'gateway_client',
  subject_id TEXT,
  client_label TEXT NOT NULL DEFAULT '',
  responsible_user_id TEXT,
  owner_note TEXT NOT NULL DEFAULT '',
  pending_reveal INTEGER NOT NULL DEFAULT 0,
  allowed_actions TEXT NOT NULL DEFAULT '["tools/list","tools/call"]',
  expires_at TEXT,
  expiry_override_reason TEXT,
  expiry_override_by_user_id TEXT,
  expiry_override_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  expiry_override_at TEXT,
  last_used_at TEXT,
  revoked_at TEXT,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX tool_mcp_gateway_tokens_hash_uq
  ON tool_mcp_gateway_tokens (token_hash);
CREATE INDEX tool_mcp_gateway_tokens_expires_idx
  ON tool_mcp_gateway_tokens (expires_at, id);
CREATE INDEX tool_mcp_gateway_tokens_company_gateway_idx
  ON tool_mcp_gateway_tokens (company_id, gateway_id);
CREATE INDEX tool_mcp_gateway_tokens_company_subject_idx
  ON tool_mcp_gateway_tokens (company_id, subject_type, subject_id);
CREATE INDEX tool_mcp_gateway_tokens_company_expires_idx
  ON tool_mcp_gateway_tokens (company_id, expires_at);
CREATE TABLE tool_gateway_rate_limit_counters (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  counter_key TEXT NOT NULL,
  window_start_at TEXT NOT NULL,
  window_ms INTEGER NOT NULL,
  "limit" INTEGER NOT NULL,
  count INTEGER NOT NULL DEFAULT 0,
  reset_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CONSTRAINT tool_gateway_rate_limit_counters_window_bounds
    CHECK (window_ms > 0 AND "limit" > 0 AND count >= 0)
);
CREATE INDEX tool_gateway_rate_limit_counters_company_idx
  ON tool_gateway_rate_limit_counters (company_id);
CREATE UNIQUE INDEX tool_gateway_rate_limit_counters_window_uq
  ON tool_gateway_rate_limit_counters
  (company_id, counter_key, window_start_at);
ALTER TABLE tool_access_audit_events
  RENAME TO tool_access_audit_events_old;
CREATE TABLE tool_access_audit_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  gateway_id TEXT REFERENCES tool_mcp_gateways (id) ON DELETE SET NULL,
  gateway_token_id TEXT REFERENCES tool_mcp_gateway_tokens (id) ON DELETE SET NULL,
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
INSERT INTO tool_access_audit_events
  (id, company_id, gateway_id, gateway_token_id, gateway_public_id,
   client_name, correlation_id, connection_id, catalog_entry_id,
   actor_type, actor_id, action, outcome, reason_code, details,
   created_at)
SELECT id, company_id, gateway_id, gateway_token_id, gateway_public_id,
       client_name, correlation_id, connection_id, catalog_entry_id,
       actor_type, actor_id, action, outcome, reason_code, details,
       created_at
  FROM tool_access_audit_events_old;
DROP TABLE tool_access_audit_events_old;
CREATE INDEX tool_access_audit_company_created_idx
  ON tool_access_audit_events (company_id, created_at);
CREATE INDEX tool_access_audit_connection_idx
  ON tool_access_audit_events (connection_id);
CREATE INDEX tool_access_audit_gateway_idx
  ON tool_access_audit_events (company_id, gateway_id);
