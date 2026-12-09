-- Issue question deliveries (Phase 8 contract section 4.4, S2):
-- one row per answered `ask_user_questions` interaction, inserted
-- in the claim transaction. Persistence only this phase; the
-- delivery consumer is deferred (contract section 10).

CREATE TABLE IF NOT EXISTS issue_question_deliveries (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  interaction_id TEXT NOT NULL REFERENCES issue_thread_interactions (id) ON DELETE CASCADE,
  answered_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  answered_by_user_id TEXT,
  result_json TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS issue_question_deliveries_interaction_idx
  ON issue_question_deliveries (company_id, issue_id, interaction_id, created_at, id);
