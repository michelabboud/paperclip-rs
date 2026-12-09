-- Document annotations (Phase 9 contract section 5.1, slice S3-AV1):
-- issue-owner vertical only. Portable TEXT style after 0010; the
-- upstream routine/case owner columns and the
-- document_annotation_anchor_snapshots audit table are deferred
-- (contract section 10), so snapshot state lives on the thread row
-- (anchor_state/confidence/reason current-state columns).
-- `source_trust` on comments always stays NULL this phase (the
-- resolver is deferred loud, contract section 5.3).

CREATE TABLE IF NOT EXISTS document_annotation_threads (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  base_revision_id TEXT,
  base_revision_number INTEGER NOT NULL,
  anchor_selector_json TEXT NOT NULL DEFAULT '{}',
  quote TEXT NOT NULL DEFAULT '',
  position_json TEXT NOT NULL DEFAULT '{}',
  prefix TEXT NOT NULL DEFAULT '',
  suffix TEXT NOT NULL DEFAULT '',
  anchor_state TEXT NOT NULL DEFAULT 'matched',
  anchor_confidence TEXT NOT NULL DEFAULT 'exact',
  anchor_reason TEXT,
  status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved')),
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  created_by_run_id TEXT,
  resolved_by_actor_id TEXT,
  resolved_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS document_annotation_threads_company_issue_status_idx
  ON document_annotation_threads (company_id, issue_id, status);
CREATE INDEX IF NOT EXISTS document_annotation_threads_company_document_status_idx
  ON document_annotation_threads (company_id, document_id, status);

CREATE TABLE IF NOT EXISTS document_annotation_comments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  thread_id TEXT NOT NULL REFERENCES document_annotation_threads (id) ON DELETE CASCADE,
  body TEXT NOT NULL,
  author_agent_id TEXT,
  author_user_id TEXT,
  created_by_run_id TEXT,
  issue_comment_id TEXT,
  source_trust TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS document_annotation_comments_company_thread_created_idx
  ON document_annotation_comments (company_id, thread_id, created_at);

CREATE TABLE IF NOT EXISTS document_annotation_comment_reactions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  comment_id TEXT NOT NULL REFERENCES document_annotation_comments (id) ON DELETE CASCADE,
  reaction TEXT NOT NULL CHECK (reaction IN ('done', 'check', 'thumbs_up', 'question')),
  actor_type TEXT NOT NULL CHECK (actor_type IN ('agent', 'user')),
  actor_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  removed_at TEXT,
  UNIQUE (comment_id, reaction, actor_type, actor_id)
);
CREATE INDEX IF NOT EXISTS document_annotation_comment_reactions_company_comment_idx
  ON document_annotation_comment_reactions (company_id, comment_id);
