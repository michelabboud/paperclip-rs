# Phase 29 contract — hire-path compensation + create shared-tx (0.1.31)

Smaller chunk per owner direction (2 slices). H1 closes the
Phase-28 recorded hole: the hire-approval path still swallows
terminate failures (`let _ =`, `routes_core.rs:1375`) and
skips compensation. X1 lands the first shared-tx increment
(E24-2/E25-11/E28-10 root fix) on the CREATE path: agent row
+ both binding syncs in one store transaction.

Base: `checkpoint/0.1.30` (1305 tests enumerated, catalog 279
distinct paths / 364 ops — HANDOFF.md:3-9, opened). Migrations
through 0050. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- Compensation helper (Phase 28): `compensate_create_sync_failure`
  (`routes_core.rs:1182` region) + patch snapshot/restore;
  hire path at `:1375` still `let _ = state.store.
  terminate_agent(agent.id).await` (grep opened this
  contract). Hire-approval upstream wraps row + both syncs
  in one tx (E28-10 parity record).
- Store tx pattern: ops open `BEGIN IMMEDIATE` (SQLite) /
  `pg_advisory_xact_lock` (PG) internally
  (`sync_user_secret_declarations_for_target` db `lib.rs:9360`
  region; plain twin `:9603` region, Phase-25). Executor
  abstraction: V-lane pins how ops acquire connections
  (`pool()` vs tx handle) — composition feasibility hinges
  on it.
- Agent write ops: `create_agent` / `update_agent` store ops
  (V-lane pins signatures + internal tx behavior).

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| H1 | L-SRV | Hire-approval path: same compensation chain as create (terminate counted, purge both sets, loud 500 on chain failure; original-error preservation) | secrets-widening (remainder) — hire parity (E28-8 scope hole) | GO per §5.1 pins |
| X1 | L-DB then L-SRV (sequential) | ONE composed store op: agent insert + plain sync + user sync in a single tx (create path); route switches create to it; compensation becomes safety net | secrets-widening (remainder) — shared-tx create (E24-2/E28-10) | GO per §5.2 pins; patch path stays compensated, deferred loud |

## 3. Store ops

### 3.1 H1 — zero new ops (reuse Phase-28 helper/ops; generalize helper if needed inside server crate).

### 3.2 X1 — one composed op

`create_agent_with_bindings(...)` (name per §12 pin):
single tx = serialized begin (house pattern) → agent-row
insert (same semantics as `create_agent`) → plain
`sync_secret_refs` body → user declarations sync body →
commit. Internal bodies refactored to executor-taking
helpers; existing public ops keep signatures (other callers
unaffected). Lock ordering: ONE company lock for the whole
tx (pin key set — V-lane/architect: advisory key must cover
both sync lock domains or document why one suffices;
deadlock discipline vs per-sync locks in concurrent
requests). PG branch argued from shared DDL/tx code only
(live proof deferred standing).

## 4. Routes

### 4.1 H1 — hire-approval failure paths gain E28-8 chain

V-lane pins the Rust hire flow (which syncs run, order,
current failure surfaces). Compensation mirrors create:
terminate (counted) → purge plain (&[]) → purge user (&[]),
all attempted; chain ok ⇒ original error; chain fail ⇒
`ApiError::internal` 500. If hire runs only ONE sync sync,
purge both anyway (no-op-safe), per E28-8 precedent.

### 4.2 X1 — create route swaps to composed op

Pre-write validation/resolution unchanged (collector,
S7, existence/scoping — all pre-tx). Failure inside the
composed tx ⇒ whole rollback (no agent, no bindings);
route surface = the pinned error mapping of the failing
step (409 duplicate configPath etc. — preserve today's
surfaces exactly; V-lane pins each). Phase-28 compensation
on create becomes unreachable-by-construction safety net:
KEEP it (defense in depth) or remove if §12 proves dead —
§12 decides loud; patch path compensation unchanged.

## 5. Tests

- H1 route test: hire-approval second-sync failure ⇒
  terminated hire has zero bindings (same fault recipe as
  Phase-28: duplicate `env.GREETING` configPath; V-lane
  confirms recipe applies on hire path or pins its own).
- X1 store tests (new `phase29_store.rs`): composed create
  happy (row + both sets, one tx); user-sync conflict ⇒
  rollback leaves NO agent row and NO plain bindings;
  plain-sync failure ⇒ rollback likewise; company isolation.
- X1 route tests: existing Phase-24/25/28 writer tests stay
  green unmodified (behavioral parity); new rollback test
  via duplicate-configPath recipe asserting zero residue
  WITHOUT relying on compensation (store-level count).
- Enumeration: 1305 + new − 0 flips outside §12 pins.

## 6. Deferred loud / owner gates

