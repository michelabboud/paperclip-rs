# W3-05 — Agent project access (GET/POST additive endpoint parity)

Builder plan. Follow `docs/guides/small-model-lanes.md`. TS source of truth:
`/home/michel/projects/paperclip` HEAD `d3d3628`. Research: workflow W3-05
(A–F reports + synthesis).

## Anchor corrections (load-bearing)

- Coordinator anchor `docs/plans/parity/wave-3-split.md:131-135` is **wrong**:
  W3-05 does NOT use `project_access_members` (that table, Rust
  `0053_project_access_members.sql`, is the separate private-project privacy
  system). TS route/service (`server/src/routes/agent-project-access.ts`,
  `server/src/services/agent-project-access.ts`) import only `agents, projects`.
- Storage is `agents.permissions.authorizationPolicy.trustBoundary.projectIds[]`
  JSON inside the existing `agents.permissions` column. **No migration.**
- Anchors `:11`/`:18` are route-file GET/POST, not service lines.

## Scope decision (frozen)

**Endpoint-only-inert (substrate), enforcement = named follow-up W3-05e.**
Ship GET/POST with TS-exact gates/validation/service writing the real JSON.
Do NOT wire the low-trust resolver into `authorization::decide` / workspace /
presentation in this batch: Rust `trust_preset.rs` exists but is unwired, so
stored grants change nothing today (fail-open inert, same as before this
endpoint). Partial enforcement (raw-list check) would feign containment —
rejected. Module header must state inertness loudly and name W3-05e with its
scope: full `decideLowTrustAccess` table, merged agent∩project∩issue∩run
boundary intersection, `assertTaskWorkspaceSourceProjectAccess` typed denial
(`project_access_denied` persistence + `userAction:"project_access"`
presentation), retained-boundary runs, SQL boundary conditions, importer
remap scan (partially researched), personal-project `taskContainerOnly`.

Removal/revoke: **none** (TS has no DELETE; removal only via generic
`PATCH /agents/:id/permissions` wholesale policy replace — no Rust equivalent
route exists; named follow-up, do not invent). Retention notify
(`notifyAttentionRetentionWork`, TS service :59): deferred with W3-05e —
recorded divergence, not silent (comment in store method).

## TS facts (exact)

- Routes: `GET /api/agents/{id}/project-access` + `POST` same path; both 200
  (POST not 201); body `{projectIds: string[], canManage: boolean}`.
  Add-only; no revoke.
- Stored shape: `agents.permissions` JSON; `trustPreset` top-level copy gates
  (inner `authorizationPolicy.trustPreset` copy also stored, unused by these
  gates); `authorizationPolicy.trustBoundary{mode:"low_trust_review",
  companyId?, projectIds?, rootIssueId?, issueIds?, allowedAgentIds?,
  allowedSecretBindingIds?, allowedToolClasses?, outputPromotionTarget?}`
  (`.strict()` keys); unknown policy-level keys survive writes
  (`.catchall`). Dangling project ids persist (project delete never scrubs).
  Per-request cap 100 only; cumulative unbounded; stored dups verbatim on read.
- POST validation first (before auth/404): `{projectIds: uuid[1..100]}.strict()`
  → `400 {error:"Validation error", details:[...]}`. Extra key/empty/>100/
  non-UUID/missing all 400. `:id` param unvalidated.
- Gate order: validate → `assertBoard` (agent/non-board → 403; TS board body
  coded/remediation — house body instead, see decisions) → unscoped lookup →
  masked `404 "Agent not found"` (missing or cross-company, byte-identical) →
  `assertCompanyAccess` (viewer POST → 403 `"Viewer access is read-only"`) →
  service.
- Service GET (`readAgentProjectAccess`): 200 always (post-route-gates);
  `projectIds` = stored list, `[]` if policy unparseable;
  `canManage` = board ∧ `agents:create` allowed ∧ status≠pending_approval ∧
  policy parses ∧ top-level `trustPreset==="low_trust_review"` ∧ boundary
  absent-or-(mode low ∧ companyId absent-or-equal). Valid list returned even
  when `canManage:false`.
- Service POST (`addAgentProjectAccess`, one tx, agent row lock):
  board → gone 404 → `decide agents:create` deny ⇒ 403 decision.explanation
  (variable) → pending_approval ⇒ 409 `"Pending approval agent permissions
  cannot be changed before board approval"` → policy safeParse fail ⇒ 409
  `"The agent’s trust settings need review before adding project access."`
  (U+2019 ’) → top `trustPreset`≠low_trust_review OR boundary companyId≠company
  ⇒ 409 `"The agent’s trust settings changed. Refresh before adding project access."`
  (U+2019) → dedupe request → existence scoped (company,id∈) mismatch ⇒ 404
  `"A selected project is unavailable"` → `project:read` deny ⇒ 403 same
  message → union `[...previous, ...added]`; only if added>0: UPDATE
  (raw-spread rewrite preserving all sibling keys; boundary created if absent
  with `{mode, companyId, projectIds}`; no reviewPreset synthesized) + activity
  `agent.project_access_added` details `{addedProjectIds, trustPreset:
  "low_trust_review"}` actorType user. No-op re-add: no write/no audit, still
  200 `{projectIds: next, canManage: true}` (POST hardcodes true). No revision
  row; rollback snapshots exclude `permissions`.

