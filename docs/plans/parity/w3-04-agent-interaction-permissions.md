# W3-04 — Agent interaction permissions (GET/PATCH endpoint parity)

Builder plan. Follow `docs/guides/small-model-lanes.md`. TS source of truth:
`/home/michel/projects/paperclip` HEAD `d3d3628`. Research: workflow W3-04
(A–F reports + synthesis; coordinator anchor `tool-access.ts:2616` is wrong).

## Scope decision (frozen)

**(A) endpoint-only, explicitly inert.** Build GET/PATCH (validation, gates,
masked errors, in-tx audit, smuggle-guard verification) with parity-in-place
storage. **Stored denials will NOT yet block anything** — the veto evaluator
(`agentInteractionDenial` in TS `agent-interaction-policy.ts`, ~70 assert sites,
delivery recheck) is the named follow-up **W3-04b**. The route module header
must state this inertness where a reader will see it. (Synthesis recommended
(B) minimal evaluator in the same batch; frozen choice is (A) in this batch
because the evaluator touches `authorization.rs::decide` plus issue
create/comment paths — a separate blast radius. Dissent recorded here.)

Storage: **parity-in-place, no migration.** TS stores sparse boolean overrides
at `agents.permissions.interactions` JSONB (`packages/db/src/schema/agents.ts:49`).
Rust `agents.permissions` is TEXT NOT NULL DEFAULT '{}' (`0001_phase1.sql:84`)
and `Store::get_agent_permissions` exists (`lib.rs:5772`). No new table.

Explicit non-goal: `interaction_resolver_governance` column (0044) is a
different feature; do not read or write it here.

## TS facts (exact)

- 11 keys, canonical order (`packages/shared/src/agent-interaction-permissions.ts:3-15`):
  `canAssignTasksToAgents`, `canReceiveAssignmentsFromAgents`,
  `canAssignTasksToHumans`, `canMentionAgents`, `canReceiveMentionsFromAgents`,
  `canCommentOnOtherTasks`, `canReceiveCommentsFromAgents`, `canEditOtherTasks`,
  `canReceiveTaskEditsFromAgents`, `canConfigureOtherAgents`,
  `canReceiveConfigurationChangesFromAgents`.
- Default allow: effective value is `overrides[key] !== false` — only explicit
  stored `false` denies. Wire state `{agentId, companyId, overrides, effective}`;
  `overrides` sparse (absent key when empty — stored "none" is a *deleted*
  `interactions` key, never `{}`); `effective` always all 11 keys. GET never writes.
- Write = per-key MERGE patch (null deletes that one override; absent untouched;
  sibling keys in `agents.permissions` preserved; all-null removes `interactions`
  entirely; no-op patch still writes + audits). One UPDATE + one activity insert
  in one tx; realtime published post-commit.
- Routes: `GET`/`PATCH` `/api/agents/:id/interaction-permissions`
  (`server/src/routes/agent-interaction-permissions.ts`, mounted `app.ts:897`).
- Validation: strict object, each value `boolean|null|optional`, non-empty refine
  `"Provide at least one interaction permission"`; bad body → `400 {error:"Validation error", details:[...]}`.
  PATCH validates **before** any auth assert (400 even unauthenticated).
- Target chain: non-UUID-like id (v1–5 only, `agent-url-key.ts:3-8`) →
  `400 "Agent ID must be a UUID"`; missing agent OR no company access → identical
  masked `404 "Agent not found"`.
- GET gate: `decide agent_config:read` with scope `{agentId, targetAgentId}`;
  agent self-read allowed; denied → 403 dynamic explanation.
- PATCH chain: validate → 401 → board-only (`403 "Board access required"` +
  code/remediation) → plugin-origin refusal (`403 "Only human permission managers
  can change interaction permissions"`) → in-tx `decide users:manage_permissions`
  denied → 403 explanation → missing → `404 "Agent not found"` →
  `status==="pending_approval"` → `409 "Pending approval agent permissions cannot
  be changed before board approval"` → corrupt stored →
  `409 "Stored interaction permissions are invalid"` + `details:{code:"invalid_agent_interaction_permissions"}`.
- Audit: `action:"agent.interaction_permissions_updated"`, `entityType:"agent"`,
  `entityId:agentId`, `actorType:"user"`, `actorId: actor.userId ?? "local-board"`,
  `details:{before, after:overrides}` — inserted in the same tx as the update.
- Smuggle guard: generic agent create/update cannot set `interactions`
  (create rejects initial key; legacy update preserves-or-rejects with
  `403` + `code:"agent_interaction_permissions_separate_endpoint"`).

