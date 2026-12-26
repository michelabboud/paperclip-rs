-- What of Slack not everybody there may see and a task has read (P121). What
-- the task writes later may only go where that was, or to who asked for it.
CREATE TABLE IF NOT EXISTS chat_slack_sources (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  channel TEXT NOT NULL,
  -- Who asked for it, as Slack knows them.
  account_id TEXT NOT NULL,
  -- The direct chat with them that the task is about.
  direct_channel TEXT,
  created_at TEXT NOT NULL,
  PRIMARY KEY (endpoint_id, issue_id, channel, account_id)
);
