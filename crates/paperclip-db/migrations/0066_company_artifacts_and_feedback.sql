-- Artifacts (work products, assets, attachments, starred documents) and feedback traces.
CREATE TABLE IF NOT EXISTS document_memberships (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  starred_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, document_id)
);
CREATE TABLE IF NOT EXISTS assets (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  provider TEXT NOT NULL,
  object_key TEXT NOT NULL,
  content_type TEXT NOT NULL,
  byte_size INTEGER NOT NULL,
  sha256 TEXT NOT NULL,
  original_filename TEXT,
  created_by_agent_id TEXT REFERENCES agents (id),
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, object_key)
);
CREATE TABLE IF NOT EXISTS issue_attachments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  asset_id TEXT NOT NULL REFERENCES assets (id) ON DELETE CASCADE,
  issue_comment_id TEXT REFERENCES issue_comments (id) ON DELETE SET NULL,
  originating_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  issue_level INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (asset_id)
);
CREATE INDEX IF NOT EXISTS issue_attachments_company_issue_idx ON issue_attachments (company_id, issue_id);
CREATE TABLE IF NOT EXISTS issue_work_products (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE SET NULL,
  runtime_service_id TEXT REFERENCES workspace_runtime_services (id) ON DELETE SET NULL,
  type TEXT NOT NULL,
  provider TEXT NOT NULL,
  external_id TEXT,
  title TEXT NOT NULL,
  url TEXT,
  status TEXT NOT NULL,
  review_state TEXT NOT NULL DEFAULT 'none',
  is_primary INTEGER NOT NULL DEFAULT 0,
  health_status TEXT NOT NULL DEFAULT 'unknown',
  summary TEXT,
  metadata TEXT,
  source_trust TEXT,
  created_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS issue_work_products_company_updated_idx ON issue_work_products (company_id, updated_at);
CREATE TABLE IF NOT EXISTS feedback_votes (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  author_user_id TEXT NOT NULL,
  vote TEXT NOT NULL,
  reason TEXT,
  shared_with_labs INTEGER NOT NULL DEFAULT 0,
  shared_at TEXT,
  consent_version TEXT,
  redaction_summary TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, target_type, target_id, author_user_id)
);
CREATE TABLE IF NOT EXISTS feedback_exports (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  feedback_vote_id TEXT NOT NULL REFERENCES feedback_votes (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  author_user_id TEXT NOT NULL,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  vote TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'local_only',
  destination TEXT,
  export_id TEXT,
  consent_version TEXT,
  schema_version TEXT NOT NULL DEFAULT 'paperclip-feedback-envelope-v2',
  bundle_version TEXT NOT NULL DEFAULT 'paperclip-feedback-bundle-v2',
  payload_version TEXT NOT NULL DEFAULT 'paperclip-feedback-v1',
  payload_digest TEXT,
  payload_snapshot TEXT,
  target_summary TEXT NOT NULL,
  redaction_summary TEXT,
  attempt_count INTEGER NOT NULL DEFAULT 0,
  last_attempted_at TEXT,
  exported_at TEXT,
  failure_reason TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (feedback_vote_id)
);
CREATE INDEX IF NOT EXISTS feedback_exports_company_created_idx ON feedback_exports (company_id, created_at);
