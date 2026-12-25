-- What data has to be like that programs send along (P62), as JSON Schema. A
-- version never changes.

CREATE TABLE IF NOT EXISTS company_schemas (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  version INTEGER NOT NULL,
  description TEXT,
  json_schema TEXT NOT NULL,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_by_profile TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (company_id, name, version)
);

-- The data itself, as a JSON list of `{schema, version, data}`.
ALTER TABLE issues ADD COLUMN schema_blocks TEXT NOT NULL DEFAULT '[]';
ALTER TABLE issue_comments ADD COLUMN schema_blocks TEXT NOT NULL DEFAULT '[]';
ALTER TABLE scheduled_board_posts ADD COLUMN schema_blocks TEXT NOT NULL DEFAULT '[]';

-- What the result of a task has to be like, as `name@version`.
ALTER TABLE issues ADD COLUMN result_schema_ref TEXT;
