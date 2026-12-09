-- Decisions bounded core (Phase 10 contract section S2.3):
-- bundles, decisions, target rows. NO
-- decision_effect_executions table this phase (effects
-- deferred loud). Running/open-expiry/continuation partial
-- indexes omitted bounded (workers deferred, recorded).

CREATE TABLE IF NOT EXISTS decision_bundles (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  title TEXT NOT NULL,
  summary TEXT NOT NULL,
  origin_agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  origin_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  origin_run_id TEXT NOT NULL REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS decision_bundles_company_created_at_idx
  ON decision_bundles (company_id, created_at);

CREATE TABLE IF NOT EXISTS decisions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  bundle_id TEXT REFERENCES decision_bundles (id) ON DELETE SET NULL,
  origin_agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  origin_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  origin_run_id TEXT NOT NULL REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  rule_key TEXT,
  title TEXT NOT NULL,
  body TEXT NOT NULL,
  options_json TEXT NOT NULL,
  inputs_json TEXT,
  status TEXT NOT NULL DEFAULT 'open',
  execution_status TEXT,
  chosen_option_id TEXT,
  input_values_json TEXT,
  decided_by_user_id TEXT,
  decided_at TEXT,
  expires_at TEXT NOT NULL,
  idempotency_key TEXT,
  signed_spec TEXT NOT NULL,
  target_snapshots_json TEXT NOT NULL,
  continuation_policy TEXT NOT NULL DEFAULT 'none',
  metadata_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS decisions_company_status_expires_at_idx
  ON decisions (company_id, status, expires_at);
CREATE INDEX IF NOT EXISTS decisions_bundle_idx
  ON decisions (bundle_id);
CREATE INDEX IF NOT EXISTS decisions_origin_issue_idx
  ON decisions (origin_issue_id);
CREATE UNIQUE INDEX IF NOT EXISTS decisions_company_idempotency_uq
  ON decisions (company_id, idempotency_key)
  WHERE idempotency_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS decision_target_issues (
  decision_id TEXT NOT NULL REFERENCES decisions (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  PRIMARY KEY (decision_id, issue_id)
);
CREATE INDEX IF NOT EXISTS decision_target_issues_issue_idx
  ON decision_target_issues (issue_id);
