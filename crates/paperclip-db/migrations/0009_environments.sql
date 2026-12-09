-- Environments core registry (Phase 6 contract section 7.1).
-- Instance-scoped: upstream `environments` has NO `company_id`
-- (board-only auth). Portable pattern after 0006_plugin_state.sql;
-- PG-only jsonb partial indexes are skipped (recorded). The
-- single-`local` rule and duplicate-name 409 are enforced by the
-- handlers mirroring the pinned store-op semantics.

CREATE TABLE IF NOT EXISTS environments (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  description TEXT,
  driver TEXT NOT NULL DEFAULT 'local',
  status TEXT NOT NULL DEFAULT 'active',
  config_json TEXT NOT NULL DEFAULT '{}',
  env_vars_json TEXT NOT NULL DEFAULT '{}',
  metadata_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS environments_status_driver
  ON environments (status, driver);
