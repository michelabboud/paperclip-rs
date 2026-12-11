# Phase 30 contract — patch shared-tx + approval-in-tx (0.1.32)

Smaller chunk per owner direction (2 slices, both atomicity
family). U1 extends the Phase-29 composed transaction to the
PATCH path (E24-2 remainder). H2 folds the pending-approval
insert into the create transaction, closing the last
compensated window on the create-pending branch.

Base: `checkpoint/0.1.31` (1311 tests enumerated, catalog 279
distinct paths / 364 ops — HANDOFF.md:3-9, opened). Migrations
through 0050. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- Phase-29 composed op: `create_agent_with_bindings`
  (db `lib.rs:1206` region — opened at Phase-29 close-out:
  pre-tx blank-ref validation → BEGIN IMMEDIATE / both PG
  advisory keys in fixed order → `create_agent_on` →
  `sync_secret_refs_on` → `sync_user_secret_declarations_on`
  → commit → post-commit `get_agent`). Public wrappers keep
  signatures/commit points via `_on` bodies (E29-10) — U1
  mirrors exactly this pattern for update.
- Patch path today: snapshot both sets → `update_agent` →
  plain sync → user sync → restore-on-second-failure
  (Phase-28 E28-8/9, routes_core.rs patch region).
- Approval insert: `create_approval` store op (V-lane pins
  signature/body + callers); create-pending flow calls it
  post-commit with H1 compensation on failure
  (routes_core.rs:1360-1385 region, opened Phase-29).
  Portability sibling same shape (routes_portability.rs
  :3187 region) — H2 scope decision per §12 (create path
  only default).

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| U1 | L-DB then L-SRV (sequential) | `update_agent_with_bindings` composed op (extract `update_agent_on`); patch route switches; snapshot/restore removed on patch | secrets-widening (remainder) — shared-tx patch (E24-2 remainder) | GO per §5.1 pins |
| H2 | L-DB then L-SRV (sequential, after U1 DB if same file) | Optional approval insert inside composed create tx (pending branch); H1 chain on that branch becomes unreachable safety net or is removed per §12 | secrets-widening (remainder) — approval-in-tx | GO per §5.2 pins; portability sibling per §12 bound |

## 3. Store ops

### 3.1 U1 — one composed op, mirror pattern

Extract `update_agent_on(conn, ...)` from `update_agent`
body verbatim (public wrapper unchanged). New
`update_agent_with_bindings(company_id, agent_id, patch
fields..., plain_refs, user_refs) -> StoreResult<Agent>`:
pre-tx validations preserved at wrapper level as today →
serialized begin (BEGIN IMMEDIATE / both PG keys fixed
order E29-9) → update_on → plain_on(replace_all=true) →
user_on(replace_all=true) → commit → post-commit re-read.
Snapshot/restore call sites removed (patch route);
`list_agent_user_secret_declarations` keeps its Phase-28
caller? If patch was sole caller, op stays (tested,
bounded) — removal only via §12 with caller evidence.

### 3.2 H2 — approval joins composed create

`create_agent_with_bindings` gains the approval insert
inside the same tx when `pending_approval` is true
(approval row fields per `create_approval` body ported to
an `_on` helper; public op unchanged). Signature change
allowed here (Phase-29 op, few callers — V-lane enumerates;
callers updated in-lane). Portability sibling: §12 decides
include (same composed op) or leave compensated.

## 4. Routes

### 4.1 U1 — patch switches to composed op

Pre-write resolves/validations unchanged. Failure inside
tx ⇒ rollback (old config AND old bindings intact);
surfaces preserved exactly (409 duplicate configPath etc.
per Phase-28/29 pins). Phase-28 patch tests flip by design
to rollback assertions (named in §12; patch restore test
becomes rollback test).

### 4.2 H2 — pending branch loses its compensation window

Create-pending: composed op (now incl. approval) replaces
insert+syncs+approval+H1-chain. Approval-insert failure ⇒
full rollback (no agent/bindings/approval). Error surfaces
preserved (`create_approval` error mapping today). H1
chain remains for portability sibling if §12 excludes it.

## 5. Tests

- U1 store tests (extend `phase29_store.rs`): composed
  update happy (row+sets replaced atomically); second-sync
  conflict ⇒ old row + old bindings intact; plain failure
  ⇒ intact likewise.
- U1 route tests: Phase-28 patch-restore test flips to
  rollback assertion (§12-named); other writer tests green
  unmodified.
- H2 store test: pending composed create with approval
  failure injection (duplicate/conflict per `create_approval`
  semantics) ⇒ zero residue.
