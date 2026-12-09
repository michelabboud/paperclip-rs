-- Per-company plugin config (Phase 7 contract section 7.2):
-- one row per (plugin, company); plugin_id is the manifest id
-- TEXT (no plugins table/FK in Rust, same as 0006/0007).
-- Company FK cascades with its parent row on both engines.

CREATE TABLE IF NOT EXISTS plugin_configs (
  plugin_id TEXT NOT NULL,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  config_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (plugin_id, company_id)
);
