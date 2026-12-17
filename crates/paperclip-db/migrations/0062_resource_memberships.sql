-- Personal follow and star choices. No row means joined and not starred.
CREATE TABLE IF NOT EXISTS project_memberships (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'joined' CHECK (state IN ('joined', 'left')),
  starred_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, project_id)
);
CREATE INDEX IF NOT EXISTS project_memberships_project_idx ON project_memberships (project_id);
CREATE TABLE IF NOT EXISTS agent_memberships (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'joined' CHECK (state IN ('joined', 'left')),
  starred_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, agent_id)
);
CREATE INDEX IF NOT EXISTS agent_memberships_agent_idx ON agent_memberships (agent_id);
CREATE TABLE IF NOT EXISTS document_memberships (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  starred_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, document_id)
);
