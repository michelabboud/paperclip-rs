-- What agents did in Slack (P122). Each is here before Slack is asked for it, so
-- that nothing is done twice and one can say what became of it.
CREATE TABLE IF NOT EXISTS chat_slack_writes (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  -- Kept when the run is gone.
  run_id TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  -- For whom, as Slack knows them.
  account_id TEXT NOT NULL,
  tool TEXT NOT NULL,
  -- The agent chose this, and says it again when it tries again.
  request_key TEXT NOT NULL,
  -- Of all that was asked for.
  request_hash TEXT NOT NULL,
  channel TEXT,
  thread TEXT,
  status TEXT NOT NULL CHECK (status IN ('sending', 'done', 'failed', 'uncertain')),
  -- What Slack called the matter, and when it can be tried again.
  code TEXT,
  retry_at TEXT,
  receipt TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (endpoint_id, issue_id, request_key)
);
