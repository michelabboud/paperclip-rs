-- Agents hear and answer in Slack (P116).
-- For whom a message sets the agent to work, and in which run.
ALTER TABLE chat_deliveries ADD COLUMN person_id TEXT;
ALTER TABLE chat_deliveries ADD COLUMN run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL;
-- When its chat was told what came of that run.
ALTER TABLE chat_deliveries ADD COLUMN answered_at TEXT;
CREATE INDEX IF NOT EXISTS chat_deliveries_unanswered_idx
  ON chat_deliveries (run_id) WHERE run_id IS NOT NULL AND answered_at IS NULL;

-- A task that a chat began is a conversation, and says so.
UPDATE issues SET origin_kind = 'chat_channel'
WHERE origin_kind = 'manual' AND origin_id IS NULL
  AND id IN (SELECT issue_id FROM chat_conversations);
