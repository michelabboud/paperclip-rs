-- The files of cases (W2-09; TS `case_attachments`).
CREATE TABLE IF NOT EXISTS case_attachments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  case_id TEXT NOT NULL REFERENCES cases (id) ON DELETE CASCADE,
  asset_id TEXT NOT NULL REFERENCES assets (id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS case_attachments_company_case_idx
  ON case_attachments (company_id, case_id);
CREATE UNIQUE INDEX IF NOT EXISTS case_attachments_asset_uq ON case_attachments (asset_id);
