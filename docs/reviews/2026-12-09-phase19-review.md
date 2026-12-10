# Phase 19 review — SELECT* hardening, import issues (checkpoint/0.1.21)

Date: 2026-12-09. Base: `checkpoint/0.1.20` (1096 tests enumerated).
Result: **1118 tests enumerated** (coordinator `--list` verified;
full gates at close-out). Zero new migrations (through 0044
unchanged), zero new routes, zero new dependencies.

Workflow: 10 agents (2 verify, architect, DB, server lane,
INT zero-edit, security + correctness, gap-fix, synthesis).

## Slice verdicts

- A1 SELECT* hardening — PASS (contract-delivered). Full
  164-site sweep in `crates/paperclip-db/src/lib.rs`: every
  `SELECT *` replaced with the pinned full final-schema column
  list (CREATE order + ALTER appends, derived by applying
  0001..0044 and PRAGMA table_info); WHERE/ORDER/LIMIT and
  placeholders byte-identical; by-name readers now fail loud
  (InvalidData) instead of silently defaulting after an ALTER.
  The 37 MUST-FIX sites on 10 ALTERed/rebuilt tables were the
  floor; the full sweep landed. Deterministic harness
  (`explicit_lists_survive_0043_to_0044_upgrade_on_same_connection`:
  temp-file DB at 0043, pool-A reads fail loud pre-0044,
  Store::connect applies only 0044, pool-A re-reads succeed)
  PASS in lane, security rerun, and gap-fix. Flake protocol:
  50/50 isolated `plugin_config_concurrent_first_writes_both_succeed`
  runs + 3× full phase8_store binary green. Server residue:
  exactly one — `routes_cases.rs:350` — deferred loud (A19-2).
- A2 import issues wave — PASS post-gap-fix. Preview
  `issuePlans` are unconditional-create (slug/plannedTitle/
  reason; nameOverrides applied after the loop — upstream
  dead-loop divergence recorded); recurring aborts the whole
  import loud 422 via preview errors[]; agent_safe policy
  errors verbatim; non-bool `include.issues` is an errors[]
  entry. Store `import_apply_atomic` gains the issues section
  in the single transaction (agents→projects→goals→issues→
  reportsTo): manifest-slug-first project resolution, imported-
  only workspace resolution, assignee nulling for
  pending_approval/terminated, goal derivation (project goal
  NULL-wins, else earliest company goal), post-create status/
  billing/timestamp UPDATE (`NewIssue` untouched), in-tx
  comments, parent/blockedBy batch second passes (missing/
  self/cycle skip), manifest identifier ignored (contiguous
  in-tx counter). Security MEDIUM (manifest `authorUserId`
  attribution forgery) fixed by gap-fix at the store root:
  user comments attribute to the importer, never the manifest;
  mutation-proven (restoring manifest preference reproduced
  the forgery, fix restored green) plus a new cross-company
  refs-null test. No BLOCKER/HIGH in either review.

## Coordinator rulings recorded

- A19-1 full 164-site sweep RATIFIED as shipped (37 was the
  merge floor, not the target).
- A19-2 `routes_cases.rs:350` ACCEPTED deferred loud: the
  table has never been ALTERed, so the panic class does not
  apply; the one-line explicit-list fix rides a later small
  slice. Confirmed by coordinator grep: exactly one `SELECT *`
  remains workspace-wide.
- A19-3 comments included, A19-4 preserved timestamps via
  post-create UPDATE, A19-5 nameOverrides applied, A19-6
  TASK.md deferred with the package parser, A19-7 recurring
  aborts whole import, A19-8 presentation/metadata verbatim
  (no Rust validator — parity risk named), A19-9 include echo
  = requested flag: all RATIFIED as pinned defaults.
- phase18_store mechanical `&[]` flips: 9 callsites landed vs
  5 enumerated in contract §8.1 — RATIFIED (zero assertion
  changes; contract caveat "impl re-derives" applied).
- `Store::from_pool` KEPT: required by the A1 staged-schema
  harness, documented, single test caller.
- Duplicate-slug route warning fidelity (LOW, warnings only —
  no wrong edges): carried loud, not fixed cosmetically.

## Residuals (loud, unchanged)

- Import labels/documents/workProducts/attachments/monitor
  deferred loud warnings (issues still created, zero rows);
  export `include.issues` stays 422; TASK.md package parser
  deferred (real upstream bundles need that wave end-to-end).
- Resolve-from-comment Blockers A–D (conversation writers,
  review_policy, run-write revocation, claim tx).
- Carried: X16-9, W15-1/4/5, Y17-7, D1.

## Deferred loud (never fake success)

resolve-from-comment, import labels/documents/workProducts/
attachments/monitor/recurring/skills waves, export issues,
secrets declarations mediation, chat publications + other
providers + 48 mgmt, issues deferred families, skills
rename/import-install/policy gate, OAuth-AS (owner decision),
Postgres proof 0006–0044, `routes_cases.rs:350` SELECT*.

## Counts

1096 → 1118 enumerated (+22: phase19_store 8,
routes_phase19_issues 14). Coordinator full run: 1117 passed
+ 1 failed — the failure is the known ETXTBSY spawn race
(`plugin_worker::tests::handshake_config_log_round_trip_and_proxy`,
"os error 26"); isolated rerun PASS (1 passed). INT and
gap-fix runs were 1118/0 clean. fmt/clippy clean, audit
0 vulnerabilities (1 allowed chrono warning), both smokes
PASS, scenarios 10/10 at 0.1.21. Catalog unchanged (265
paths / 349 ops; INT diff 0, server lib.rs untouched).
Inventory §16 appended from contract §16 verbatim.

Known flakes unchanged (isolated-green): adapters
hermes/gemini parallel-load ETXTBSY; server ETXTBSY spawn
race (plugin_worker handshake, plugin_host); phase8
concurrent-first-writes race — the SELECT* class is FIXED
by A1 (50/50 protocol), which was its root cause.
