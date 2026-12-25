-- The tasks that were made from a plan somebody accepted (P48), so that asking
-- for them again makes none twice.

CREATE TABLE IF NOT EXISTS issue_plan_decompositions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  accepted_plan_revision_id TEXT NOT NULL REFERENCES document_revisions (id) ON DELETE CASCADE,
  accepted_interaction_id TEXT REFERENCES issue_thread_interactions (id) ON DELETE SET NULL,
  -- in_flight or completed.
  status TEXT NOT NULL,
  request_fingerprint TEXT NOT NULL,
  requested_child_count BIGINT NOT NULL,
  requested_children TEXT NOT NULL,
  -- Those that are made, in the order they were asked for.
  child_issue_ids TEXT NOT NULL,
  owner_agent_id TEXT,
  owner_user_id TEXT,
  owner_run_id TEXT,
  completed_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, source_issue_id, accepted_plan_revision_id)
);
