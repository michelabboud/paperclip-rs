-- W3-28 public MCP assistant OAuth (personal mode).
-- TS schema/public_mcp.ts (migrations 0301/0303/0304/0317/0319/0440),
-- personal subset only: metadata admissions, client mirror state/changes,
-- mutation receipts, event subscriptions/deliveries and file tickets are
-- deferred (W3-28b/c). Token/code/device secrets are stored ONLY as
-- unsalted SHA-256 hex digests (TS hashMcpSecret parity); plaintext is
-- returned once at issuance and never persisted. revocation_index_receipt
-- is carried for shape parity but never written (cloud revocation-index
-- sync deferred). purpose/kind/status vocabularies are TS constants
-- (no DB CHECK beyond ingress_owner, mirroring TS).

CREATE TABLE mcp_oauth_clients (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  registration_source_hash TEXT,
  redirect_uris TEXT NOT NULL,
  grant_types TEXT NOT NULL DEFAULT '["authorization_code","refresh_token"]',
  created_at TEXT NOT NULL
);

CREATE TABLE mcp_oauth_grants (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL REFERENCES "user" (id) ON DELETE CASCADE,
  client_id TEXT NOT NULL REFERENCES mcp_oauth_clients (id) ON DELETE CASCADE,
  resource TEXT NOT NULL,
  purpose TEXT NOT NULL DEFAULT 'personal',
  agent_id TEXT REFERENCES agents (id) ON DELETE CASCADE,
  scopes TEXT NOT NULL,
  revoked_at TEXT,
  revocation_revision INTEGER NOT NULL DEFAULT 0,
  revocation_index_receipt TEXT,
  created_at TEXT NOT NULL
);

CREATE INDEX mcp_oauth_grants_user_company_idx
  ON mcp_oauth_grants (user_id, company_id);

CREATE TABLE mcp_oauth_requests (
  id TEXT PRIMARY KEY,
  client_id TEXT NOT NULL REFERENCES mcp_oauth_clients (id) ON DELETE CASCADE,
  redirect_uri TEXT NOT NULL,
  resource TEXT NOT NULL,
  scopes TEXT NOT NULL,
  state TEXT,
  challenge TEXT NOT NULL,
  requested_company_id TEXT,
  grant_id TEXT REFERENCES mcp_oauth_grants (id) ON DELETE CASCADE,
  code_hash TEXT,
  decided_at TEXT,
  consumed_at TEXT,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE UNIQUE INDEX mcp_oauth_requests_code_uq
  ON mcp_oauth_requests (code_hash);

CREATE INDEX mcp_oauth_requests_expiry_idx
  ON mcp_oauth_requests (expires_at);

CREATE TABLE mcp_oauth_tokens (
  id TEXT PRIMARY KEY,
  grant_id TEXT NOT NULL REFERENCES mcp_oauth_grants (id) ON DELETE CASCADE,
  token_hash TEXT NOT NULL,
  kind TEXT NOT NULL,
  used_at TEXT,
  revocation_revision INTEGER NOT NULL DEFAULT 0,
  expires_at TEXT,
  created_at TEXT NOT NULL
);

CREATE UNIQUE INDEX mcp_oauth_tokens_hash_uq
  ON mcp_oauth_tokens (token_hash);

CREATE INDEX mcp_oauth_tokens_grant_idx
  ON mcp_oauth_tokens (grant_id);

CREATE INDEX mcp_oauth_tokens_revocation_revision_idx
  ON mcp_oauth_tokens (grant_id, revocation_revision, id);

CREATE INDEX mcp_oauth_tokens_expiry_idx
  ON mcp_oauth_tokens (expires_at);

CREATE TABLE mcp_oauth_device_requests (
  id TEXT PRIMARY KEY,
  client_id TEXT NOT NULL REFERENCES mcp_oauth_clients (id) ON DELETE CASCADE,
  ingress_owner TEXT NOT NULL DEFAULT 'tenant'
    CHECK (ingress_owner IN ('tenant', 'cloud')),
  device_code_hash TEXT NOT NULL,
  user_code_hash TEXT NOT NULL,
  resource TEXT NOT NULL,
  scopes TEXT NOT NULL,
  requested_company_id TEXT,
  source_hash TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending',
  grant_id TEXT REFERENCES mcp_oauth_grants (id) ON DELETE CASCADE,
  interval_seconds INTEGER NOT NULL DEFAULT 5,
  next_poll_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE UNIQUE INDEX mcp_oauth_device_code_uq
  ON mcp_oauth_device_requests (device_code_hash);

CREATE UNIQUE INDEX mcp_oauth_user_code_uq
  ON mcp_oauth_device_requests (user_code_hash);

CREATE INDEX mcp_oauth_device_expiry_idx
  ON mcp_oauth_device_requests (expires_at);
