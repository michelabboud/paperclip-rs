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

-- Its title and description were the words of whoever began it, all of them
-- guests until now. They stay in the comment, which is marked.
UPDATE issues SET description = 'Started from a chat'
WHERE origin_kind = 'chat_channel' AND EXISTS (SELECT 1 FROM chat_conversations c
  JOIN chat_message_links l ON l.conversation_id = c.id AND l.direction = 'inbound'
  JOIN issue_comments k ON k.id = l.comment_id
  WHERE c.issue_id = issues.id AND k.body = issues.description);
UPDATE issues SET title = (SELECT CASE e.provider
    WHEN 'github' THEN c.external_conversation_id || ' #' || c.external_thread_id
    ELSE 'Chat ' || c.external_conversation_id END
  FROM chat_conversations c JOIN chat_endpoints e ON e.id = c.endpoint_id
  WHERE c.issue_id = issues.id ORDER BY c.created_at, c.id LIMIT 1)
WHERE origin_kind = 'chat_channel' AND EXISTS (SELECT 1 FROM chat_conversations c
  WHERE c.issue_id = issues.id AND (
    substr(issues.title, 1, length(c.external_conversation_id) + 7)
      = 'Chat ' || c.external_conversation_id || ': '
    OR substr(issues.title, 1,
        length(c.external_conversation_id) + length(c.external_thread_id) + 4)
      = c.external_conversation_id || ' #' || c.external_thread_id || ': '));

-- To find the runs that follow one that did not work.
CREATE INDEX IF NOT EXISTS heartbeat_runs_retry_of_idx
  ON heartbeat_runs (retry_of_run_id) WHERE retry_of_run_id IS NOT NULL;
-- A handoff to another agent is not an answer to a chat.
CREATE INDEX IF NOT EXISTS case_handoffs_comment_idx ON case_handoffs (comment_id);
CREATE INDEX IF NOT EXISTS chat_message_links_delivery_idx
  ON chat_message_links (delivery_id) WHERE delivery_id IS NOT NULL;
