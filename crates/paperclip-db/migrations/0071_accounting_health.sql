ALTER TABLE heartbeat_runs ADD COLUMN accounting_projection_version TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN accounting_last_attempt_at TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN accounting_last_error TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN accounting_attempt_count INTEGER NOT NULL DEFAULT 0
  CHECK (accounting_attempt_count >= 0);
ALTER TABLE budget_policies ADD COLUMN enforcement_delivered_version INTEGER NOT NULL DEFAULT 0
  CHECK (enforcement_delivered_version >= 0);
ALTER TABLE cost_events ADD COLUMN reported_amount_sub_cents BIGINT
  CHECK (reported_amount_sub_cents >= 0);

CREATE TABLE IF NOT EXISTS accounting_runtime_baselines (
  agent_id TEXT NOT NULL PRIMARY KEY REFERENCES agents (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  amount_sub_cents BIGINT NOT NULL CHECK (amount_sub_cents >= 0),
  input_tokens BIGINT NOT NULL CHECK (input_tokens >= 0),
  cached_input_tokens BIGINT NOT NULL CHECK (cached_input_tokens >= 0),
  output_tokens BIGINT NOT NULL CHECK (output_tokens >= 0),
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS accounting_runtime_baselines_company_idx
  ON accounting_runtime_baselines (company_id);

CREATE TABLE IF NOT EXISTS budget_reservations (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  prompt_injection_invocation_id TEXT,
  decision_invocation_id TEXT,
  fast_response_request_id TEXT,
  responsibility_summary_invocation_id TEXT,
  agent_id TEXT REFERENCES agents (id) ON DELETE CASCADE,
  project_id TEXT,
  amount_sub_cents BIGINT NOT NULL CHECK (amount_sub_cents >= 0),
  state TEXT NOT NULL DEFAULT 'held' CHECK (state IN ('held', 'settled', 'released')),
  provider_started_at TEXT,
  settled_at TEXT,
  created_at TEXT NOT NULL,
  CHECK ((CASE WHEN run_id IS NULL THEN 0 ELSE 1 END) +
    (CASE WHEN prompt_injection_invocation_id IS NULL THEN 0 ELSE 1 END) +
    (CASE WHEN decision_invocation_id IS NULL THEN 0 ELSE 1 END) +
    (CASE WHEN fast_response_request_id IS NULL THEN 0 ELSE 1 END) +
    (CASE WHEN responsibility_summary_invocation_id IS NULL THEN 0 ELSE 1 END) = 1),
  UNIQUE (company_id, run_id),
  UNIQUE (company_id, prompt_injection_invocation_id),
  UNIQUE (company_id, decision_invocation_id),
  UNIQUE (company_id, fast_response_request_id),
  UNIQUE (company_id, responsibility_summary_invocation_id)
);
CREATE INDEX IF NOT EXISTS budget_reservations_held_idx
  ON budget_reservations (company_id, agent_id, project_id) WHERE state = 'held';
