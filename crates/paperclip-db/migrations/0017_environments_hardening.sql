-- Environments hardening (Phase 8 contract section 7, S5):
-- single-local backstop partial unique index (item 7; the
-- check-then-insert in the store stays, the index is the arbiter
-- under races) and the instance_settings singleton (items 6b/10).
-- Singleton row id=1 / singleton_key='default' mirrors upstream.

CREATE UNIQUE INDEX IF NOT EXISTS environments_local_driver_idx
  ON environments (driver) WHERE driver = 'local';

CREATE TABLE IF NOT EXISTS instance_settings (
  id INTEGER PRIMARY KEY,
  singleton_key TEXT NOT NULL UNIQUE,
  default_environment_id TEXT REFERENCES environments (id) ON DELETE SET NULL,
  general_json TEXT NOT NULL DEFAULT '{}',
  experimental_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
INSERT INTO instance_settings
  (id, singleton_key, default_environment_id, general_json, experimental_json, created_at, updated_at)
VALUES
  (1, 'default', NULL, '{}', '{}', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
