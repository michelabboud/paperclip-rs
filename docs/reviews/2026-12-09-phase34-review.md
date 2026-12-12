# Phase 34 review — authorization substrate + worker arm (checkpoint/0.1.36)

Date: 2026-12-11. Base: `checkpoint/0.1.35` (1363 tests enumerated).
Result: **1395 tests enumerated** (coordinator `--list` verified;
full workspace run 1395 passed / 0 failed). Migration 0053
added (through 0053), zero new routes (catalog unchanged,
285 paths / 370 ops recounted exact), zero new dependencies.

Workflow: 14 agents (6 research, architect, DB, SRV-W, SRV-A,
security + correctness reviews, gap-fix, synthesis). DB lane
ran alone first; reviews are independent session-model lanes
(muse-wonder ids still not in this session's catalog). Gap-fix
ran and edited only `services/authorization.rs`.

## Slice verdicts

- A authorization substrate — PASS as bounded (E34-1…E34-14,
  E34-21), one pin amended at review (below). Pure sync
  `decide()` for `project:read` and `skill_config:update`
  over DB-preloaded `AuthorizationInputs` (membership,
  grants, instance-admin flag, responsible snapshot, project
  visibility + access subjects). Board arms: local-implicit
  shortcut, instance-admin, simple member incl viewer,
  protected-grant tri-state in verbatim order. Agent arms,
  responsible-user intersection with the skill exception,
  project-privacy overlay (open OR access member; agent
  delegate AND). Migration 0053 carries exact upstream
  `project_access_members` DDL with cascade; loader and
  list/insert ops landed. Instance-admin source is the Rust
  `is_instance_admin` column vs upstream
  `instance_user_roles` — recorded divergence (E34-21).
- W worker platform arm — PASS with D-W2 carve-out
  (E34-15/E34-16). Closure order: agent deny → missing-setup
  deny → `project:read` deny "Project access changed…" →
  `skill_config:update` fatal-except (tolerated:
  deny_no_grant / deny_missing_consent / deny_missing_grant)
  → `skills.import` policy. The Phase-33 security MEDIUM is
  discharged for ordinary revoked/suspended/non-member
  stored users. Residual D-W2: an instance-admin stored
  setup passes without membership and skips privacy —
  accepted loud (upstream arm order), bounds verified.
  403-deactivation stays deferred (E34-16).
- AD adopt gate — PASS (E34-17…E34-19). Pre-tx workspace
  read → preload → decide; denial masked as the same 404
  `Project repository not found` as missing workspace/repo.
  In-tx callback after the repo-conflict check. The
  `skills.import` policy evaluate at adopt is NOT wired
  (E34-19; E31-8 board gate stands).
- decideReads — DEFERRED loud (E34-20). The substrate now
  exists; the skill-access visibility consumers are the
  follow-up slice.

## Reviews

Correctness: 2 BLOCKERs — the contract's E34-5 unscoped
`scopeAllows` reduction misread upstream
`authorization.ts:500-501` (any non-empty grant scope denies
when no scope is requested). Gap-fix flipped code + pins to
deny_scope, mutation-checked; coordinator amendment ratified
in contract §13 (upstream body governs). Security: no
BLOCKER; D-W2 MEDIUM accepted loud (above); agent-privacy
MEDIUM (mutation-insensitive branches) FIXED by gap-fix —
tests added, both mutants killed, code already matched
upstream. Five LOWs carried below. Reviewer targeted reruns
green throughout (phase34_store 9, authorization 16, worker
11, routes_skill_sources 6, ledger suites).

## Carried LOWs (loud, deferred)

(1) Board arms never verify user existence — loader keeps
membership/grants on `get_user` NotFound (latent deleted-user
pass; no user-delete op exists today; verify in loader before
one lands). (2) Privacy gate fail-open when visibility is
None (upstream-pinned; current callers safe). (3) Adopt in-tx
arm nil freshness + pre-tx `project_id` (no workspace
project-update op exists). (4) Worker snapshot window D-A1
(mid-sweep revocation links once, denied next sweep).
(5) Scope families beyond the pinned six untested
(agent:/subtree:/targetAgent). Standing: D-W2, decideReads
consumers, authorizing-user intersection (E34-9),
keyScope/low-trust arms (E34-22), 403-deactivation (E34-16),
connection CRUD/routes/grants, worker scan/publish/lease/
backoff, Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0053.

## Coordinator gates (0.1.36)

fmt `--check` clean; enumeration exactly 1395; full workspace
1395 passed / 0 failed; clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only); catalog
285/370 exact; both smokes PASS; scenarios 10/10.

Disk note: the first suite attempt died at 0 free disk
(exit 101; 616 passed / 0 failed before the linker starved).
A pre-gate `cargo clean` freed 35G and the rerun (with
`CARGO_INCREMENTAL=0`) went fully green. Standing lesson
recorded in contract §13: coordinator `cargo clean` BEFORE
gates whenever free disk is under 30G.

Dispositions: contract §13. Inventory: §31 addendum. Next:
Phase 35 — decideReads consumers slice first (substrate now
landed), then connection CRUD; smaller chunk per BACKLOG.
