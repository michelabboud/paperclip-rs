-- Company secret proposals (Phase 17 contract Y2, migration
-- 0043): mirrors upstream `company_secret_proposals`
-- (`packages/db/src/schema/company_secret_proposals.ts`)
-- TEXT-adapted to house style. `value_ciphertext` is the
-- provider envelope string (house TEXT adaptation of upstream
-- jsonb); the ancestor snapshots are JSON-array TEXT. The
-- shape CHECK mirrors upstream: a secret proposal carries a
-- name + key and no binding reference; a binding proposal
-- carries exactly one of secret_id / secret_proposal_id plus
-- an agent target and a config path. Deleting a referenced
-- secret cascades its binding proposals (secret_id FK);
-- deleting a prerequisite secret proposal cascades its
-- dependents (self-FK).

CREATE TABLE IF NOT EXISTS company_secret_proposals (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN ('secret', 'binding')),
  status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'approved', 'rejected', 'withdrawn', 'expired')),
  proposed_name TEXT,
  proposed_key TEXT,
  proposed_description TEXT,
  justification TEXT NOT NULL,
  value_ciphertext TEXT,
  value_fingerprint_sha256 TEXT,
  value_length INTEGER,
  secret_id TEXT REFERENCES company_secrets (id) ON DELETE CASCADE,
  secret_proposal_id TEXT REFERENCES company_secret_proposals (id) ON DELETE CASCADE,
  target_type TEXT,
  target_id TEXT REFERENCES agents (id) ON DELETE CASCADE,
  config_path TEXT,
  projection_class TEXT NOT NULL DEFAULT 'unclassified' CHECK (projection_class = 'unclassified'),
  binding_target_policy_snapshot TEXT,
  proposer_ancestor_ids_snapshot TEXT,
  target_ancestor_ids_snapshot TEXT,
  proposed_by_agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  origin_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  origin_run_id TEXT NOT NULL REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  interaction_id TEXT REFERENCES issue_thread_interactions (id) ON DELETE SET NULL,
  resolved_by_user_id TEXT,
  resolved_at TEXT,
  resolution_reason TEXT,
  created_secret_id TEXT REFERENCES company_secrets (id) ON DELETE SET NULL,
  applied_binding_config_path TEXT,
  ciphertext_scrubbed_at TEXT,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CHECK (
    (kind = 'secret'
      AND proposed_name IS NOT NULL
      AND proposed_key IS NOT NULL
      AND secret_id IS NULL
      AND secret_proposal_id IS NULL
      AND target_type IS NULL
      AND target_id IS NULL
      AND config_path IS NULL)
    OR (kind = 'binding'
      AND ((secret_id IS NOT NULL) + (secret_proposal_id IS NOT NULL)) = 1
      AND target_type = 'agent'
      AND target_id IS NOT NULL
      AND config_path IS NOT NULL)
  )
);
CREATE INDEX IF NOT EXISTS company_secret_proposals_company_status_idx
  ON company_secret_proposals (company_id, status);
CREATE INDEX IF NOT EXISTS company_secret_proposals_proposer_status_idx
  ON company_secret_proposals (proposed_by_agent_id, status);
CREATE INDEX IF NOT EXISTS company_secret_proposals_expiry_idx
  ON company_secret_proposals (status, expires_at);
CREATE INDEX IF NOT EXISTS company_secret_proposals_secret_proposal_idx
  ON company_secret_proposals (secret_proposal_id);
CREATE INDEX IF NOT EXISTS company_secret_proposals_interaction_idx
  ON company_secret_proposals (interaction_id);