## Rust seams (verified this session)

- `Actor::{Board{user_id,company_ids,read_only_companies}, Agent{agent_id,company_id}, None}`
  (`auth.rs:84-123`); `require_board` message `"board access required"`
  (lowercase — house divergence from TS, see decisions); `require_company`
  (`auth.rs:225`) 404s inaccessible companies, 403s read-only boards.
- `assert_company_permission(state, actor, company_id, key)` (`routes_access.rs:634`)
  = require_company + instance-admin bypass + human-role grants + explicit grants.
  Use for `users:manage_permissions`.
- `authorization::decide` supports only `project:read` + `skill_config:update`
  (W3-06 research) — no `agent_config:read` semantics. Route-local gate instead (below).
- Smuggle guard is **vacuous** in Rust: `AgentUpdate` (`lib.rs:8917`) has no
  `permissions` field; `POST /companies/{cid}/agents` (`create_agent`,
  `routes_core.rs:1161`) never reads body `permissions`; `patch_agent`
  (`routes_core.rs`) never reads it either. Document; no guard code needed.
- `serde_json = "1.0.157"` workspace (no `preserve_order` at root) — objects are
  BTreeMap-ordered; emit all 11 `effective` keys; do not promise canonical wire order.

## Frozen divergence decisions

1. GET gate (route-local, after masked target resolution):
   - `Actor::None` → `401 "authentication required"` (before load; TS test gap noted).
   - `Actor::Agent{agent_id, company_id}`: self (`agent_id == path id`) and same
     company → allow; different company → masked `404 "Agent not found"`;
     other agent same company → `403 "agent config read access required"`.
   - `Actor::Board` → `require_company(agent.company_id)`; its `NotFound`
     (no access) remapped to masked `404 "Agent not found"`; read-only-board 403 stands (house).
2. PATCH board denial: house `require_board` body `403 "board access required"`
   (lowercase, no code/remediation) — accepted divergence, consistent with all
   Rust board-only routes (W3-06 precedent). TS-exact body NOT reproduced.
3. PATCH permission denial: `assert_company_permission(…, "users:manage_permissions")`
   house 403 (dynamic TS explanation not reproduced). Plugin-origin branch is
   vacuous (no such Rust actor) — comment in code, do not invent.
4. UUID check: strict form — length 36, hyphens at 8/13/18/23, hex
   digits elsewhere, version digit at index 14 in `'1'..='5'` **or `'7'`**.
   Else `400 "Agent ID must be a UUID"`. (Rust `Uuid::parse_str` accepts
   braced/urn forms TS rejects; do not use it for this check.)
   **Amended during build:** the Rust store mints v7 ids for every agent,
   so a v1–5-only gate 400s every real agent (caught by seeding tests).
   v7 acceptance is a documented divergence from TS `isUuidLike`; v6/nil/
   slug/braced stay rejected and pinned by test.
5. Corrupt stored (permissions JSON invalid, `interactions` present but not an
   object, or any `interactions` value non-boolean) → PATCH:
   `409 "Stored interaction permissions are invalid"` + `details:{code:"invalid_agent_interaction_permissions"}`.
   GET with corrupt stored: same 409 body (TS GET behavior untested; documented choice).
6. Audit atomicity: store method runs UPDATE + activity insert in one tx
   (`begin_write` + `log_activity_on` — make it `pub(crate)` or add a store method
   taking `&mut conn`; prefer a single store method, no visibility churn elsewhere).
   `actorId = board user_id ?? "local-board"`.
7. Smuggle guard: no code (vacuous, verified above). Test pins that generic
   `PATCH /api/agents/{id}` with a `permissions` body leaves stored overrides intact.

## Steps

### Step 1 — Store layer (`crates/paperclip-db/src/lib.rs`)

Add, near `get_agent_permissions` (~5772):

- `pub struct AgentInteractionState { company_id: Uuid, status: String, permissions: Value }`
  (status as stored text; route maps it).
