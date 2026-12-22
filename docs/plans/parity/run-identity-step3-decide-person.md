# Run-identity step 3 — decide the person

Program: `docs/plans/2026-12-13-run-identity-plan.md` step 3 ("One
function, in the enqueue and claim transactions, with upstream's
order"). Steps 1 (readers) and 2 (table+ops, 0107) are complete.
Step 4 (routines/revisions) is out of scope and waits.

TS sources: `server/src/services/run-identity.ts` (operator arms,
initialize precedence :348-352, append/activate :153-215),
`server/src/services/heartbeat/queue.ts` (seed resolver +
manual-wake marker construction/coalesce exemption),
`server/src/services/heartbeat/run-preparation.ts` (claim resolve).

Scope: decide fn + producers (seed at enqueue, rows at
claim/checkout) + manual marker + projections + interaction stamp.
NO routine arm (step 4), NO github writers, NO 0108/continuation
columns, NO steering capture (frozen-absent below).

## Frozen decisions

- D29 Manual marker: the manual-wake route (`routes_core.rs`
  `agent_wakeup`, authenticated Board actor, non-failed-run arm)
  injects `payload.manualUserWake=true` server-side (TS agents.ts
  board arm; caller markers never trusted). The store strips
  `manualUserWake` from any payload whose actor_type is `agent`
  (program threat: agent picks its person through payload). The
  marker stays in the stored payload (resume restamps from it).
  Manual wakes are exempt from idempotency replay: a replay mints
  a fresh receipt+run (TS coalesce exemption) and persists a NULL
  idempotency_key on its wake row (the table's (company,key)
  UNIQUE would otherwise collide — found in S1 testing). Normal
  replay unchanged.
- D30 No actor_type rewrite: stored `requested_by_actor_type`
  values stay as written ('board' at routes_core/checkout, 'user'
  elsewhere). The decide fn normalizes at read: 'board'|'user'
  with a user id is the person arm; 'agent' is the agent arm.
- D31 Two-phase decide (TS-faithful): ONE decide fn
  `decide_run_responsible_on(conn, ...)` used at (a) enqueue inner
  tx — stamps the seed into the run INSERT's `responsible_user_id`
  (column only, NO identity row; TS seed); (b) claim tx
  (`claim_next_run` after `start_queued_run`) and checkout tx
  (`enqueue_and_checkout` after start) — appends accepted rows via
  a new conn-scoped internal variant `insert_run_identity_context_on`
  (step-2 op refactored to delegate; its own tx otherwise unchanged),
  dispatch row then per-wake-comment message rows, activate stamps.
  A run that already has an active row: capture is a no-op (TS
  initialize idempotent early-return) — replay/coalesce arms and
  double capture stay harmless via (run,correlation) dedupe.
- D32 Routine arm DEFERRED to step 4: decide has no routine arm;
  routine wakes decide via the remaining arms. Frozen-absent pin.
- D33 Retry arm reads `retry_of_run_id` only when actually set
  (no prod writer today — creator frozen-absent): copies the
  predecessor's active-context responsible VERBATIM including NULL
  (TS explicit-null preserved through continuation; no fall-through),
  parent_context_id = predecessor active id. Queued-comment
  coalesce creates no row at replay time.
- D34 Pre-0107 queued runs: first claim captures normally (rev 1
  via the usual order; wake-row actor fields survive upgrade).
  Settled/historical runs are never backfilled (program plan:54).
- D35 Steering: NO pending rows in step 3. Queued comments joining
  a still-queued run materialize as message rows at its claim;
  comments joining an already-running run get no identity row
  (mid-run steering capture frozen-absent; disposition stays
  'unsupported' as today).
- D36 Projections minimal wiring: domain `HeartbeatRun` gains
  `responsible_user_id` + `active_identity_context_id`
  (Option, serde default/skip-none like neighbours) filled by
  `run_from` + the run SELECT lists; `INTERACTION_SELECT_COLUMNS`
  + `interaction_value` gain `source_identity_context_id`.
  `BrokerRunContext`/`RunContextRow` already carry responsible —
  pin tests only, no struct change.
- D37 github: step-3 writers always pass NULL (connection handoffs
  excluded, program plan:54). No shape validation.
- D38 NO migration 0108: `issues.origin/continuation_identity_context_id`
  stay OUT; TS continuation stamp recorded frozen-absent (resume
  lifecycle, post-step-3 plan owns it).
- D39 Interaction stamp: at interaction creation (`routes_mcp4`),
  after insert, stamp `source_identity_context_id` from the
  forced (agent) / validated (board) source run's ACTIVE context;
  no source run or no active row yet => stamp stays NULL. A body
  `sourceIdentityContextId` is never read (program plan:44).
  Connection-intent creation stamp: frozen-absent in step 3.
- D40 TS milestone-notify side effect in activate: frozen-absent
  (no Rust twin), carried from step 2.
- D41 Precedence (program order + TS seed order, one fn):
  1 manual operator (D29 marker + board/user actor) ->
  2 last wake-comment author (queued comment entries for the run,
    latest first; at enqueue the verified comment being admitted)
  -> 3 retry predecessor (D33) -> 4 routine (D32: skipped) ->
  5 existing run responsible (fill-only guard: generic arms never
     overwrite a non-null run value; arms 1 and 3 may override,
     TS initialize semantics) ->
  6 run issue's responsible -> 7 parent issue's responsible ->
  8 requested actor (person arm, no issue) ->
  9 company default responsible -> 10 oldest active owner ->
  11 oldest active member -> NULL.
  Cause strings: dispatch row = `manual_user_wake` (arm 1) |
  `queued_comment_interrupt` (arm 2 with wake comments) |
  `dispatch` (else); message rows cause=`instruction`,
  correlation=`message:<comment_id>`, responsible=comment author
  (null-author comments skipped), parent=dispatch row id.
  Reading of program "issue's empty responsible filled ... never
  overwritten": the RUN's value is filled from the result only
  when empty (arm 5); issue rows are read-only in step 3 (no TS
  write-back exists). Flagged for owner reversal if wrong.
- D42 Stamp-time membership: every arm candidate must be an active
  company member at decide time (`get_active_user_company_role`,
  step-1 D2); an inactive/left candidate falls through to the next
  arm. Blank/"unknown"/"local-board" ids are no-person (D1) and
  never stamp. (Program: checked at stamp and again at use.)
- D43 Seed scope: enqueue seed stamps in ALL admissions of the
  inner fn (Normal, Checkout, TreeControl) — replay/coalesce arms
  return the existing run untouched (no re-seed). Seed writes the
  run column only; a NULL decide leaves NULL.

## Open questions for step 4 (recorded, not decided here)

- Routine person + revision capture: `routines.responsible` /
  revision source, `routine_runs` writes (today neither), and the
  step-4 decide arm position.
- Retry/continue creator: who sets `retry_of_run_id` in prod.
- Steering pending lifecycle + interrupt-successor operator proof
  (TS receipt-chain 403s) if Rust gains the mechanism.
- Connection handoffs + github column writers (own plan).
- issues.continuation stamp timing (needs 0108, D38).

## Steps

- S1 Decide core (db `lib.rs`): `decide_run_responsible_on` (D41/
  D42) + `insert_run_identity_context_on` refactor + enqueue seed
  (D43, in inner run INSERT) + manual strip/exempt (D29 store
  side). Tests in `phase13_store.rs`: each reachable arm, inactive
  fall-through, cross-company invisibility, agent marker strip,
  manual replay mints fresh run, normal replay unchanged, seed on
  run row, routine fall-through pin (D32). Check:
  `cargo test -p paperclip-db --test phase13_store -- --test-threads=4`
- S2 Claim+checkout capture (db): claim tx + checkout tx append
  dispatch+message rows (D31/D34/D35), active-row no-op. Heartbeat
  flip: token 'unknown' assert (:2437) and guard t9 update to the
  seeded person (verify t9 body first). Register CI lane
  `--lib heartbeat`. Check: phase13 lane + `--lib heartbeat`.
- S3 Route marker + projections + interaction stamp: routes_core
  injection (D29), domain/selects/interaction-value wiring (D36),
  routes_mcp4 stamp (D39), frozen-arm pins (D37/D38/D40 asserts:
  github NULL on captured rows). Register lanes `--test
  routes_core` (if file exists as such) + `--lib routes_mcp4`.
  Check: phase13 + heartbeat + routes_issues + routes_mcp_skills +
  routes_attention_run_history + new lanes.

Close-out per landing batch: scoped rustfmt, clippy db+server
`--all-targets -D warnings`, commit/push, dispatch CI. 8 stale
0074 ledger pins remain ESCALATE-owned. Append step-1 S7 CI-green
record (51023197120) with S1 landing.

## Build record

- S1: `decide_run_responsible_on` (D41 arms 1-11 minus routine,
  D42 active validation, D33 retry verbatim-null) +
  `insert_run_identity_context_on` conn core (public op now
  delegates) + enqueue seed into run INSERT (D43) + manual
  marker: agent strip + replay exemption + NULL-key persistence
  (D29; unique-index collision found by test, freeze amended).
  Tests: 3 new phase13 seed tests (manual/agent-strip/replay,
  issue/parent/default/owner/member arms + inactive fall-through,
  D1-null + routine fall-through + no-rows-at-enqueue).
  Check: phase13_store 18 passed; clippy db clean. Step-1 S7
  CI-green record appended (51023197120 success on 9d298c3).
  Step-2 CI 51027205522 still in flight at this landing; its
  tree is an ancestor of this commit.
- S2: `capture_run_identity_on` (dispatch + per-comment
  instruction rows, operator-carries-message-rows under manual,
  active-row no-op) wired into claim tx (after start_queued_run)
  and checkout tx (enqueue_and_checkout). Tests: 3 new phase13
  (claim dispatch+message rows with arm2 beating seed, manual
  cause + pre-0107 queued run first-claim capture, checkout
  capture + keyed replay stays single-revision). Heartbeat flip
  census resolved with NO edits: seeded() fixture has no
  memberships so decide stays NULL and the token "unknown"
  assert (:2437) survives; guard_t9 explicit UPDATE preserved.
  Check: phase13_store 21 passed, `--lib heartbeat` 41 passed
  (new CI lane registered). Step-2 CI 51027205522: success.
- S3: board manual marker injection in routes_core agent_wakeup
  plain arm (D29); domain HeartbeatRun + run_from + both run
  SELECT lists carry responsible/active (D36); claim/checkout
  re-read the run after capture so returned runs carry the stamp;
  INTERACTION_SELECT_COLUMNS (+3 inline copies) and
  interaction_value gain sourceIdentityContextId; routes_mcp4
  creation stamps source run's active context in-tx (D39, body
  identity id never read). Frozen pins: captured github NULL
  (D37), issues has no origin/continuation columns (D38).
  New CI lanes: `--test routes_core`, `--lib routes_mcp4`.
  Check: phase13 22, heartbeat 41, routes_core 11, routes_mcp4
  27, routes_issues 27, routes_mcp_skills 11,
  routes_attention_run_history 6 — all passed; clippy clean.
  Frozen-absent carried: milestone notify (D40), connection-
  intent stamp + github writers (D37/D39), server-side
  interaction to_value sourceIdentityContextId (db projection
  only, D36 scope), steering pending capture (D35), routine arm
  (D32, step 4).
