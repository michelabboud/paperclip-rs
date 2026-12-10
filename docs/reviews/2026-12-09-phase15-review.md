# Phase 15 review — skills DELETE wired, cancel_issue_tree (checkpoint/0.1.17)

Date: 2026-12-09. Base: `checkpoint/0.1.16` (974 tests enumerated).
Result: **1006 tests enumerated** (coordinator `--list` verified;
full gates at close-out). Zero new routes, zero migrations
(0042 stays free), zero dependencies.

Workflow: 11 agents (2 verify lanes, architect, DB lane,
2 server lanes, INT, security + correctness reviews, gap-fix,
synthesis).

## Slice verdicts

- W1 skills DELETE — PASS post-gap-fix (contract scope, not
  exact parity). `delete_company_skill_guarded` rechecks
  protected pins and usage inside one tx; route answers
  upstream-wording 422s, 404 "Skill not found", activity
  `company.skill_deleted`, 200 pre-delete row. Coordinator
  ruling U14-2 thereby discharged. Gap-fix also fixed the
  usage-normalization MEDIUM (slug-normalized matcher in db).
- W2 cancel_issue_tree — PASS post-gap-fix (contract scope,
  not upstream-equivalent authority). BFS collector, signed
  descendant scope at create, single-tx reverse-order cancel
  + single target comment, strict set-equality. Security
  HIGH (assignee-only origin deny let unassigned/user-assigned
  descendants through) fixed at both halves: executor now
  requires positive origin assignment over target+descendants
  and create answers 403 for target/descendants outside the
  origin boundary, with mutation-counterfactual regressions.
  Test file renamed to the contract-pinned name.

## Coordinator rulings recorded

- W15-2 accepted as known divergence: the fail-closed
  positive-assignment predicate is stricter than upstream
  standard-trust semantics for unassigned issues (no Rust
  trust substrate). Interaction-policy asserts remain absent.
- Lane S 404 wording normalization ("Skill not found" on
  DELETE only): accepted (matches upstream route wording,
  no existence oracle).

## Residuals (loud, unchanged)

- W15-1 deferred-tx window (no BEGIN IMMEDIATE/advisory;
  concurrent writers fail loud, not silently).
- W15-3 D13-8 remainder: skills.remove policy evaluate
  unwired (board-only stands); comment/status/resolve_blocker
  origin halves + assign origin half still owed (Phase 16).
- W15-4 lease-window protected undercount (needs lease
  substrate/migration; helper fails closed otherwise).
- W15-5 lenient stored-row cancel unreachable (strict-only
  validators) — loud invalid_signed_cancellation_scope.
- LOWs: bare `delete_company_skill` pub-but-unwired;
  verify_row pre-claim vs claimed-row re-read (no API write
  path); warn-only post-commit skill activity.

## Deferred loud (never fake success)

skills rename/import/policy gate, secrets proposals/
declarations mediation, D13-8 remainder, chat publications +
other providers + 48 mgmt, import waves + export, issues
deferred families, OAuth-AS (owner decision), Postgres proof.

## Counts

974 → 1006 enumerated (+32). Catalog 256 paths / 341 methods
unchanged (skills summary flipped to honest "delete").
Inventory addendum appended from contract §7.

Known flakes unchanged (isolated-green): adapters
hermes/gemini parallel-load; server ETXTBSY spawn race.
