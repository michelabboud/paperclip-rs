# Phase 31 review — skill-sources subset + approval-in-batch (checkpoint/0.1.33)

Date: 2026-12-11. Base: `checkpoint/0.1.32` (1315 tests enumerated).
Result: **1329 tests enumerated** (coordinator `--list` verified;
full workspace run 1329 passed / 0 failed). Migration 0051
added (through 0051), +4 routes (catalog 283 paths / 368 ops),
zero new dependencies.

Workflow: 11 agents (2 verify, architect, DB, S2, H3, INT,
security + correctness reviews, gap-fix, synthesis). DB lane
ran alone first (Phase-28/29 ordering lesson applied);
reviews are independent session-model lanes (muse-wonder ids
still not in this session's catalog).

## Slice verdicts

- S2 skill-sources DB subset — PASS as bounded by §12
  (E31-5…E31-10). Migration 0051 widens BOTH source tables
  (company 27 cols; project 15 cols + workspace_repo_ref
  unique + sync indexes; CHECKs on package_mode/status);
  entries table and company partial uniques explicitly NOT
  ported. Four routes: GET list, GET project-repositories
  (board=all parseable, agent=[]), POST adopt-project
  (202 `{bindingId}`), PATCH settings. Adopt is
  BINDING-ONLY (E31-5 option A): enqueue upsert with
  100/20 capacity, re-pend iff source_id NULL,
  removed-source detach, in-tx activity persist — NO
  source creation and NO access_source_id stamp sweep
  (the contract's §3.1/§7 stamp wording was superseded by
  §12; the stamp lands with the sync worker). Settings is
  DB-arm only: connectionId/trackingRef present ⇒ loud
  422 before the CAS 409 (verbatim). Detail port bounded:
  entries [], projects [], stripped keys absent,
  syncState/repairAction verbatim. Gates: reads
  require_company, mutations board (E31-8). Network arms
  (branches/repositories/discover) ABSENT-FEASIBLE
  deferred loud.
- H3 portability approval-in-batch — PASS (E31-11 option
  A). `import_apply_atomic` inserts HireAgent approvals
  in-tx after the reportsTo pass, before commit
  (create_approval_on; pending over created only; NULL
  requester inserts; payload {agentId} built in-tx). Any
  approval failure rolls back the WHOLE batch (generic
  500) — the E31-3 behavior change vs H1b's compensate-
  only-agent-N, recorded loud. Compensation helper, both
  sync wrappers, and both call sites (portability +
  catalog) deleted (supersedes E30-8 "STAYS live"). The
  E30-8 asymmetry is discharged; the atomicity arc is now
  complete on every agent-write path.

## Reviews

Both lanes COMPLIANT — no BLOCKER, no MEDIUM. Gap-fix made
zero edits (all 11 findings LOW, deferred per lane rules).

## Carried LOWs (loud, deferred)

Adopt id-keyed follow-ups omit the company predicate
(unreachable via HTTP today: board gate + verified
workspace; no prod writer sets source_id yet); pre-tx
project_id staleness (same-company board-only); adopt
capacity race (queue fairness only); settings UPDATE
relies on the route visible-source pre-check
(defense-in-depth); SQLite IS NOT vs Drizzle <> sweep
edge (NULL rows no producer creates); no project-exists
recheck on adopt (E31-5 pin; FK-500-vs-404 edge); GitHub
URL parser WHATWG exotics; settings revision float 3.0
rejected (422 vs upstream accept); corrupt-JSON silent
degrade (raw-seeded rows only); 404 trailing-period pin
(E31-8 intentional); stale "helper stays live" comment at
routes_core.rs:1190 (docs-only). Ledger wording note: the
50→51 flips span 4 files, not the 3 the contract named —
same authorized class, ratified in §13. Standing:
decideReads, sync worker + producers, connection arm
(E24-8), Blockers A–D, D1, D6, OAuth-AS, PG proof
0006–0051, skills remote arms (SSRF).

## Coordinator gates (0.1.33)

fmt `--check` clean; enumeration exactly 1329; full workspace
1329 passed / 0 failed (INT run had the timing flake
isolated-green; coordinator run fully green); clippy
`-D warnings` clean; audit 0 vulnerabilities (1 allowed
chrono RUSTSEC-2026-0543); zero dependency changes
(Cargo.lock version-only); both smokes PASS; scenarios 10/10.

Dispositions: contract §13. Inventory: §28 addendum. Next:
Phase 32 — smaller chunk per BACKLOG.
