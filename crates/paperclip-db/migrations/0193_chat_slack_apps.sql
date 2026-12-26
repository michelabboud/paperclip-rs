-- The app of a Slack connection, when Paperclip makes it (P119). What is
-- secret in here is encrypted. Its signing secret and the token of its bot are
-- kept with the connection.
CREATE TABLE IF NOT EXISTS chat_slack_apps (
  endpoint_id TEXT PRIMARY KEY REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  method TEXT NOT NULL CHECK (method IN ('automatic', 'manual', 'existing')),
  app_name TEXT NOT NULL,
  bot_name TEXT NOT NULL,
  command TEXT NOT NULL,
  -- None before it is begun.
  status TEXT CHECK (status IN ('creating', 'uncertain', 'failed', 'install',
    'credentials_saved', 'configured', 'removed')),
  error_code TEXT,
  request_id TEXT,
  manifest TEXT,
  callback_uri TEXT,
  app_id TEXT,
  client_id TEXT,
  client_secret_enc TEXT,
  -- Only until the connection has it.
  bot_token_enc TEXT,
  workspace_id TEXT,
  bot_user_id TEXT,
  -- Who installed it, there and here.
  account_id TEXT,
  account_person TEXT,
  account_status TEXT CHECK (account_status IN ('pending', 'linked')),
  welcome_status TEXT,
  verification_status TEXT,
  -- The installation that is under way, which only that person can finish.
  install_hash TEXT UNIQUE,
  install_person TEXT,
  install_session TEXT,
  install_until TEXT,
  created_by TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_slack_apps_greetings_idx
  ON chat_slack_apps (updated_at)
  WHERE status = 'configured' AND account_status = 'linked'
    AND (welcome_status IN ('pending', 'sending') OR verification_status IN ('pending', 'sending'));
