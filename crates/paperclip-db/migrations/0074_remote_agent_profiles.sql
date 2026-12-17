CREATE TABLE IF NOT EXISTS remote_agent_profiles (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  profile_key TEXT NOT NULL,
  display_name TEXT NOT NULL,
  service TEXT NOT NULL CHECK (service = 'aws_bedrock_agentcore_harness'),
  configuration TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  retention_acknowledged INTEGER NOT NULL DEFAULT 0 CHECK (retention_acknowledged IN (0, 1)),
  qualification TEXT NOT NULL DEFAULT '{}',
  qualified_at TEXT,
  qualified_revision TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, profile_key),
  CHECK ((qualified_at IS NULL AND qualified_revision IS NULL) OR
         (qualified_at IS NOT NULL AND qualified_revision IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS remote_agent_profiles_company_name_idx
  ON remote_agent_profiles (company_id, display_name, id);
