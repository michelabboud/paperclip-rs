-- Channels whose tasks the server hands to an agent (P67). To which one, and how
-- many at a time, is `managedPool` in `queue_config`.

-- With what whoever wanted that came, as JSON, so that it goes on only as long as
-- they still could give those tasks themselves. Of a key only its hash is here.
-- NULL is a channel without a pool.
ALTER TABLE channels ADD COLUMN pool_came_with TEXT;

CREATE INDEX IF NOT EXISTS channels_pool_idx ON channels (company_id)
  WHERE pool_came_with IS NOT NULL;
