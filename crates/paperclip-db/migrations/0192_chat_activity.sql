-- What happened in a chat connection, the newest first (P117).
CREATE INDEX IF NOT EXISTS chat_deliveries_activity_idx
  ON chat_deliveries (endpoint_id, created_at, id);
CREATE INDEX IF NOT EXISTS chat_publications_activity_idx
  ON chat_publications (endpoint_id, created_at, id);