## Frozen divergence decisions

1. Non-UUID `:id` → masked `404 "Agent not found"` (TS unpinned; Rust TEXT
   compare misses naturally — never 400/500).
2. Board denial: house `require_board` (`401` anon / `403 "board access
   required"` agent) — TS runtime plain/coded 403 not reproduced (W3-04 precedent).
3. `agents:create` gate: `assert_company_permission(…, "agents:create")`
   (house 403 body; TS variable `decision.explanation` not reproduced).
   Viewer POST therefore gets the house permission 403, not
   `"Viewer access is read-only"` — recorded.
4. `project:read` per-project: ported `authorization::decide` (Board actor,
   `load_authorization_inputs(cid,"user",principal,None,Some(project))`,
   privacy overlay included); deny ⇒ `403 "A selected project is unavailable"`.
   Computed before the store tx for ids that exist in-company (decide results
   for missing ids are discarded); store re-checks existence inside its tx so
   TS order pending→parse→mismatch→404→403 is preserved observably.
5. Request UUID items: any `Uuid::parse_str`-parseable value accepted (Rust
   projects are v7; TS zod version range not reproduced — W3-04 amendment
   precedent). Strict object, 1..=100 raw count (pre-dedupe), duplicates
   deduped in service.
6. Policy parse (stored): strict boundary keys listed above; container/type
   shape only (guid format not re-verified). Invalid stored JSON text ⇒
   PolicyReview 409 on POST / `[]`+false on GET. Top-level-only preset gate;
   both copies stored verbatim (raw BTreeMap round-trip preserves unknown keys).
7. Retention notify deferred to W3-05e (recorded; activity audit still in-tx).
8. Archived projects: grantable if they exist in-company and `project:read`
   allows (no archived filter — TS parity).

## Steps

### Step 1 — Store layer (`crates/paperclip-db/src/lib.rs`, near W3-04 block)

- `pub fn parse_trust_policy(perms: &Value) -> Option<TrustPolicyParse>` with
  `pub struct TrustPolicyParse { boundary_company_id: Option<String>, project_ids: Vec<String> }`
  (`None` = unparseable per decision 6; absent policy/boundary ⇒ empty parse).
- `pub enum AddProjectAccessOutcome { Added { next: Vec<String>, added: Vec<String> }, NoChange { next: Vec<String> }, PendingApproval, PolicyReview, PolicyChanged, ProjectUnavailable, NotFound }`
- `add_agent_project_access(company_id, agent_id, requested: &[String], readable: &HashSet<String>, actor_user_id: &str) -> StoreResult<AddProjectAccessOutcome>`:
  one `begin_write` tx: select status+permissions by (id,company) → NotFound;
  pending → PendingApproval; parse JSON+policy → PolicyReview; top trustPreset
  ≠ `"low_trust_review"` or boundary companyId present-and-≠company →
  PolicyChanged; dedupe requested (order-preserving); existence: every requested
  id must be a `projects` row in company (count via `SELECT id FROM projects
  WHERE company_id=? AND id IN (...)`) → ProjectUnavailable; every requested id
  ∈ readable else ProjectUnavailable-with-403? — NO: readable check must yield
  403 at route. Return distinct `ProjectUnreadable` outcome instead (route maps
  403 `"A selected project is unavailable"`; existence maps 404 same message).
  previous = parsed project_ids verbatim; added = deduped − previous;
  next = previous ++ added; added empty → NoChange (commit nothing… rollback/
  drop tx); else rewrite JSON (raw perms object; set
  `authorizationPolicy.trustBoundary` = existing boundary object clone-or-`{}`
  with mode/companyId/projectIds overwritten), UPDATE agents (permissions,
  updated_at), activity insert `agent.project_access_added` details
  `{addedProjectIds: added, trustPreset: "low_trust_review"}`, commit → Added.
  Retention-notify deferral comment at the write site.

Check: `cargo test -p paperclip-db --test agent_project_access_store` (Step 4).

### Step 2 — Server module (`crates/paperclip-server/src/routes_agent_project_access.rs`, new)

Header: endpoint summary + INERTNESS NOTICE (W3-05e named) + divergences 2/3/7.

- `validate_add_body(body) -> Result<Vec<String>, Vec<String>>`: object, only
  `projectIds` key, array 1..=100, each `Uuid::parse_str`-parseable string.
- GET handler: `require_board` → parse id (fail → masked 404) → load
  `get_agent_interaction_state` (reuse W3-04 store read; None → 404 masked) →
  `require_company` masked-NotFound → compute: parse JSON (fail ⇒ projectIds [],
  canManage false); `parse_trust_policy` None ⇒ [],false; else projectIds
  verbatim; canManage = `permission_held(agents:create)` (make pub(crate) in
  routes_access) ∧ status≠pending_approval ∧ top trustPreset==low ∧ boundary
  company absent-or-equal. 200 `{projectIds, canManage}`.