- H2 route tests: Phase-29 trigger tests for create-pending
  flip by design (§12-named) to rollback assertions;
  portability suites green either way.
- Enumeration: 1311 + new − 0 flips outside §12-named set.

## 6. Deferred loud / owner gates

- Standing: producers/decideReads, connection arm (E24-8),
  Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0050,
  skills remote arms (SSRF), chat remainder, skill-sources
  family (Phase-31 candidate).

## 7. Inventory block (verbatim append to phase11-inventory §27)

### 27. Phase 30 addendum (2026-12-09-phase30-contract)

| Slice id | Routes | Phase-30 classification |
|---|---|---|
| secrets-widening (remainder) — shared-tx patch (U1) | 0 new | PRESENT DIVERGENT-BOUNDED (update_agent_with_bindings composes row update + both syncs in one tx via update_agent_on extraction; second-sync failure rolls back to old config+bindings; patch snapshot/restore removed; E24-2 discharged for patch) |
| secrets-widening (remainder) — approval-in-tx (H2) | 0 new | PRESENT DIVERGENT-BOUNDED (pending-approval insert joins composed create tx; approval failure rolls back agent+bindings+approval; H1 chain retained only where §12 leaves it (portability sibling); create-pending window closed) |

## 8. Acceptance gates (normative, Phase 30)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1311 tests enumerated, 0
   failed**. Final = 1311 + new (§5) − flips in §12-named set.
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes; audit 1 allowed chrono.
5. Both smokes PASS; scenarios 10/10 at 0.1.32.
6. Catalog unchanged 279/364 (INT recount).

### 8.1 Pins

Any flip beyond §12-named = BLOCKED → amendment first.

## 9. Coordinator defaults (stand unless §12 amends)

- E30-1: U1 mirrors E29-10 pattern exactly (extract `_on`,
  wrappers unchanged).
- E30-2: H2 create path only; portability sibling stays
  H1-compensated unless §12 includes it with evidence.
- E30-3: `list_agent_user_secret_declarations` retained
  even if patch was sole caller (tested op, no removal
  churn) unless §12 proves dead with evidence.
- E30-4: no new migrations/ops beyond the two composed ops.

## 10. Research-lane obligations

V1 (U1): `update_agent` body + callers, patch route flow
(snapshot sites), lock keys. V2 (H2): `create_approval`
body/callers, composed-op callers, portability create flow
shape. Contradiction = BLOCKED → amendment.

## 11. Amendment protocol (binding until close-out)

As Phase-29 §11.

## 12. Coordinator amendment (recorded pre-lane, 0.1.32)

Recorded 2026-12-09 (architect lane, pre-lane) from the
V1 (U1 patch-path) and V2 (H2 approval/portability)
verify results, diffed against §1/§3/§4/§5. No
irreconcilable contradiction: both lanes GO with the
pins below. Lane order is load-bearing: L-DB alone
first (U1 extraction, then H2 on top of it in the same
file), then L-SRV-U1, then L-SRV-H2.

V-diff outcomes. V1: every §1/§3.1/§4.1 substrate claim
re-verified in opened bodies (`update_agent`
db `lib.rs:6016-6044`, composed op `:1206-1265`, patch
route `routes_core.rs:1418-1564`); gaps were
underspecification only, pinned in E30-5/E30-6. V2:
`create_approval` body/callers and composed-op callers
verified (`lib.rs:3922-3947`, `:1206-1217`); one
material gap (C1, org-field update between composed
commit and approval) resolved by folding that update
into the tx (E30-7) instead of narrowing §4.2; C2
portability wording infeasible as written, resolved
EXCLUDE (E30-8); C3/C4/C5 pinned in E30-7/E30-8 and
amend §5 test wording as noted.

### E30-5 U1 store op — exact signatures (resolves V1 4a/4b/4c)

