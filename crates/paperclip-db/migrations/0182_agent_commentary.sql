-- What agents say about their work (P95; TS `agent_commentary`).
CREATE TABLE IF NOT EXISTS agent_commentary (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  run_id TEXT NOT NULL REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  -- No foreign key: it stays when the task is deleted, and hides the entry.
  issue_id TEXT,
  kind TEXT NOT NULL CHECK (kind IN ('complaint', 'suggestion')),
  body TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  payload_hash TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (company_id, run_id, idempotency_key)
);
CREATE INDEX IF NOT EXISTS agent_commentary_newest_idx
  ON agent_commentary (company_id, created_at, id);
