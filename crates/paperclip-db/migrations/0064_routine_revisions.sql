-- Routine description revisions (minimal substrate for P11; the
-- full P10 revision-write routes are a separate slice).
CREATE TABLE IF NOT EXISTS routine_revisions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  routine_id TEXT NOT NULL REFERENCES routines (id) ON DELETE CASCADE,
  revision_number INTEGER NOT NULL,
  title TEXT NOT NULL DEFAULT '',
  description TEXT NOT NULL DEFAULT '',
  snapshot TEXT NOT NULL DEFAULT '{}',
  change_summary TEXT,
  restored_from_revision_id TEXT,
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  responsible_user_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (routine_id, revision_number)
);
CREATE INDEX IF NOT EXISTS routine_revisions_routine_number_idx
  ON routine_revisions (routine_id, revision_number);