```rust
// Extracted verbatim from get_agent (lib.rs:2991-2998:
// SELECT, agent_from mapping, NotFound `agent {id}`).
async fn get_agent_on(conn: &mut sqlx::AnyConnection,
    id: Uuid) -> StoreResult<Agent>

// Verbatim UPDATE (lib.rs:6027-6042); cur via
// get_agent_on(conn, …) INSIDE the tx (read-your-tx
// after BEGIN IMMEDIATE — pinned over the pool
// pre-tx read). Budget<0 Conflict check stays OUT
// at wrapper/pre-tx level (mirror blank-ref check).
async fn update_agent_on(conn: &mut sqlx::AnyConnection,
    id: Uuid, upd: AgentUpdate) -> StoreResult<()>

pub async fn get_agent(&self, id: Uuid)
    -> StoreResult<Agent>   // delegates: acquire conn
                            // -> get_agent_on (mirror
                            // create_agent lib.rs:1111)
pub async fn update_agent(&self, id: Uuid,
    upd: AgentUpdate) -> StoreResult<Agent>
                            // signature unchanged:
                            // budget check -> acquire
                            // -> update_agent_on ->
                            // pool get_agent
pub async fn update_agent_with_bindings(&self,
    company_id: Uuid, agent_id: Uuid, upd: AgentUpdate,
    plain_refs: &[SecretRef],
    user_refs: &[UserSecretDeclarationRef])
    -> StoreResult<Agent>
```

Composed body: pre-tx budget<0 `Conflict` verbatim
(`lib.rs:6019-6025`) + blank-user-ref loop verbatim
(`lib.rs:1218-1228`) → SQLite `BEGIN IMMEDIATE` /
Postgres `pg_advisory_xact_lock` `sync_secret_refs:
{company_id}` FIRST, `sync_user_secret_declarations:
{company_id}` SECOND → `update_agent_on` →
`sync_secret_refs_on(replace_all=true)` →
`sync_user_secret_declarations_on(replace_all=true,
None)` → commit → pool `get_agent`. `AgentUpdate` by
value is the patch-fields parameter (no flattened
fields). AdapterConfig-absent case (V1 4a, load-bearing
wipe risk): the route branches (E30-6); the composed
op treats both slices as authoritative replace-all
sets and must never be called with empty slices for an
absent-adapterConfig PATCH.

### E30-6 U1 route, flip list, helper deletions (resolves V1 4d/4e)

Patch route: resolves (`routes_core.rs:1463-1489`) and
`upd` construction (`:1515-1525`) unchanged. Present
adapterConfig (`plain_refs.is_some()`) ⇒ composed op;
absent ⇒ existing `update_agent` only (also avoids PG
locks on name/title-only self-patches). DELETE snapshot
block (`:1490-1514`) and restore block (`:1540-1562`);
the restore-500 branch becomes unreachable by design
(rollback replaces it). Surfaces preserved: duplicate
configPath `Conflict` ×2 in the `_on` bodies ⇒ 409 via
`ApiError::from` as today; blank-ref `InvalidData` now
pre-tx inside the composed op, same surface, row
untouched either way.

Named flips (the complete U1 flip set; §4.1's singular
"restore test" is amended — TWO tests flip because
§4.1 changes the keeps-new-config posture):

- `patch_plain_sync_failure_keeps_new_config_and_old_bindings`
  (`routes_declaration_writers.rs:1242`) → rename
  `patch_plain_sync_failure_rolls_back_old_config_and_bindings`;
  stored adapterConfig == OLD config (assertions
  `:1278-1279` flip); 409 and old-bindings assertions
  unchanged.
- `patch_second_sync_failure_restores_both_prior_sets`
  (`routes_declaration_writers.rs:1562`) → rename
  `patch_second_sync_failure_rolls_back_both_prior_sets`;
  stored == OLD/prior config (assertions `:1622-1626`
  flip); tuple-identical priors now hold via rollback;
  409 + error text (`:1603-1610`) preserved.

DELETE dead private helpers `secret_refs_from_binding_rows`
(`routes_core.rs:1212-1241`) and
`user_refs_from_declaration_rows` (`:1248-1262`) —
sole callers were the snapshot (`:1509-1510`); leaving
them fails clippy `-D warnings`. KEEP
`sync_agent_secret_refs` / `sync_agent_user_secret_declarations`
wrappers (still called by `compensate_create_sync_failure`
`:1196-1197`).

### E30-7 H2 store op — signatures, payload, org-fold (resolves V2 C1/C5)

```rust
// Verbatim INSERT (lib.rs:3932-3945), executor-bound,
// caller-minted id, returns (). No get re-read in-tx.
async fn create_approval_on(
    conn: &mut sqlx::AnyConnection, id: Uuid,
    company_id: Uuid, approval_type: &ApprovalType,
    requested_by_agent_id: Option<Uuid>,
    requested_by_user_id: Option<&str>,
    payload: &Value) -> StoreResult<()>

pub async fn create_approval(...) -> StoreResult<Approval>
    // signature unchanged: mint id -> acquire ->
    // create_approval_on -> pool get_approval

pub async fn create_agent_with_bindings(&self,
    company_id: Uuid, name: &str, role: AgentRole,
    adapter_type: &AdapterType, adapter_config: &Value,
    created_by_user_id: Option<&str>,
    pending_approval: bool,
    hire_approval_requested_by_user: Option<&str>,
    org_update: Option<AgentUpdate>,
    plain_refs: &[SecretRef],
    user_refs: &[UserSecretDeclarationRef])
    -> StoreResult<Agent>
```

