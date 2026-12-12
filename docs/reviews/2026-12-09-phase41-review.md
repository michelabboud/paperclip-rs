# Phase 41 review — grant resolution (checkpoint/0.1.43)

Date: 2026-12-12. Base: `checkpoint/0.1.42` (1578 tests enumerated).
Result: **1616 tests enumerated** (coordinator `--list` verified;
full workspace run 1616 passed / 0 failed). No migration
(through 0055), zero new routes (catalog unchanged,
286 paths / 375 ops), zero new dependencies.

Workflow: 4 research lanes + architect + sequenced DB -> SVC ->
GLUE lanes + security/correctness reviews + gap-fix +
synthesis. Findings again stranded partly in result notes;
the coordinator dispositioned inline from the full report
index (standing mitigation).

## Slice verdicts

- Trait channel + limiter keys (E41-1..3) — PASS as bounded.
  Company/caller are bound at reader construction over
  shared client+limiter deps built once; sentinel keys are
  gone. Caller spellings follow upstream (`agent:{id}`,
  `board:{user|BoardSource::as_str}`).
- Credential resolution (E41-5..8, as superseded) — PASS in
  final tree. Exactly two new DB read ops, no migration.
  Board candidates resolve lazily per attempt (gap-fix
  superseded the eager interim pin toward upstream), single-
  pass newest-first secret selection, company+deleted fence
  before decrypt, one audit row per attempt. Fallthrough is
  message-keyed interim (faithful status-keyed form stays
  BLOCKED on a `ScanError` status carrier); force-refresh
  once, board+connection only. Probe tries every candidate
  per ref (gap-fix F1) and rescan rotates the chosen first
  (helper-proven; route-level rescan mutation not run).
- Route glue (E41-11..14) — PASS with recorded deviation.
  Production path detects the slot by Arc identity and
  resolves per-operation readers; wire `connectionId` is
  company-fenced to 422 before any scan (Phase 39 LOW
  closed); stamps come from the successful candidate only.
  AppState gained a shared-deps field (deviation justified:
  per-request deps would fragment limiter counts).
- Worker (E41-15) — DEFERRED by pin to Phase 42. Research
  proved lease/claim, failure-stamp, due-selection, and
  checkCommit ops plus budget reserve/settle bodies are
  absent/unopened; worker diff is empty.

## Reviews

Security: 0 BLOCKER, 1 MEDIUM (eager decrypt-all), LOWs on
slot stamp, fence audit metadata, empty-plaintext audit,
probe limiter bypass, error disclosure, probing oracle.
Correctness: F1/F2 MEDIUM (probe fallthrough, upfront
resolution abort) + F3–F7 LOW. Gap-fix fixed all
BLOCKER/MEDIUM and nearly all LOWs with 10 mutation proofs,
superseding four contract pins toward upstream bodies
(recorded in the contract addendum). Carried LOW:
credential-probing oracle, accepted as upstream parity
(bounded by limiter caps + full decrypt audit trail).

## Parallel hexe DL-D audit (subscription lane)

An owner-directed `ari-sol` (gpt-6.2-sol, subscription)
lane audited the landed DL-D code in parallel and finished
exit 20 (ESCALATE): its sandbox denied loopback binds, so
13 HTTP + 2 wiring tests were unrun there. Coordinator
harvested after workflow terminal: clean subset (config
Debug base redaction, one-pass audit scanners with JS
whitespace/UTF-16 parity, git runner pipe/group ownership,
summary path quoting) plus a hand-merge of the HTTP
reader (validated base URL with HTTPS-except-loopback,
sensitive Authorization header, task-local permit scoping,
overflow-safe retry parsing via the `time` crate,
pre-extend body-cap check). All formerly blocked HTTP
suites pass in the main tree. Two coordinator merge fixes
were needed (`set_path` unit return, doc-comment clippy).

## Carried (loud)

B1 connection_grants substrate BLOCKED (Phase 42 decision);
B2 per_user/per_user_with_fallback/per_agent resolution
BLOCKED fail-closed; B3 agent run credentials BLOCKED
fail-closed/anonymous; E41-8 faithful status fallthrough
BLOCKED on `ScanError` status carrier; E41-15 worker
swap-in deferred (budget bodies unopened); rescan rotation
route-level mutation unrun; viewer fence residual for nil/
missing-membership board users (route stage owns denial);
credential-probing oracle LOW. Standing: snapshots table,
legacy import arm, Blockers A–D, D1, D6, OAuth-AS, PG proof.

## Coordinator gates (0.1.43)

fmt `--check` clean; enumeration exactly 1616; full
workspace 1616 passed / 0 failed; targeted clippy
(server+db) `-D warnings` clean; audit 0 vulnerabilities
(1 allowed chrono); catalog 286/375; both smokes PASS;
scenarios 10/10 first run at 0.1.43. Disk healthy
(79–111G free through gates); close-out builds targeted
with `CARGO_INCREMENTAL=0` per hygiene discipline.

Dispositions: contract §8 + GAP-FIX addendum. Inventory:
§38 addendum. Next: Phase 42 — E41-15 worker swap-in
(open budget reserve/settle bodies first) + E41-10/B1
grants substrate decision; then chat remainder, issues
families, UI parity last.
