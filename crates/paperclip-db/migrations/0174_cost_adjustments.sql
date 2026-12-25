-- Corrections of costs that were booked (P71; TS `cost_adjustments`). What a
-- cost was before stays here.
CREATE TABLE IF NOT EXISTS cost_adjustments (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  cost_event_id TEXT NOT NULL REFERENCES cost_events (id) ON DELETE CASCADE,
  invoice_line_id TEXT REFERENCES billing_invoice_lines (id) ON DELETE CASCADE,
  idempotency_key TEXT NOT NULL,
  receipt_hash TEXT NOT NULL,
  previous_sub_cents BIGINT NOT NULL CHECK (previous_sub_cents >= 0),
  corrected_sub_cents BIGINT NOT NULL CHECK (corrected_sub_cents >= 0),
  previous_status TEXT NOT NULL,
  previous_pricing_json TEXT NOT NULL,
  reason TEXT NOT NULL,
  actor_id TEXT NOT NULL,
  pricing_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (company_id, idempotency_key),
  UNIQUE (company_id, invoice_line_id)
);
CREATE INDEX IF NOT EXISTS cost_adjustments_event_idx
  ON cost_adjustments (company_id, cost_event_id, created_at);

-- Where the price of a cost is from. NULL is one that nobody told.
ALTER TABLE cost_events ADD COLUMN pricing_json TEXT;
