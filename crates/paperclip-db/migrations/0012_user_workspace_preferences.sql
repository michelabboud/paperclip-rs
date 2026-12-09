-- User workspace preferences (Phase 7 contract section 8.1):
-- instance-wide per-user row; upstream has NO company scope on the
-- row (companyId is audit context only). Portable 0009 style.
-- The local-implicit board actor's nil-UUID user_id is the one
-- local row (pinned, documented).

CREATE TABLE IF NOT EXISTS user_workspace_preferences (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL UNIQUE,
  coordinator_workspace_enabled INTEGER NOT NULL DEFAULT 1,
  classic_workspace_enabled INTEGER NOT NULL DEFAULT 0,
  time_zone TEXT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
