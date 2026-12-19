-- W3-14 stored content deletion: connection deletion jobs
-- (TS tool_connection_content_deletions.ts). Text statuses/
-- reasons with no CHECKs (TS parity); the partial unique
-- index is load-bearing (single pending job per connection).
CREATE TABLE tool_connection_content_deletions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL REFERENCES tool_connections (id) ON DELETE CASCADE,
  status TEXT NOT NULL DEFAULT 'pending',
  reason TEXT NOT NULL DEFAULT 'requested',
  requested_by_actor_type TEXT NOT NULL,
  requested_by_actor_id TEXT,
  requested_at TEXT NOT NULL,
  progress TEXT NOT NULL DEFAULT '{}',
  attempts INTEGER NOT NULL DEFAULT 0,
  last_error TEXT,
  not_before TEXT,
  completed_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_connection_content_deletions_connection_idx
  ON tool_connection_content_deletions (company_id, connection_id, created_at);
CREATE UNIQUE INDEX tool_connection_content_deletions_pending_uq
  ON tool_connection_content_deletions (company_id, connection_id)
  WHERE status = 'pending';
CREATE INDEX tool_connection_content_deletions_pending_idx
  ON tool_connection_content_deletions (requested_at)
  WHERE status = 'pending';
