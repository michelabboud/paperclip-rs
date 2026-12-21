-- W3-26: tool runtime slots, runtime metric counters, and the
-- tool_call_events.runtime_slot_id FK. Mirrors TS schema
-- toolRuntimeSlots / toolRuntimeMetricCounters
-- (packages/db/src/schema/tool_access.ts:633-675,1216-1232) and
-- migrations 0148/0149. No CHECKs on slots (TS vocabularies are
-- constants); counters keep the TS count>=0 check. The FK rebuild
-- follows the 0087 precedent; runtime_slot_id shipped FK-less in
-- 0088 (W3-22 Q1 pick: W3-26 adds the constraint).

CREATE TABLE tool_runtime_slots (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  application_id TEXT REFERENCES tool_applications (id) ON DELETE SET NULL,
  connection_id TEXT REFERENCES tool_connections (id) ON DELETE CASCADE,
  project_workspace_id TEXT REFERENCES project_workspaces (id) ON DELETE SET NULL,
  execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  owner_scope_type TEXT NOT NULL DEFAULT 'connection',
  owner_scope_id TEXT,
  runtime_kind TEXT NOT NULL DEFAULT 'local_stdio',
  slot_key TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'stopped',
  reuse_key TEXT,
  workspace_scope TEXT,
  credential_scope_hash TEXT,
  provider TEXT,
  provider_ref TEXT,
  process_id INTEGER,
  command_template_key TEXT,
  health_status TEXT NOT NULL DEFAULT 'unchecked',
  health_message TEXT,
  last_health_check_at TEXT,
  last_started_at TEXT,
  started_at TEXT,
  stopped_at TEXT,
  last_used_at TEXT,
  idle_expires_at TEXT,
  idle_deadline_at TEXT,
  last_error TEXT,
  metadata TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX tool_runtime_slots_company_idx
  ON tool_runtime_slots (company_id);
CREATE INDEX tool_runtime_slots_connection_idx
  ON tool_runtime_slots (connection_id);
CREATE INDEX tool_runtime_slots_execution_workspace_idx
  ON tool_runtime_slots (company_id, execution_workspace_id);
CREATE UNIQUE INDEX tool_runtime_slots_slot_key_uq
  ON tool_runtime_slots (company_id, slot_key);

CREATE TABLE tool_runtime_metric_counters (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  metric TEXT NOT NULL,
  bucket_start_at TEXT NOT NULL,
  count INTEGER NOT NULL DEFAULT 0 CHECK (count >= 0),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX tool_runtime_metric_counters_company_metric_idx
  ON tool_runtime_metric_counters (company_id, metric, bucket_start_at);
CREATE UNIQUE INDEX tool_runtime_metric_counters_bucket_uq
  ON tool_runtime_metric_counters (company_id, metric, bucket_start_at);

ALTER TABLE tool_call_events
  RENAME TO tool_call_events_old;
CREATE TABLE tool_call_events (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  event_type TEXT NOT NULL,
  actor_type TEXT NOT NULL DEFAULT 'system',
  actor_id TEXT,
  agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  gateway_id TEXT REFERENCES tool_mcp_gateways (id) ON DELETE SET NULL,
  gateway_token_id TEXT REFERENCES tool_mcp_gateway_tokens (id) ON DELETE SET NULL,
  gateway_public_id TEXT,
  client_subject_type TEXT,
  client_subject_id TEXT,
  client_name TEXT,
  mcp_session_id TEXT,
  correlation_id TEXT,
  application_id TEXT REFERENCES tool_applications (id) ON DELETE SET NULL,
  connection_id TEXT REFERENCES tool_connections (id) ON DELETE SET NULL,
  catalog_entry_id TEXT REFERENCES tool_catalog_entries (id) ON DELETE SET NULL,
  invocation_id TEXT REFERENCES tool_invocations (id) ON DELETE SET NULL,
  action_request_id TEXT REFERENCES tool_action_requests (id) ON DELETE SET NULL,
  runtime_slot_id TEXT REFERENCES tool_runtime_slots (id) ON DELETE SET NULL,
  tool_name TEXT,
  decision TEXT,
  matched_policy_ids TEXT NOT NULL DEFAULT '[]',
  reason_code TEXT,
  policy_explanation TEXT,
  credential_scope_summary TEXT,
  header_policy_summary TEXT,
  outcome TEXT NOT NULL DEFAULT 'pending',
  latency_ms INTEGER,
  arguments_summary TEXT,
  request_hash TEXT,
  request_summary TEXT,
  result_hash TEXT,
  result_summary TEXT,
  result_size_bytes INTEGER,
  redaction_plan TEXT,
  rate_limit_state TEXT,
  metadata TEXT,
  error_code TEXT,
  error_message TEXT,
  created_at TEXT NOT NULL
);
INSERT INTO tool_call_events
  (id, company_id, event_type, actor_type, actor_id, agent_id, run_id,
   issue_id, gateway_id, gateway_token_id, gateway_public_id,
   client_subject_type, client_subject_id, client_name, mcp_session_id,
   correlation_id, application_id, connection_id, catalog_entry_id,
   invocation_id, action_request_id, runtime_slot_id, tool_name, decision,
   matched_policy_ids, reason_code, policy_explanation,
   credential_scope_summary, header_policy_summary, outcome, latency_ms,
   arguments_summary, request_hash, request_summary, result_hash,
   result_summary, result_size_bytes, redaction_plan, rate_limit_state,
   metadata, error_code, error_message, created_at)
SELECT id, company_id, event_type, actor_type, actor_id, agent_id, run_id,
   issue_id, gateway_id, gateway_token_id, gateway_public_id,
   client_subject_type, client_subject_id, client_name, mcp_session_id,
   correlation_id, application_id, connection_id, catalog_entry_id,
   invocation_id, action_request_id, runtime_slot_id, tool_name, decision,
   matched_policy_ids, reason_code, policy_explanation,
   credential_scope_summary, header_policy_summary, outcome, latency_ms,
   arguments_summary, request_hash, request_summary, result_hash,
   result_summary, result_size_bytes, redaction_plan, rate_limit_state,
   metadata, error_code, error_message, created_at
  FROM tool_call_events_old;
DROP TABLE tool_call_events_old;
CREATE INDEX tool_call_events_company_created_idx
  ON tool_call_events (company_id, created_at);
CREATE INDEX tool_call_events_run_idx
  ON tool_call_events (company_id, run_id);
CREATE INDEX tool_call_events_issue_idx
  ON tool_call_events (company_id, issue_id);
CREATE INDEX tool_call_events_invocation_idx
  ON tool_call_events (invocation_id);
CREATE INDEX tool_call_events_gateway_idx
  ON tool_call_events (company_id, gateway_id);
CREATE INDEX tool_call_events_connection_error_idx
  ON tool_call_events (connection_id, created_at)
  WHERE error_message IS NOT NULL;
