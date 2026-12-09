-- Finance events Tier B2 (Phase 10 contract section S6.1):
-- append-only money ledger beside cost_events. Money is i64
-- sub-cents only (10^-7 cent units, B1 pin); `estimated` is
-- INTEGER 0/1 (pinned encoding). Idempotency uniqueness is
-- (company_id, idempotency_key); receipt_hash conflict
-- detection lives in the store op.

CREATE TABLE IF NOT EXISTS finance_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  goal_id TEXT REFERENCES goals (id) ON DELETE SET NULL,
  heartbeat_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  cost_event_id TEXT REFERENCES cost_events (id) ON DELETE SET NULL,
  idempotency_key TEXT,
  receipt_hash TEXT,
  billing_code TEXT,
  description TEXT,
  event_kind TEXT NOT NULL,
  direction TEXT NOT NULL DEFAULT 'debit',
  biller TEXT NOT NULL,
  provider TEXT,
  execution_adapter_type TEXT,
  pricing_tier TEXT,
  region TEXT,
  model TEXT,
  quantity INTEGER,
  unit TEXT,
  amount_sub_cents BIGINT NOT NULL CHECK (amount_sub_cents >= 0),
  currency TEXT NOT NULL DEFAULT 'USD',
  estimated INTEGER NOT NULL DEFAULT 0,
  external_invoice_id TEXT,
  metadata_json TEXT,
  occurred_at TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS finance_events_company_receipt_idx
  ON finance_events (company_id, idempotency_key);
CREATE INDEX IF NOT EXISTS finance_events_company_occurred_idx
  ON finance_events (company_id, occurred_at);
CREATE INDEX IF NOT EXISTS finance_events_company_biller_occurred_idx
  ON finance_events (company_id, biller, occurred_at);
CREATE INDEX IF NOT EXISTS finance_events_company_kind_occurred_idx
  ON finance_events (company_id, event_kind, occurred_at);
CREATE INDEX IF NOT EXISTS finance_events_company_direction_occurred_idx
  ON finance_events (company_id, direction, occurred_at);
CREATE INDEX IF NOT EXISTS finance_events_company_heartbeat_run_idx
  ON finance_events (company_id, heartbeat_run_id);
CREATE INDEX IF NOT EXISTS finance_events_company_cost_event_idx
  ON finance_events (company_id, cost_event_id);
