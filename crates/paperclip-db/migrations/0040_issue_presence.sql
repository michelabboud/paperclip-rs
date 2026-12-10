-- Issue presence (Phase 13 contract T3 wave B, migration
-- 0040): mirrors upstream `issue_read_states`
-- (`issue_read_states.ts`) and `issue_inbox_archives`
-- (`issue_inbox_archives.ts`) TEXT-adapted. The unique
-- (company, issue, user) upsert keys mirror upstream. The
-- `archived_by_actor_type` CHECK (user|agent) mirrors
-- upstream. Recorded divergence: `archived_by_agent_id` /
-- `archived_by_run_id` are plain TEXT with no FK (upstream is
-- SET NULL; the bounded core keeps rows addressable without
-- the FK, and the store enforces the agent-shape invariant).

CREATE TABLE IF NOT EXISTS issue_read_states (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  last_read_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, issue_id, user_id)
);
CREATE INDEX IF NOT EXISTS issue_read_states_company_issue_idx
  ON issue_read_states (company_id, issue_id);
CREATE INDEX IF NOT EXISTS issue_read_states_company_user_idx
  ON issue_read_states (company_id, user_id);

CREATE TABLE IF NOT EXISTS issue_inbox_archives (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  archived_by_actor_type TEXT NOT NULL DEFAULT 'user'
    CHECK (archived_by_actor_type IN ('user', 'agent')),
  archived_by_agent_id TEXT,
  archived_by_run_id TEXT,
  archived_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, issue_id, user_id)
);
CREATE INDEX IF NOT EXISTS issue_inbox_archives_company_issue_idx
  ON issue_inbox_archives (company_id, issue_id);
CREATE INDEX IF NOT EXISTS issue_inbox_archives_company_user_idx
  ON issue_inbox_archives (company_id, user_id);