- Patch-path shared-tx (compensated until executor refactor
  extends); hire-path shared-tx (compensated in H1).
- Standing: producers/decideReads, connection arm (E24-8),
  Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0050,
  skills remote arms (SSRF), chat remainder.

## 7. Inventory block (verbatim append to phase11-inventory §26)

### 26. Phase 29 addendum (2026-12-09-phase29-contract)

| Slice id | Routes | Phase-29 classification |
|---|---|---|
| secrets-widening (remainder) — hire parity (H1) | 0 new | PRESENT DIVERGENT-BOUNDED (hire-approval failure runs E28-8 compensation chain: counted terminate, purge both binding sets, loud 500 on chain failure; swallowed-terminate hole closed) |
| secrets-widening (remainder) — shared-tx create (X1) | 0 new | PRESENT DIVERGENT-BOUNDED (create_agent_with_bindings: agent row + plain sync + user sync in one tx, failure rolls back all; patch path remains compensation-based ABSENT-FEASIBLE deferred loud; E24-2/E28-10 create-side discharged) |

## 8. Acceptance gates (normative, Phase 29)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1305 tests enumerated**
   (1304 passed + 1 isolated-green timing flake at base).
   Final = 1305 + new (§5) − 0 flips outside §12 pins.
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes; audit 1 allowed chrono.
5. Both smokes PASS; scenarios 10/10 at 0.1.31.
6. Catalog unchanged 279/364 (INT recount).

### 8.1 Pins

Any flip = BLOCKED → §12 amendment first. Executor refactor
touching OTHER callers' behavior = BLOCKED trigger.

## 9. Coordinator defaults (stand unless §12 amends)

- E29-1: X1 create-path only; patch compensation stands.
- E29-2: compensation kept as safety net post-X1 (dead-code
  removal only via §12 proof).
- E29-3: one company lock for composed tx; key discipline
  pinned by architect from V-lane evidence.
- E29-4: no signature changes to existing public ops.

## 10. Research-lane obligations

V1 (H1): hire flow bodies both sides (Rust hire handler +
sync sites; upstream hire tx). V2 (X1): executor/tx
plumbing in db lib (how ops begin/commit; can bodies be
shared?), create_agent/update_agent internals, lock keys of
both syncs, all callers of the four ops. Contradiction =
BLOCKED → amendment.

## 11. Amendment protocol (binding until close-out)

As Phase-28 §11. BLOCKED: executor refactor unbounded
(>create-path ops); lock discipline cannot be made safe;
any unlisted flip.

## 12. Coordinator amendment (recorded pre-lane, 0.1.31)

Amended 2026-12-09 (architect lane; V1/V2 diff below).
E29-1 and E29-4 stand; E29-2 stands as amended by E29-11;
E29-3 is superseded by E29-9. §1/§4.1/§5 hire pins are
superseded by E29-5/E29-8; §5 parity claim is superseded
by E29-12 for the four named tests only.

- E29-5 (H1 site re-point; V1 diff): `routes_core.rs:1375`
  is in `create_agent`'s pending branch, AFTER both syncs
  succeeded (`:1327-1333`, both regardless of `pending`);
  its failure surface is `create_approval` failure only.
  Sync failures on that path are already compensated
  (`:1336`). Flow B (decide hook `:2256`, `/approve`) runs
  zero syncs and is OUT of H1 (no change, no test).
  Mechanism pin stands: terminate counted → purge plain
  (&[]) → purge user (&[]), all attempted; chain ok ⇒
  original error; chain fail ⇒ `ApiError::internal` 500.
- E29-6 (H1 sibling INCLUDED): identical hole at
  `routes_portability.rs:3187` (`create_pending_hire_approvals`,
  callers import apply `:3326` + teams install) gets the
  same chain via the same helper (`pub(crate)`); purges are
  no-op-safe where import/team agents carry no bindings.
  H1 closes both holes; neither stays swallowed.
- E29-7 (helper generalization): `compensate_create_sync_failure`
  gains a label parameter. Create caller keeps verbatim
  `agent create compensation failed`; both H1 sites use
  `agent hire compensation failed`. First-error order and
  500 surface unchanged. Private fn — E29-4 unaffected.
- E29-8 (H1 test recipe REPLACED; duplicate-`env.GREETING`
  recipe MUST NOT be used for `:1375` — it exercises the
  already-compensated sync path and passes pre-H1):
  discriminating recipe = pending company
  (`update_company(..., Some(true))`, precedent
  `routes_declaration_writers.rs:583`) + one plain + one
  user binding + SQLite trigger via `store.pool()`
  (`BEFORE INSERT ON approvals ... RAISE(ABORT, ...)`)
  installed before the request, dropped after. Post-H1:
  agent `terminated`, both binding counts 0, original
  `create_approval` error preserved (pre-H1: bindings
  remain). Second pin: add `BEFORE UPDATE ON agents`
  abort trigger ⇒ terminate counted-fails, purges still
  attempted, response = 500 hire-compensation text.
