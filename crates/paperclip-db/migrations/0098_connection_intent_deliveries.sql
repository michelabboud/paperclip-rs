-- W3-27: connection-intent delivery outbox. Mirrors TS migration
-- 0246_nostalgic_medusa.sql and schema
-- connection_intent_deliveries.ts. Content-free 1:1 outbox keyed
-- by interaction; the widened issue_thread_interactions row
-- (kind = connection_intent, migration 0011) holds the
-- authoritative result and audience.

CREATE TABLE connection_intent_deliveries (
  interaction_id TEXT PRIMARY KEY
    REFERENCES issue_thread_interactions (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  next_attempt_at TEXT NOT NULL,
  delivered_at TEXT,
  created_at TEXT NOT NULL
);

CREATE INDEX connection_intent_deliveries_pending_idx
  ON connection_intent_deliveries (delivered_at, next_attempt_at);