In-tx order (after existing pre-tx blank-ref loop and
`BEGIN IMMEDIATE` / both PG keys): `create_agent_on` →
plain_on → user_on → approval (iff
`hire_approval_requested_by_user` is `Some`:
`create_approval_on(&mut tx, new_id(), company_id,
&ApprovalType::HireAgent, None, Some(req_by),
&json!({"agentId": id.to_string()}))` — payload built
in-tx because it embeds the tx-minted agent id) →
`update_agent_on` (iff `org_update` is `Some`) →
commit → pool `get_agent`. Pre-tx adds the verbatim
budget<0 `Conflict` check for `org_update`. Approval
inserts iff the new param is `Some` (explicit param,
V2 option B — NOT derived from the `pending_approval`
bool, which is retained solely for status selection in
`create_agent_on`); the route guarantees
`Some(created_by)` iff pending (§4.2/E30-8).

C1 resolution: §1's create-pending description omits
the post-commit org-field `update_agent`
(`routes_core.rs:1337-1351`) between the composed
commit and the approval insert; folding approval in-tx alone would
leave that window (failure ⇒ pending agent+approval
persisted, violating §4.2). Pinned instead: the org
update folds into the same tx via U1's
`update_agent_on` (lane order guarantees the substrate
exists), so approval failure AND org-update failure
both roll back agent+bindings+approval fully — §4.2
holds literally. Note the intended surface change: a
negative budget on create now answers 409 pre-tx with
zero residue (today: 409 after the composed commit,
agent persisted). Signature-change callers updated
in-lane (§3.2): production exactly 1
(`routes_core.rs:1322`, updated by L-SRV-H2) and tests
exactly 5 (`phase29_store.rs:133,186,223,261,303`,
updated by L-DB, passing `None, None`); return type
unchanged (`Agent`; the route discards `Approval`).

### E30-8 H2 route, flip list, portability EXCLUDE (resolves V2 C2/C3/C4)

Route: delete the post-commit org block
(`routes_core.rs:1337-1351`) → `org_update` param
(`Some(AgentUpdate{title, reports_to, capabilities,
budget_monthly_cents: budget, ..Default::default()})`
iff any present, else `None` — same condition as
today); delete the pending approval+H1 block
(`:1352-1387`) → `hire_approval_requested_by_user`
param. Error propagation stays `?` →
`ApiError::from` (trigger abort still surfaces the
generic internal 500). The `compensate_create_sync_failure`
invocation on this branch is removed; the helper itself
STAYS live (portability caller).

Named flips (complete H2 flip set):

- `hire_approval_failure_terminates_and_purges_both_binding_sets`
  (`routes_declaration_writers.rs:1638`) → rename
  `hire_approval_failure_rolls_back_create`; assertions
  flip to 0 agents, 0 bindings, 0 declarations, 0
  approval rows; 500 generic surface (`:1674-1675`)
  preserved.
- `hire_compensation_terminate_failure_still_purges_bindings`
  (`routes_declaration_writers.rs:1691`) → repurpose
  in place as `hire_org_update_failure_rolls_back_create`:
  keep the `BEFORE UPDATE ON agents` abort trigger
  recipe (drop the approvals trigger), send a create
  carrying a title (so `org_update` is `Some`), assert
  500 generic + 0 agents/bindings/declarations/
  approvals. The terminate step no longer exists on
  this path; the repurposed test pins the C1 fold.
  (Rename/repurpose, not deletion: enumeration-neutral.)

§5 amendment (C4): `create_approval` is a plain INSERT
with fresh id — no duplicate/conflict semantics exist.
The H2 store test injects failure with an abort trigger
on `approvals` INSERT inside the composed tx (route-test
recipe `routes_declaration_writers.rs:1646-1652`) and
asserts zero residue. U1 store tests reuse the
duplicate-config_path ⇒ `Conflict` injection
(`phase29_store.rs:177-212` pattern). New tests: U1 ×3
(happy; plain failure; second-sync conflict — old row +
both sets intact), H2 ×1 (approval trigger ⇒ zero
residue). Expected enumeration: 1311 + 4 new − 0
deletions = **1315**; renames/repurposes above are the
complete flip set — any other flip is §8.1 BLOCKED.

