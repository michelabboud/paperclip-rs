-- Auth hardening (0005): database-enforced case-insensitive email
-- uniqueness, a single instance admin, and a per-claim attempt
-- counter for board claim codes (portable SQLite + Postgres).

CREATE UNIQUE INDEX IF NOT EXISTS user_email_lower_idx ON "user" (lower(email));
CREATE UNIQUE INDEX IF NOT EXISTS user_one_admin_idx ON "user" (is_instance_admin) WHERE is_instance_admin = 1;
ALTER TABLE board_claims ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
