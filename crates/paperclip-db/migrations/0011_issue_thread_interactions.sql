-- Issue thread interactions (Phase 7 contract section 5.1,
-- slice S2): create/list CORE only; status/result/resolved_*
-- columns exist for the resolve follow-up. source_identity_context_id
-- is OMITTED (no Rust identity contexts; recorded deviation).
-- Partial-unique idempotency index mirrors the 0001 precedent.

CREATE TABLE IF NOT EXISTS issue_thread_interactions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending',
  continuation_policy TEXT NOT NULL DEFAULT 'wake_assignee',
  requested_resolver_policy TEXT NOT NULL DEFAULT 'anyone',
  effective_resolver_policy TEXT NOT NULL DEFAULT 'anyone',
  resolver_policy_provenance TEXT NOT NULL DEFAULT 'inherited',
  effective_resolver_policy_source TEXT NOT NULL DEFAULT 'requested',
  idempotency_key TEXT,
  origin_comment_ids TEXT NOT NULL DEFAULT '[]',
  source_comment_id TEXT, source_run_id TEXT,
  title TEXT, summary TEXT,
  created_by_agent_id TEXT, addressee_agent_id TEXT,
  addressee_user_id TEXT, created_by_user_id TEXT,
  resolved_by_agent_id TEXT, resolved_by_run_id TEXT,
  resolved_by_user_id TEXT,
  payload TEXT NOT NULL, result TEXT,
  resolved_at TEXT, dismissed_at TEXT, dismissed_by_user_id TEXT,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS issue_thread_interactions_by_issue
  ON issue_thread_interactions (company_id, issue_id, created_at, id);
CREATE UNIQUE INDEX IF NOT EXISTS issue_thread_interactions_idem
  ON issue_thread_interactions (company_id, issue_id, idempotency_key)
  WHERE idempotency_key IS NOT NULL;
