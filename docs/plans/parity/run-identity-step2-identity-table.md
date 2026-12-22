# Run-identity step 2 — identity table (storage only)

Program: `docs/plans/2026-12-13-run-identity-plan.md` step 2 ("Store the
identity": new table linked from runs and interactions; who requested
each wake is kept). Step 1 (readers-only) is complete; this plan is
step 2 only. Deciding the person is step 3; routines/revisions step 4.

TS sources: `packages/db/src/schema/run_identity_contexts.ts` (+ origin
migration `0240_pink_fantastic_four.sql`, FK fix `0244`/`0245`),
`server/src/services/run-identity.ts` append/activate (:140-215),
`packages/db/src/schema/heartbeat_runs.ts:45-47`,
`packages/db/src/schema/issue_thread_interactions.ts:44-45`.

Scope: migration 0107 + registry + editable ledger pin + store ops +
db tests. NO production writers, NO reader/projection wiring in this
step (frozen D24/D27 below).

## Frozen decisions

- D20 Table freeze (TS-faithful): file
  `0107_run_identity_contexts.sql`; registry append after 0106;
  phase13 pin len 106->107 + versions[106]. Columns (house TEXT):
  id PK, company_id NOT NULL, run_id NOT NULL, revision INTEGER NOT
  NULL, responsible_user_id, message_id, parent_context_id,
  cause NOT NULL, correlation_id NOT NULL, status NOT NULL
  DEFAULT 'accepted', accepted_at, github TEXT, created_at NOT NULL.
  Indexes with TS names: UNIQUE(run_id,revision),
  UNIQUE(run_id,correlation_id), INDEX(company_id,run_id).
  ONLY FK: company_id -> companies ON DELETE CASCADE. run_id /
  responsible / message / parent are bare TEXT (attribution survives
  run deletion; TS dropped the run FK in 0244).
- D21 Links are bare columns, no FK/index (TS-faithful):
  `heartbeat_runs.active_identity_context_id`,
  `issue_thread_interactions.source_identity_context_id` (Rust 0011
  explicitly omitted the latter; this step adds it).
- D22 Who-requested-wake stays where TS keeps it: NO wake column on
  the identity row. `agent_wakeup_requests.requested_by_actor_*`
  (already written by the enqueue tx) reached via the existing
  `heartbeat_runs.wakeup_request_id` FK; the identity row carries
  responsible_user_id + cause + correlation_id.
- D23 cause/status are free TEXT, no CHECK (TS schema declares no
  enum/check); status DEFAULT 'accepted'.
- D24 NO production writers in step 2. TS appends accepted rows
  post-claim at run preparation (`run-identity.ts:218` "Called only
  for newly dispatched runs. Historical rows are never
  backfilled."); that decide-at-enqueue/claim behaviour is step 3
  (program plan:25). Step 2 ships table + ops only; prod table stays
  empty, `responsible_user_id` stays NULL, every step-1 reader
  behaviour is unchanged. No pending-at-enqueue rows (no TS
  equivalent; would invent cause/correlation vocab).
- D25 `github` column present as TEXT, no writers, no shape
  validation (connection handoffs excluded by program plan:54).
- D26 `issues.origin_identity_context_id` /
  `issues.continuation_identity_context_id` links DEFERRED to the
  step-3 plan (outside the program's "runs and interactions"
  wording; TS activate stamps continuation at resume, not enqueue).
- D27 Projections write-only in step 2: domain `HeartbeatRun` /
  `run_from`, `BrokerRunContext`, `RunContextRow`,
  `INTERACTION_SELECT_COLUMNS` unchanged. The activate op stamps the
  run row (responsible + active id) for step-3 use; step 3 wires
  projections when it calls it.
- D28 Pre-0107 queued runs claimed after upgrade: no rows, no
  backfill (TS :218). Whether step-3 claim creates their first row
  is a step-3 freeze.
- Append semantics freeze (mirror `run-identity.ts:153-176`):
  dedupe on (run_id, correlation_id) returns the existing row
  unchanged (no re-activation); revision = max(revision)+1 (or 1);
  accepted_at NULL iff status='pending' else now; a newly inserted
  'accepted' row activates in the same op. Activate stamps
  `heartbeat_runs.responsible_user_id` + `active_identity_context_id`
  scoped by (id, company_id); the TS milestone-notify side effect
  and issues.continuation stamp are step-3 concerns (no Rust twin /
  no column yet), recorded frozen-absent here.

## Open questions for step 3 (recorded, not decided here)

- Manual-wake capture: TS requires `payload.manualUserWake===true`
  AND actor_type='user' (`run-identity.ts:29-33`); Rust manual wake
  sends actor_type='board' and no manualUserWake marker, and the
  idempotency replay has no manual-wake exemption (TS `queue.ts`
  nulls the coalesce target for manual wakes).
- Routine person source (`routines.rs` fire passes actor None/None;
  `insert_routine_run` writes neither responsible nor revision).
- Retry/continue creator: `retry_of_run_id` exists but no prod
  writer; coalesced queued-comment replay returns the existing run.
- Checkout path bypasses the claim tx (`enqueue_and_checkout`
  flips queued->running in the enqueue tx); interaction wakes are
  post-commit enqueues; steering pending lifecycle.
- Interaction creation: derive `source_identity_context_id` from
  the forced actor run (agent) vs body `sourceRunId` (board);
  body-supplied identity ids never accepted (program plan:44).

## Steps

- S1 Migration 0107 + registry append + phase13 pin bump
  (len 107, versions[106]). Check:
  `cargo test -p paperclip-db --test phase13_store -- --test-threads=4`
- S2 Store ops in `crates/paperclip-db/src/lib.rs`:
  `RunIdentityContextRow`; `insert_run_identity_context`
  (D28-append semantics, one write tx); `get_run_identity_context`;
  `list_run_identity_contexts` (revision asc);
  `get_active_run_identity_context` (via run's active pointer);
  `activate_run_identity_context`; `set_interaction_source_identity`.
  Tests in `phase13_store.rs`: insert/dedupe/revision, pending vs
  accepted accepted_at + activation stamp, list order, active
  lookup, interaction stamp, company cascade, unknown-id NotFound.
  Check: same phase13 lane.

Close-out per step batch: scoped rustfmt, clippy db+server
`--all-targets -D warnings`, commit/push, dispatch CI. No new CI
lane needed (identity tests live in the existing phase13 db lane;
step 2 changes no server code). 8 stale 0074 ledger pins remain
ESCALATE/coordinator-owned (already mismatched at 0106, absent from
CI) — 0107 does not newly break them.

## Build record

- S1: migration 0107_run_identity_contexts.sql (table+2 links+3
  indexes, D20/D21) + registry append + phase13 pin (len 107,
  versions[106]). Check: phase13_store 12 passed.
- S2: RunIdentityContextRow + insert (dedupe/revision/pending/
  activate-in-op, D28 semantics)/get/list/get_active/activate/
  set_interaction_source_identity in paperclip-db lib.rs; 3 new
  phase13 tests (append+dedupe+revision+stamp, pending-no-activate
  +manual activate+NotFound legs, interaction stamp + cross-company
  scope). Check: phase13_store 15 passed (12+3). fmt/clippy
  db+server clean. No new CI lane (tests ride the phase13 db lane).
  Frozen-absent recorded: milestone notify, issues.continuation,
  github writers, projections wiring (D25-D28).
