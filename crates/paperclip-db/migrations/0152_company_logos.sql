-- The logo of a company, among its uploaded files (W2-06, P27; TS
-- `company_logos`).
CREATE TABLE IF NOT EXISTS company_logos (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  asset_id TEXT NOT NULL REFERENCES assets (id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS company_logos_company_uq ON company_logos (company_id);
CREATE UNIQUE INDEX IF NOT EXISTS company_logos_asset_uq ON company_logos (asset_id);
