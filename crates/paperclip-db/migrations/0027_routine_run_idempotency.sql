-- Webhook delivery dedup backstop (Phase 10 contract section
-- S8.1): one run per (trigger, idempotency key). Stronger
-- than the upstream non-unique index (recorded); the
-- pre-existing routine_runs_trigger_idempotency_idx (0001)
-- stays for compatibility.

CREATE UNIQUE INDEX IF NOT EXISTS routine_runs_delivery_uq
  ON routine_runs (trigger_id, idempotency_key)
  WHERE idempotency_key IS NOT NULL AND trigger_id IS NOT NULL;
