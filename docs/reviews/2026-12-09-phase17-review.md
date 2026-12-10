# Phase 17 review — create_issue alignment, secrets proposals (checkpoint/0.1.19)

Date: 2026-12-09. Base: `checkpoint/0.1.18` (1031 tests enumerated).
Result: **1061 tests enumerated** (coordinator `--list` verified;
full gates at close-out). Migration 0043. Zero new dependencies.

Workflow: 11 agents (2 verify, architect, DB, 2 server lanes,
INT, security + correctness, gap-fix, synthesis).

## Slice verdicts

- Y1 create_issue origin alignment — PASS, CLEAN in both
  reviews. Executor predicate flipped to the positive form
  over {target, effective parent, blockers}; create-time 403
  guard covers create_issue (bundles inherit). **X16-8
  CLOSED**: all six effect types now share one predicate.
- Y2 secrets proposals — PASS as contracted reduced core
  post-gap-fix (not upstream parity). Migration 0043 (both
  twin pins advanced), 12 store ops, six routes, lazy expiry
  sweep, binding approval minting adapter ref + binding row
  in one tx. Correctness BLOCKER (Y1 tests in a new file)
  fixed by relocation to `routes_phase16_origin.rs`;
  security HIGH (any-board binding approval) fixed by
  tightening the resolver gate to definition-admin for both
  kinds, mutation-proven; Y17-4 orphan-secret race closed
  via single-tx `apply_secret_proposal_approval`.

## Coordinator rulings recorded

- Catalog merged `['get','post']` row: RATIFIED (split rows
  would overwrite in `openapi_json` and drop an op; method
  pairs identical).
- D2/Y17-1: definition-admin proxy for binding approve/
  reject ACCEPTED as shipped tightening (supersedes the
  board-only contract pin; fail-closed vs upstream
  `agent_config:update`+change-grant decide, which needs
  the decide substrate). Non-admin change-grant holders are
  denied loud 403 — recorded divergence, never fake success.
- Y17-2 inline-400 exactly-one-ref, Y17-3 lazy sweep,
  Y17-5 declarations split OUT (loud 422), Y17-6 `{id,name}`
  views: ACCEPTED as pinned.
- Y17-7 quota count-then-insert race: CARRIED (sequential
  caps test-pinned; no advisory-lock substrate).
- D1 `secrets:propose` decide absence: CARRIED (no decide
  substrate; run-token+running gate stands).
- Stub `routes_phase17_create_align.rs` deleted by
  coordinator at close-out (gap-fix instruction).

## Residuals (loud, unchanged)

X16-9 assign userReason-only; W15-1 deferred-tx window;
W15-4 lease-window; W15-5 lenient cancel unreachable;
Y2 remainders: interaction card (interaction_id NULL),
resolution notifications, delivery-work expiry, user-scope
bindings/declarations, non-local providerConfigId, redaction
registry, `rejectPendingBindingsForSecret` on secret delete
(store FK cascade instead), per-dependent cascade activities.

## Deferred loud (never fake success)

declarations mediation, chat publications + other providers +
48 mgmt, import waves + export, issues deferred families,
skills rename/import/policy gate, OAuth-AS (owner decision),
Postgres proof 0006–0043.

## Counts

1031 → 1061 enumerated (+30). Catalog 260 → 265 paths /
343 → 349 ops (+6 Y2 ops). Inventory addendum appended from
contract §14 (inventory §14).

Known flakes unchanged (isolated-green): adapters
hermes/gemini parallel-load; server ETXTBSY spawn race.
