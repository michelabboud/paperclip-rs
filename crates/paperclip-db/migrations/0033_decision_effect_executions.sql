-- Decision effect executions (Phase 11 contract S3, migration
-- 0033): mirrors upstream `decision_effect_executions`
-- (decisions.ts:100-121) TEXT-style. `target_issue_id` is
-- deliberately NOT FK-enforced: upstream inserts the execution
-- row before validating the target reference (decisions.ts
-- insert then `invalid_effect_reference` finish), and an FK
-- would abort the very failure row that records a deleted or
-- cross-company target. `result_json` is the house name for
-- upstream `result`. No created_at (upstream parity).

CREATE TABLE IF NOT EXISTS decision_effect_executions (
  id TEXT PRIMARY KEY,
  decision_id TEXT NOT NULL REFERENCES decisions (id) ON DELETE CASCADE,
  effect_index INTEGER NOT NULL,
  effect_type TEXT NOT NULL,
  target_issue_id TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'claimed'
    CHECK (status IN ('claimed', 'executed', 'failed', 'skipped')),
  result_json TEXT,
  error TEXT,
  activity_log_id TEXT REFERENCES activity_log (id) ON DELETE SET NULL,
  executed_at TEXT,
  UNIQUE (decision_id, effect_index)
);
CREATE INDEX IF NOT EXISTS decision_effect_executions_target_idx
  ON decision_effect_executions (target_issue_id);
