-- Issue documents (Phase 7 contract section 5.1, slice S2):
-- upstream 3-table split (documents / document_revisions /
-- issue_documents) for shape parity. Portable TEXT/INTEGER style
-- after 0008/0009; upstream jsonb/timestamptz/boolean map to
-- TEXT/INTEGER (recorded). locked_* and source_trust columns land
-- NOW even where handlers defer (avoids later migration churn).

CREATE TABLE IF NOT EXISTS documents (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  title TEXT, format TEXT NOT NULL DEFAULT 'markdown',
  latest_body TEXT NOT NULL, latest_revision_id TEXT,
  latest_revision_number INTEGER NOT NULL DEFAULT 1,
  created_by_agent_id TEXT, created_by_user_id TEXT,
  updated_by_agent_id TEXT, updated_by_user_id TEXT,
  locked_at TEXT, locked_by_agent_id TEXT, locked_by_user_id TEXT,
  source_trust TEXT,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS document_revisions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  revision_number INTEGER NOT NULL,
  title TEXT, format TEXT NOT NULL, body TEXT NOT NULL,
  change_summary TEXT,
  created_by_agent_id TEXT, created_by_user_id TEXT,
  created_by_run_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (document_id, revision_number)
);
CREATE TABLE IF NOT EXISTS issue_documents (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  UNIQUE (company_id, issue_id, key),
  UNIQUE (document_id)
);
