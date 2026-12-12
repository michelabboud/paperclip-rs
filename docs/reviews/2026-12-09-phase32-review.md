# Phase 32 review — connections substrate + sync-worker op (checkpoint/0.1.34)

Date: 2026-12-11. Base: `checkpoint/0.1.33` (1329 tests enumerated).
Result: **1344 tests enumerated** (coordinator `--list` verified;
full workspace run 1344 passed / 0 failed). Migration 0052
added (through 0052), zero routes (catalog unchanged, 283 paths /
368 ops), zero new dependencies.

Workflow: 11 agents (2 verify, architect, DB, SRV, INT,
security + correctness reviews, gap-fix, synthesis). DB lane
ran alone first (Phase-28/29 ordering lesson applied; both
slices store-only, no SRV lane admitted); reviews are
independent session-model lanes (muse-wonder ids still not in
this session's catalog). Gap-fix made zero edits.

## Slice verdicts

- K1 connections substrate — PASS store-only (E32-1/E32-1a/
  E32-1b/E32-5). Migration 0052 carries the exact upstream
  minimal `tool_connections` DDL — `application_id` MUST NOT
  exist (no parent table). `apply_connection_credential_bindings`
  is the apply op: in-tx row read of the connection (signature
  takes company_id + connection_id + grant refs, not a row),
  prefix-helper normalization with dedup-last-wins, user-only
  secret declarations (missing definition dropped; deleted
  definition ⇒ rollback), manual company delete+insert (not
  the `_on` helper reuse), pinned key order against BOTH
  Postgres sync keys (`sync_secret_refs`, then
  `sync_user_secret_declarations`). Zero routes — no Rust
  caller substrate exists today (verified); connection
  CRUD/routes/runtime deferred loud.
- S3 sync-worker op — PASS store-only (E32-3/E32-4a–4d/E32-8).
  Corrected reading ratified: every adoptable binding is a
  GitHub URL, so `process_pending_project_skill_source_bindings`
  processes ALL pending GitHub bindings in one transaction —
  no network scan. Admit caps (100/20) → selection on its own
  projection (limit 10) → verbatim reuse-or-create at
  projects scope → guarded link insert → exact-match stamp
  (`source_type='github' AND source_locator=?`). The stamp
  has no upstream sweep (E32-4c): upstream never sweeps
  `access_source_id` in the worker, so the exact-match stamp
  is a recorded Rust divergence. Zero routes; decideReads
  unchanged.

## Reviews

Security: LOW-only — no bleed found. Correctness: one MEDIUM,
process-only — the 51→52 migration-ledger flips span FIVE
files, the fifth being `phase31_store.rs`, outside §8.1's four
named files. The flip itself is necessary and verified (same
class as Phase 31's fourth file); ratified as E32-9 in
contract §13. Gap-fix zero edits (counts stand at 1344).

## Carried LOWs (loud, deferred)

(1) Stamp reuse via a non-projects-scope source can re-point
skills, flipping Phase-27 gate visibility fail-closed→visible
— same-company only, unreachable via HTTP today (the worker
op has no caller); REQUIRED scope-guard named for the
worker-trigger slice. (2) Capacity-admit mutates waiting
non-GitHub rows (cap-slot poisoning; raw-seed reachable only).
(3) Whole-tx poison pill: one malformed pending row stalls
≤10 bindings plus admits (E32-4d pinned; per-binding
isolation rides the worker slice). (4) Lease predicate
3-disjunct pin (informational). (5) Worker op has no actor —
upstream authorizes `skills.import`/`project:read`; the
trigger slice MUST add it. Standing: connection CRUD/routes,
worker loop/trigger, decideReads, Blockers A–D, D1, D6,
OAuth-AS, PG proof 0006–0052.

## Coordinator gates (0.1.34)

fmt `--check` clean; enumeration exactly 1344; full workspace
1344 passed / 0 failed; clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only); both smokes
PASS; scenarios 10/10.

Scenario flake note: the first two scenario runs at close-out
failed S8 with a 500 (9/10, then 8/10 on the first run). Root
cause investigation: server log empty at warn level; Phase-32
diff touches no S8 code path (issue PATCH, wake, document
PUT/GET) — additions only in db lib. Disk had fallen to 12G
free (99% full) with load 11–16 immediately after the gate
builds. Three consecutive reruns (one info-logged scratch
copy, two real) pass 10/10 with no error lines. Verdict:
environmental flake under disk/load pressure, not a Phase-32
regression. Standing risk until the per-phase `cargo clean`
lands: scenario 500s at <15G free disk.

Dispositions: contract §13. Inventory: §29 addendum. Next:
Phase 33 — worker-trigger slice first (stamp scope-guard +
actor authorization + per-binding isolation), then connection
CRUD/routes; smaller chunk per BACKLOG.
