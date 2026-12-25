-- What people decided about runs that say nothing (P19; TS
-- `heartbeat_run_watchdog_decisions`). Who decided stays also when that
-- person is gone.
CREATE TABLE IF NOT EXISTS heartbeat_run_watchdog_decisions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  run_id TEXT NOT NULL REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  decision TEXT NOT NULL
    CHECK (decision IN ('snooze', 'continue', 'dismissed_false_positive')),
  snoozed_until TEXT,
  reason TEXT,
  created_by_user_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  CHECK ((decision = 'dismissed_false_positive') = (snoozed_until IS NULL))
);
CREATE INDEX IF NOT EXISTS heartbeat_run_watchdog_decisions_run_idx
  ON heartbeat_run_watchdog_decisions (run_id, created_at);
CREATE INDEX IF NOT EXISTS heartbeat_run_watchdog_decisions_company_idx
  ON heartbeat_run_watchdog_decisions (company_id);
