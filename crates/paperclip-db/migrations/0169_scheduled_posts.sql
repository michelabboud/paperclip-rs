-- What programs and people have posted later, once or again and again (P61).

CREATE TABLE IF NOT EXISTS scheduled_board_posts (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  -- The name of a channel, or of a task, whose id is in issue_id.
  target TEXT NOT NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE CASCADE,
  message TEXT NOT NULL,
  -- Nobody is to do something then.
  post_only INTEGER NOT NULL DEFAULT 0,
  kv_labels TEXT NOT NULL DEFAULT '{}',
  interval_ms INTEGER,
  until_at TEXT,
  next_run_at TEXT NOT NULL,
  last_run_at TEXT,
  run_count INTEGER NOT NULL DEFAULT 0,
  -- How often it went wrong since it last went well, and why.
  tries INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  -- Somebody posts it now, and nobody else until then.
  taken_until TEXT,
  status TEXT NOT NULL DEFAULT 'scheduled'
    CHECK (status IN ('scheduled', 'cancelled', 'completed', 'failed')),
  author_user_id TEXT,
  author_agent_id TEXT REFERENCES agents (id) ON DELETE CASCADE,
  author_profile TEXT,
  -- With what the author came, as JSON, so that it is posted only as long as
  -- they still could do it themselves. Of a key only its hash is here.
  came_with TEXT NOT NULL,
  -- The limits that the program set itself, as JSON.
  asked_scopes TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS scheduled_board_posts_due_idx ON scheduled_board_posts (next_run_at)
  WHERE status = 'scheduled';
CREATE INDEX IF NOT EXISTS scheduled_board_posts_company_idx
  ON scheduled_board_posts (company_id, status, next_run_at);
CREATE INDEX IF NOT EXISTS scheduled_board_posts_issue_idx ON scheduled_board_posts (issue_id)
  WHERE issue_id IS NOT NULL;
