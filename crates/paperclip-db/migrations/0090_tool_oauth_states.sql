-- W3-01 (GitHub sign-in contract slices 1+2): OAuth attempt
-- states with hashed state + encrypted verifier (contract
-- divergence from upstream plaintext storage), plus nullable
-- expiry/lease columns on connection_grants (upstream keeps
-- them in provider_tenant JSON; columns make the W3-10 lease
-- a plain conditional update). House TEXT style (0057).
CREATE TABLE tool_oauth_states (
  state_hash TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL,
  code_verifier_enc TEXT NOT NULL,
  client_id TEXT NOT NULL,
  redirect_uri TEXT NOT NULL,
  credential_policy TEXT NOT NULL,
  created_by_user_id TEXT NOT NULL,
  session_id TEXT NOT NULL,
  subject_user_id TEXT,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  FOREIGN KEY (company_id, connection_id)
    REFERENCES tool_connections (company_id, id) ON DELETE CASCADE
);
CREATE INDEX tool_oauth_states_company_connection_idx
  ON tool_oauth_states (company_id, connection_id);
CREATE INDEX tool_oauth_states_company_starter_expiry_idx
  ON tool_oauth_states (company_id, created_by_user_id, expires_at);
CREATE INDEX tool_oauth_states_expiry_idx
  ON tool_oauth_states (expires_at);
ALTER TABLE connection_grants ADD COLUMN access_token_expires_at TEXT;
ALTER TABLE connection_grants ADD COLUMN refresh_token_expires_at TEXT;
ALTER TABLE connection_grants ADD COLUMN refreshed_at TEXT;
ALTER TABLE connection_grants ADD COLUMN refresh_lease_id TEXT;
ALTER TABLE connection_grants ADD COLUMN refresh_lease_expires_at TEXT;
