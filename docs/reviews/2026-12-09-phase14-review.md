# Phase 14 review — verdict-create, create_issue, skills DELETE deferred (checkpoint/0.1.16)

Date: 2026-12-09. Base: `checkpoint/0.1.15` (948 tests enumerated).
Result: **974 tests enumerated** (coordinator `--list` verified;
full gates at close-out). Zero new routes, zero migrations,
zero dependencies.

Workflow: 13 agents (3 verify lanes, architect, DB lane,
3 server lanes, INT, security + correctness reviews, gap-fix,
synthesis).

## Slice verdicts

- U1 verdict-create reachability — PASS (contract scope).
  `request_item_verdicts` creatable via POST /interactions
  with full payload validation; create → submit chain works
  over HTTP. qualityReview items answer loud 422 (no quality
  substrate; pinned deviation U14-1, accepted by coordinator).
- U2 decisions `create_issue` — PASS post-gap-fix. NewIssue
  gained `blocked_by_issue_ids` with shared in-tx create
  helper (dedupe, self-check, cycle walk, same-company refs);
  executor creates with parent/project fallbacks, strict
  multi-ref staleness, claim-once replay. Security review
  found HIGH (no origin-intersection/tasks:assign, D12-4
  class extended to creation); gap-fix implemented BOTH
  halves — origin denied over target+parent+blockers
  (`failed/deny_decision_intersection`) and decider
  `tasks:assign` guard for create-with-assignee and assign —
  with mutation-counterfactual tests. This is stricter than
  the contract pin; recorded as gap-fix deviation.
- U3 skills DELETE — NOT shipped, deferred loud. Store ops
  (`delete_company_skill`, `heartbeat_skill_protected_pins`)
  landed unused; DELETE stays 404 with attestation test.
  Coordinator ruling **U14-2: ACCEPTED** — the bounded
  fail-closed protected approximation may ship, conditioned
  on closing the latent TOCTOU first (protected+usage recheck
  inside the delete tx). Wiring is Phase 15's first slice;
  the bare pool ops must not be wired as-is.

## Coordinator rulings recorded

- U14-1 qualityReview loud-422 deviation: accepted as pinned.
- U14-2 skills DELETE bounded guard: accepted, conditional
  on in-tx guard recheck (Phase 15).
- U14-3/D13-8: partially superseded — origin+decider halves
  now enforced for create_issue (origin) and create/assign
  (decider); remainder (comment/status/resolve_blocker
  origin halves, assign origin half, scoped-grant evaluation)
  stays carried loud.
- U14-6 priority Medium inference: accepted as pinned.

## Residuals (loud)

- U1 MEDIUM (inherited, pre-existing for all CORE kinds):
  CORE-lite write gate allows runless same-company agents on
  unassigned issues; unchecked addresseeUserId strings. No
  new forgery introduced by U1.
- U3 latent MEDIUM if wired as-is: TOCTOU between guard reads
  and delete; terminal+leased-run undercount vs upstream.
  Ops have zero server callers today.
- cancel_issue_tree stays deferred row (Phase 15 slice).

## Deferred loud (never fake success)

cancel_issue_tree, resolve-from-comment, skills
rename/import/policy gate, verdict supersede consumers,
per-item stale flips, D13-8 remainder, chat publications +
other providers + 48 mgmt, secrets proposals/agent-me/
access-events/declarations, import waves + export, OAuth-AS,
Postgres proof 0006–0041.

## Counts

948 → 974 enumerated (+26: 23 phase + 3 gap-fix guard tests).
Zero route/migration/dependency delta (catalog 257 entries
unchanged; INT cross-check missing=0). Inventory addendum
appended from contract §7.

Known flakes unchanged (isolated-green): adapters
hermes/gemini parallel-load; server ETXTBSY spawn race.
