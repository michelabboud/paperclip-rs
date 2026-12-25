-- P15: what the settings of an agent were before and after each change. What
-- may be a secret is masked before it is saved here.
CREATE TABLE agent_config_revisions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  source TEXT NOT NULL,
  rolled_back_from_revision_id TEXT,
  changed_keys TEXT NOT NULL,
  before_config TEXT NOT NULL,
  after_config TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX agent_config_revisions_agent_idx
  ON agent_config_revisions (agent_id, created_at, id);
