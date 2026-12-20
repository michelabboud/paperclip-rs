-- W3-22: tool gateway sessions, invocations, action requests
-- (+ deliveries outbox), tool call events (TS final shapes:
-- packages/db/src/schema/tool_access.ts:703-737 sessions,
-- :763-824 invocations, :1055-1093 action requests, :1095-1150
-- call events; tool_action_deliveries in
-- schema/tool_action_deliveries.ts). House TEXT style. All
-- vocabularies are TS text over constants.ts arrays (no DB
-- enums/checks upstream). tool_call_events.runtime_slot_id
-- ships WITHOUT its FK (tool_runtime_slots is W3-26).
CREATE TABLE tool_gateway_sessions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  run_id TEXT NOT NULL REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  gateway_id TEXT REFERENCES tool_mcp_gateways (id) ON DELETE SET NULL,
  gateway_token_id TEXT REFERENCES tool_mcp_gateway_tokens (id) ON DELETE SET NULL,
  gateway_public_id TEXT,
  client_subject_type TEXT,
  client_subject_id TEXT,
  client_name TEXT,
  mcp_session_id TEXT,
  correlation_id TEXT,
  created_by_user_id TEXT,
  token_hash TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  last_used_at TEXT,
  revoked_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX tool_gateway_sessions_token_hash_uq
  ON tool_gateway_sessions (token_hash);
CREATE INDEX tool_gateway_sessions_company_agent_idx
  ON tool_gateway_sessions (company_id, agent_id);
CREATE INDEX tool_gateway_sessions_company_expires_idx
  ON tool_gateway_sessions (company_id, expires_at);
CREATE INDEX tool_gateway_sessions_expiry_idx
  ON tool_gateway_sessions (expires_at);
CREATE INDEX tool_gateway_sessions_run_idx
  ON tool_gateway_sessions (company_id, run_id);
CREATE INDEX tool_gateway_sessions_issue_idx
  ON tool_gateway_sessions (company_id, issue_id);
CREATE INDEX tool_gateway_sessions_gateway_idx
  ON tool_gateway_sessions (company_id, gateway_id);

CREATE TABLE tool_invocations (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  idempotency_key TEXT,
  actor_type TEXT NOT NULL DEFAULT 'system',
  actor_id TEXT,
  agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  execution_run_id TEXT,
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
  catalog_version_hash TEXT,
  catalog_schema_hash TEXT,
  provider_type TEXT,
  application_key TEXT,
  upstream_tool_name TEXT,
  risk_level TEXT,
  tool_name TEXT NOT NULL,
  arguments_hash TEXT,
  arguments_summary TEXT,
  policy_decision TEXT,
  matched_policy_ids TEXT NOT NULL DEFAULT '[]',
  policy_explanation TEXT,
  credential_scope_summary TEXT,
  header_policy_summary TEXT,
  approval_state TEXT NOT NULL DEFAULT 'not_required',
  status TEXT NOT NULL DEFAULT 'pending',
  upstream_request_id TEXT,
  result_hash TEXT,
  result_summary TEXT,
  result_size_bytes INTEGER,
  result_artifact_id TEXT,
  error_code TEXT,
  error_message TEXT,
  started_at TEXT,
  completed_at TEXT,
  progress TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_invocations_company_created_idx
  ON tool_invocations (company_id, created_at);
CREATE INDEX tool_invocations_run_idx
  ON tool_invocations (company_id, run_id);
CREATE INDEX tool_invocations_issue_idx
  ON tool_invocations (company_id, issue_id);
CREATE INDEX tool_invocations_gateway_idx
  ON tool_invocations (company_id, gateway_id);
CREATE INDEX tool_invocations_connection_error_idx
  ON tool_invocations (connection_id, created_at)
  WHERE error_message IS NOT NULL;
CREATE UNIQUE INDEX tool_invocations_company_idempotency_uq
  ON tool_invocations (company_id, idempotency_key);

CREATE TABLE tool_action_requests (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  invocation_id TEXT NOT NULL REFERENCES tool_invocations (id) ON DELETE CASCADE,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  interaction_id TEXT REFERENCES issue_thread_interactions (id) ON DELETE SET NULL,
  approval_id TEXT REFERENCES approvals (id) ON DELETE SET NULL,
  status TEXT NOT NULL DEFAULT 'pending',
  canonical_arguments_hash TEXT NOT NULL,
  canonical_arguments_summary TEXT NOT NULL,
  signed_arguments TEXT,
  preview_markdown TEXT,
  requested_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  requested_by_user_id TEXT,
  resolved_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  resolved_by_user_id TEXT,
  decided_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  decided_by_user_id TEXT,
  decided_at TEXT,
  expires_at TEXT,
  resolved_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX tool_action_requests_company_status_idx
  ON tool_action_requests (company_id, status);
CREATE INDEX tool_action_requests_pending_expiry_idx
  ON tool_action_requests (expires_at, id)
  WHERE status = 'pending';
CREATE INDEX tool_action_requests_company_pending_expiry_idx
  ON tool_action_requests (company_id, expires_at)
  WHERE status = 'pending';
CREATE INDEX tool_action_requests_executing_deadline_idx
  ON tool_action_requests (updated_at, id)
  WHERE status = 'executing';
CREATE INDEX tool_action_requests_approved_idx
  ON tool_action_requests (id)
  WHERE status = 'approved';
CREATE INDEX tool_action_requests_invocation_idx
  ON tool_action_requests (invocation_id);
CREATE INDEX tool_action_requests_company_interaction_idx
  ON tool_action_requests (company_id, interaction_id);
CREATE INDEX tool_action_requests_issue_idx
  ON tool_action_requests (company_id, issue_id);

CREATE TABLE tool_action_deliveries (
  action_request_id TEXT PRIMARY KEY
    REFERENCES tool_action_requests (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  interaction_id TEXT NOT NULL
    REFERENCES issue_thread_interactions (id) ON DELETE CASCADE,
  delivered_at TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX tool_action_deliveries_pending_idx
  ON tool_action_deliveries (delivered_at, created_at);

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
  runtime_slot_id TEXT,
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
