-- Plugin worker state (Phase 5 contract section 6A). One row per
-- (plugin, scope, namespace, key); plugin_id is the manifest id
-- TEXT (no plugins table/FK in Rust — recorded deviation). The
-- expression unique index dedupes NULL scope_id rows portably.

CREATE TABLE IF NOT EXISTS plugin_state (
  plugin_id TEXT NOT NULL,
  scope_kind TEXT NOT NULL,
  scope_id TEXT,
  namespace TEXT NOT NULL DEFAULT 'default',
  state_key TEXT NOT NULL,
  value_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS plugin_state_key_uq
  ON plugin_state (plugin_id, scope_kind, coalesce(scope_id, ''), namespace, state_key);
