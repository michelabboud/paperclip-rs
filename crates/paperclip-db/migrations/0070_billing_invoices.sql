ALTER TABLE cost_events ADD COLUMN provider_request_id TEXT;
CREATE INDEX IF NOT EXISTS cost_events_invoice_request_idx
  ON cost_events (company_id, biller, provider_request_id);

CREATE TABLE IF NOT EXISTS billing_invoices (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  biller TEXT NOT NULL,
  external_id TEXT NOT NULL,
  currency TEXT NOT NULL,
  receipt_hash TEXT NOT NULL,
  imported_by TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (company_id, biller, external_id),
  UNIQUE (company_id, id)
);
CREATE INDEX IF NOT EXISTS billing_invoices_company_created_idx
  ON billing_invoices (company_id, created_at, id);

CREATE TABLE IF NOT EXISTS billing_invoice_lines (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  invoice_id TEXT NOT NULL,
  external_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('inference', 'fee', 'credit')),
  amount_sub_cents BIGINT NOT NULL CHECK (amount_sub_cents >= 0),
  occurred_at TEXT NOT NULL,
  cost_event_id TEXT REFERENCES cost_events (id) ON DELETE SET NULL,
  run_id TEXT,
  provider_request_id TEXT,
  model TEXT,
  pricing_json TEXT NOT NULL DEFAULT '{}',
  FOREIGN KEY (company_id, invoice_id) REFERENCES billing_invoices (company_id, id) ON DELETE CASCADE,
  UNIQUE (invoice_id, external_id)
);
CREATE INDEX IF NOT EXISTS billing_invoice_lines_company_invoice_idx
  ON billing_invoice_lines (company_id, invoice_id);
