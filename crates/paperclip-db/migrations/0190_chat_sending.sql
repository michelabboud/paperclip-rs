-- Messages go out to Slack (P115).
ALTER TABLE chat_endpoints ADD COLUMN bot_token_secret_id TEXT
  REFERENCES company_secrets (id) ON DELETE SET NULL;

-- Who sends a message now, and until when that counts. One whose time ran out
-- may have gone out or not.
ALTER TABLE chat_publications ADD COLUMN claim TEXT;
ALTER TABLE chat_publications ADD COLUMN claimed_until TEXT;
-- The place among the parts of a text that is too long for one message.
ALTER TABLE chat_publications ADD COLUMN part INTEGER NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS chat_publications_conversation_idx
  ON chat_publications (conversation_id, state, created_at);

-- What was written while nothing could be sent does not go out by surprise now.
-- A person can still have it sent.
UPDATE chat_publications SET state = 'failed',
  redacted_error = 'It was written before messages could be sent. Send it again if it is still wanted.'
WHERE state IN ('pending', 'retry', 'streaming');

-- The token of the bot is given to use and not to be known (as in 0185).
CREATE TRIGGER IF NOT EXISTS chat_endpoints_bot_token
AFTER UPDATE OF bot_token_secret_id ON chat_endpoints
BEGIN
  UPDATE company_secrets SET signs_in = 1
  WHERE company_id = NEW.company_id AND scope = 'company' AND id = NEW.bot_token_secret_id;
END;
