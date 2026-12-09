-- Plugin lifecycle inbox (Phase 8 contract section 6.5, S4):
-- bounded read/ack slice only. Rows are seeded through the store
-- in tests; the core-domain producer is deferred (contract
-- section 10), so an empty inbox honestly returns [].

CREATE TABLE IF NOT EXISTS plugin_lifecycle_inbox (
  id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  payload_json TEXT NOT NULL DEFAULT '{}',
  acked_at TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS plugin_lifecycle_inbox_company_idx
  ON plugin_lifecycle_inbox (plugin_id, company_id, created_at, id);
