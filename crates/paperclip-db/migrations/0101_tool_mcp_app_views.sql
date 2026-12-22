-- W3-30 MCP Apps views (SEP-1730 host side).
-- TS schema/tool_access.ts toolMcpAppViews, migrations
-- 0473_elite_kat_farrell.sql (table) + 0477_friendly_toro.sql
-- (model_context columns). One completed call to a tool declaring an
-- MCP Apps view; holds arguments + redacted result. The view document
-- itself is read from the connection on demand (never stored here).
-- model_context is the view's latest `ui/update-model-context`,
-- bounded, delivered to the task's next run as untrusted app data.
-- Messages have NO storage (provenance-only attribution over the
-- normal comment path). NO status/updated_at/unique index/enum/CHECK,
-- mirroring TS.

CREATE TABLE tool_mcp_app_views (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  invocation_id TEXT REFERENCES tool_invocations (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE CASCADE,
  run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  responsible_user_id TEXT,
  connection_id TEXT NOT NULL REFERENCES tool_connections (id) ON DELETE CASCADE,
  catalog_entry_id TEXT REFERENCES tool_catalog_entries (id) ON DELETE SET NULL,
  application_name TEXT NOT NULL,
  tool_name TEXT NOT NULL,
  upstream_tool_name TEXT NOT NULL,
  resource_uri TEXT NOT NULL,
  tool_input TEXT NOT NULL DEFAULT '{}',
  tool_result TEXT NOT NULL,
  model_context TEXT,
  model_context_updated_at TEXT,
  created_at TEXT NOT NULL
);

CREATE INDEX tool_mcp_app_views_issue_idx
  ON tool_mcp_app_views (company_id, issue_id, created_at);

CREATE INDEX tool_mcp_app_views_connection_idx
  ON tool_mcp_app_views (connection_id);
