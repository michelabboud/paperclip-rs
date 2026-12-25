-- Short acknowledgements by a quick model (W4-23; TS `company_fast_responses`,
-- `fast_response_requests`).

-- What was chosen stays when the connection is deleted. It is checked at each
-- use.
CREATE TABLE IF NOT EXISTS company_fast_responses (
  company_id TEXT PRIMARY KEY REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT,
  grant_id TEXT,
  model TEXT,
  provider TEXT,
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  allow_sponsored INTEGER NOT NULL DEFAULT 1 CHECK (allow_sponsored IN (0, 1)),
  updated_at TEXT NOT NULL,
  CHECK ((connection_id IS NULL AND grant_id IS NULL)
    OR (connection_id IS NOT NULL AND grant_id IS NOT NULL)),
  CHECK (enabled = 0 OR (connection_id IS NOT NULL AND model IS NOT NULL))
);

-- Neither the message nor the credential is kept. Who asked and for what stays
-- also when that is deleted, so those are no references.
CREATE TABLE IF NOT EXISTS fast_response_requests (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_key TEXT NOT NULL,
  source_comment_id TEXT,
  issue_id TEXT,
  project_id TEXT,
  agent_id TEXT,
  responsible_user_id TEXT,
  status TEXT NOT NULL DEFAULT 'pending'
    CHECK (status IN ('pending', 'running', 'succeeded', 'failed', 'unknown', 'skipped')),
  publication_status TEXT NOT NULL DEFAULT 'pending',
  connection_id TEXT,
  grant_id TEXT,
  provider TEXT,
  model TEXT,
  provider_request_id TEXT,
  cost_event_id TEXT REFERENCES cost_events (id),
  error_code TEXT,
  comment_id TEXT,
  accepted_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  started_at TEXT,
  finished_at TEXT,
  duration_ms BIGINT,
  input_tokens BIGINT,
  output_tokens BIGINT
);
CREATE UNIQUE INDEX IF NOT EXISTS fast_response_requests_source_idx
  ON fast_response_requests (company_id, source_key);
CREATE INDEX IF NOT EXISTS fast_response_requests_history_idx
  ON fast_response_requests (company_id, accepted_at);
CREATE INDEX IF NOT EXISTS fast_response_requests_work_idx
  ON fast_response_requests (expires_at) WHERE status IN ('pending', 'running');
