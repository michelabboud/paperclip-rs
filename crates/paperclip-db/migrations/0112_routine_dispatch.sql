-- P10 S5a: the tasks of routines that changed last, for bringing their
-- runs in line (`settle_routine_runs`).
CREATE INDEX issues_routine_updated_idx ON issues (updated_at)
  WHERE origin_kind = 'routine_execution';

-- A key is one run's for each way of starting it, as it is looked up.
DROP INDEX routine_runs_delivery_uq;
CREATE UNIQUE INDEX routine_runs_delivery_uq
  ON routine_runs (trigger_id, source, idempotency_key)
  WHERE idempotency_key IS NOT NULL AND trigger_id IS NOT NULL;
