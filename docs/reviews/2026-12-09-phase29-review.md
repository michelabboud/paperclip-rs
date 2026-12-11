# Phase 29 review — hire compensation + create shared-tx (checkpoint/0.1.31)

Date: 2026-12-11. Base: `checkpoint/0.1.30` (1305 tests enumerated).
Result: **1311 tests enumerated** (coordinator `--list` verified;
full workspace run 1311 passed / 0 failed — no flake fired).
Zero new routes (catalog unchanged 279/364), zero new
migrations (through 0050), zero new dependencies.

Workflow: 11 agents planned (2 verify, architect, DB, H1,
X1-route, INT, security + correctness reviews, gap-fix,
synthesis). The INT slot hit provider quota (429, reset
2026-12-11T19:35Z) and died; synthesis died the same way.
A journal resume replayed the cached failure instead of
re-running the failed slots. Coordinator substitution
(Phase-21 precedent, recorded loud in contract §13): INT
gates and a bounded self-review were run inline by the
coordinator after the quota reset. Muse-wonder ids remain
uncatalogued (Phase-21…28 precedent).

## Slice verdicts

- H1 hire-path compensation — PASS (E29-5…E29-8). The
  `:1375` site is create-pending's approval branch (after
  both syncs succeeded), not a sync-failure site — the
  contract's premise was corrected pre-lane by the
  architect. Both it and the portability sibling (import
  apply + teams install, `routes_portability.rs:3187`) now
  run the counted chain: terminate (failure counts) → purge
  plain → purge user, all attempted; chain success returns
  the original error, chain failure answers loud 500
  `agent hire compensation failed`. Trigger-recipe tests
  (SQLite BEFORE INSERT/UPDATE RAISE(ABORT)) pin both
  outcomes deterministically — this also closes the
  Phase-28 evidence gap class for the hire label. Flow B
  (decide/approve, zero syncs) untouched, recorded.
- X1 create shared-tx — PASS (E29-9…E29-13).
  `create_agent_with_bindings` composes agent insert +
  plain sync + user sync in ONE transaction via three
  private `_on` extractions; public ops keep signatures
  and commit points. PG locks: both existing advisory keys
  in fixed order (deadlock-free vs standalone syncs, which
  never wait on a second key); SQLite `BEGIN IMMEDIATE`.
  Any step failure rolls back row + both binding sets —
  the Phase-28 compensation invocation is removed on the
  create path (post-rollback there is nothing to
  compensate; helper kept live for H1). Four Phase-28
  create tests flipped by design to zero-rows rollback
  assertions (E29-12; 409/error text unchanged). Patch
  path remains Phase-28 snapshot/restore compensation —
  shared-tx patch deferred loud pending executor extension
  to `update_agent`. E24-2/E28-10 discharged create-side.

## Coordinator self-review (substituted lanes)

Opened and verified inline: hire chain site (match Ok⇒
original error, Err⇒compensation 500), composed op body
(pre-tx validation, both PG keys in E29-9 order,
insert→plain→user→commit, post-commit re-read), create
switch site. No finding beyond the §12 pins; no code
changed by the review.

## Carried items (loud)

Patch-path shared-tx deferred (compensated until executor
extends); hire Flow B has no syncs to compensate;
compensation-failure⇒500 on the CREATE path is now
structurally unreachable post-X1 (rollback instead) but
the hire-label 500 is runtime-tested via triggers.
Standing: producers/decideReads, connection arm (E24-8),
shared-tx hire, Blockers A–D, D1, D6, OAuth-AS, PG proof
0006–0050, skills remote arms (SSRF).

## Coordinator gates (0.1.31)

fmt `--check` clean; enumeration exactly 1311; full workspace
1311 passed / 0 failed (both known flakes absent this run);
clippy `-D warnings` clean; audit 0 vulnerabilities (1
allowed chrono RUSTSEC-2026-0543); zero dependency changes
(Cargo.lock version-only); both smokes PASS; scenarios 10/10.

Dispositions: contract §13. Inventory: §26 addendum. Next:
Phase 30 — smaller chunk per BACKLOG.
