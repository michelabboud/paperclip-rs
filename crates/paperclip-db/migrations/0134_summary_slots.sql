-- W4-28: the place of a summary: of a project, a workspace, or the overview
-- of all workspaces, which has no scope_id.
CREATE TABLE summary_slots (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  scope_kind TEXT NOT NULL,
  scope_id TEXT,
  slot_key TEXT NOT NULL,
  document_id TEXT REFERENCES documents (id) ON DELETE SET NULL,
  status TEXT NOT NULL DEFAULT 'idle',
  failure_reason TEXT,
  -- The task that writes the next one.
  generating_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  -- The tasks named in that task, as a JSON list.
  told_issue_ids TEXT NOT NULL DEFAULT '[]',
  last_generated_at TEXT,
  last_generated_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  last_model TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX summary_slots_company_scope_slot_uq
  ON summary_slots (company_id, scope_kind, COALESCE(scope_id, ''), slot_key);
CREATE UNIQUE INDEX summary_slots_document_uq ON summary_slots (document_id);
CREATE INDEX summary_slots_company_generating_issue_idx
  ON summary_slots (company_id, generating_issue_id);

-- The private tasks of the place that the writer of a version could read, or
-- was told about. A task that is gone stays here, and keeps the version from
-- being shown.
CREATE TABLE summary_revision_sources (
  revision_id TEXT NOT NULL REFERENCES document_revisions (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL,
  PRIMARY KEY (revision_id, issue_id)
);
