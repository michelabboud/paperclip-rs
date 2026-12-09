-- Plugin entities registry (Phase 5 contract section 6B). One row
-- per (company, plugin, type, external id); the expression unique
-- index dedupes NULL company_id/external_id rows portably.

CREATE TABLE IF NOT EXISTS plugin_entities (
  id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  entity_type TEXT NOT NULL,
  scope_kind TEXT NOT NULL,
  scope_id TEXT,
  external_id TEXT,
  title TEXT,
  status TEXT,
  data_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS plugin_entities_key_uq
  ON plugin_entities (coalesce(company_id, ''), plugin_id, entity_type, coalesce(external_id, ''));
