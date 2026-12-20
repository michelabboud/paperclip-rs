-- W3-24b: minimal connection_token_issuances substrate for the
-- tool-connection usage issuance series. Full token-broker
-- columns (agent/run/issue/project/scopes/token_hash/...) land
-- with W3-10 as additive migrations.
CREATE TABLE connection_token_issuances (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL REFERENCES tool_connections (id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  outcome TEXT NOT NULL,
  path TEXT NOT NULL
);
CREATE INDEX connection_token_issuances_company_connection_created_idx
  ON connection_token_issuances (company_id, connection_id, created_at);
