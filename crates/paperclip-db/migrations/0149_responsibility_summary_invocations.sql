-- One call of a model that wrote a summary of responsibilities (W4-32; TS
-- `responsibility_summary_invocations`). Neither the facts nor the text are
-- kept. What it was about and who asked stays also when that is deleted, so
-- those are no references.
CREATE TABLE IF NOT EXISTS responsibility_summary_invocations (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  feature TEXT NOT NULL
    CHECK (feature IN ('where_things_stand', 'what_is_affecting_the_number')),
  responsibility_id TEXT,
  owner_user_id TEXT,
  actor_type TEXT NOT NULL,
  actor_id TEXT NOT NULL,
  responsible_user_id TEXT,
  connection_id TEXT NOT NULL,
  grant_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  model TEXT NOT NULL,
  prompt_version TEXT NOT NULL,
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
CREATE INDEX IF NOT EXISTS responsibility_summary_invocations_company_started_idx
  ON responsibility_summary_invocations (company_id, started_at, id);
CREATE INDEX IF NOT EXISTS responsibility_summary_invocations_pending_idx
  ON responsibility_summary_invocations (started_at) WHERE status = 'running';
CREATE INDEX IF NOT EXISTS responsibility_summary_invocations_cost_idx
  ON responsibility_summary_invocations (cost_event_id);
