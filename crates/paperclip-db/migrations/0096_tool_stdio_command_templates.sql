-- W3-25: admin stdio command templates. Mirrors TS
-- packages/db/src/migrations/0153_tool_stdio_command_templates.sql and
-- schema/tool_access.ts toolStdioCommandTemplates. Built-in templates
-- stay code constants (no rows); only admin rows live here. Unique per
-- (company, template_key); connection templateId stays inside
-- tool_connections.config JSON (no new connection column).

CREATE TABLE tool_stdio_command_templates (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  template_key TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT,
  status TEXT NOT NULL DEFAULT 'active'
    CHECK (status IN ('active', 'disabled')),
  command TEXT NOT NULL,
  args TEXT NOT NULL DEFAULT '[]',
  env_keys TEXT NOT NULL DEFAULT '[]',
  tools TEXT NOT NULL DEFAULT '[]',
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  disabled_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX tool_stdio_command_templates_company_idx
  ON tool_stdio_command_templates (company_id);
CREATE INDEX tool_stdio_command_templates_company_status_idx
  ON tool_stdio_command_templates (company_id, status);
CREATE UNIQUE INDEX tool_stdio_command_templates_company_key_uq
  ON tool_stdio_command_templates (company_id, template_key);
