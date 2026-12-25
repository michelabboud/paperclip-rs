-- What a provider said a project or workspace cost on a day (P72; TS
-- `provider_billing_snapshots`). What is read again books only the difference.
CREATE TABLE IF NOT EXISTS provider_cost_snapshots (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  provider TEXT NOT NULL,
  account_id TEXT NOT NULL,
  scope_id TEXT NOT NULL,
  day TEXT NOT NULL,
  amount_sub_cents BIGINT NOT NULL CHECK (amount_sub_cents >= 0),
  revision BIGINT NOT NULL DEFAULT 1,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, provider, account_id, scope_id, day)
);

-- What a secret is for, as whoever keeps it says. A key for reading bills
-- names the provider and the account here.
ALTER TABLE company_secrets ADD COLUMN provider_metadata TEXT;
