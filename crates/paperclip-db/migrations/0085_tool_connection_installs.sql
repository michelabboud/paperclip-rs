-- W3-18: tool connection installs (TS tool_access.ts:322-345
-- final shape, house TEXT style). No CHECK on target_type
-- (W3-17/0079 precedent: zod $type owns enums; the TS check
-- tool_connection_installs_target_type_check is not ported).
CREATE TABLE tool_connection_installs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL REFERENCES tool_connections (id) ON DELETE CASCADE,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX tool_connection_installs_company_target_idx
  ON tool_connection_installs (company_id, target_type, target_id);
CREATE INDEX tool_connection_installs_connection_idx
  ON tool_connection_installs (company_id, connection_id);
CREATE UNIQUE INDEX tool_connection_installs_target_uq
  ON tool_connection_installs (company_id, connection_id, target_type, target_id);