Portability: EXCLUDED from H2 (E30-2 default stands;
§3.2 "same composed op" is infeasible as worded — V2
C2). Evidence: import apply (`routes_portability.rs:
3311-3344`) and teams install (`routes_catalog.rs:
1650-1653`) call `import_apply_atomic` /
`import_agents_atomic` (batch tx, direct agent INSERTs,
never `create_agent_with_bindings`), then
`create_pending_hire_approvals` (`routes_portability.rs:
3159-3210`) post-commit with the H1b chain. Including
it would mean new work inside `import_apply_atomic`'s
batch tx — out of scope. H1b chain and portability
suites unchanged; the pre-existing bounded asymmetry
(batch committed; failure on agent N compensates only
N) is retained and recorded, not fixed here.

### E30-9 `list_agent_user_secret_declarations` retention verdict

RETAINED (E30-3 stands). Post-U1 its sole production
caller (patch snapshot, `routes_core.rs:1505`) is gone,
leaving zero production callers, but test callers keep
it live (`phase28_store.rs:215,242,247`,
`phase29_store.rs:164`, `routes_declaration_writers.rs:
1500` — opened/verified). Tested bounded op
(`lib.rs:19535-19550`); no removal churn in Phase 30.
This verdict covers only the store op — the route-side
snapshot helpers are deleted per E30-6.

### E30-10 Lane pins (summary; E30-5..E30-9 above govern)

- L-DB (alone, first): `get_agent_on` extraction +
  `get_agent` delegation; `update_agent_on` verbatim +
  `update_agent` wrapper (signature/commit point
  unchanged); `update_agent_with_bindings` per E30-5;
  `create_approval_on` verbatim + `create_approval`
  wrapper unchanged; `create_agent_with_bindings`
  gains the two params and in-tx approval + org steps
  per E30-7; update the 5 `phase29_store.rs` call sites
  (`None, None`); add U1 ×3 + H2 ×1 store tests per
  E30-8. Do NOT touch server routes. Workspace will
  not compile the server crate until L-SRV-H2 updates
  its sole caller — expected mid-sequence, not a defect.
- L-SRV-U1: patch branch + snapshot/restore deletion +
  dead-helper deletion per E30-6; flip the 2 named
  patch route tests. No store changes.
- L-SRV-H2: create-route param wiring + block deletions
  per E30-8; flip/repurpose the 2 named hire route
  tests. Portability/catalog untouched. If grepping
  for the org-fold surfaces any other test asserting
  the old keeps-new-config / persists-after-failure
  posture, STOP — §8.1 BLOCKED → amendment first.

## 13. Close-out dispositions (coordinator, 0.1.32)

- **U1 PASS (E30-5..E30-10).** `update_agent_with_bindings`
  composes row update + both syncs in one tx (get_agent_on
  cur-read in-tx; wrappers unchanged); patch route branches
  on adapterConfig presence (absent ⇒ plain update, no
  empty-slice wipe); snapshot/restore + dead helpers
  deleted; 2 route tests flipped to rollback assertions.
  E24-2 discharged for patch. `list_agent_user_secret_
  declarations` retained (zero prod callers, test-live).
- **H2 PASS create path (E30-7/E30-8).** Approval insert +
  org-field update folded into the composed create tx
  (order create→plain→user→approval→org→commit; approval
  iff explicit param Some, payload built in-tx); approval
  or org failure rolls back everything; 2 hire tests
  flipped/repurposed. Intended surface change ratified:
  negative budget on create now 409s pre-tx with zero
  residue (was 409 post-commit with agent persisted).
  Portability sibling EXCLUDED per E30-8 (batch-tx shape):
  H1b compensation retained there, asymmetry recorded.
- **Reviews COMPLIANT both lanes; gap-fix zero edits**
  (INT counts describe the final tree — gap-fix changed
  no code; both known flakes passed in-run at INT).
- **Carried LOWs loud:** patch `unreachable!()` at
  routes_core.rs:1429 (unreachable today by construction;
  fix needs enumeration amendment); decoupled
  pending/approval params at store level (E30-7 pinned;
  sole caller consistent, no forgery path); post-commit
  pool `get_agent` failure after landed commit (inherited
  mirror pattern, retry may duplicate); portability
  batch-compensation asymmetry (agent N only). Standing:
  producers/decideReads, connection arm, Blockers A–D,
  D1, D6, OAuth-AS, PG proof 0006–0050.