- POST handler: validate first (raw 400 envelope on failure, before auth) →
  `require_board` → parse id fail→404 masked → load state None→404 →
  `require_company` masked → `assert_company_permission(…,"agents:create")` →
  dedupe requested; existing = projects in company ∩ requested (store query);
  any missing → 404 `"A selected project is unavailable"`; readable =
  decide-allowed per existing project (Board decide pattern, local-implicit
  shortcut: LocalImplicit board ⇒ readable without decide, mirror
  routes_company_search); pass readable set into store tx →
  outcomes: Added/NoChange → 200 `{projectIds: next, canManage: true}`;
  PendingApproval → 409 pending msg; PolicyReview → 409 review msg (U+2019);
  PolicyChanged → 409 changed msg (U+2019); ProjectUnavailable → 404 available
  msg; ProjectUnreadable → 403 available msg; NotFound → 404 Agent not found.
  Actor id: board user_id non-nil else `"local-board"`.
  Store existence query: add
  `projects_existing_in_company(company_id, ids) -> StoreResult<HashSet<String>>`
  in db (one SELECT) or inline sqlx in route via store.pool()? House prefers
  store methods — add the small store method.

Check: `cargo test -p paperclip-server --lib routes_agent_project_access` (Step 4).

### Step 3 — Wiring

`pub mod routes_agent_project_access;` + `.merge(...)` + catalog row
`("/api/agents/{id}/project-access", &["get","post"], "Agent project access")`
in server `lib.rs`. Visibility: `permission_held` → `pub(crate)` in
`routes_access.rs`. CI: add `--test agent_project_access_store` + server
filter `routes_agent_project_access`.

Check: `cargo check -p paperclip-server`.

### Step 4 — Tests

`crates/paperclip-db/tests/agent_project_access_store.rs`:
1. union write preserves unknown policy keys (`customPolicy`), top-level keys,
   boundary sibling keys (`issueIds`); boundary created when absent;
   `companyId`/`mode` forced; stored JSON deep-equal except projectIds.
2. no-op re-add → NoChange, no audit row; added>0 → exactly one
   `agent.project_access_added` row with details `{addedProjectIds,
   trustPreset:"low_trust_review"}`.
3. pending → PendingApproval; standard preset → PolicyChanged; boundary
   company mismatch → PolicyChanged; strict-boundary unknown key → PolicyReview;
   invalid JSON → PolicyReview; foreign/missing project → ProjectUnavailable;
   existing-but-unreadable → ProjectUnreadable; wrong company → NotFound.
   None of the failures write audit.
4. `parse_trust_policy` table: absent policy, absent boundary, valid,
   non-object sections, wrong-typed fields.

Route tests (in-module; local-implicit board router + direct-handler matrix):
1. GET defaults: standard agent → `{projectIds:[], canManage:false}`; seeded
   low-trust agent → list verbatim, canManage true (local board holds
   agents:create via instance-admin bypass… `permission_held` returns true for
   local implicit — verify while writing; if not, use owner-role fixture).
2. POST happy: add → 200 canManage true; GET reflects; idempotent re-POST →
   200, audit count unchanged.
3. POST validation pre-auth: anon + `{}`/extra-key/101-items/non-UUID → 400
   envelope; anon + valid → 401 (house divergence recorded).
4. Foreign project → 404 `"A selected project is unavailable"`, stored JSON
   unchanged; agent actor POST → 403; pending agent → 409 pending msg;
   standard preset → 409 changed msg (U+2019 byte-exact);
   corrupt stored → 409 review msg.
5. Viewer (session board, viewer membership): GET 200 canManage false with
   list intact; POST → 403.
6. Cross-company: session board of other company GET/POST → masked
   `404 "Agent not found"` identical to unknown-id body; garbage id → same 404.
7. unreadable project: private project not readable by board member → POST
   403 `"A selected project is unavailable"` (fixture: session board whose
   membership is in-company but project private — mirror an existing
   project:read privacy fixture pattern if cheap; if the decide path makes
   local boards always readable, use a non-local session board + private
   project with no membership row).

Checks: both suites green; `cargo clippy -p paperclip-db -p paperclip-server
--all-targets -- -D warnings`; scoped rustfmt; `cargo fmt --check` clean.
Full db suite expected to fail only in the eight coordinator ledger files
(0074 assertions) — ESCALATE names, never edit.

## Out of scope (named follow-ups)

- **W3-05e enforcement**: resolver-into-decide wiring, workspace denial +
  persistence/presentation, retained boundary, importer remap, retention notify.
- Generic `PATCH /agents/:id/permissions` replace-revoke path (no Rust route).
- `prepareHire` create-time normalization tracing (untraced in research;
  create path ignores `permissions` today — same posture as W3-04 smuggle pin).
