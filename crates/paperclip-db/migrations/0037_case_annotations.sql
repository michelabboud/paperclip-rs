-- Case annotations (Phase 12 contract S4, migration 0037):
-- REBUILD of the 0019 annotation tables so a thread/comment is
-- owned by exactly one of (issue, case). SQLite cannot drop a
-- NOT NULL or add a CHECK in place, and the runner applies each
-- migration in one transaction with FK ON, so the 12-step
-- table-rebuild runs child-first by rename (modern SQLite
-- rewrites FK references on RENAME; the old tables are dropped
-- child-first at the end, which also drops their indexes before
-- the new indexes are created under the same names).
-- Threads: `issue_id` becomes nullable, `case_id` joins with
-- the same cascade, exactly-one CHECK via the portable `<>`
-- boolean spelling (the `+` spelling is SQLite-only). The
-- upstream `routine_id` owner is EXCLUDED (recorded
-- divergence: no routine-annotation substrate this phase).
-- Comments: `issue_id`/`case_id` nullable FKs, `document_id`
-- NOT NULL, `author_type` CHECK agent|user; owner columns and
-- `document_id` backfill from the parent thread, `author_type`
-- derives from `author_agent_id` presence. Reactions rebuild
-- unchanged in shape, re-pointed at the new comments table.
-- The upstream anchor-snapshot audit table stays deferred loud
-- (contract section 9); snapshot state remains on the thread.

ALTER TABLE document_annotation_comment_reactions RENAME TO document_annotation_comment_reactions_old;
ALTER TABLE document_annotation_comments RENAME TO document_annotation_comments_old;
ALTER TABLE document_annotation_threads RENAME TO document_annotation_threads_old;

CREATE TABLE document_annotation_threads (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT REFERENCES issues (id) ON DELETE CASCADE,
  case_id TEXT REFERENCES cases (id) ON DELETE CASCADE,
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
  updated_at TEXT NOT NULL,
  CHECK ((issue_id IS NOT NULL) <> (case_id IS NOT NULL))
);

INSERT INTO document_annotation_threads (
  id, company_id, issue_id, case_id, document_id, base_revision_id,
  base_revision_number, anchor_selector_json, quote, position_json,
  prefix, suffix, anchor_state, anchor_confidence, anchor_reason,
  status, created_by_agent_id, created_by_user_id, created_by_run_id,
  resolved_by_actor_id, resolved_at, created_at, updated_at
)
SELECT
  id, company_id, issue_id, NULL, document_id, base_revision_id,
  base_revision_number, anchor_selector_json, quote, position_json,
  prefix, suffix, anchor_state, anchor_confidence, anchor_reason,
  status, created_by_agent_id, created_by_user_id, created_by_run_id,
  resolved_by_actor_id, resolved_at, created_at, updated_at
FROM document_annotation_threads_old;

CREATE TABLE document_annotation_comments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  thread_id TEXT NOT NULL REFERENCES document_annotation_threads (id) ON DELETE CASCADE,
  issue_id TEXT REFERENCES issues (id) ON DELETE CASCADE,
  case_id TEXT REFERENCES cases (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  body TEXT NOT NULL,
  author_type TEXT NOT NULL CHECK (author_type IN ('agent', 'user')),
  author_agent_id TEXT,
  author_user_id TEXT,
  created_by_run_id TEXT,
  issue_comment_id TEXT,
  source_trust TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CHECK ((issue_id IS NOT NULL) <> (case_id IS NOT NULL))
);

INSERT INTO document_annotation_comments (
  id, company_id, thread_id, issue_id, case_id, document_id, body,
  author_type, author_agent_id, author_user_id, created_by_run_id,
  issue_comment_id, source_trust, created_at, updated_at
)
SELECT
  c.id, c.company_id, c.thread_id, t.issue_id, NULL, t.document_id,
  c.body,
  CASE WHEN c.author_agent_id IS NOT NULL THEN 'agent' ELSE 'user' END,
  c.author_agent_id, c.author_user_id, c.created_by_run_id,
  c.issue_comment_id, c.source_trust, c.created_at, c.updated_at
FROM document_annotation_comments_old c
JOIN document_annotation_threads_old t ON t.id = c.thread_id;

CREATE TABLE document_annotation_comment_reactions (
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

INSERT INTO document_annotation_comment_reactions (
  id, company_id, comment_id, reaction, actor_type, actor_id,
  created_at, removed_at
)
SELECT id, company_id, comment_id, reaction, actor_type, actor_id,
       created_at, removed_at
FROM document_annotation_comment_reactions_old;

DROP TABLE document_annotation_comment_reactions_old;
DROP TABLE document_annotation_comments_old;
DROP TABLE document_annotation_threads_old;

CREATE INDEX IF NOT EXISTS document_annotation_threads_company_issue_status_idx
  ON document_annotation_threads (company_id, issue_id, status);
CREATE INDEX IF NOT EXISTS document_annotation_threads_company_case_status_idx
  ON document_annotation_threads (company_id, case_id, status);
CREATE INDEX IF NOT EXISTS document_annotation_threads_company_document_status_idx
  ON document_annotation_threads (company_id, document_id, status);
CREATE INDEX IF NOT EXISTS document_annotation_comments_company_thread_created_idx
  ON document_annotation_comments (company_id, thread_id, created_at);
CREATE INDEX IF NOT EXISTS document_annotation_comments_company_case_created_idx
  ON document_annotation_comments (company_id, case_id, created_at);
CREATE INDEX IF NOT EXISTS document_annotation_comment_reactions_company_comment_idx
  ON document_annotation_comment_reactions (company_id, comment_id);
