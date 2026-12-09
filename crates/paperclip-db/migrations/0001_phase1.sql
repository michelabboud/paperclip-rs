-- Phase-1 schema (23 tables + budget_incidents), portable SQL subset.
--
-- One DDL file serves SQLite (embedded dev) and Postgres (production):
-- ids are app-generated UUIDv7 TEXT, timestamps are RFC3339 UTC TEXT,
-- booleans are INTEGER 0/1, JSON payloads are TEXT validated by the app,
-- money is INTEGER in 10^-7-cent units (upstream numeric(24,7) precision,
-- exact on both engines, never float). Partial unique indexes (the
-- idempotency backbone upstream) exist on both engines.
--
-- Deliberate deviations from upstream Drizzle DDL: issues.checkout_run_id /
-- execution_run_id / claim_holder_agent_id carry no FK (circular with
-- heartbeat_runs.issue_id; the app enforces ownership, checkout stays a
-- conditional UPDATE). Single-assignee gains a real CHECK (upstream is
-- service-only). heartbeat_run_events.id is app UUID TEXT, not bigserial.
-- Wakeup idempotency deviation (documented): upstream fences per key
-- prefix with differing status sets; Phase 1 emits keys only for
-- manual/api/webhook sources and fences queued+claimed here.

CREATE TABLE IF NOT EXISTS "user" (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  email TEXT NOT NULL,
  email_verified INTEGER NOT NULL DEFAULT 0,
  image TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS companies (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  description TEXT,
  status TEXT NOT NULL DEFAULT 'active',
  pause_reason TEXT,
  paused_at TEXT,
  issue_prefix TEXT NOT NULL DEFAULT 'PAP',
  issue_counter INTEGER NOT NULL DEFAULT 0,
  budget_monthly_cents INTEGER NOT NULL DEFAULT 0,
  spend_month_utc TEXT,
  spent_sub_cents BIGINT NOT NULL DEFAULT 0,
  default_responsible_user_id TEXT,
  require_board_approval_for_new_agents INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS companies_issue_prefix_idx ON companies (issue_prefix);

CREATE TABLE IF NOT EXISTS company_memberships (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  principal_type TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'active',
  membership_role TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS company_memberships_company_principal_unique_idx
  ON company_memberships (company_id, principal_type, principal_id);
CREATE INDEX IF NOT EXISTS company_memberships_company_status_idx
  ON company_memberships (company_id, status);

CREATE TABLE IF NOT EXISTS agents (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  name TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'general',
  title TEXT,
  icon TEXT,
  status TEXT NOT NULL DEFAULT 'idle',
  lifecycle_state TEXT NOT NULL DEFAULT 'ready',
  reports_to TEXT REFERENCES agents (id),
  capabilities TEXT,
  adapter_type TEXT NOT NULL DEFAULT 'process',
  adapter_config TEXT NOT NULL DEFAULT '{}',
  runtime_config TEXT NOT NULL DEFAULT '{}',
  default_environment_id TEXT,
  budget_monthly_cents INTEGER NOT NULL DEFAULT 0,
  spend_month_utc TEXT,
  spent_sub_cents BIGINT NOT NULL DEFAULT 0,
  pause_reason TEXT,
  paused_at TEXT,
  error_reason TEXT,
  permissions TEXT NOT NULL DEFAULT '{}',
  last_heartbeat_at TEXT,
  metadata TEXT,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id)
);
CREATE INDEX IF NOT EXISTS agents_company_status_idx ON agents (company_id, status);
CREATE INDEX IF NOT EXISTS agents_company_reports_to_idx ON agents (company_id, reports_to);

CREATE TABLE IF NOT EXISTS goals (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  title TEXT NOT NULL,
  description TEXT,
  level TEXT NOT NULL DEFAULT 'task',
  status TEXT NOT NULL DEFAULT 'planned',
  parent_id TEXT REFERENCES goals (id),
  owner_agent_id TEXT REFERENCES agents (id),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS goals_company_idx ON goals (company_id);

CREATE TABLE IF NOT EXISTS projects (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  goal_id TEXT REFERENCES goals (id),
  name TEXT NOT NULL,
  description TEXT,
  visibility TEXT NOT NULL DEFAULT 'open' CHECK (visibility IN ('open', 'private')),
  status TEXT NOT NULL DEFAULT 'backlog',
  lead_agent_id TEXT REFERENCES agents (id),
  target_date TEXT,
  color TEXT,
  icon TEXT,
  env TEXT,
  archived_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id)
);
CREATE INDEX IF NOT EXISTS projects_company_idx ON projects (company_id);

CREATE TABLE IF NOT EXISTS project_goals (
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  goal_id TEXT NOT NULL REFERENCES goals (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (project_id, goal_id)
);
CREATE INDEX IF NOT EXISTS project_goals_company_idx ON project_goals (company_id);

CREATE TABLE IF NOT EXISTS project_workspaces (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  source_type TEXT NOT NULL DEFAULT 'local_path',
  cwd TEXT,
  repo_url TEXT,
  repo_ref TEXT,
  default_ref TEXT,
  visibility TEXT NOT NULL DEFAULT 'default',
  setup_command TEXT,
  cleanup_command TEXT,
  metadata TEXT,
  is_primary INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS project_workspaces_company_project_idx
  ON project_workspaces (company_id, project_id);

CREATE TABLE IF NOT EXISTS issues (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  project_id TEXT REFERENCES projects (id),
  goal_id TEXT REFERENCES goals (id),
  parent_id TEXT REFERENCES issues (id),
  visibility TEXT NOT NULL DEFAULT 'open' CHECK (visibility IN ('open', 'private')),
  scope TEXT NOT NULL DEFAULT 'board' CHECK (scope IN ('board', 'channel', 'agent', 'chat')),
  title TEXT NOT NULL,
  description TEXT,
  status TEXT NOT NULL DEFAULT 'backlog',
  work_mode TEXT NOT NULL DEFAULT 'standard',
  priority TEXT NOT NULL DEFAULT 'medium',
  assignee_agent_id TEXT REFERENCES agents (id),
  assignee_user_id TEXT,
  checkout_run_id TEXT,
  execution_run_id TEXT,
  execution_locked_at TEXT,
  claim_epoch BIGINT NOT NULL DEFAULT 0,
  claim_token_hash TEXT,
  claim_holder_agent_id TEXT,
  claim_holder_user_id TEXT,
  claim_leased_at TEXT,
  claim_lease_expires_at TEXT,
  claim_attempt_count INTEGER NOT NULL DEFAULT 0,
  issue_number INTEGER,
  identifier TEXT,
  origin_kind TEXT NOT NULL DEFAULT 'manual',
  origin_id TEXT,
  origin_run_id TEXT,
  origin_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  billing_code TEXT,
  origin_fingerprint TEXT NOT NULL DEFAULT 'default',
  responsible_user_id TEXT,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  project_workspace_id TEXT REFERENCES project_workspaces (id) ON DELETE SET NULL,
  started_at TEXT,
  completed_at TEXT,
  cancelled_at TEXT,
  hidden_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id),
  UNIQUE (identifier),
  CHECK (assignee_agent_id IS NULL OR assignee_user_id IS NULL),
  CHECK (claim_holder_agent_id IS NULL OR claim_holder_user_id IS NULL)
);
CREATE UNIQUE INDEX IF NOT EXISTS issues_open_routine_execution_uq
  ON issues (company_id, origin_kind, origin_id, origin_fingerprint)
  WHERE status IN ('backlog', 'todo', 'in_progress', 'in_review', 'blocked') AND execution_run_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS issues_company_status_idx ON issues (company_id, status);
CREATE INDEX IF NOT EXISTS issues_company_assignee_status_idx
  ON issues (company_id, assignee_agent_id, status);
CREATE INDEX IF NOT EXISTS issues_company_parent_idx ON issues (company_id, parent_id);
CREATE INDEX IF NOT EXISTS issues_company_project_idx ON issues (company_id, project_id);
CREATE INDEX IF NOT EXISTS issues_company_updated_idx ON issues (company_id, updated_at);

CREATE TABLE IF NOT EXISTS issue_relations (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  related_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  type TEXT NOT NULL,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS issue_relations_company_edge_uq
  ON issue_relations (company_id, issue_id, related_issue_id, type);

CREATE TABLE IF NOT EXISTS issue_comments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  author_agent_id TEXT REFERENCES agents (id),
  author_user_id TEXT,
  author_type TEXT,
  created_by_run_id TEXT,
  client_request_id TEXT,
  origin TEXT NOT NULL DEFAULT 'comment',
  body TEXT NOT NULL,
  presentation TEXT,
  metadata TEXT,
  deleted_at TEXT,
  deleted_by_type TEXT,
  deleted_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  deleted_by_user_id TEXT,
  deleted_by_run_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id)
);
CREATE UNIQUE INDEX IF NOT EXISTS issue_comments_client_request_uq
  ON issue_comments (issue_id, author_user_id, client_request_id);
CREATE UNIQUE INDEX IF NOT EXISTS issue_comments_agent_client_request_uq
  ON issue_comments (issue_id, author_agent_id, client_request_id);
CREATE INDEX IF NOT EXISTS issue_comments_company_issue_created_idx
  ON issue_comments (company_id, issue_id, created_at);

CREATE TABLE IF NOT EXISTS agent_wakeup_requests (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  agent_id TEXT NOT NULL REFERENCES agents (id),
  source TEXT NOT NULL,
  trigger_detail TEXT,
  reason TEXT,
  payload TEXT,
  status TEXT NOT NULL DEFAULT 'queued',
  coalesced_count INTEGER NOT NULL DEFAULT 0,
  requested_by_actor_type TEXT,
  requested_by_actor_id TEXT,
  idempotency_key TEXT,
  run_id TEXT,
  requested_at TEXT NOT NULL,
  claimed_at TEXT,
  finished_at TEXT,
  error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS agent_wakeup_requests_company_agent_status_idx
  ON agent_wakeup_requests (company_id, agent_id, status);
CREATE INDEX IF NOT EXISTS agent_wakeup_requests_company_requested_idx
  ON agent_wakeup_requests (company_id, requested_at);
CREATE UNIQUE INDEX IF NOT EXISTS agent_wakeup_requests_idempotency_uq
  ON agent_wakeup_requests (company_id, idempotency_key)
  WHERE idempotency_key IS NOT NULL AND status IN ('queued', 'claimed');

CREATE TABLE IF NOT EXISTS heartbeat_runs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  agent_id TEXT NOT NULL REFERENCES agents (id),
  scope_kind TEXT NOT NULL DEFAULT 'company' CHECK (scope_kind IN ('company', 'issue')),
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  invocation_source TEXT NOT NULL DEFAULT 'on_demand',
  trigger_detail TEXT,
  status TEXT NOT NULL DEFAULT 'queued',
  responsible_user_id TEXT,
  started_at TEXT,
  finished_at TEXT,
  error TEXT,
  wakeup_request_id TEXT REFERENCES agent_wakeup_requests (id),
  exit_code INTEGER,
  signal TEXT,
  cost_accounted_at TEXT,
  usage_json TEXT,
  result_json TEXT,
  session_id_before TEXT,
  session_id_after TEXT,
  stdout_excerpt TEXT,
  stderr_excerpt TEXT,
  error_code TEXT,
  external_run_id TEXT,
  retry_of_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  scheduled_retry_at TEXT,
  scheduled_retry_attempt INTEGER NOT NULL DEFAULT 0,
  scheduled_retry_reason TEXT,
  context_snapshot TEXT,
  cost_accounting_pending INTEGER NOT NULL DEFAULT 0,
  next_event_seq BIGINT NOT NULL DEFAULT 1,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CHECK ((scope_kind = 'company' AND issue_id IS NULL) OR scope_kind = 'issue')
);
CREATE INDEX IF NOT EXISTS heartbeat_runs_company_agent_status_idx
  ON heartbeat_runs (company_id, agent_id, status);
CREATE INDEX IF NOT EXISTS heartbeat_runs_company_status_created_idx
  ON heartbeat_runs (company_id, status, created_at);
CREATE INDEX IF NOT EXISTS heartbeat_runs_issue_idx ON heartbeat_runs (issue_id);

CREATE TABLE IF NOT EXISTS heartbeat_run_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  run_id TEXT NOT NULL REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents (id),
  seq BIGINT NOT NULL,
  event_type TEXT NOT NULL,
  stream TEXT,
  level TEXT,
  message TEXT,
  payload TEXT,
  created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS heartbeat_run_events_run_seq_uq
  ON heartbeat_run_events (run_id, seq);
CREATE INDEX IF NOT EXISTS heartbeat_run_events_company_run_idx
  ON heartbeat_run_events (company_id, run_id);

CREATE TABLE IF NOT EXISTS approvals (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  type TEXT NOT NULL,
  requested_by_agent_id TEXT REFERENCES agents (id),
  requested_by_user_id TEXT,
  status TEXT NOT NULL DEFAULT 'pending',
  payload TEXT NOT NULL DEFAULT '{}',
  decision_note TEXT,
  decided_by_user_id TEXT,
  decided_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS approvals_company_status_idx ON approvals (company_id, status, type);

CREATE TABLE IF NOT EXISTS activity_log (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  actor_type TEXT NOT NULL DEFAULT 'system',
  actor_id TEXT NOT NULL,
  action TEXT NOT NULL,
  entity_type TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  agent_id TEXT REFERENCES agents (id),
  run_id TEXT REFERENCES heartbeat_runs (id),
  responsible_user_id TEXT,
  details TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS activity_log_company_created_idx
  ON activity_log (company_id, created_at);
CREATE INDEX IF NOT EXISTS activity_log_company_entity_idx
  ON activity_log (company_id, entity_type, entity_id);

CREATE TABLE IF NOT EXISTS cost_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  agent_id TEXT REFERENCES agents (id),
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  project_id TEXT REFERENCES projects (id),
  heartbeat_run_id TEXT REFERENCES heartbeat_runs (id),
  goal_id TEXT REFERENCES goals (id) ON DELETE SET NULL,
  responsible_user_id TEXT,
  usage_kind TEXT NOT NULL DEFAULT 'agent',
  idempotency_key TEXT,
  receipt_hash TEXT,
  provider TEXT NOT NULL,
  biller TEXT NOT NULL DEFAULT 'unknown',
  billing_type TEXT NOT NULL DEFAULT 'unknown',
  cost_status TEXT NOT NULL DEFAULT 'reported',
  model TEXT NOT NULL,
  input_tokens INTEGER NOT NULL DEFAULT 0,
  cached_input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0,
  amount_sub_cents BIGINT NOT NULL,
  occurred_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  CHECK (usage_kind IN ('decision', 'fast_response', 'prompt_injection', 'responsibility_summary') OR (usage_kind = 'agent' AND agent_id IS NOT NULL)),
  CHECK (amount_sub_cents >= 0 AND input_tokens >= 0 AND cached_input_tokens >= 0 AND output_tokens >= 0)
);
CREATE UNIQUE INDEX IF NOT EXISTS cost_events_company_receipt_idx
  ON cost_events (company_id, idempotency_key);
CREATE INDEX IF NOT EXISTS cost_events_company_occurred_idx
  ON cost_events (company_id, occurred_at);
CREATE INDEX IF NOT EXISTS cost_events_company_agent_occurred_idx
  ON cost_events (company_id, agent_id, occurred_at);
CREATE INDEX IF NOT EXISTS cost_events_company_project_occurred_idx
  ON cost_events (company_id, project_id, occurred_at);

CREATE TABLE IF NOT EXISTS budget_policies (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  scope_type TEXT NOT NULL,
  scope_id TEXT NOT NULL,
  metric TEXT NOT NULL DEFAULT 'billed_cents',
  window_kind TEXT NOT NULL,
  amount_cents INTEGER NOT NULL DEFAULT 0,
  warn_percent INTEGER NOT NULL DEFAULT 80,
  hard_stop_enabled INTEGER NOT NULL DEFAULT 1,
  unpriced_usage_policy TEXT NOT NULL DEFAULT 'block',
  notify_enabled INTEGER NOT NULL DEFAULT 1,
  is_active INTEGER NOT NULL DEFAULT 1,
  enforcement_version INTEGER NOT NULL DEFAULT 0,
  created_by_user_id TEXT,
  updated_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CHECK (amount_cents >= 0)
);
CREATE UNIQUE INDEX IF NOT EXISTS budget_policies_company_scope_metric_unique_idx
  ON budget_policies (company_id, scope_type, scope_id, metric, window_kind);

CREATE TABLE IF NOT EXISTS budget_incidents (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  policy_id TEXT NOT NULL REFERENCES budget_policies (id),
  scope_type TEXT NOT NULL,
  scope_id TEXT NOT NULL,
  metric TEXT NOT NULL,
  window_kind TEXT NOT NULL,
  window_start TEXT NOT NULL,
  window_end TEXT NOT NULL,
  threshold_type TEXT NOT NULL,
  amount_limit INTEGER NOT NULL,
  amount_observed_sub_cents BIGINT NOT NULL,
  status TEXT NOT NULL DEFAULT 'open',
  approval_id TEXT REFERENCES approvals (id),
  resolved_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS budget_incidents_policy_window_threshold_idx
  ON budget_incidents (policy_id, window_start, threshold_type)
  WHERE status = 'open';
CREATE INDEX IF NOT EXISTS budget_incidents_company_status_idx
  ON budget_incidents (company_id, status);

CREATE TABLE IF NOT EXISTS routines (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT REFERENCES projects (id) ON DELETE CASCADE,
  goal_id TEXT REFERENCES goals (id) ON DELETE SET NULL,
  parent_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  title TEXT NOT NULL,
  description TEXT,
  assignee_agent_id TEXT REFERENCES agents (id),
  priority TEXT NOT NULL DEFAULT 'medium',
  status TEXT NOT NULL DEFAULT 'active',
  concurrency_policy TEXT NOT NULL DEFAULT 'coalesce_if_active',
  catch_up_policy TEXT NOT NULL DEFAULT 'skip_missed',
  activity_gate_policy TEXT NOT NULL DEFAULT 'always',
  activity_gate_scope TEXT NOT NULL DEFAULT 'company',
  origin_kind TEXT NOT NULL DEFAULT 'manual',
  origin_id TEXT,
  variables TEXT NOT NULL DEFAULT '[]',
  env TEXT,
  latest_revision_number INTEGER NOT NULL DEFAULT 1,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  responsible_user_id TEXT,
  updated_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  updated_by_user_id TEXT,
  last_triggered_at TEXT,
  last_enqueued_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS routines_company_status_idx ON routines (company_id, status);
CREATE INDEX IF NOT EXISTS routines_company_assignee_idx ON routines (company_id, assignee_agent_id);

CREATE TABLE IF NOT EXISTS routine_triggers (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  routine_id TEXT NOT NULL REFERENCES routines (id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  label TEXT,
  enabled INTEGER NOT NULL DEFAULT 1,
  archived INTEGER NOT NULL DEFAULT 0,
  cron_expression TEXT,
  timezone TEXT,
  next_run_at TEXT,
  last_fired_at TEXT,
  public_id TEXT,
  signing_mode TEXT,
  last_result TEXT,
  setup_pending INTEGER NOT NULL DEFAULT 0,
  secret_id TEXT,
  replay_window_sec INTEGER,
  last_rotated_at TEXT,
  last_webhook_delivery TEXT,
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  updated_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  updated_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS routine_triggers_public_id_uq
  ON routine_triggers (public_id);
CREATE INDEX IF NOT EXISTS routine_triggers_next_run_idx ON routine_triggers (next_run_at);
CREATE INDEX IF NOT EXISTS routine_triggers_company_routine_idx
  ON routine_triggers (company_id, routine_id);

CREATE TABLE IF NOT EXISTS routine_runs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  routine_id TEXT NOT NULL REFERENCES routines (id) ON DELETE CASCADE,
  trigger_id TEXT REFERENCES routine_triggers (id) ON DELETE SET NULL,
  source TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'received',
  triggered_at TEXT NOT NULL,
  responsible_user_id TEXT,
  idempotency_key TEXT,
  trigger_payload TEXT,
  linked_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  failure_reason TEXT,
  routine_revision_id TEXT,
  dispatch_fingerprint TEXT,
  coalesced_into_run_id TEXT,
  completed_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS routine_runs_company_routine_idx
  ON routine_runs (company_id, routine_id, created_at);
CREATE INDEX IF NOT EXISTS routine_runs_trigger_idempotency_idx
  ON routine_runs (trigger_id, idempotency_key);

CREATE TABLE IF NOT EXISTS agent_api_keys (
  id TEXT PRIMARY KEY,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id),
  name TEXT NOT NULL,
  key_hash TEXT NOT NULL,
  responsible_user_id TEXT NOT NULL,
  scope_config TEXT,
  expires_at TEXT,
  last_used_at TEXT,
  revoked_at TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS agent_api_keys_key_hash_idx ON agent_api_keys (key_hash);

CREATE TABLE IF NOT EXISTS board_api_keys (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL REFERENCES "user" (id) ON DELETE CASCADE,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  key_hash TEXT NOT NULL,
  scopes TEXT,
  last_used_at TEXT,
  revoked_at TEXT,
  expires_at TEXT,
  created_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS board_api_keys_key_hash_uq ON board_api_keys (key_hash);
