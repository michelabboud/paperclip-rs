-- Which agents a person lets tidy their inbox (W4-37). Mirrors TS
-- `schema/user_inbox_agent_policies.ts`. No row is not the same as a saved
-- `open`: only the latter is consent for agents that work for others.
CREATE TABLE user_inbox_agent_policies (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  mode TEXT NOT NULL DEFAULT 'open' CHECK (mode IN ('open', 'allowlist', 'disabled')),
  allowed_agent_ids TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id)
);
