# Run-identity step 4 — routines keep their revision

Program: `docs/plans/2026-12-13-run-identity-plan.md` step 4 ("Keep
the revision a routine run started from, and use its person").
Steps 1-3 complete (step 3 froze the routine arm out, D32).

TS sources: `server/src/services/execution-environment-bindings.ts`
`getRoutineEnvForExecutionIssue` person chain (:74-79),
routine fire path (caller-read latestRevisionId, no re-read, fire
creates no revision), seed resolver routine arm position.

Scope: revision pick + routine_runs capture at fire + decide
routine arm. NO revision writers (P10 slice owns them; 0064 table
is read-only substrate here), NO snapshot-JSON person source (no
Rust writers exist to freeze one — revision row column replaces
it, D49).

## Frozen decisions

- D44 Revision pick at FIRE time: `latest_routine_revision_id`
  (new db op) = routine_revisions row with max revision_number
  for (company, routine), else NULL. TS caller-reads
  latestRevisionId with no re-read under lock; Rust fires read
  the routine row as a Value, so the pick is one indexed read at
  fire start, frozen onto the run row. Decide-time latest-pick is
  forbidden; fire creates no revision (TS).
- D45 routine_runs capture: `insert_routine_run` gains the picked
  revision id and writes `routine_revision_id` plus
  `responsible_user_id` = revision.responsible_user_id ??
  routines.responsible_user_id (read inside the op, company
  scoped). Both fire legs (no-assignee failed row, main row).
  Verbatim write (membership re-validated at decide, D42).
- D46 Arm position: BETWEEN existing-run (arm 5) and issue (arm 6)
  — TS seed order step 5 (critic-amended C2). At enqueue the
  existing arm is empty so routine wins (TS seed); at capture the
  seed value wins over routine (TS prep existing-wins). No phase
  flag needed. Program order (routine before issue) preserved.
- D47 Cause: routine-arm dispatch rows carry cause `dispatch`
  (TS has no literal routine cause; company_default stickiness is
  a continuation concern, frozen-absent here).
- D48 Threading: fire payload gains `routineRunId` beside the
  existing `routineId` (server-built payload; decide parses both
  at seed from the request payload and at capture from the wake
  payload). `fire_routine` signature unchanged (routine arrives
  as a Value); scheduler/manual/webhook legs share it (C5).
- D49 Person chain (TS getRoutineEnvForExecutionIssue mirrored):
  routine_runs.responsible_user_id (by payload routineRunId,
  company+routine scoped) ?? that row's revision
  responsible_user_id (by routine_revision_id) ?? live
  routines.responsible_user_id. Without a routineRunId link
  (legacy callers): only the live routines.responsible_user_id,
  and only when the routines row exists in this company. Every
  candidate membership-validated (D42). The TS snapshot-JSON
  source (snapshot.routine.responsibleUserId) is frozen-absent:
  the 0064 revision row's responsible column is its replacement.
- D50 Step-3 D32 pin (random routineId falls through) stays green
  unchanged: no same-company routines row => arm misses.

## Steps

- S1 Capture at fire (db+server): `latest_routine_revision_id`
  op; `insert_routine_run` writes revision+responsible (D45);
  `fire_routine` picks + passes + `routineRunId` payload (D48).
  Tests: phase13 (latest pick incl. company scoping + no-revision
  NULL; insert writes revision??routine chain). Check:
  `cargo test -p paperclip-db --test phase13_store -- --test-threads=4`
  + `--lib routines`.
- S2 Decide routine arm: parse routine ids (seed+capture),
  insert arm after arm 5 (D46/D49 chain, D47 cause). Tests:
  phase13 (fire->seed = revision person over issue arm; capture
  existing-wins; live-routine fallback without revision;
  inactive revision person falls through; random-id fall-through
  pin unchanged). Register CI lane `--lib routines`. Check:
  phase13 + `--lib routines` + `--lib heartbeat`.

Close-out per landing: scoped rustfmt, clippy db+server+domain,
commit/push, dispatch CI. Program run-identity plan completes
with this step; remaining frozen-absent items (steering pending,
continuation stamp, github writers, milestone notify) belong to
their own future plans, recorded in step-3/step-4 build records.

## Build record

- S1: `latest_routine_revision_id` op (D44 max-number pick,
  company+routine scoped); `insert_routine_run` gains revision
  param and writes routine_revision_id + responsible
  (revision ?? live routine, D45); `fire_routine` picks once
  before both insert legs and adds `routineRunId` to the wake
  payload (D48). phase10_store call sites updated (None
  revision). Test: phase13 pick+scoping+capture chain
  (rev2/rev1/live). Check: phase13 routine test ok, `--lib
  routines` 22 passed; clippy db+server clean. Step-3 CI
  51036377466 (S3): success — step 3 complete.
- S2: decide routine arm after existing-run (D46) with the
  frozen-run ?? revision ?? live-routine chain (D49),
  routineId/routineRunId parsed at seed (request payload) and
  capture (wake payload); cause dispatch (D47). Tests: 2 new
  phase13 (seed beats issue arm + capture existing-wins over
  mutated routine_run; frozen-revision-not-latest, live
  fallback, inactive-chain fall-through to issue arm). D32 pin
  unchanged green. New CI lane `--lib routines`. Check:
  phase13_store 25, `--lib routines` 22, `--lib heartbeat` 41
  passed; clippy clean. Run-identity program (steps 1-4)
  complete; frozen-absent: steering pending capture, issues
  continuation stamp (needs own 0108 plan), github writers,
  milestone notify, revision snapshot-JSON person source.
