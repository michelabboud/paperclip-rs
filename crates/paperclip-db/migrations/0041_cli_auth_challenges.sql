-- CLI auth challenges (Phase 13 contract T4, migration
-- 0041): mirrors upstream `cli_auth_challenges`
-- (`packages/db/src/schema/cli_auth_challenges.ts`)
-- TEXT-adapted. `secret_hash` / `pending_key_hash` hold
-- sha256 hex only (never plaintext). `challenge_kind` CHECK
-- mirrors the upstream board|agent_key union. Recorded
-- divergence: `approved_by_user_id` / `board_api_key_id` /
-- `approved_agent_id` are plain TEXT with no FK (upstream is
-- SET NULL; the bounded core has no auth-users FK target
-- shape for the plain user ids the approve op stamps).
-- Status is derived (cancelled > expired > approved >
-- pending) by callers from these columns, never stored.

CREATE TABLE IF NOT EXISTS cli_auth_challenges (
  id TEXT PRIMARY KEY,
  secret_hash TEXT NOT NULL,
  command TEXT NOT NULL,
  client_name TEXT,
  requested_access TEXT NOT NULL DEFAULT 'board',
  challenge_kind TEXT NOT NULL DEFAULT 'board'
    CHECK (challenge_kind IN ('board', 'agent_key')),
  requested_agent_name TEXT,
  requested_agent_role TEXT,
  requested_company_id TEXT REFERENCES companies (id) ON DELETE SET NULL,
  pending_key_hash TEXT NOT NULL,
  pending_key_name TEXT NOT NULL,
  approved_by_user_id TEXT,
  board_api_key_id TEXT,
  approved_agent_id TEXT,
  approved_at TEXT,
  cancelled_at TEXT,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS cli_auth_challenges_secret_hash_idx
  ON cli_auth_challenges (secret_hash);
CREATE INDEX IF NOT EXISTS cli_auth_challenges_approved_by_idx
  ON cli_auth_challenges (approved_by_user_id);
CREATE INDEX IF NOT EXISTS cli_auth_challenges_requested_company_idx
  ON cli_auth_challenges (requested_company_id);
