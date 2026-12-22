-- Run-identity step 2 (D20-D23): run_identity_contexts table + links,
-- mirror TS packages/db/src/schema/run_identity_contexts.ts (origin
-- migration 0240_pink_fantastic_four.sql). Immutable attribution
-- records: one row per identity revision per run. Only company_id
-- carries an FK (cascade); run_id / responsible / message / parent
-- are bare links so attribution survives run deletion (TS 0244
-- dropped the run FK). Link columns on runs and interactions are
-- bare too (service validates the company/run boundary). No
-- backfill and no writers yet: step 3 decides the person in the
-- enqueue/claim transactions. github stays TEXT until connection
-- handoffs land.

CREATE TABLE run_identity_contexts (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  run_id TEXT NOT NULL,
  revision INTEGER NOT NULL,
  responsible_user_id TEXT,
  message_id TEXT,
  parent_context_id TEXT,
  cause TEXT NOT NULL,
  correlation_id TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'accepted',
  accepted_at TEXT,
  github TEXT,
  created_at TEXT NOT NULL
);

CREATE UNIQUE INDEX run_identity_contexts_run_revision_idx
  ON run_identity_contexts (run_id, revision);
CREATE UNIQUE INDEX run_identity_contexts_run_correlation_idx
  ON run_identity_contexts (run_id, correlation_id);
CREATE INDEX run_identity_contexts_company_run_idx
  ON run_identity_contexts (company_id, run_id);

ALTER TABLE heartbeat_runs ADD COLUMN active_identity_context_id TEXT;
ALTER TABLE issue_thread_interactions ADD COLUMN source_identity_context_id TEXT;
