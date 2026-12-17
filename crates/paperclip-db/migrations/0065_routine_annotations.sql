-- Routine description annotation threads, comments, and reactions.
CREATE TABLE IF NOT EXISTS routine_annotation_threads (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  routine_id TEXT NOT NULL REFERENCES routines (id) ON DELETE CASCADE,
  document_key TEXT NOT NULL DEFAULT 'description',
  status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved')),
  anchor_state TEXT NOT NULL DEFAULT 'active',
  anchor_confidence TEXT NOT NULL DEFAULT 'exact',
  anchor_reason TEXT,
  original_revision_id TEXT,
  original_revision_number INTEGER NOT NULL,
  current_revision_id TEXT,
  current_revision_number INTEGER NOT NULL,
  selected_text TEXT NOT NULL DEFAULT '',
  prefix_text TEXT NOT NULL DEFAULT '',
  suffix_text TEXT NOT NULL DEFAULT '',
  normalized_start INTEGER NOT NULL,
  normalized_end INTEGER NOT NULL,
  markdown_start INTEGER NOT NULL,
  markdown_end INTEGER NOT NULL,
  anchor_selector_json TEXT NOT NULL DEFAULT '{}',
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  created_by_run_id TEXT,
  resolved_by_agent_id TEXT,
  resolved_by_user_id TEXT,
  resolved_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS routine_annotation_threads_company_routine_status_idx
  ON routine_annotation_threads (company_id, routine_id, status);

CREATE TABLE IF NOT EXISTS routine_annotation_comments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  thread_id TEXT NOT NULL REFERENCES routine_annotation_threads (id) ON DELETE CASCADE,
  routine_id TEXT NOT NULL REFERENCES routines (id) ON DELETE CASCADE,
  body TEXT NOT NULL,
  author_type TEXT NOT NULL CHECK (author_type IN ('agent', 'user')),
  author_agent_id TEXT,
  author_user_id TEXT,
  created_by_run_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS routine_annotation_comments_company_thread_created_idx
  ON routine_annotation_comments (company_id, thread_id, created_at);

CREATE TABLE IF NOT EXISTS routine_annotation_comment_reactions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  comment_id TEXT NOT NULL REFERENCES routine_annotation_comments (id) ON DELETE CASCADE,
  reaction TEXT NOT NULL CHECK (reaction IN ('done', 'check', 'thumbs_up', 'question')),
  actor_type TEXT NOT NULL CHECK (actor_type IN ('agent', 'user')),
  actor_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  removed_at TEXT,
  UNIQUE (comment_id, reaction, actor_type, actor_id)
);
CREATE INDEX IF NOT EXISTS routine_annotation_comment_reactions_company_comment_idx
  ON routine_annotation_comment_reactions (company_id, comment_id);
