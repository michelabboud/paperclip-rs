-- What people decided, with everything that was known then, as examples to
-- learn from (W4-20). An example goes when its task goes.

CREATE TABLE decision_training_examples (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_kind TEXT NOT NULL
    CHECK (source_kind IN ('interaction', 'approval', 'execution_decision')),
  source_id TEXT NOT NULL,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  -- Nothing later than this is in the snapshot.
  cutoff_at TEXT NOT NULL,
  notes TEXT NOT NULL DEFAULT '',
  notes_history TEXT NOT NULL DEFAULT '[]',
  decision_outcome TEXT,
  retention_policy TEXT NOT NULL DEFAULT 'scrub_deleted_comments_v1',
  snapshot TEXT NOT NULL,
  created_by_user_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (source_kind, source_id, created_by_user_id)
);
CREATE INDEX decision_training_examples_company_created_at_idx
  ON decision_training_examples (company_id, created_at);
CREATE INDEX decision_training_examples_issue_idx
  ON decision_training_examples (issue_id);
