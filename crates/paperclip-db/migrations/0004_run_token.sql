-- Per-run execution token: only the hash and expiry live on the run
-- row (the plaintext token is handed to the agent process once).

ALTER TABLE heartbeat_runs ADD COLUMN run_token_hash TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN run_token_expires_at TEXT;
