-- W3-10: full broker columns on connection_token_issuances
-- (deferred by the 0089 header). All additive/nullable so the
-- W3-24b usage reader keeps working unchanged. token_hash holds
-- ONLY the sha256 hex of the minted child token — never plaintext
-- (TS token-broker/issuance.ts parity).
ALTER TABLE connection_token_issuances ADD COLUMN application_id TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN agent_id TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN run_id TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN issue_id TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN project_id TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN responsible_user_id TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN requested_scope TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN issued_scope TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN ttl_seconds INTEGER;
ALTER TABLE connection_token_issuances ADD COLUMN expires_at TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN token_hash TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN error_code TEXT;
ALTER TABLE connection_token_issuances ADD COLUMN metadata TEXT;
CREATE INDEX IF NOT EXISTS connection_token_issuances_broker_idx
    ON connection_token_issuances(company_id, connection_id, agent_id, outcome, created_at);
