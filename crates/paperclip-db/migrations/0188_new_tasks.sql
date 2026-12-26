-- What comes with a new task (P111). Mirrors TS `issues.title_needs_generation`,
-- `issue_create_idempotency_keys` and the title receipts of a run.

-- The title is only the beginning of what was asked, until somebody gives it one.
ALTER TABLE issues ADD COLUMN title_needs_generation INTEGER NOT NULL DEFAULT 0;

-- Which task was made for a key, for whoever asks again.
CREATE TABLE task_creation_keys (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  PRIMARY KEY (company_id, key)
);
CREATE INDEX task_creation_keys_issue ON task_creation_keys (issue_id);
CREATE INDEX task_creation_keys_age ON task_creation_keys (company_id, created_at);

-- What a run was told when it gave a title with a key.
CREATE TABLE task_title_keys (
  run_id TEXT NOT NULL REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  -- Of what was asked for, which is not kept.
  asked_sha256 TEXT NOT NULL,
  only_if_provisional INTEGER NOT NULL,
  title TEXT NOT NULL,
  title_needs_generation INTEGER NOT NULL,
  changed INTEGER NOT NULL,
  PRIMARY KEY (run_id, key)
);
CREATE INDEX task_title_keys_issue ON task_title_keys (issue_id);
