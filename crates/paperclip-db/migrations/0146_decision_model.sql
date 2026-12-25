-- Which shared connection answers small questions for the server, and what each
-- question cost (W4-25; TS `company_decision_models`, `decision_invocations`).

-- What was chosen stays when the connection is deleted. It is checked at each
-- use.
CREATE TABLE IF NOT EXISTS company_decision_models (
  company_id TEXT PRIMARY KEY REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT,
  grant_id TEXT,
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  allow_background INTEGER NOT NULL DEFAULT 1 CHECK (allow_background IN (0, 1)),
  provider TEXT,
  model TEXT,
  updated_at TEXT NOT NULL,
  CHECK ((connection_id IS NULL AND grant_id IS NULL)
    OR (connection_id IS NOT NULL AND grant_id IS NOT NULL)),
  CHECK (enabled = 0
    OR (connection_id IS NOT NULL AND provider IS NOT NULL AND model IS NOT NULL))
);

-- Neither the question nor the answer is kept. Who asked and for what stays
-- also when that is deleted, so those are no references.
CREATE TABLE IF NOT EXISTS decision_invocations (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  feature TEXT NOT NULL,
  actor_type TEXT NOT NULL,
  actor_id TEXT NOT NULL,
  responsible_user_id TEXT,
  agent_id TEXT,
  issue_id TEXT,
  project_id TEXT,
  run_id TEXT,
  identity_context_id TEXT,
  connection_id TEXT NOT NULL,
  grant_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  model TEXT NOT NULL,
  question_types TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'running'
    CHECK (status IN ('running', 'succeeded', 'failed', 'unknown')),
  error_code TEXT,
  provider_request_id TEXT,
  cost_event_id TEXT REFERENCES cost_events (id),
  started_at TEXT NOT NULL,
  finished_at TEXT,
  duration_ms BIGINT,
  input_tokens BIGINT,
  output_tokens BIGINT
);
CREATE INDEX IF NOT EXISTS decision_invocations_company_started_idx
  ON decision_invocations (company_id, started_at, id);
CREATE INDEX IF NOT EXISTS decision_invocations_pending_idx
  ON decision_invocations (started_at) WHERE status = 'running';
CREATE INDEX IF NOT EXISTS decision_invocations_cost_idx
  ON decision_invocations (cost_event_id);
