-- Run-identity step 1 (D5): agent_api_keys.responsible_user_id
-- becomes nullable, matching TS
-- packages/db/src/schema/agent_api_keys.ts:14 (no .notNull()).
-- The both-null claim path (agent approver + no requesting
-- user) must store NULL, like TS `approvedBy ??
-- requestingUserId ?? null`. Table rebuild (create-new / copy /
-- drop / rename, 0102 pattern); nothing references
-- agent_api_keys(id), so no child FK is disturbed.

CREATE TABLE agent_api_keys_new (
  id TEXT PRIMARY KEY,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id),
  name TEXT NOT NULL,
  key_hash TEXT NOT NULL,
  responsible_user_id TEXT,
  scope_config TEXT,
  expires_at TEXT,
  last_used_at TEXT,
  revoked_at TEXT,
  created_at TEXT NOT NULL
);

INSERT INTO agent_api_keys_new
  (id, agent_id, company_id, name, key_hash, responsible_user_id,
   scope_config, expires_at, last_used_at, revoked_at, created_at)
SELECT id, agent_id, company_id, name, key_hash, responsible_user_id,
       scope_config, expires_at, last_used_at, revoked_at, created_at
FROM agent_api_keys;

DROP TABLE agent_api_keys;

ALTER TABLE agent_api_keys_new RENAME TO agent_api_keys;

CREATE INDEX agent_api_keys_key_hash_idx ON agent_api_keys (key_hash);
