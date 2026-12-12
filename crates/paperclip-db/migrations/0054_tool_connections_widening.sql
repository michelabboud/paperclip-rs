-- Phase 36 CW (contract E36-1, migration 0054):
-- minimal tool_applications parent (discharges the
-- 0052/E33-13 parent rule: application_id MUST NOT exist
-- without it) + tool_connections rebuild widening to the
-- columns create/update read or write plus the identity/
-- status fields list/get echo. One tx (0037 precedent):
-- rename-old / create-new / backfill / drop-old.
-- DEFERRED LOUD (8 runtime-only columns, no CW reader or
-- writer): credential_source, external_credential (plus
-- its one-of CHECK, ported only when the credential-
-- source cols land), health_status, health_message,
-- health_checked_at, last_health_at,
-- last_catalog_refresh_at, last_error. Upstream
-- description/pluginId/ownerAgentId/ownerUserId/
-- archivedAt also deferred (no CW reader/writer;
-- plugin_id FK substrate not opened). The upstream
-- channel-transport CHECK (needs config JSON extraction)
-- is NOT ported: API writes gate purpose/transport in
-- the route layer (E36-7/E36-8). No CHECK on status
-- (none upstream; the validator owns the enum).
-- PG mirror sealed deferred (standing, 0052 pattern).
CREATE TABLE tool_applications (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  application_key TEXT,
  name TEXT NOT NULL,
  type TEXT NOT NULL CHECK (type IN
    ('rest_api','mcp_http','mcp_stdio','paperclip_plugin','a2a','chat')),
  status TEXT NOT NULL DEFAULT 'active',
  metadata TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, name),
  UNIQUE (company_id, application_key)
);
CREATE INDEX tool_applications_company_idx
  ON tool_applications (company_id);
CREATE INDEX tool_applications_company_status_idx
  ON tool_applications (company_id, status);

ALTER TABLE tool_connections RENAME TO tool_connections_old;
CREATE TABLE tool_connections (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  application_id TEXT NOT NULL REFERENCES tool_applications (id),
  name TEXT NOT NULL,
  uid TEXT NOT NULL,
  connection_kind TEXT NOT NULL DEFAULT 'managed'
    CHECK (connection_kind IN ('managed')),
  connection_purpose TEXT NOT NULL DEFAULT 'tool'
    CHECK (connection_purpose IN ('tool','channel','ai')),
  ownership TEXT NOT NULL DEFAULT 'customer'
    CHECK (ownership IN ('platform_shared','platform_provisioned','customer','dcr')),
  transport TEXT NOT NULL
    CHECK (transport IN ('mcp_remote','rest_api','local_stdio','chat_sdk','voice','runtime_auth','plugin')),
  auth_kind TEXT NOT NULL DEFAULT 'none'
    CHECK (auth_kind IN ('oauth','api_key','none')),
  credential_policy TEXT NOT NULL DEFAULT 'shared'
    CHECK (credential_policy IN ('shared','per_user','per_user_with_fallback','per_agent')),
  status TEXT NOT NULL DEFAULT 'draft',
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0,1)),
  agent_instructions TEXT,
  config TEXT NOT NULL DEFAULT '{}',
  transport_config TEXT NOT NULL DEFAULT '{}',
  credential_refs TEXT NOT NULL DEFAULT '[]',
  credential_secret_refs TEXT NOT NULL DEFAULT '[]',
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, uid),
  UNIQUE (company_id, id)
);
-- Legacy backfill (0052 rows are substrate-only seeds;
-- deterministic, no invented identity beyond the row id):
INSERT INTO tool_applications
  (id, company_id, application_key, name, type, status, metadata, created_at, updated_at)
SELECT id, company_id, 'legacy-' || substr(id, 1, 8),
  'Tool connection ' || substr(id, 1, 8), 'rest_api', 'active', '{}',
  created_at, updated_at FROM tool_connections_old;
INSERT INTO tool_connections
  (id, company_id, application_id, name, uid, connection_kind,
   connection_purpose, ownership, transport, auth_kind,
   credential_policy, status, enabled, config, transport_config,
   credential_refs, credential_secret_refs, created_at, updated_at)
SELECT id, company_id, id, 'Tool connection ' || substr(id, 1, 8),
  'legacy/tool-connection-' || substr(id, 1, 8), 'managed', 'tool',
  'customer', 'rest_api', 'none', 'shared', 'draft', 0, '{}', '{}',
  credential_refs, credential_secret_refs, created_at, updated_at
FROM tool_connections_old;
DROP TABLE tool_connections_old;
CREATE INDEX tool_connections_company_idx ON tool_connections (company_id);
CREATE INDEX tool_connections_application_idx ON tool_connections (application_id);
CREATE INDEX tool_connections_company_enabled_idx ON tool_connections (company_id, enabled);
