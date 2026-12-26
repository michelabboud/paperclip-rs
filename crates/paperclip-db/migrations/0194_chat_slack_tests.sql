-- What people had sent to themselves in Slack to try a connection (P120), so
-- that nothing goes out twice and not too much.
CREATE TABLE IF NOT EXISTS chat_slack_tests (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  person TEXT NOT NULL,
  request_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('message', 'invitation')),
  -- Whom it goes to in Slack.
  account_id TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('sending', 'sent', 'uncertain')),
  -- The chat where the message is, or until when the invitation holds.
  chat TEXT,
  until TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (endpoint_id, person, request_id, kind)
);
CREATE INDEX IF NOT EXISTS chat_slack_tests_endpoint_idx
  ON chat_slack_tests (endpoint_id, created_at);
