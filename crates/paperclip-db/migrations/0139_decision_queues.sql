-- What waits for a person, sorted into queues, put off, and laid aside
-- (W4-14, W4-15). Mirrors TS `schema/decision_queues.ts`. A source is named by
-- its kind and its id, as it can be one of eleven things.
CREATE TABLE decision_queues (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  title TEXT NOT NULL,
  description TEXT,
  created_by_type TEXT NOT NULL CHECK (created_by_type IN ('agent', 'user', 'system')),
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  retention_days INTEGER CHECK (retention_days IS NULL OR retention_days BETWEEN 1 AND 3650),
  seed_rules TEXT NOT NULL DEFAULT '[]',
  seed_rules_enabled INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, key)
);
CREATE INDEX decision_queues_company_updated_idx ON decision_queues (company_id, updated_at);

CREATE TABLE decision_queue_items (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  queue_id TEXT NOT NULL REFERENCES decision_queues (id) ON DELETE CASCADE,
  source_kind TEXT NOT NULL,
  source_id TEXT NOT NULL,
  added_by_type TEXT NOT NULL CHECK (added_by_type IN ('agent', 'user', 'system')),
  added_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  added_by_user_id TEXT,
  added_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  responsible_user_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (queue_id, source_kind, source_id)
);
CREATE INDEX decision_queue_items_company_source_idx
  ON decision_queue_items (company_id, source_kind, source_id);

CREATE TABLE decision_triage (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_kind TEXT NOT NULL,
  source_id TEXT NOT NULL,
  -- `today`, `this_week`, `whenever` or a day.
  decide_by TEXT,
  snoozed_until TEXT,
  set_by_type TEXT NOT NULL CHECK (set_by_type IN ('agent', 'user')),
  set_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  set_by_user_id TEXT,
  set_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  responsible_user_id TEXT,
  version INTEGER NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, source_kind, source_id)
);
CREATE INDEX decision_triage_company_decide_by_idx ON decision_triage (company_id, decide_by);

CREATE TABLE decision_triage_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  queue_id TEXT REFERENCES decision_queues (id) ON DELETE SET NULL,
  source_kind TEXT,
  source_id TEXT,
  action TEXT NOT NULL,
  actor_type TEXT NOT NULL CHECK (actor_type IN ('agent', 'user', 'system')),
  actor_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  actor_user_id TEXT,
  actor_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  responsible_user_id TEXT,
  details TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL
);
CREATE INDEX decision_triage_events_company_source_created_idx
  ON decision_triage_events (company_id, source_kind, source_id, created_at);
CREATE INDEX decision_triage_events_queue_created_idx
  ON decision_triage_events (queue_id, created_at);

CREATE TABLE decision_retention (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_kind TEXT NOT NULL,
  source_id TEXT NOT NULL,
  source_activity_at TEXT NOT NULL,
  keep INTEGER NOT NULL DEFAULT 0,
  archived_at TEXT,
  archived_reason TEXT,
  archived_by_type TEXT,
  archived_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  archived_by_user_id TEXT,
  archived_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  version INTEGER NOT NULL DEFAULT 1,
  -- How often it was laid aside.
  archive_version INTEGER NOT NULL DEFAULT 0,
  -- When somebody took it back. It stays for as long as something new.
  revived_at TEXT,
  -- The agent that asked, while it is not told yet that nobody answered and it
  -- was laid aside, and the task it asked on.
  tell_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  tell_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, source_kind, source_id),
  CHECK ((archived_at IS NULL) = (archived_by_type IS NULL))
);
CREATE INDEX decision_retention_company_archived_idx
  ON decision_retention (company_id, archived_at);
CREATE INDEX decision_retention_tell_idx
  ON decision_retention (company_id) WHERE tell_agent_id IS NOT NULL;
