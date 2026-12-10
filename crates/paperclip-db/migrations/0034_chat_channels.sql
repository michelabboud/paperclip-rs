-- Chat channel endpoints + ingress records (Phase 12 lane R1
-- bounded core, migration 0034): mirrors upstream
-- `chat_endpoints` / `chat_conversations` / `chat_deliveries` /
-- `chat_message_links` (packages/db/src/schema/chat_channels.ts)
-- TEXT-style. Deliberate bounded divergences:
-- - `connection_id` is a generated value with no FK: the Rust
--   store has no `tool_connections` table (upstream FK target);
--   endpoint-to-connection rows stay deferred substrate.
-- - `signing_secret_id` / `webhook_secret_id` reference
--   `company_secrets` (house secret rows) instead of upstream
--   connection credential refs; `installation_id` is the bound
--   GitHub App installation (upstream credential, carried as a
--   plain column in the bounded core).
-- - `setup_step` + `webhook_verified_at` project the upstream
--   `setup` JSONB fields the bounded core reads.
-- - Deferred tables (resources, principals, identity links,
--   publications, actions, leases, SDK state) are NOT created;
--   outbound publication creation answers deferred-loud 422.

CREATE TABLE IF NOT EXISTS chat_endpoints (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL,
  provider TEXT NOT NULL CHECK (provider IN ('slack', 'github', 'discord', 'microsoft-teams', 'telegram', 'speko', 'agentmail', 'imessage-photon')),
  public_id TEXT NOT NULL UNIQUE,
  name TEXT,
  assigned_agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE RESTRICT,
  sponsor_user_id TEXT,
  status TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'verifying', 'active', 'paused', 'attention', 'revoked', 'archived')),
  deployment_mode TEXT NOT NULL DEFAULT 'direct' CHECK (deployment_mode IN ('direct', 'relay')),
  publication_mode TEXT NOT NULL DEFAULT 'automatic' CHECK (publication_mode IN ('automatic', 'explicit')),
  external_execution_policy TEXT NOT NULL DEFAULT 'restricted' CHECK (external_execution_policy IN ('restricted', 'agent')),
  provider_account_id TEXT,
  bot_external_id TEXT,
  bot_username TEXT,
  bot_display_name TEXT,
  installation_id TEXT,
  signing_secret_id TEXT REFERENCES company_secrets (id) ON DELETE SET NULL,
  webhook_secret_id TEXT REFERENCES company_secrets (id) ON DELETE SET NULL,
  allow_direct_messages INTEGER NOT NULL DEFAULT 1,
  require_at_mention INTEGER NOT NULL DEFAULT 0,
  allow_group_chats INTEGER NOT NULL DEFAULT 0,
  allow_unlinked_people INTEGER NOT NULL DEFAULT 1,
  concurrency_policy TEXT NOT NULL DEFAULT 'queue' CHECK (concurrency_policy IN ('burst', 'queue', 'debounce', 'drop', 'concurrent')),
  communication_instructions TEXT NOT NULL DEFAULT '',
  execution_defaults TEXT,
  capabilities TEXT NOT NULL,
  setup_step TEXT NOT NULL DEFAULT 'provider_setup',
  webhook_verified_at TEXT,
  health_message TEXT,
  last_error TEXT,
  last_event_at TEXT,
  last_publication_at TEXT,
  activated_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id)
);
CREATE INDEX IF NOT EXISTS chat_endpoints_company_idx
  ON chat_endpoints (company_id);
CREATE INDEX IF NOT EXISTS chat_endpoints_status_idx
  ON chat_endpoints (company_id, status);
CREATE INDEX IF NOT EXISTS chat_endpoints_agent_idx
  ON chat_endpoints (company_id, assigned_agent_id);

CREATE TABLE IF NOT EXISTS chat_conversations (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id),
  external_conversation_id TEXT NOT NULL,
  external_thread_id TEXT NOT NULL DEFAULT '',
  session_generation INTEGER NOT NULL DEFAULT 1,
  external_label TEXT NOT NULL DEFAULT '',
  provider_url TEXT,
  is_direct_message INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'waiting', 'completed', 'unavailable', 'endpoint_removed')),
  last_activity_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id),
  UNIQUE (endpoint_id, external_conversation_id, external_thread_id, session_generation)
);
CREATE INDEX IF NOT EXISTS chat_conversations_issue_idx
  ON chat_conversations (company_id, issue_id);

CREATE TABLE IF NOT EXISTS chat_deliveries (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  conversation_id TEXT REFERENCES chat_conversations (id) ON DELETE SET NULL,
  provider_event_id TEXT NOT NULL,
  deduplication_key TEXT NOT NULL,
  event_kind TEXT NOT NULL,
  normalized_event TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'received' CHECK (state IN ('received', 'filtered', 'processing', 'processed', 'retry', 'failed')),
  attempts INTEGER NOT NULL DEFAULT 0,
  redacted_error TEXT,
  next_attempt_at TEXT,
  received_at TEXT NOT NULL,
  processed_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id),
  UNIQUE (endpoint_id, provider_event_id),
  UNIQUE (endpoint_id, deduplication_key)
);
CREATE INDEX IF NOT EXISTS chat_deliveries_work_idx
  ON chat_deliveries (state, next_attempt_at);

CREATE TABLE IF NOT EXISTS chat_message_links (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  conversation_id TEXT NOT NULL REFERENCES chat_conversations (id) ON DELETE CASCADE,
  delivery_id TEXT REFERENCES chat_deliveries (id) ON DELETE SET NULL,
  comment_id TEXT REFERENCES issue_comments (id) ON DELETE SET NULL,
  provider_message_id TEXT NOT NULL,
  direction TEXT NOT NULL CHECK (direction IN ('inbound', 'outbound')),
  created_at TEXT NOT NULL,
  UNIQUE (endpoint_id, conversation_id, provider_message_id)
);
CREATE INDEX IF NOT EXISTS chat_message_links_comment_idx
  ON chat_message_links (company_id, comment_id);
