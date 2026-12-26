-- Before tools of connected apps could be used, each call of one ended with this
-- error and kept its key. Nothing was done, so the same may be asked for now.
UPDATE tool_invocations SET idempotency_key = NULL
WHERE status = 'failed'
  AND error_message = 'Live tool execution is not available on this gateway yet.';
