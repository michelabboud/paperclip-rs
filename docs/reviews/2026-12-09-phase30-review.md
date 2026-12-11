# Phase 30 review — patch shared-tx + approval-in-tx (checkpoint/0.1.32)

Date: 2026-12-11. Base: `checkpoint/0.1.31` (1311 tests enumerated).
Result: **1315 tests enumerated** (coordinator `--list` verified;
full workspace run 1315 passed / 0 failed — both known flakes
passed in-run). Zero new routes (catalog unchanged 279/364),
zero new migrations (through 0050), zero new dependencies.

Workflow: 11 agents (2 verify, architect, DB, U1, H2, INT,
security + correctness reviews, gap-fix, synthesis). Lane
ordering honored (DB alone first — Phase-28/29 lesson
applied). Reviews ran as independent session-model lanes
(muse-wonder ids still not in this session's catalog).

## Slice verdicts

- U1 patch shared-tx — PASS (E30-5…E30-10).
  `update_agent_with_bindings` composes in-tx cur-read +
  row update + plain sync + user sync in one transaction
  (both PG advisory keys, fixed order; wrappers unchanged).
  Route branches on adapterConfig presence: absent ⇒ plain
  `update_agent` (composed op never sees empty slices —
  no wipe risk); present ⇒ composed op. Phase-28
  snapshot/restore deleted (rollback replaces it); dead
  row→ref helpers deleted. Two route tests flipped to
  rollback assertions; 3 new store tests. E24-2 discharged
  for patch — the atomicity arc (Phase-28 compensation →
  Phase-29 create tx → Phase-30 patch tx) is complete on
  the agent-write paths.
- H2 approval-in-tx — PASS on the create path (E30-7/E30-8).
  The hire-approval insert AND the post-commit org-field
  update are folded into the composed create transaction
  (order create→plain→user→approval→org→commit; approval
  iff the explicit param is Some, payload built in-tx from
  the tx-minted id). Approval or org failure rolls back
  everything. One intended surface change ratified:
  negative budget on create now answers 409 pre-tx with
  zero residue instead of persisting the agent first.
  Portability sibling EXCLUDED (E30-8): it runs inside
  `import_apply_atomic`'s batch tx and never calls the
  composed op; H1b compensation retained there with the
  batch asymmetry recorded loud.

## Reviews

Both lanes COMPLIANT — no BLOCKER, no MEDIUM. Gap-fix made
zero edits (no fixable findings; four LOW dispositions
deferred per lane rules). INT counts describe the final
tree (gap-fix changed no code; INT log postdates last
source mtime).

## Carried LOWs (loud, deferred)

Patch `unreachable!()` at `routes_core.rs:1429` —
unreachable today by construction (both resolves key off
the same adapterConfig presence); fixing needs an
enumeration amendment. Decoupled `pending_approval` /
approval params at store level (E30-7 pinned; sole caller
consistent, no forgery path). Post-commit pool `get_agent`
failure after a landed commit (inherited mirror pattern;
client sees 500, retry may duplicate). Portability
batch-compensation asymmetry (failure on agent N
compensates only N). Standing: producers/decideReads,
connection arm (E24-8), Blockers A–D, D1, D6, OAuth-AS,
PG proof 0006–0050, skills remote arms (SSRF).

## Coordinator gates (0.1.32)

fmt `--check` clean; enumeration exactly 1315; full workspace
1315 passed / 0 failed (both known flakes passed in-run);
clippy `-D warnings` clean; audit 0 vulnerabilities (1
allowed chrono RUSTSEC-2026-0543); zero dependency changes
(Cargo.lock version-only); both smokes PASS; scenarios 10/10.

Dispositions: contract §13. Inventory: §27 addendum. Next:
Phase 31 — smaller chunk per BACKLOG (skill-sources family
first candidate).
