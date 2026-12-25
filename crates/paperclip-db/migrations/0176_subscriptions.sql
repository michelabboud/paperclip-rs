-- Plans that a company pays for by the month or year (P73; TS
-- `ai_subscriptions`, `ai_subscription_prices`, `ai_subscription_connections`).
CREATE TABLE IF NOT EXISTS ai_subscriptions (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  provider TEXT NOT NULL,
  -- A digest: of the account and seat at the provider, or of a credential of
  -- which nobody knows yet whose it is.
  account_key TEXT NOT NULL,
  identity_verified INTEGER NOT NULL DEFAULT 0,
  name TEXT NOT NULL,
  -- Who may change the price, also after the connection is gone. A JSON list.
  owner_user_ids TEXT NOT NULL DEFAULT '[]',
  shared INTEGER NOT NULL DEFAULT 0,
  detected_plan TEXT,
  observed_at TEXT,
  last_checked_at TEXT,
  refresh_status TEXT,
  merged_into_id TEXT REFERENCES ai_subscriptions (id),
  revision BIGINT NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  UNIQUE (company_id, provider, account_key),
  CHECK (merged_into_id IS NULL OR merged_into_id <> id)
);

-- Each price that was ever set. The current one has the revision of its
-- subscription.
CREATE TABLE IF NOT EXISTS ai_subscription_prices (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  subscription_id TEXT NOT NULL REFERENCES ai_subscriptions (id) ON DELETE CASCADE,
  revision BIGINT NOT NULL,
  plan TEXT NOT NULL,
  amount_sub_cents BIGINT CHECK (amount_sub_cents IS NULL OR amount_sub_cents >= 0),
  currency TEXT NOT NULL DEFAULT 'USD',
  cadence TEXT NOT NULL DEFAULT 'month' CHECK (cadence IN ('month', 'year')),
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'ended', 'excluded')),
  source TEXT NOT NULL CHECK (source IN ('catalog', 'user', 'unknown')),
  source_url TEXT,
  effective_at TEXT NOT NULL,
  UNIQUE (subscription_id, revision)
);

-- Which subscription the credential of a connection belongs to now.
CREATE TABLE IF NOT EXISTS ai_subscription_connections (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL REFERENCES tool_connections (id) ON DELETE CASCADE,
  grant_id TEXT NOT NULL REFERENCES connection_grants (id) ON DELETE CASCADE,
  credential_key TEXT NOT NULL,
  subscription_id TEXT NOT NULL REFERENCES ai_subscriptions (id) ON DELETE CASCADE,
  UNIQUE (company_id, grant_id)
);
CREATE INDEX IF NOT EXISTS ai_subscription_connections_account_idx
  ON ai_subscription_connections (company_id, subscription_id);

-- The subscription a run worked with.
ALTER TABLE cost_events ADD COLUMN subscription_id TEXT;