- `get_agent_interaction_state(&self, agent_id: Uuid) -> StoreResult<Option<AgentInteractionState>>`
  — `SELECT company_id, status, permissions FROM agents WHERE id = ?` (by id only;
  company fencing is the route's masked-404 job). Invalid stored JSON → return raw
  text? Keep signature simple: parse with `serde_json::from_str`; on parse failure
  return `permissions: Value::Null` sentinel — NO. Instead add a `corrupt: bool`
  field? Cleaner: return the raw `String` and let the route + store-patch parse.
  **Frozen:** `permissions: String` (raw text); parsing/corruption rules live in one
  shared helper (server side for GET; store side for PATCH — see below).
- `pub enum ApplyInteractionsOutcome { Updated { before: Value, after: Value }, PendingApproval, CorruptStored, NotFound }`
  where `before`/`after` are the `interactions` sub-objects (sparse, `{}` when absent).
- `apply_agent_interaction_patch(&self, company_id: Uuid, agent_id: Uuid, patch: &[(String, Option<bool>)], actor_user_id: &str, at: DateTime-ish) -> StoreResult<ApplyInteractionsOutcome>`
  — one `begin_write` tx: `SELECT status, permissions … WHERE id=? AND company_id=?`
  (no row → `NotFound`); `status == "pending_approval"` → `PendingApproval`;
  parse permissions (invalid JSON / non-object / `interactions` non-object /
  non-bool value → `CorruptStored`); compute `before`; merge patch (Some(b) set,
  None delete); if merged empty remove `interactions` key else set it; `after` =
  merged object (post-delete form `{}` when removed); `UPDATE agents SET
  permissions=?, updated_at=? WHERE id=? AND company_id=?`; insert activity via
  `log_activity_on(&mut tx, …)` with action/entity/actor/details per spec;
  commit → `Updated{before, after}`.
  Timestamp param: follow existing store idiom (check a sibling method's `at`
  handling while writing; reuse it, no new time crate use).
- Corrupt-check helper in db: `fn parse_interactions(perms: &Value) -> Result<Map<String,bool>, ()>`
  procured inside the patch method (not exported).

Check: `cargo test -p paperclip-db --test agent_interactions_store` (Step 5).

### Step 2 — Server module (`crates/paperclip-server/src/routes_agent_interactions.rs`, new)

Module doc header: what it is + **INERTNESS NOTICE** (stored denials do not block
anything until W3-04b; evaluator deferred loudly) + frozen divergences summary.

- `pub const INTERACTION_KEYS: [&str; 11]` canonical order (above).
- `fn is_uuid_like_v1_5(s: &str) -> bool` (decision 4).
- `fn validate_patch(body: &Value) -> Result<Vec<(String, Option<bool>)>, ApiError>`:
  body must be object; every key in the 11 (unknown → validation error);
  every value `bool|null` (absent impossible in JSON object); empty object →
  `400 "Provide at least one interaction permission"` wrapped in TS envelope:
  `{"error":"Validation error","details":[...]}`. Implement `ApiError` raw-body
  construction per house pattern (check how other routes emit coded bodies;
  e.g. raw `Response`/`ApiError::raw` — mirror an existing sibling).
  Error detail strings (zod-like) are not pinned by TS tests beyond envelope;
  keep details simple strings per issue.
- `fn parse_stored_interactions(raw: &str) -> Result<Map<String,bool>, ()>` server
  twin of the store helper (invalid JSON/non-object/non-object interactions/
  non-bool value → Err). Duplication accepted (db helper is private), or export
  from db — prefer exporting `pub fn` from paperclip-db if it stays tiny.
- `fn state_body(agent_id, company_id, overrides: &Map) -> Value`:
  `{agentId, companyId, overrides, effective}`; `effective` all 11 keys,
  value `overrides.get(k) != Some(false)`.
- `GET /api/agents/{id}/interaction-permissions`:
  `is_uuid_like` else 400; `Actor::None` → 401; load state (missing → 404 masked);
  company fence per decision 1 (agent self allow / cross-company 404 masked /
  other-agent 403 / board require_company with NotFound→404 masked);
  parse stored (corrupt → 409 decision 5); `200 state_body`.
- `PATCH /api/agents/{id}/interaction-permissions`:
  **validate body first** (decision: before auth) → `require_board` (house 403) →
  `is_uuid_like` else 400 → load state (missing → 404 masked) →
  board `require_company` with NotFound→404 masked (viewer read-only 403 stands —
  note: TS order is board assert before target; viewer edge documented) →
  `assert_company_permission(…, agent.company_id, "users:manage_permissions")`
  (it re-runs require_company; harmless) → `store.apply_agent_interaction_patch`
  mapping: `NotFound`→404 masked (race), `PendingApproval`→409 pending body,
  `CorruptStored`→409 corrupt body w/ details code, `Updated`→200 state_body
  built from `after`.
  Order note: TS runs `users:manage_permissions` decide *inside* the tx-ish
  service call after plugin-origin refusal, before pending/corrupt checks.
  Our store returns Pending/Corrupt after the route's permission assert —
  same observable order (403 permission before 409 pending/corrupt). ✓
- Actor id for audit: `board_user_id(&actor)` helper exists (routes_core) or
  match `Actor::Board{user_id}`; nil/empty → `"local-board"`. Check sibling usage.

Check: `cargo test -p paperclip-server routes_agent_interactions` (Step 5) + clippy.

### Step 3 — Wiring (`crates/paperclip-server/src/lib.rs`)

- Mount `routes_agent_interactions::routes()` (check sibling module wiring pattern).
- Endpoint catalog rows: `("/api/agents/{id}/interaction-permissions", &["get","patch"], "Agent interaction permissions")`
  — check exact catalog tuple shape from a sibling row while writing.
  (Catalog tests may pin counts — if a catalog count test fails, it is in
  server tests we own; update its expectation +2 routes. Unlike db ledger files,
  server catalog tests are editable.)

Check: `cargo check -p paperclip-server`.

### Step 4 — Smuggle-guard verification (no code)

Confirm by test (Step 5): `PATCH /api/agents/{id}` body containing
`permissions:{interactions:{canMentionAgents:false}}` leaves stored overrides
unchanged (field ignored). Also `POST /companies/{cid}/agents` with such a body
creates agent with default `'{}'` permissions. If either DOES persist the key,
ESCALATE — do not silently widen scope.

### Step 5 — Tests

`crates/paperclip-db/tests/agent_interactions_store.rs` (in-memory; model on
`tests/phase13_store.rs` harness; create company+agent via store APIs):
1. merge set/delete/absent-untouched; sibling keys preserved; all-null removes
   `interactions` key from stored JSON (GET via `get_agent_permissions`).
2. pending_approval agent → `PendingApproval`; corrupt stored JSON → `CorruptStored`;
   wrong company → `NotFound`; non-bool interactions value → `CorruptStored`.
3. audit row inserted exactly once per successful patch with
   `action="agent.interaction_permissions_updated"`, details `{before, after}`;
   failed patch (pending) inserts none.
4. no-op patch (set same value) still writes + audits.

In-module route tests (`routes_agent_interactions.rs`, model on
`routes_tool_content_deletion.rs` tests):
1. GET happy: board member 200, `effective` all true when no overrides; overrides sparse.
2. GET self-agent 200; other-agent same company 403; cross-company agent 404 masked;
   unknown id 404 body identical to cross-company body; non-v1–5 id (`"x"`, nil UUID,
   v7-shaped) → 400 `"Agent ID must be a UUID"`; anon → 401.
3. PATCH: malformed body (unknown key / string value / `{}`) → 400 **while
   unauthenticated** (validate-before-auth pin); empty-body message
   `"Provide at least one interaction permission"` inside envelope.
4. PATCH agent actor → 403 board; board without `users:manage_permissions` → 403
   (fixture: board user not member? use a company where actor lacks the grant —
   check how routes_access tests fixture this; if hard, pin member-with-grant 200
   + role-without-grant case only if an existing fixture pattern is cheap. If no
   cheap fixture exists, ESCALATE with what you tried rather than inventing one.)
5. PATCH merge: set false → GET effective false for that key only; null → back to
   default true and key absent from overrides; pending agent → 409 pending body;
   corrupt stored → 409 + details code.
6. Smuggle (Step 4): generic PATCH/POST with `permissions.interactions` body →
   stored overrides unchanged.
7. Audit: one `agent.interaction_permissions_updated` row per successful PATCH.

Check: `cargo test -p paperclip-db --test agent_interactions_store` and
`cargo test -p paperclip-server routes_agent_interactions`; then
`cargo clippy -p paperclip-db -p paperclip-server --all-targets -- -D warnings`
and `rustfmt --edition 2024` on touched files. Full `cargo test -p paperclip-db`
expected to fail ONLY in the eight coordinator ledger files (latest-migration
0074 assertions — ESCALATE those names, do not edit).

## Out of scope (named follow-ups)

- **W3-04b evaluator**: port `agentInteractionDenial` into authorization decide
  (4 action mappings) + mention checks + ~70 assert sites + delivery recheck.
  Stored denials inert until then.
- TS `403 "Board access required"` + code/remediation body (house body used).
- Dynamic `decision.explanation` 403 bodies (house bodies used).
- Plugin-origin actor branch (vacuous in Rust).
- `interaction_resolver_governance` (different feature).
