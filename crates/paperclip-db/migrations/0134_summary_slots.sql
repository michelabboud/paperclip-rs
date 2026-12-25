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

-- The tasks that the writer of a version knew of, except those that were
-- open to everybody and that nobody told it about.
CREATE TABLE document_revision_sources (
  revision_id TEXT NOT NULL REFERENCES document_revisions (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL,
  -- When it was written. One that is gone since then keeps the version from
  -- being shown only if it was.
  was_private INTEGER NOT NULL,
  PRIMARY KEY (revision_id, issue_id)
);

-- A run on such a task reads only what is open to everybody, whatever its
-- agent may read elsewhere.
ALTER TABLE issues ADD COLUMN reads_open_only INTEGER NOT NULL DEFAULT 0;
-- What a run on such a task leaves in the files of its agent is not saved, as
-- the next one may write for others.
ALTER TABLE issues ADD COLUMN keeps_agent_files INTEGER NOT NULL DEFAULT 1;
