-- Cases bounded core (Phase 10 contract section S3.1):
-- cases, case_issue_links, case_events, case_access_sources.
-- DEFER tables loud: case_documents, case_labels,
-- case_attachments, case_handoffs (no labels/assets/workflows
-- substrate). `cases` omits work_issue_id/workflow_id/phase/
-- handoff_version. GIN trigram search indexes omitted (SQLite
-- has no equivalent; q filter is LIKE in the store).

CREATE TABLE IF NOT EXISTS cases (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  case_number INTEGER NOT NULL,
  identifier TEXT NOT NULL,
  case_type TEXT NOT NULL,
  key TEXT,
  title TEXT NOT NULL,
  summary TEXT,
  status TEXT NOT NULL DEFAULT 'draft'
    CHECK (status IN ('draft', 'in_progress', 'in_review', 'approved', 'done', 'cancelled')),
  fields_json TEXT NOT NULL DEFAULT '{}',
  parent_case_id TEXT REFERENCES cases (id) ON DELETE SET NULL,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  completed_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS cases_company_case_number_uq
  ON cases (company_id, case_number);
CREATE UNIQUE INDEX IF NOT EXISTS cases_identifier_uq
  ON cases (identifier);
CREATE UNIQUE INDEX IF NOT EXISTS cases_company_type_key_uq
  ON cases (company_id, case_type, key)
  WHERE key IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS cases_company_type_null_key_uq
  ON cases (company_id, case_type)
  WHERE key IS NULL;
CREATE INDEX IF NOT EXISTS cases_company_status_idx
  ON cases (company_id, status);
CREATE INDEX IF NOT EXISTS cases_company_type_idx
  ON cases (company_id, case_type);
CREATE INDEX IF NOT EXISTS cases_company_project_idx
  ON cases (company_id, project_id);
CREATE INDEX IF NOT EXISTS cases_parent_idx
  ON cases (parent_case_id);

CREATE TABLE IF NOT EXISTS case_issue_links (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  case_id TEXT NOT NULL REFERENCES cases (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  role TEXT NOT NULL CHECK (role IN ('origin', 'work', 'reference')),
  created_by_run_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (case_id, issue_id)
);
CREATE INDEX IF NOT EXISTS case_issue_links_company_case_idx
  ON case_issue_links (company_id, case_id);
CREATE INDEX IF NOT EXISTS case_issue_links_issue_idx
  ON case_issue_links (issue_id);

CREATE TABLE IF NOT EXISTS case_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  case_id TEXT NOT NULL REFERENCES cases (id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN (
    'created', 'updated', 'fields_changed', 'status_changed', 'issue_linked',
    'issue_unlinked', 'document_revised', 'child_linked', 'attachment_added',
    'label_added', 'label_removed', 'handoff_requested', 'handoff_applied',
    'handoff_delivered', 'handoff_completed', 'handoff_cancelled')),
  actor_type TEXT NOT NULL CHECK (actor_type IN ('user', 'agent', 'system')),
  actor_user_id TEXT,
  actor_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  run_id TEXT,
  payload_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS case_events_case_created_idx
  ON case_events (case_id, created_at);
CREATE INDEX IF NOT EXISTS case_events_company_case_idx
  ON case_events (company_id, case_id);

CREATE TABLE IF NOT EXISTS case_access_sources (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  case_id TEXT NOT NULL REFERENCES cases (id) ON DELETE CASCADE,
  source_kind TEXT NOT NULL CHECK (source_kind IN ('issue', 'project')),
  source_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (case_id, source_kind, source_id)
);
CREATE INDEX IF NOT EXISTS case_access_sources_company_case_idx
  ON case_access_sources (company_id, case_id);
