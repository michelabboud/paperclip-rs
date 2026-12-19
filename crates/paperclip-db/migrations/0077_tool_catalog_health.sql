-- W3-09 Phase A: tool catalog entries + connection health substrate.
-- Adds the six health/refresh columns deferred since 0054 to
-- tool_connections and creates tool_catalog_entries (TS
-- tool_access.ts:375-417 shape in house TEXT/INTEGER style).
-- credential_source / external_credential stay deferred
-- (entangled with Phase B credential resolution); no CHECKs
-- on the catalog table (TS parity — validators own enums).
ALTER TABLE tool_connections ADD COLUMN health_status TEXT NOT NULL DEFAULT 'unchecked';
ALTER TABLE tool_connections ADD COLUMN health_message TEXT;
ALTER TABLE tool_connections ADD COLUMN health_checked_at TEXT;
ALTER TABLE tool_connections ADD COLUMN last_health_at TEXT;
ALTER TABLE tool_connections ADD COLUMN last_catalog_refresh_at TEXT;
ALTER TABLE tool_connections ADD COLUMN last_error TEXT;

CREATE TABLE tool_catalog_entries (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  application_id TEXT REFERENCES tool_applications (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL REFERENCES tool_connections (id) ON DELETE CASCADE,
  entry_kind TEXT NOT NULL DEFAULT 'tool',
  name TEXT NOT NULL,
  tool_name TEXT NOT NULL,
  title TEXT,
  description TEXT,
  input_schema TEXT NOT NULL DEFAULT '{}',
  output_schema TEXT,
  annotations TEXT NOT NULL DEFAULT '{}',
  ui_meta TEXT,
  icons TEXT,
  risk_level TEXT NOT NULL DEFAULT 'read',
  is_read_only INTEGER NOT NULL DEFAULT 1,
  is_write INTEGER NOT NULL DEFAULT 0,
  is_destructive INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL DEFAULT 'active',
  version TEXT,
  version_hash TEXT NOT NULL,
  schema_hash TEXT,
  first_seen_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  reviewed_at TEXT,
  reviewed_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  reviewed_by_user_id TEXT,
  quarantined_at TEXT,
  quarantine_reason TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (connection_id, name)
);
CREATE INDEX tool_catalog_entries_company_idx
  ON tool_catalog_entries (company_id);
CREATE INDEX tool_catalog_entries_application_idx
  ON tool_catalog_entries (application_id);
CREATE INDEX tool_catalog_entries_connection_idx
  ON tool_catalog_entries (connection_id);
CREATE INDEX tool_catalog_entries_company_status_idx
  ON tool_catalog_entries (company_id, status);
