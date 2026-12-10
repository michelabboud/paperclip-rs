-- Access management bounded subset (Phase 12 contract S2,
-- migration 0035): invites, join requests, and principal
-- permission grants, mirroring upstream
-- `packages/db/src/schema/invites.ts` / `join_requests.ts` /
-- `principal_permission_grants.ts` TEXT-style. House deviations:
-- FK deletes cascade (0019/0034 style); jsonb payloads are TEXT
-- (`defaults_payload`, `scope`, `agent_defaults_payload`).
-- `board_api_keys.locked_profile` lands here (upstream
-- `board_api_keys.ts`); Rust `scopes` stays the flat TEXT list
-- owned by the auth lane (contract D12-5), the upstream
-- `{channels,actions}` jsonb shape is NOT adopted.
-- `user_one_admin_idx` (0005) is DROPPED for upstream
-- multi-admin parity (contract D12-1): `claim_first_admin`
-- keeps its count-guard CAS, so first-admin claiming is
-- unchanged with or without any admins present.

CREATE TABLE IF NOT EXISTS invites (
  id TEXT PRIMARY KEY,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  invite_type TEXT NOT NULL DEFAULT 'company_join',
  token_hash TEXT NOT NULL UNIQUE,
  allowed_join_types TEXT NOT NULL DEFAULT 'both',
  defaults_payload TEXT,
  expires_at TEXT NOT NULL,
  invited_by_user_id TEXT,
  revoked_at TEXT,
  accepted_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS invites_company_invite_state_idx
  ON invites (company_id, invite_type, revoked_at, expires_at);

CREATE TABLE IF NOT EXISTS join_requests (
  id TEXT PRIMARY KEY,
  invite_id TEXT NOT NULL REFERENCES invites (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  request_type TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending_approval',
  request_ip TEXT NOT NULL,
  requesting_user_id TEXT,
  request_email_snapshot TEXT,
  agent_name TEXT,
  adapter_type TEXT,
  capabilities TEXT,
  agent_defaults_payload TEXT,
  claim_secret_hash TEXT,
  claim_secret_expires_at TEXT,
  claim_secret_consumed_at TEXT,
  created_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  approved_by_user_id TEXT,
  approved_at TEXT,
  rejected_by_user_id TEXT,
  rejected_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (invite_id)
);
CREATE INDEX IF NOT EXISTS join_requests_pending_retention_idx
  ON join_requests (updated_at, id)
  WHERE status = 'pending_approval';
CREATE INDEX IF NOT EXISTS join_requests_company_status_type_created_idx
  ON join_requests (company_id, status, request_type, created_at);
CREATE UNIQUE INDEX IF NOT EXISTS join_requests_pending_human_user_uq
  ON join_requests (company_id, requesting_user_id)
  WHERE request_type = 'human' AND status = 'pending_approval' AND requesting_user_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS join_requests_pending_human_email_uq
  ON join_requests (company_id, lower(request_email_snapshot))
  WHERE request_type = 'human' AND status = 'pending_approval' AND request_email_snapshot IS NOT NULL;

CREATE TABLE IF NOT EXISTS principal_permission_grants (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  principal_type TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  permission_key TEXT NOT NULL,
  scope TEXT,
  granted_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, principal_type, principal_id, permission_key)
);
CREATE INDEX IF NOT EXISTS principal_permission_grants_company_permission_idx
  ON principal_permission_grants (company_id, permission_key);

ALTER TABLE board_api_keys ADD COLUMN locked_profile TEXT;

DROP INDEX IF EXISTS user_one_admin_idx;
