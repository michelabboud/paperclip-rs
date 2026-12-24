-- W2-40 E6b: which run a service was started or kept for. When no run works
-- in its workspace any more, its stop policy says what becomes of it.
ALTER TABLE workspace_runtime_services
  ADD COLUMN used_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL;

CREATE INDEX workspace_runtime_services_run_idx
  ON workspace_runtime_services (used_by_run_id) WHERE used_by_run_id IS NOT NULL;
