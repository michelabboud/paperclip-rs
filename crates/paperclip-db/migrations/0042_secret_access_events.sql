-- Secret access events (Phase 16 contract X2 pin 1,
-- migration 0042): mirrors upstream `secret_access_events`
-- (`packages/db/src/schema/secret_access_events.ts`)
-- TEXT-adapted. One row per recorded secret value-read
-- attempt (success or failure) at the pinned decrypt sites;
-- `created_at` is store-stamped (`fmt_time(now())`), house
-- TEXT pattern. Recorded divergence: `plugin_id` is plain
-- TEXT with no FK (upstream SET NULL to plugins; house
-- precedent `owner_plugin_id` on `company_secrets`). No
-- retention/pruning job (upstream has none); deleting a
-- secret cascades its events via the `secret_id` FK.

CREATE TABLE IF NOT EXISTS secret_access_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  secret_id TEXT REFERENCES company_secrets (id) ON DELETE CASCADE,
  user_secret_definition_id TEXT REFERENCES user_secret_definitions (id) ON DELETE SET NULL,
  secret_scope TEXT NOT NULL DEFAULT 'company',
  version INTEGER,
  provider TEXT NOT NULL,
  responsible_user_id TEXT,
  credential_owner_user_id TEXT,
  credential_subject_type TEXT,
  credential_subject_id TEXT,
  actor_type TEXT NOT NULL,
  actor_id TEXT,
  consumer_type TEXT NOT NULL,
  consumer_id TEXT NOT NULL,
  config_path TEXT,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  heartbeat_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  plugin_id TEXT,
  outcome TEXT NOT NULL,
  error_code TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS secret_access_events_company_created_idx
  ON secret_access_events (company_id, created_at);
CREATE INDEX IF NOT EXISTS secret_access_events_secret_created_idx
  ON secret_access_events (secret_id, created_at);
CREATE INDEX IF NOT EXISTS secret_access_events_user_definition_created_idx
  ON secret_access_events (user_secret_definition_id, created_at);
CREATE INDEX IF NOT EXISTS secret_access_events_company_credential_owner_idx
  ON secret_access_events (company_id, credential_owner_user_id, created_at);
CREATE INDEX IF NOT EXISTS secret_access_events_consumer_idx
  ON secret_access_events (company_id, consumer_type, consumer_id);
CREATE INDEX IF NOT EXISTS secret_access_events_run_idx
  ON secret_access_events (heartbeat_run_id);