- E29-9 (X1 lock; supersedes E29-3 literal one-lock):
  Option A — composed tx takes BOTH existing PG keys in
  fixed body order, `sync_secret_refs:{cid}` then
  `sync_user_secret_declarations:{cid}`. Deadlock-free:
  standalone syncs hold one key and never wait for the
  second; composed holds both in fixed order. SQLite:
  `BEGIN IMMEDIATE` unchanged. Serialized begin is copied
  from the syncs, NOT `import_apply_atomic`'s deferred
  begin.
- E29-10 (X1 composed op, insert-only): exactly
  `create_agent_with_bindings(company_id: Uuid, name: &str,
  role: AgentRole, adapter_type: &AdapterType,
  adapter_config: &Value, created_by_user_id: Option<&str>,
  pending_approval: bool, plain_refs: &[SecretRef],
  user_refs: &[UserSecretDeclarationRef]) -> StoreResult<Agent>`.
  Pre-tx: shared blank-ref validation (user refs) before
  begin (no lock on invalid, as today). One tx: agent
  INSERT (caller-minted id, SQL/binds verbatim from
  `lib.rs:1116-1131` on `conn`) → plain `_on` body
  (`:9672-9801` verbatim minus commit) → user `_on` body
  (`:9505-9603` verbatim minus validation/commit) →
  commit → `get_agent` on pool post-commit (never
  pre-commit). Any `?` drops tx: no agent, no bindings.
  Out of tx, route unchanged: org-field `update_agent`
  (`routes_core.rs:1345`) and H1 approval site. NO
  `update_agent` extraction. Public `create_agent` +
  both sync wrappers keep signatures, validation
  placement, and commit points (E29-4), refactored onto
  the `_on` bodies (`create_agent` via acquired conn).
- E29-11 (compensation retention; E29-2 as amended):
  helper KEPT — live for H1/H1b. Its create-path
  invocation is REMOVED when the route switches to the
  composed op (§12 proof: drop-rollback leaves no agent,
  so chaining would mask the original error). Patch
  snapshot/restore untouched.
- E29-12 (§5 flip pin, X1 only): four Phase-28 create
  tests flip BY DESIGN to rollback assertions
  (`list_agents` len 1 terminated → 0 rows; 409 + error
  text unchanged; rename to `*_rolls_back*`):
  `sync_failure_on_create_terminates_agent`,
  `plain_sync_failure_on_create_terminates_agent`,
  `plain_sync_runs_before_user_sync_on_create`,
  `create_second_sync_failure_purges_both_binding_sets`.
  Patch tests unchanged. Renames only — no count change.
- E29-13 (§11 assessment, bounded): NO trigger fires.
  DB lane = 3 private `_on` extractions + 1 new op in
  `lib.rs`; zero public signature or caller-behavior
  changes; lock safe per E29-9; flips only E29-12. Scope
  guard: touching `update_agent`, other callers, or any
  unlisted flip = BLOCKED report, not improvisation.

## 13. Close-out dispositions (coordinator, 0.1.31)

- **H1 PASS (E29-5/E29-6/E29-7/E29-8).** The `:1375` site is
  create-pending's approval branch AFTER syncs succeeded;
  both it and the portability sibling (`:3187`, import
  apply + teams install) now run the counted chain
  (terminate → purge plain → purge user, all attempted;
  happy ⇒ original error, chain-fail ⇒ loud 500
  `agent hire compensation failed`). Trigger-recipe tests
  pin both outcomes. Flow B (decide/approve, zero syncs)
  untouched, recorded.
- **X1 PASS create-side (E29-9/E29-10/E29-11/E29-12).**
  `create_agent_with_bindings`: 3 private `_on` extractions,
  public ops unchanged in signature/commit points; both PG
  lock keys in fixed order (E29-9 supersedes E29-3);
  create route switched, compensation invocation removed
  there (post-rollback nothing to compensate; helper KEPT
  for H1). Four Phase-28 create tests flipped by design to
  rollback assertions (E29-12). Patch path stays
  compensated — shared-tx patch ABSENT-FEASIBLE deferred
  loud; E24-2/E28-10 create-side discharged.
- **Process record (loud):** workflow INT + review lanes
  died on provider quota (429, reset 2026-12-11T19:35Z);
  resume replayed the cached failure instead of re-running
  the failed slots. Coordinator ran INT gates inline and a
  bounded self-review of the H1/X1 diff (Phase-21 precedent
  for lane substitution; muse-wonder still uncatalogued).
  No finding was suppressed by this substitution — gates
  below are the coordinator's own full runs.
