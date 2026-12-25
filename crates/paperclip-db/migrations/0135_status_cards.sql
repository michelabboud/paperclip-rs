-- W4-16: what somebody wants to follow, in their own words, and the text
-- that is written about it.
CREATE TABLE status_cards (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  created_by_user_id TEXT,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  title TEXT,
  title_pinned INTEGER NOT NULL DEFAULT 0,
  interest_prompt TEXT NOT NULL,
  queries TEXT NOT NULL DEFAULT '[]',
  query_version INTEGER NOT NULL DEFAULT 0,
  query_compiled_at TEXT,
  query_compiled_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  -- Who writes it, when not the Summarizer.
  agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  refresh_policy TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'compiling',
  pending_change_count INTEGER NOT NULL DEFAULT 0,
  pending_change_hash TEXT,
  last_change_at TEXT,
  -- The tasks as they were when the text was asked for.
  fingerprint TEXT,
  fingerprint_at TEXT,
  mentioned_issue_ids TEXT NOT NULL DEFAULT '[]',
  document_id TEXT REFERENCES documents (id) ON DELETE SET NULL,
  last_update_run_kind TEXT,
  last_generated_at TEXT,
  last_model TEXT,
  -- The task that the card waits for, and what it is for. The second stays
  -- when the task is deleted.
  generating_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  generating_for TEXT,
  failure_reason TEXT,
  -- In a row, up to now.
  failures INTEGER NOT NULL DEFAULT 0,
  next_eval_at TEXT,
  -- When it was last looked for changes.
  checked_at TEXT,
  archived_at TEXT,
  archived_by_user_id TEXT,
  archived_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  -- Goes up with each change, so that nobody saves over one they missed.
  revision INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX status_cards_company_archived_idx ON status_cards (company_id, archived_at);
CREATE INDEX status_cards_next_eval_idx ON status_cards (next_eval_at);
CREATE INDEX status_cards_generating_issue_idx ON status_cards (generating_issue_id);
CREATE UNIQUE INDEX status_cards_document_uq ON status_cards (document_id);

CREATE TABLE status_card_updates (
  id TEXT PRIMARY KEY,
  card_id TEXT NOT NULL REFERENCES status_cards (id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  trigger TEXT NOT NULL,
  generation_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  changes TEXT NOT NULL DEFAULT '[]',
  model TEXT,
  query_version INTEGER,
  change_summary TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  status TEXT NOT NULL,
  error TEXT
);
CREATE INDEX status_card_updates_card_started_idx ON status_card_updates (card_id, started_at);
CREATE INDEX status_card_updates_generation_issue_idx
  ON status_card_updates (generation_issue_id);
-- The few that nobody finished yet.
CREATE INDEX status_card_updates_running_idx
  ON status_card_updates (card_id) WHERE finished_at IS NULL;
-- Whether anything was said since a card was looked at.
CREATE INDEX issue_comments_company_updated_idx ON issue_comments (company_id, updated_at);
-- What a card costs is read from what its tasks cost.
CREATE INDEX IF NOT EXISTS cost_events_issue_idx ON cost_events (issue_id);
