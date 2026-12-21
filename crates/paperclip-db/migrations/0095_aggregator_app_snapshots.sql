-- W3-15: aggregator (Arcade) app snapshots + sync leases.
-- Mirrors TS packages/db/src/schema/tool_connection_app_snapshots.ts and
-- tool_connection_app_syncs.ts. Snapshots unique per (company, connection,
-- user, toolkit) with credential_key overwritten on upsert; syncs unique
-- per (company, connection, user, credential_key). Composite FK to
-- tool_connections(company_id, id) cascades with the connection.

CREATE TABLE tool_connection_app_snapshots (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL,
  user_id TEXT NOT NULL,
  credential_key TEXT NOT NULL,
  toolkit TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('connected', 'not_connected')),
  accounts TEXT NOT NULL DEFAULT '[]',
  checked_at TEXT NOT NULL,
  error_at TEXT,
  UNIQUE (company_id, connection_id, user_id, toolkit),
  FOREIGN KEY (company_id, connection_id)
    REFERENCES tool_connections (company_id, id) ON DELETE CASCADE
);

CREATE TABLE tool_connection_app_syncs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL,
  user_id TEXT NOT NULL,
  credential_key TEXT NOT NULL,
  lease_id TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('syncing', 'ready', 'error', 'unsupported')),
  checked INTEGER NOT NULL DEFAULT 0,
  total INTEGER NOT NULL DEFAULT 0,
  failed INTEGER NOT NULL DEFAULT 0,
  last_completed_at TEXT,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, connection_id, user_id, credential_key),
  FOREIGN KEY (company_id, connection_id)
    REFERENCES tool_connections (company_id, id) ON DELETE CASCADE
);
