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
  created_by_user_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  -- From where the code in the snapshot is, to ask who may see it.
  execution_workspace_id TEXT,
  -- Large, so it comes last.
  snapshot TEXT NOT NULL,
  UNIQUE (source_kind, source_id, created_by_user_id)
);
CREATE INDEX decision_training_examples_company_created_at_idx
  ON decision_training_examples (company_id, created_at);
CREATE INDEX decision_training_examples_issue_idx
  ON decision_training_examples (issue_id);
CREATE INDEX decision_training_examples_author_idx
  ON decision_training_examples (company_id, created_by_user_id, source_kind, source_id);

-- Which runs went on with the session of another one.
CREATE INDEX heartbeat_runs_session_before_idx
  ON heartbeat_runs (session_id_before) WHERE session_id_before IS NOT NULL;
CREATE INDEX heartbeat_runs_session_after_idx
  ON heartbeat_runs (session_id_after) WHERE session_id_after IS NOT NULL;
