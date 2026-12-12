-- Phase 32 K1 (contract section 12 E32-1, migration 0052):
-- minimal tool_connections substrate for the credential-
-- bindings apply op. Upstream apply reads ONLY id,
-- companyId, credentialRefs, credentialSecretRefs from
-- the toolConnections row (connection-credential-
-- bindings.ts:6-112, opened), so 0052 carries exactly
-- those columns plus timestamps, house TEXT style.
-- DEFERRED LOUD: every other upstream column
-- (tool_access.ts:124-151: applicationId FK impossible —
-- no tool_applications table in Rust, and application_id
-- MUST NOT be added without its parent; name/uid/
-- transport/authKind/config/health/…), connection_grants,
-- tool_applications, connections CRUD/routes/runtime.
-- PG mirror sealed deferred (contract section 6 standing,
-- PG proof 0006-0052).
CREATE TABLE tool_connections (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  credential_refs TEXT NOT NULL DEFAULT '[]',
  credential_secret_refs TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id)
);
CREATE INDEX tool_connections_company_idx
  ON tool_connections (company_id);
