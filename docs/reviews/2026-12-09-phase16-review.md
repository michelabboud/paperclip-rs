# Phase 16 review — origin halves complete, secrets tail (checkpoint/0.1.18)

Date: 2026-12-09. Base: `checkpoint/0.1.17` (1006 tests enumerated).
Result: **1031 tests enumerated** (coordinator `--list` verified;
full gates at close-out). Migration 0042. Zero new dependencies.
Note: the first workflow launch failed on a script bug after INT
(self-referencing helper); resumed from journal — no lane work
was lost or repeated.

Workflow: 11 agents + resume slice (2 verify, architect, DB,
2 server lanes, INT, security + correctness, gap-fix, synthesis).

## Slice verdicts

- X1 origin halves complete — PASS, CLEAN in both reviews.
  comment/status/resolve_blocker/assign now deny at create
  (403) and in-tx at execute (deny_decision_intersection)
  unless every referenced issue is positively assigned to the
  origin agent (W15-2 predicate). No board-origin exemption
  exists or is forgeable. All six effect types now carry
  origin halves; decider halves unchanged (X16-9 carried).
- X2 secrets tail — PASS as contract-defined reduced core
  post-gap-fix. Migration 0042 `secret_access_events` + record
  funnel at resolve/reveal/agent-me/plugin/routine sites
  (correctness BLOCKER on the two INT sites fixed by gap-fix
  with counterfactual tests; MEDIUM-2 manifest forge strip
  in `enqueue_wakeup_inner` also fixed). Agent-me ships
  reduced: run-token + running-run recheck, direct bindings,
  manifest reader (inert, no writer), strict-mode refusal.
  Catalog labels "(board)"/"(reduced core)" honestly.

## Coordinator rulings recorded

- X16-1 agent-me reduced core: ACCEPTED as shipped (loud
  divergences: no secrets:read decide, no redaction registry,
  strict-mode refusal, manifest reader inert).
- phase13_store twin fresh-migrate pin flip (41→42): RATIFIED
  (semantically required, §8.1 omission amended here).
- Test-file naming deviations (routes_phase16_origin.rs,
  combined routes_secrets_phase16.rs): ACCEPTED on record;
  coverage present, renaming deferred as cosmetic.
- X16-8 create_issue not-other predicate exception: CARRIED
  loud (only arm not on the positive predicate).
- X16-9 assign both-fail userReason-only: CARRIED loud.

## Residuals (loud, unchanged)

- W15-1 deferred-tx window; W15-4 lease-window protected
  undercount; W15-5 lenient cancel unreachable.
- Agent-me parity gaps: decide substrate, redaction registry,
  env/manifest writer (separate substrate slice).
- Routine event edge: unparseable routineId records nothing
  (unattributable), prior 500 answers kept.
- LOW verify_row pre-claim vs claimed-row re-read (no API
  write path); bare delete_company_skill unwired.

## Deferred loud (never fake success)

secrets proposals + declarations mediation, skills
rename/import/policy gate, chat publications + other
providers + 48 mgmt, import waves + export, issues deferred
families, OAuth-AS (owner decision), Postgres proof 0006–0042.

## Counts

1006 → 1031 enumerated (+25). Catalog 257 → 260 paths /
340 → 343 ops (+3 X2). Inventory addendum appended from
contract §7.

Known flakes unchanged (isolated-green): adapters
hermes/gemini parallel-load (one transient gemini rewrite
failure observed this phase, green alone and on rerun);
server ETXTBSY spawn race.
