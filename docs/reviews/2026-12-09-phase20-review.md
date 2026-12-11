# Phase 20 review — SELECT* closure, skills rename (checkpoint/0.1.22)

Date: 2026-12-09. Base: `checkpoint/0.1.21` (1118 tests enumerated).
Result: **1139 tests enumerated** (coordinator `--list` verified;
full workspace run 1139 passed / 0 failed). Zero new migrations
(through 0044 unchanged), +1 route (skills rename), catalog
266 paths / 350 ops, zero new dependencies.

Workflow: first run 11 agents (3 verify, architect, DB, server,
INT zero-edit; review/gap-fix/synthesis died on provider quota
429, reset 2026-12-14) → coordinator amendments (§11) →
follow-up workflow 5 agents (security + correctness + census
parallel, gap-fix, synthesis) completed independently.

## Slice verdicts

- B1 SELECT* closure — PASS. `routes_cases.rs:350` replaced
  with the pinned 8-col explicit list (0025 CREATE order);
  WHERE/ORDER/binds and the by-name reader byte-identical;
  discharges A19-2. Coordinator ruling B20-D folded in V1's
  census correction: 8 dotted-star `SELECT x.*` sites in
  paperclip-db (approvals, issues, budget_incidents ×2,
  execution_workspaces, decisions, cases, labels) expanded
  to qualified explicit final-schema lists (PRAGMA-derived
  over 0001..0044; correctness independently probed
  set+order equality). Workspace star grep (plain, dotted,
  case-insensitive, multiline variants) = 0; 90 `COUNT(*)`
  sites correctly out of class. The `issues` dotted site
  was live against 0044 — same panic class as A1.
- B2 skills rename — PASS post-gap-fix. Store
  `rename_company_skill` (single tx) + route
  `POST /api/companies/{cid}/skills/{skillId}/rename`
  (board-only pin; `skills.edit` evaluate unwired, recorded
  divergence) + 1 catalog row. Contract pin 3 step 6
  ("no new revision") proved wrong against upstream at
  build time (managed publish appends a revision when
  content changes); coordinator amendment B20-A adopted
  upstream append semantics: identical content reuses,
  changed appends max+1 + flips `current_version_id`,
  NULL/dangling current mints rev1. Collision/OCC messages
  byte-exact from upstream bodies; agent reassignment
  sweep + `company.skill_renamed` activity per pin 4.
- Security review: B1 CLEAN; B2-route authz CLEAN with
  LOWs; B2-store 1 MEDIUM (deferred-tx guard race: silent
  OCC lost-update / legacy-key slug squat, concurrent
  append 500-not-409). Correctness: COMPLIANT as amended,
  F1–F5 Low + 2 ratifications. Census: all five checks
  PASS (delta exactly +1/+1; 266/350 independently
  recounted with the non-`/api` plugins row explaining
  the old regex gap; migrations/Cargo untouched).
- Gap-fix: MEDIUM fixed at root cause — serialized begin
  (SQLite `BEGIN IMMEDIATE`; Postgres per-company
  `pg_advisory_xact_lock`) + `constraint_conflict`-wrapped
  version INSERT, mutation-proved by new S10 concurrency
  test (reverted = loud failure reproduced, restored =
  green). No BLOCKER/HIGH ever confirmed.

## Coordinator rulings recorded

- B20-A append semantics RATIFIED (supersedes B20-3
  column-only default; S1/S7 test expectations amended
  inside the new phase20_store.rs — zero pre-existing flips).
- B20-B touch-only writer ACCEPTED loud; §11
  "reader-equivalent" CORRECTED per F1: holds for
  shape/dedupe, not for last-segment/id matcher arms.
- R-A (broader matcher): ACCEPTED as intentional
  divergence — Rust preserves agent skill mounts that
  upstream's narrower resolver drops; registered in
  contract §12 as the §6 row §11 promised.
- R-B (empty-string slug derives from name): ACCEPTED
  loud (upstream service `??` chain parity; only zod
  min(1) differs).
- B20-C ASCII-only slug normalizer ACCEPTED loud
  (pre-existing shipped normalizer).
- B20-D dotted-star closure folded into B1 (see above).
- B20-1 full analogue, B20-2 no-op short-circuit, B20-4
  quote-from-body OCC, B20-5 frontmatter rule as shipped,
  B20-6 message-only 409, B20-7 board-only: all RATIFIED.
  OCC null-skips divergence RATIFIED.
- F4 (stale test header) and F5 (§17 placement) fixed at
  close-out before commit; §17 wording carries B20-A/B/D
  corrections vs the contract §7 block (deviation recorded
  in contract §12).

## Residuals (loud, unchanged)

- Security LOWs accepted: corrupt `adapter_config` JSON
  anywhere in the company aborts rename 500 (fail-closed);
  no name/slug length caps on rename; by-ref rename may
  target first row under legacy duplicate slugs.
- F3 test-fidelity gaps: R4 agent-of-other-company
  sub-case, route-level OCC HTTP body, YAML-quoted-name
  HTTP test, S6 id-arm fixture (all correct by
  construction or store-covered).
- Gap-fix residuals: PG advisory branch SQLite-unproven;
  `create_skill_version_snapshot` still appends under
  deferred tx (snapshot-vs-rename interleave can still
  500 in the snapshot op); `BEGIN IMMEDIATE` contention
  past busy_timeout surfaces loud `Database`, rollback
  intact.
- Carried: X16-9, W15-1/4/5 (W15-1 superseded for rename
  only), Y17-7, D1, resolve-from-comment Blockers A–D.

## Deferred loud (never fake success)

skills import-install + policy-gate wiring, upstream file
branch (no source substrate; refusal string pinned),
secrets declarations mediation (V3-pinned bounded slice
needs migration 0045 — Phase 21 candidate), chat
publications + other providers + 48 mgmt, issues deferred
families, import labels/documents/workProducts/
attachments/monitor/recurring/skills waves, OAuth-AS
(owner decision), Postgres proof 0006–0044.

## Counts

1118 → 1139 enumerated (+21: phase20_store 13 incl. S10,
rename route 7, B1 cases 1). Coordinator gates: fmt clean;
full workspace 1139 passed / 0 failed (65 suites, no
flakes observed); clippy clean; audit 0 vulnerabilities
(1 allowed chrono); both smokes PASS; scenarios 10/10 at
0.1.22. Catalog 266 paths / 350 ops (+1/+1, census
recounted). Inventory §17 appended (EOF, B20-corrected).

Known flakes unchanged (isolated-green): adapters
hermes/gemini + plugin_worker ETXTBSY spawn races under
parallel load (none observed this run).
