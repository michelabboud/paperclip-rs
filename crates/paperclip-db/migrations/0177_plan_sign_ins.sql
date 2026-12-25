-- Somebody signs in to a plan of an AI provider on this server (P75; the rows
-- of TS `adapter_auth_sessions` with the method `local_subscription`). What the
-- program shows and what it gets is never kept here.
CREATE TABLE IF NOT EXISTS plan_sign_ins (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  -- The account that it is for, as JSON.
  intent TEXT NOT NULL,
  environment_id TEXT,
  status TEXT NOT NULL DEFAULT 'waiting_for_user'
    CHECK (status IN ('waiting_for_user', 'authenticated', 'cancelled', 'timed_out')),
  connection_id TEXT,
  grant_id TEXT,
  expires_at TEXT NOT NULL,
  finished_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- One at a time for a person.
CREATE UNIQUE INDEX IF NOT EXISTS plan_sign_ins_open_uq
  ON plan_sign_ins (company_id, user_id, provider)
  WHERE status = 'waiting_for_user';
CREATE INDEX IF NOT EXISTS plan_sign_ins_expiry_idx
  ON plan_sign_ins (status, expires_at);
