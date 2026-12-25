-- Tasks that were made in one go with a key (P63), so that whoever asks again
-- with it gets the same. A key belongs to who used it.

CREATE TABLE IF NOT EXISTS task_batches (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  -- `agent:<id>` or `user:<id>`.
  author TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  -- Of all that was asked for.
  digest TEXT NOT NULL,
  -- A JSON list of `[key, id]`, in the order in which they were made.
  tasks TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (company_id, author, idempotency_key)
);

-- What a task waits for is looked up from the task, and now for many at once.
CREATE INDEX IF NOT EXISTS issue_relations_waiting_idx
  ON issue_relations (company_id, related_issue_id, type);

-- Programs list the newest tasks of a company, or those after one (P64).
CREATE INDEX IF NOT EXISTS issues_company_number_idx ON issues (company_id, issue_number);
