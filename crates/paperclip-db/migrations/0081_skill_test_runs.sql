-- W3-34: skill test runs final TS shape (packages/db/src/schema/
-- company_skills.ts:295-341; TS migrations 0137 table + issues.
-- harness_kind / 0138 retention cols / 0139 template snapshot cols,
-- house TEXT style). RESTRICT FKs on version/agent/issue, UNIQUE
-- (company_id, issue_id), template_id TEXT with NO FK (holds the
-- built-in sentinel), NO status CHECK (TS parity; reads normalize
-- unknown statuses to 'queued').
--
-- LOUD DEFERRAL: the completion bridge is NOT wired in W3-34 —
-- checkout->running, issue-done->succeeded, heartbeat-finalize and
-- native-committer hooks, pinned-files delivery and skill_test JWT
-- scope are a named follow-up. Store ops exist and are tested;
-- woken runs execute but stay 'queued' until cancelled.
ALTER TABLE issues ADD COLUMN harness_kind TEXT;
CREATE INDEX issues_company_harness_kind_idx
  ON issues (company_id, harness_kind);
CREATE TABLE company_skill_test_runs (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  skill_id TEXT NOT NULL REFERENCES company_skills (id) ON DELETE CASCADE,
  input_id TEXT REFERENCES company_skill_test_inputs (id) ON DELETE SET NULL,
  input_snapshot TEXT NOT NULL,
  skill_version_id TEXT NOT NULL REFERENCES company_skill_versions (id) ON DELETE RESTRICT,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE RESTRICT,
  agent_config_snapshot TEXT NOT NULL DEFAULT '{}',
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE RESTRICT,
  template_id TEXT,
  template_name TEXT,
  template_body TEXT,
  rendered_template_body TEXT,
  harness_issue_description TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'queued',
  output_document_key TEXT NOT NULL DEFAULT 'output',
  output_snapshot TEXT NOT NULL DEFAULT '',
  error TEXT,
  deleted_at TEXT,
  superseded_at TEXT,
  harness_issue_expires_at TEXT,
  harness_issue_deleted_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX company_skill_test_runs_company_skill_created_idx
  ON company_skill_test_runs (company_id, skill_id, created_at);
CREATE UNIQUE INDEX company_skill_test_runs_company_issue_idx
  ON company_skill_test_runs (company_id, issue_id);
CREATE INDEX company_skill_test_runs_company_input_created_idx
  ON company_skill_test_runs (company_id, input_id, created_at);
CREATE INDEX company_skill_test_runs_company_status_idx
  ON company_skill_test_runs (company_id, status);
CREATE INDEX company_skill_test_runs_company_harness_expires_idx
  ON company_skill_test_runs (company_id, harness_issue_expires_at);
