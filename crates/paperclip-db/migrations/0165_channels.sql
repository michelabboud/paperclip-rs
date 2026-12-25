-- Channels: places by name, such as team/build, in which programs and people
-- file tasks (P54).

CREATE TABLE IF NOT EXISTS channels (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  -- Lower-case parts with / between them. The server checks that.
  path TEXT NOT NULL,
  description TEXT,
  visibility TEXT NOT NULL DEFAULT 'open' CHECK (visibility IN ('open', 'private')),
  default_project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  -- How tasks are handed out there, as JSON.
  queue_config TEXT NOT NULL DEFAULT '{}',
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_by_profile TEXT,
  archived_at TEXT,
  last_activity_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, path)
);

CREATE TABLE IF NOT EXISTS channel_access_members (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  channel_id TEXT NOT NULL REFERENCES channels (id) ON DELETE CASCADE,
  subject_type TEXT NOT NULL CHECK (subject_type IN ('user', 'agent')),
  subject_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (channel_id, subject_type, subject_id)
);

ALTER TABLE issues ADD COLUMN channel_id TEXT REFERENCES channels (id) ON DELETE SET NULL;
-- It is private because its channel is, so members of that may read it. One
-- that was private before is not theirs.
ALTER TABLE issues ADD COLUMN closed_by_channel INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS issues_channel_idx ON issues (company_id, channel_id)
  WHERE channel_id IS NOT NULL;
