-- Auth: password credentials, instance-admin flag, browser sessions,
-- and one-time board claim codes (portable SQLite + Postgres).
--
-- "user" gains password_hash (NULL for OAuth-only users) and
-- is_instance_admin (INTEGER 0/1, matching the 0001 boolean convention).
-- Email uniqueness stays an application-level check in the store
-- (create_user), so the 0001 "user" table shape is unchanged here.

ALTER TABLE "user" ADD COLUMN password_hash TEXT;
ALTER TABLE "user" ADD COLUMN is_instance_admin INTEGER NOT NULL DEFAULT 0;

CREATE TABLE IF NOT EXISTS sessions (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES "user" (id) ON DELETE CASCADE,
  token_hash TEXT NOT NULL UNIQUE,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  last_used_at TEXT
);
CREATE INDEX IF NOT EXISTS sessions_user_idx ON sessions (user_id);
CREATE INDEX IF NOT EXISTS sessions_expires_idx ON sessions (expires_at);

CREATE TABLE IF NOT EXISTS board_claims (
  id TEXT PRIMARY KEY,
  token_hash TEXT NOT NULL UNIQUE,
  code_hash TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  used_at TEXT,
  created_at TEXT NOT NULL
);
