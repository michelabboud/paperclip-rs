-- Chat foundation tables + delivery principal stamp (Phase 23
-- E1, migration 0047): TEXT-adapted mirrors of upstream
-- `chat_endpoint_resources` / `chat_external_principals` /
-- `chat_identity_links` (`packages/db/src/schema/chat_channels.ts`)
-- in house style (`0034`/`0046` precedent). Deliberate divergences:
-- - Composite tenant FKs `(company, endpoint)` / `(company,
--   principal)` are NOT ported (0034/0046 precedent): single-
--   column FKs plus `UNIQUE (company_id, id)` where upstream
--   carries it; tenancy is enforced by store-scoped predicates.
--   `chat_identity_links` carries no `UNIQUE (company_id, id)`
--   beyond the PK (upstream has none there).
-- - `provider_account_id` is NOT NULL: the store canonicalizes
--   an absent endpoint account to `"unknown"` at upsert
--   (upstream `ensurePrincipal` precedent).
-- - `chat_conversations.resource_id` is deliberately NOT added
--   (no writer this phase; E23-1). Resource rows arrive only via
--   the seeding store op — no provider reconciliation.

CREATE TABLE IF NOT EXISTS chat_endpoint_resources (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  type TEXT NOT NULL,
  provider_resource_id TEXT NOT NULL,
  parent_provider_resource_id TEXT,
  label TEXT NOT NULL,
  detail TEXT,
  provider_url TEXT,
  availability TEXT NOT NULL DEFAULT 'available' CHECK (availability IN ('available', 'unavailable', 'removed')),
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  execution_defaults TEXT,
  metadata TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (endpoint_id, type, provider_resource_id),
  UNIQUE (company_id, id)
);
CREATE INDEX IF NOT EXISTS chat_endpoint_resources_endpoint_idx
  ON chat_endpoint_resources (company_id, endpoint_id);

CREATE TABLE IF NOT EXISTS chat_external_principals (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  provider TEXT NOT NULL CHECK (provider IN ('slack', 'github', 'discord', 'microsoft-teams', 'telegram', 'speko', 'agentmail', 'imessage-photon')),
  provider_account_id TEXT NOT NULL,
  external_id TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'user' CHECK (kind IN ('user', 'bot', 'app', 'system')),
  display_name TEXT,
  handle TEXT,
  avatar_url TEXT,
  is_bot INTEGER NOT NULL DEFAULT 0 CHECK (is_bot IN (0, 1)),
  last_seen_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, provider, provider_account_id, external_id),
  UNIQUE (company_id, id)
);
CREATE INDEX IF NOT EXISTS chat_external_principals_company_idx
  ON chat_external_principals (company_id);

CREATE TABLE IF NOT EXISTS chat_identity_links (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  principal_id TEXT NOT NULL REFERENCES chat_external_principals (id) ON DELETE CASCADE,
  paperclip_user_id TEXT,
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'linked', 'revoked', 'expired')),
  confirmation_token_hash TEXT,
  expires_at TEXT,
  confirmed_at TEXT,
  revoked_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS chat_identity_links_user_idx
  ON chat_identity_links (company_id, paperclip_user_id);
CREATE UNIQUE INDEX IF NOT EXISTS chat_identity_links_endpoint_principal_uq
  ON chat_identity_links (endpoint_id, principal_id);

ALTER TABLE chat_deliveries ADD COLUMN principal_id TEXT REFERENCES chat_external_principals (id) ON DELETE SET NULL;
