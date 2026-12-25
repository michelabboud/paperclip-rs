-- The key pair with which an agent can show that it is itself (P102; TS
-- `agent_identity_keys`).
CREATE TABLE IF NOT EXISTS agent_identity_keys (
  agent_id TEXT NOT NULL PRIMARY KEY REFERENCES agents (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  algorithm TEXT NOT NULL CHECK (algorithm = 'Ed25519'),
  -- `sha256:` and the hash of the public key.
  key_id TEXT NOT NULL,
  public_key_pem TEXT NOT NULL,
  -- Sealed as secrets of the company are.
  private_key TEXT NOT NULL,
  created_at TEXT NOT NULL
);
