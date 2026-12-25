-- P16: the copy of an agent's files that each of its runs works in, and what
-- became of the changes in it.
CREATE TABLE agent_file_copies (
  run_id TEXT PRIMARY KEY REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  entry_file TEXT NOT NULL,
  entry_hash TEXT,
  base TEXT,
  state TEXT NOT NULL,
  candidate TEXT,
  candidate_hash TEXT,
  error_code TEXT,
  error_message TEXT,
  -- 1 until its folder is removed.
  is_on_disk INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX agent_file_copies_agent_idx
  ON agent_file_copies (agent_id, state, created_at);
CREATE INDEX agent_file_copies_disk_idx
  ON agent_file_copies (is_on_disk, updated_at);
