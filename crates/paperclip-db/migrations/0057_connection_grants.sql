-- Phase 43 (contract E43-1/E43-2, migration 0057): the
-- B1 connection-grants substrate (`connection_grants` +
-- `connection_grant_members`), DDL recorded ready in the
-- Phase 42 contract section 8 and re-verified against
-- upstream `tool_access.ts:180-320` (opened). House TEXT
-- style (0052/0054/0056 precedents); membership in the
-- company is enforced by the composite FK to
-- `tool_connections(company_id, id)` (UNIQUE since
-- 0052/0054), exactly upstream. Timestamps are
-- app-stamped RFC3339 TEXT with no DEFAULT expression
-- (0056 precedent).
-- DEFERRED LOUD: `connection_grant_delegations` (its only
-- consumer is the B3 agent-run arm, E43-2/E43-12);
-- `external_credential` + the credential-source one-of
-- and `jsonb_array_length(credential_secret_refs)=0`
-- CHECKs (Vercel-only; 0054:8-11 deferral precedent --
-- the empty-refs gate belongs to the route layer when
-- the column lands); grant CRUD routes (tests seed via
-- raw INSERT). PG mirror sealed deferred (standing,
-- 0006-0056 precedent).
CREATE TABLE IF NOT EXISTS connection_grants (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('organization', 'user', 'agent')),
  subject_user_id TEXT,
  subject_agent_id TEXT REFERENCES agents (id) ON DELETE CASCADE,
  provider_tenant TEXT NOT NULL DEFAULT '{}',
  credential_secret_refs TEXT NOT NULL DEFAULT '[]',
  status TEXT NOT NULL DEFAULT 'active'
    CHECK (status IN ('active', 'revoked', 'expired', 'needs_reauthorization')),
  is_default INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0, 1)),
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  revoked_at TEXT,
  revoked_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  revoked_by_user_id TEXT,
  last_used_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CHECK ((kind = 'user' AND subject_user_id IS NOT NULL AND subject_agent_id IS NULL)
    OR (kind = 'agent' AND subject_agent_id IS NOT NULL AND subject_user_id IS NULL)
    OR (kind = 'organization' AND subject_user_id IS NULL AND subject_agent_id IS NULL)),
  CHECK (is_default = 0 OR kind = 'organization'),
  FOREIGN KEY (company_id, connection_id)
    REFERENCES tool_connections (company_id, id) ON DELETE CASCADE,
  UNIQUE (company_id, id),
  UNIQUE (connection_id, subject_user_id),
  UNIQUE (connection_id, subject_agent_id)
);
CREATE INDEX IF NOT EXISTS connection_grants_company_connection_idx
  ON connection_grants (company_id, connection_id);
CREATE INDEX IF NOT EXISTS connection_grants_company_subject_user_idx
  ON connection_grants (company_id, subject_user_id);
CREATE INDEX IF NOT EXISTS connection_grants_company_subject_agent_idx
  ON connection_grants (company_id, subject_agent_id);
CREATE UNIQUE INDEX IF NOT EXISTS connection_grants_default_org_idx
  ON connection_grants (connection_id)
  WHERE is_default = 1 AND kind = 'organization';
CREATE TABLE IF NOT EXISTS connection_grant_members (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  grant_id TEXT NOT NULL,
  subject_type TEXT NOT NULL CHECK (subject_type = 'user'),
  subject_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  FOREIGN KEY (company_id, grant_id)
    REFERENCES connection_grants (company_id, id) ON DELETE CASCADE,
  UNIQUE (grant_id, subject_type, subject_id)
);
CREATE INDEX IF NOT EXISTS connection_grant_members_subject_lookup_idx
  ON connection_grant_members (company_id, subject_type, subject_id);
