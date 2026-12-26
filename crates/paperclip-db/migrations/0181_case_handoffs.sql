-- Handing cases over (P94). Mirrors TS `schema/cases.ts`.

-- How often the status or the assignee of a task changed. Whoever looked at it
-- before knows by that whether it is still as it was.
ALTER TABLE issues ADD COLUMN status_version BIGINT NOT NULL DEFAULT 0;
CREATE TRIGGER IF NOT EXISTS issues_status_version
AFTER UPDATE OF status, assignee_agent_id, assignee_user_id ON issues
WHEN NEW.status IS NOT OLD.status
  OR NEW.assignee_agent_id IS NOT OLD.assignee_agent_id
  OR NEW.assignee_user_id IS NOT OLD.assignee_user_id
BEGIN
  UPDATE issues SET status_version = status_version + 1 WHERE id = NEW.id;
END;

-- The task that a case is worked on in, and how far it is.
ALTER TABLE cases ADD COLUMN work_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL;
ALTER TABLE cases ADD COLUMN phase TEXT;
ALTER TABLE cases ADD COLUMN workflow_id TEXT REFERENCES workflows (id) ON DELETE SET NULL;
ALTER TABLE cases ADD COLUMN handoff_version BIGINT NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX cases_work_issue_uq ON cases (work_issue_id) WHERE work_issue_id IS NOT NULL;
-- Cases without a key can be of the same type.
DROP INDEX IF EXISTS cases_company_type_null_key_uq;

CREATE TABLE case_handoffs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  case_id TEXT NOT NULL REFERENCES cases (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  version BIGINT NOT NULL,
  from_agent_id TEXT,
  destination_kind TEXT NOT NULL CHECK (destination_kind IN ('agent', 'done')),
  to_agent_id TEXT,
  phase TEXT NOT NULL,
  instructions TEXT NOT NULL,
  comment_id TEXT,
  actor_type TEXT NOT NULL CHECK (actor_type IN ('agent', 'user')),
  actor_id TEXT NOT NULL,
  -- For whom an agent did so.
  on_behalf_of_user_id TEXT,
  -- With what they came, as they have to be able to do it also later.
  came_with TEXT NOT NULL,
  -- The run that asked, and the one that has to end before.
  actor_run_id TEXT,
  source_run_id TEXT,
  responsible_user_id TEXT,
  expected_issue_status_version BIGINT NOT NULL,
  applied_issue_status_version BIGINT,
  workflow_transition TEXT NOT NULL DEFAULT '{}',
  workflow_prompt TEXT,
  base_workflow_revision_id TEXT,
  idempotency_key TEXT NOT NULL,
  input_fingerprint TEXT NOT NULL,
  state TEXT NOT NULL,
  attempt_count BIGINT NOT NULL DEFAULT 0,
  next_attempt_at TEXT NOT NULL,
  lease_expires_at TEXT,
  last_error_code TEXT,
  last_error TEXT,
  created_at TEXT NOT NULL,
  assignment_applied_at TEXT,
  delivered_at TEXT,
  completed_at TEXT,
  cancelled_at TEXT,
  updated_at TEXT NOT NULL,
  CHECK ((destination_kind = 'agent' AND to_agent_id IS NOT NULL
      AND state IN ('awaiting_release', 'pending_dispatch', 'delivered', 'cancelled'))
    OR (destination_kind = 'done' AND to_agent_id IS NULL
      AND state IN ('awaiting_completion', 'completed', 'cancelled'))),
  UNIQUE (company_id, case_id, version),
  UNIQUE (company_id, actor_type, actor_id, idempotency_key)
);
CREATE UNIQUE INDEX case_handoffs_open_case_uq ON case_handoffs (case_id)
  WHERE state IN ('awaiting_release', 'pending_dispatch', 'awaiting_completion');
CREATE UNIQUE INDEX case_handoffs_open_task_uq ON case_handoffs (issue_id)
  WHERE state IN ('awaiting_release', 'pending_dispatch', 'awaiting_completion');
CREATE INDEX case_handoffs_due_idx ON case_handoffs (next_attempt_at)
  WHERE state IN ('awaiting_release', 'pending_dispatch', 'awaiting_completion');
CREATE INDEX case_handoffs_case_idx ON case_handoffs (case_id, created_at);
CREATE INDEX case_handoffs_run_idx ON case_handoffs (source_run_id)
  WHERE source_run_id IS NOT NULL;
