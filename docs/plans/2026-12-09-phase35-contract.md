# Phase 35 contract — `decideReads` visibility consumers (V) + missing `sources.create` producers (P) + loader user-existence check (L) (0.1.37)

Base: `checkpoint/0.1.36` (1395 tests; Phase-34 close-out
`docs/plans/2026-12-09-phase34-contract.md:1251-1276`).
Migrations through 0053. Zero new dependencies (standing
rule). Phase 34 landed the pure sync `decide()` substrate
(`crates/paperclip-server/src/services/authorization.rs:159`,
actions `project:read` + `skill_config:update` only,
E34-1) over DB-preloaded `AuthorizationInputs`
(`load_authorization_inputs`, `crates/paperclip-db/src/lib.rs:14060`),
migration 0053 `project_access_members`, the worker
platform arm, and the adopt `project:read` gate.
`decideReads` consumers were DEFERRED loud (E34-20,
`docs/plans/2026-12-09-phase34-contract.md:927-946`):
upstream skill-access visibility makes projects-scope
sources visible per bound project via `project:read`,
while the Rust Phase-27 gate makes projects-scope
sources ALWAYS invisible (fail-closed over-denial,
`routes_skills.rs:2848-2853`).

This contract takes three slices, in dependency order:

- **V (visibility)** — port `skill-access.ts` consumers
  on the Phase-34 substrate: batch loader + pure
  `decide_reads` wrapper (E35-2/E35-3), the
  `visibleSourceIds`/`condition`/`assertSkill`/
  `assertSource` helpers (E35-4), and the exact Rust
  HTTP surfaces they gate (E35-5..E35-9).
- **P (producers)** — only producers research proves
  absent: fork-retain clone (E35-11, lands). Manual
  create + `importFromUrl` are BLOCKED on the missing
  scan/publish substrate (E35-12/E35-13). The worker
  producer is VERIFIED landed, not re-landed (E35-10).
- **L (loader)** — principal + responsible user-existence
  (Phase-34 carried LOW (1),
  `docs/plans/2026-12-09-phase34-contract.md:1251-1253`):
  loader stores `principal_user_exists` and zeroes a
  missing responsible user's snapshot (E35-14/E35-15).

Research-blocked note: the prior-result index file handed
to this architect did not exist at the supplied path, so
only the compact R-P1 evidence (prior result 4) was
available as supplied evidence; every load-bearing body
below was re-opened directly this phase (upstream
`skill-access.ts`, `authorization.ts` decideReads/board/
responsible bodies, `skill-sources.ts`, `skill-source-sync.ts`
project-repositories; Rust `authorization.rs`, loader,
`routes_skills.rs` gate, `routes_skill_sources.rs`,
`routes_mcp5.rs`, `routes_catalog.rs`,
`routes_issues.rs` activity route, fork op). Pins that
rest on consumers whose Rust counterpart was not verified
are BLOCKED in §8 with the exact missing fact.

## 1. Substrates (opened bodies; lanes re-verify by symbol)

Upstream visibility (`server/src/services/skill-access.ts`, opened whole):

- Actor carriage: `AsyncLocalStorage` (`:11-16`); Rust has
  no equivalent — explicit actor parameters instead
  (E35-1). `skillAccessService(db, actor)` takes the actor
  at construction (`:18`).
- `canReadCompany` (`:19-23`): actor present and not
  `none`; agent company mismatch ⇒ false; board with
  `companyIds` not containing the company ⇒ false UNLESS
  `local_implicit` or instance admin.
- `projectIds(companyId, sourceId?)` (`:24-34`): bindings
  from `projectSkillSources` (sourceId NOT NULL, optional
  source filter); NO actor ⇒ bindings unfiltered; else
  distinct project ids → ONE `decideReads(actor, project
  resources)` → filter bindings to allowed projects
  (order preserved, duplicates per binding kept).
- `visibleSourceIds(companyId)` (`:35-42`): `!canReadCompany`
  ⇒ `[]`; NO actor ⇒ `null` (unrestricted sentinel);
  else ALL `companySkillSources` rows in the company (no
  removed filter) filtered to `scope='company'` OR
  permitted-by-`projectIds` ids.
- `condition(companyId)` (`:43-48`): `!canReadCompany` ⇒
  SQL false; `null` ids ⇒ SQL true; else
  `accessSourceId IS NULL OR accessSourceId IN (ids)`
  (empty ids ⇒ only NULL rows).
- `assertSkill` (`:49-53`): row must exist under
  `condition`, else `notFound('Skill not found')`.
  `assertSource` (`:54-57`): `ids !== null && !includes`
  ⇒ `notFound('Skill source not found')`.
- `activityCondition` (`:58-71`): no actor ⇒ true; else
  AND of skill-condition arm (`company_skill` entities),
  source-ids arm (`company_skill_source` entities; null
  ids made it `false` in the template — unreachable since
  no-actor returned true earlier), project arm
  (`projectReadSqlCondition`).
- `retainProjectSkillAccess` (`:78-97`): see E35-11.

Upstream `decideReads` (`authorization.ts:930-994`, opened):

- `decideReads(actor, resources)` = single-actor slice of
  `decideReadsForActors` (`:930-932`). Action per resource
  type: issue→`issue:read`, project→`project:read`, else
  `company_scope:read` (`:989-991`). Concurrency 8
  (`:903`, `:989`), order preserved (`:906-916`).
- Batch pre-load (`:934-981`): shared memo + per-actor
  snapshots; project rows chunked 500 (`:973-981`) with a
  per-actor SQL `readable` boolean array
  (`projectPrivacyCondition`); issue rows chunked 500;
  run rows chunked 500. Membership/grant/admin reads stay
  per-decision but memoized per request via `batchRead`
  (`:923-928`, `:996-1021`).
- Responsible snapshot (`:1023-1053`): `userExists` =
  user row present; `activeMembership` = membership ONLY
  when the user exists (`user ? membership : null`,
  `:1051`). Deny code UNAVAILABLE when
  `!(userExists && activeMembership)` (`:2898` area,
  opened `:2895-2917`). Skill exception
  (`activeResponsibleUserCanAuthorizeAgentGrantedSkillChange`,
  `:859-877`) consumes `snapshot.activeMembership` — null
  for a deleted responsible user, so the exception cannot
  fire for one upstream.
- Board base arms (`:2142-2373`, opened): local-implicit
  allow FIRST; instance-admin (actor flag OR DB roles
  lookup); `!userId` ⇒ `deny_unauthenticated`; simple-
  member list membership. NO principal user-existence
  check anywhere in the board branch upstream — E35-14
  is a deliberate Rust-only hardening (LOW-1), pinned as
  divergence, not parity.

Rust landed state (all opened):

- `decide()` pure sync (`authorization.rs:159-169`):
  base → responsible intersection → privacy overlay.
  Actions exactly `ProjectRead`/`SkillConfigUpdate`
  (`:46-58`); resources `Company`/`Project`
  (`:62-79`). NO `decide_reads` wrapper exists.
- Loader (`lib.rs:14060-14189`): membership + grants +
  `is_instance_admin` (via `get_user`, NotFound⇒false
  `:14106-14114`) + `agent_company_id` +
  responsible `{user_exists (parse+get_user, :14132-14139),
  membership (loaded regardless of existence, :14142-14146),
  grants}` + per-project visibility/subjects (`:14155-14179`).
  `AuthorizationInputs` carries NO principal-existence
  field (`lib.rs:7260-7271` area). `company_memberships`
  `principal_id` is TEXT with NO FK to `"user"`
  (`migrations/0001_phase1.sql:48-57`); there is no
  user-delete op in `crates/` today (grep: only
  `soft_delete_user_secret_definition`).
- Skill reads are actor-blind: `list_company_skills`
  (`lib.rs:13627-13656`, no visibility predicate),
  `get_company_skill` (`:13783`), `get_company_skill_by_ref`
  (`:13833`); `skill_category_counts` (`:13797`) likewise.
- Source reads are company-scope-only:
  `list_visible_company_skill_sources` (`lib.rs:13909-13928`,
  `access_scope='company' AND removed_at IS NULL`),
  `get_visible_company_skill_source` (`:13934-13955`).
  `list_company_skill_sources` (`:13888-13900`, id+scope,
  all rows) is the Phase-27 gate lookup.
- Provenance gate (`routes_skills.rs:2848-2853`): visible
  iff a same-company source with `access_scope ==
  "company"` matches the skill's `access_source_id`;
  invisible ⇒ 404 `Skill not found`, visible ⇒ 422
  provenance (`:2804-2855` opened). Its signature carries
  no actor (`:2746-2751`); caller `import_skills`
  (`:2859+`) holds the board actor (`require_company_board`
  `:2872`).
- `resolve_skill` (`routes_skills.rs:128-153`): UUID→
  `get_company_skill`, else by-ref; absent ⇒ 404
  `Skill not found`. Callers: star/comments/versions/
  files/patch/delete/rename/fork-precheck/fork.
- HTTP skill list: `routes_mcp5.rs:277-322`
  (`GET /api/companies/{cid}/skills`, `require_company`
  then unfiltered `list_company_skills`). Skill detail:
  `routes_catalog.rs:337-380` (same direct gets).
- Sources routes (`routes_skill_sources.rs:45-63`): GET
  list, GET project-repositories, POST adopt-project,
  PATCH settings ONLY. List handler (`:210-222`) uses the
  company-only op. Settings handler pre-checks via
  `get_visible_company_skill_source` (`:468`).
  Project-repositories (`:231+`): agent ⇒ `[]`; board sees
  every workspace with NO per-project decide. Upstream
  (`skill-source-sync.ts:29-52`, opened): per-distinct-
  project `decide(project:read)`, unreadable projects
  skipped, agents included, removed sources report
  `sourceId: null`/`status: 'available'`.
- Activity GET: `/api/companies/{cid}/activity`
  (`routes_issues.rs:111-113` route; handler in same file).
- Sources create producers (compact R-P1 evidence,
  re-verified by grep this phase): upstream `create()`
  def `skill-sources.ts:229`, insert `:247`, publish
  stamps iff projects `:171`; Rust manual create MISSING
  (route table above, deferred header `:19-24`);
  `importFromUrl` MISSING (`routes_skills.rs:2882-2883`
  Remote arm ⇒ `REMOTE_IMPORT_DEFERRED`); worker producer
  LANDED bounded (stamp iff projects, `lib.rs:15206-15219`
  area); fork retain PARTIAL verbatim copy
  (`fork_skill_db_only`, `lib.rs:24375-24426` area: binds
  `access_source_id` verbatim, comment records retain
  re-scope deferred). No scan/publish substrate exists in
  Rust (grep `scan_github|ScannedSkillSource|importFromUrl`:
  only a comment at `lib.rs:14811`).

## 2. Slice V — visibility consumers (pins E35-1..E35-9)

### E35-1 — Actor context: explicit parameters, `canReadCompany` mapping

No AsyncLocalStorage port. Every helper takes
`actor: Option<&Actor>` explicitly:

- `None` (no identity context — internal/trusted callers
  only, mirroring upstream `!actor` branches:
  `projectIds` unfiltered, `visibleSourceIds` ⇒
  unrestricted, `condition` ⇒ unrestricted). HTTP handlers
  NEVER pass `None` — they pass `Some(&actor)`; an
  unauthenticated `Actor::None` at HTTP is refused by the
  existing gates (`require_company` ⇒ 401) before any
  visibility helper runs.
- `can_read_company(actor, company_id) -> bool` mirrors
  `skill-access.ts:19-23` over Rust `Actor`
  (`auth.rs` Board/Agent shapes, Phase-34 §1):
  - `Actor::None` ⇒ false.
  - `Actor::Agent` ⇒ `agent.company_id == company_id`.
  - `Actor::Board{source: LocalImplicit, ..}` ⇒ true.
  - `Actor::Board{instance_admin: true, ..}` ⇒ true.
  - `Actor::Board{company_scope: Some(scope), ..}` ⇒
    `scope == company_id` (board-key scope; upstream
    `companyIds` contains-check equivalent for the scoped
    case).
  - Session board (`BoardKey` unscoped / `Session`):
    `memberships.contains(company_id)` ⇒ true; empty
    memberships with `company_scope: None` and source
    `BoardKey` ⇒ true (unscoped board key reaches any
    company — `auth.rs` `require_company` precedent);
    session board with non-empty memberships NOT
    containing the company ⇒ false.
  This is a visibility pre-filter ONLY; handlers keep
  their existing `require_company`/`require_company_board`
  gates first (gate errors unchanged: cross-company 404,
  anonymous 401, agent-on-board-route 403).

### E35-2 — Batch loader (DB lane): shared base + per-project overlay

New store op (DB lane, alone first):

```rust
pub async fn load_authorization_inputs_for_projects(
    &self, company_id: Uuid, principal_type: &str,
    principal_id: &str, responsible_user_id: Option<&str>,
    project_ids: &[Uuid],
) -> StoreResult<Vec<(Uuid, AuthorizationInputs)>>
```

Semantics: result aligns 1:1 with input `project_ids`
order (duplicates repeat their entry; the server dedups
before calling — E35-4). Membership/grants/
`is_instance_admin`/`agent_company_id`/responsible are
loaded ONCE (exactly the `load_authorization_inputs`
body with `project_id: None`, refactored into a shared
private helper both ops call — no semantic drift between
the single and batch paths). Per-project fields come from
chunked reads (chunks of 500, upstream `:973`): projects
(id, company, visibility) in the company, and
`project_access_members` subjects for those projects;
missing or cross-company project ⇒ visibility `None` +
empty subjects (upstream gate behavior, E34-11). Empty
`project_ids` ⇒ empty vec, ZERO queries beyond the base
load — pin: with no projects the base load is also
skipped (early return `vec![]`) so empty-binding callers
pay nothing.

Supporting read ops (DB lane, same slice):

- `list_skill_access_sources(company_id) ->
  StoreResult<Vec<SkillAccessSourceRow{id, access_scope}>>`
  — ALL `company_skill_sources` rows in the company, id
  order, NO removed/scope filter (existing
  `list_company_skill_sources` at `lib.rs:13888` already
  returns exactly id+scope all-rows; REUSE it, do not add
  a duplicate).
- `list_project_skill_bindings_for_access(company_id,
  source_id: Option<Uuid>) -> StoreResult<Vec<...>>` —
  `(source_id, project_id)` pairs from
  `project_skill_sources` WHERE company + `source_id IS
  NOT NULL` (+ source filter), store order (created_at,
  id — lane pins by the row struct it adds; upstream
  order is unspecified, `skill-access.ts:25-27`, and only
  set membership is consumed).

No migration. `load_authorization_inputs` (E34-12) is
unchanged in signature; its body delegates to the shared
helper (single-project overlay = the batch body with a
1-element list, preserving E34-11/E34-12 semantics and
the Phase-34 tests).

### E35-3 — Pure `decide_reads` (A lane, `authorization.rs`)

```rust
pub fn decide_reads(actor: &DecideActor, resources: &[DecideResource],
                    inputs: &[AuthorizationInputs]) -> Vec<AuthorizationDecision>
```

- Wrapper over `decide(actor, ProjectRead, resource,
  inputs[i])` per index, order preserved (upstream
  `:989-991` maps with concurrency; Rust `decide()` is
  pure/sync so sequential map is the faithful reduction —
  concurrency is an upstream pool concern, recorded §7).
- ONLY `(ProjectRead, Project)` resources are accepted:
  the upstream action mapping for issue/company resources
  (`issue:read`, `company_scope:read`) names actions the
  Rust tranche does not have (E34-1). Pin: `debug_assert`
  on resource kind; non-Project resources are a caller
  bug, not a runtime case (no silent company-scope
  fallback). Callers (E35-4/E35-8) only build Project
  resources.
- Lengths must match: `assert_eq!` (house fail-loud;
  silent zip-truncation would manufacture denials/allowances).
- Empty input ⇒ empty vec, no decide calls.

### E35-4 — `skill_access` service (A lane, new `services/skill_access.rs`)

Server-crate async helpers over `&Store` (the Rust shape
of `skillAccessService`); construction is per-call with
the explicit actor (E35-1), no ALS:

```rust
pub enum SkillVisibility { Unrestricted, DenyAll, VisibleIds(HashSet<Uuid>) }
pub async fn visible_source_ids(store, actor: Option<&Actor>, company_id) -> StoreResult<Option<HashSet<Uuid>>>
pub async fn skill_visibility(store, actor, company_id) -> StoreResult<SkillVisibility>
pub async fn assert_skill_visible(store, actor, company_id, skill: &Value) -> Result<(), ApiError>
pub async fn assert_source_visible(store, actor, company_id, source_id: Uuid) -> Result<(), ApiError>
pub async fn readable_project_ids(store, actor: &Actor, company_id, project_ids: &[Uuid]) -> StoreResult<HashSet<Uuid>>
```

- `readable_project_ids`: dedup input ids (stable order);
  principal/responsible derivation mirrors the adopt
  handler (E34-17): board ⇒ `("user", user_id string,
  None)`; agent ⇒ `("agent", agent_id, responsible =
  trimmed non-empty responsible_user_id)`; `http_actor`
  conversion (E34-2) builds the `DecideActor`. One
  `load_authorization_inputs_for_projects` call, then
  `decide_reads`. Denied ids are simply absent from the
  result (callers filter; no error carrier — upstream
  returns filtered bindings, `skill-access.ts:33`).
- `visible_source_ids` returns `Option<...>`: `None` =
  unrestricted (`!actor` upstream sentinel). `Some(set)`:
  `!can_read_company` ⇒ `Some(empty)`; else company-scope
  source ids from `list_company_skill_sources` UNION
  permitted source ids (`projectIds` bindings filtered by
  `readable_project_ids`). NOTE the upstream `[]` vs
  `null` distinction is preserved: DenyAll-at-company-gate
  ≠ unrestricted.
- `skill_visibility` maps: no-actor ⇒ `Unrestricted`;
  `!can_read_company` ⇒ `DenyAll`; else
  `VisibleIds(visible_source_ids)`.
- Skill visible iff `Unrestricted`, or row's
  `access_source_id` is NULL/absent/empty-string (store
  projection: NULL ⇒ JSON null; the Phase-27 gate tests
  stamp `''` as a restricted-row fake — empty string is
  NOT null upstream (`isNull` check `:47`), pin: only
  JSON null/absent counts as unrestricted-null; `''`
  reads as a (never-matching) id ⇒ hidden unless DenyAll
  already), or id ∈ VisibleIds. `DenyAll` ⇒ nothing visible.
- `assert_skill_visible` / `assert_source_visible` mirror
  upstream messages: `Skill not found` (no period) /
  `Skill source not found` (no period — upstream
  `skill-access.ts:52,56`; the DB op's `Skill source not
  found.` WITH period stays only where the op itself
  answers, E35-6 pins which surface keeps which).
  Source assert: `null` ids (unrestricted) ⇒ pass;
  else id must be in set (company-scope ids are in the
  set by construction).
- Store errors propagate as `ApiError::from` at call
  sites (house pattern); helpers return `StoreResult`
  where the caller owns mapping, `ApiError` only in the
  two asserts. Lane follows the `routes_skill_sources.rs`
  adopt-handler precedent and documents the choice in-code.

### E35-5 — Skill surfaces (V1 lane)

All denials are 404 `Skill not found` (visibility mask,
never 403 — upstream `assertSkill`/`condition` shape):

1. `GET /api/companies/{cid}/skills` (`routes_mcp5.rs`
   `list_skills_inner :306-322`): after
   `list_company_skills`, filter rows by
   `skill_visibility(Some(&actor))`. `DenyAll` unreachable
   post-`require_company` for board/agent same-company —
   kept total anyway.
2. `resolve_skill` consumers (`routes_skills.rs`): pin
   visibility INSIDE `resolve_skill` by adding
   `actor: &Actor` parameter (every current caller holds
   one and has passed its gate): after the row loads,
   `assert_skill_visible` ⇒ invisible answers the same
   404 `Skill not found` as absent. This single choke
   point covers star/comments/versions/files/patch/
   delete/rename/fork-precheck/fork — matching upstream
   `getById` conditioning (`company-skills.ts:3522-3529`
   + per-handler `assertSkill` rechecks). Fork's in-tx
   recheck is E35-11's DB-side read (same tx source row).
3. Catalog detail (`routes_catalog.rs`
   `get_company_skill_detail_inner :357-380`): same assert
   after load (both UUID and by-ref arms) ⇒ 404
   `Skill not found` for invisible (upstream
   `getByRouteRef` rides the conditioned getters,
   `company-skills.ts:3561-3564`).
4. `skill_category_counts` HTTP surface (wherever routed —
   lane greps the route): counts must not leak invisible
   skills' categories. Pin: if the counts route is HTTP
   with an actor, filter counts to visible skills
   (load visible ids, count over `list_company_skills`
   filtered rows) OR keep store op and filter in-handler;
   if no HTTP surface exists, record BLOCKED-verify in
   the lane PR with the grep evidence. (Store op itself
   unchanged — internal callers stay trusted.)

Internal non-HTTP callers of `list_company_skills`
(`routes_skills.rs:1854,2001` inventory/fork-precheck
internals) are NOT visibility-filtered beyond what their
HTTP entry already asserted via `resolve_skill` — pin
loud: they operate on already-resolved rows.

### E35-6 — Source surfaces (V2 lane)

1. `GET /api/companies/{companyId}/skill-sources`
   (`routes_skill_sources.rs:210-222`): replace the
   company-only op with: all non-removed detail rows
   (NEW DB-lane widening or a `removed_at IS NULL`-only
   variant — lane choice pinned by test: detail rows for
   projects-scope sources must appear when permitted;
   order `full_name ASC, id ASC` preserved), filtered by
   `visible_source_ids`: unrestricted ⇒ all; else id ∈
   set (company-scope ids always in set; projects-scope
   only when permitted). Response shape (`detail_json`)
   unchanged; `projects: []` loud divergence STANDS
   (entries/projects substrate absent — §7).
2. PATCH `.../{sourceId}/settings` (`:453+`, pre-check at
   `:468`): keep the existing visible-source 404 FIRST
   for company-scope/absent rows exactly as today, then
   `assert_source_visible` for the projects-scope case
   the op now rejects: pin ORDER — load by id ignoring
   scope (lane adds/uses a by-id read or reuses the list
   op), absent/removed ⇒ 404 `Skill source not found.`
   (op-period message, today's surface), present but
   invisible ⇒ 404 `Skill source not found` (assert
   message); visible projects-scope ⇒ proceed to the
   settings CAS (which must then accept it — the CAS op
   has no scope predicate, `lib.rs:13971+`; lane verifies
   and pins by test). Two near-identical 404 strings on
   one surface is upstream-faithful (`row()` period vs
   `assertSource` no-period) — pinned, do not normalize.
3. `detail()` projects filtering (`skill-sources.ts:70-79`):
   NO Rust detail GET route exists; adding one is a
   non-goal (§7). The permitted-project filtering lands
   only where a projects-bearing surface exists today
   (none) — recorded, not faked.

### E35-7 — Local-import provenance gate (V1 lane)

`assert_local_import_source_allowed` (`routes_skills.rs:2746`)
gains `actor: &Actor` (caller `import_skills` passes its
board actor). The board visibility bound (`:2804-2853`):
`visible = visible_source_ids(company).contains(skill.access_source_id)`
replacing the `access_scope == "company"` match. Company-
scope stamps stay visible; projects-scope stamps become
visible exactly when the importing board actor can read
≥1 bound project. Invisible ⇒ 404 `Skill not found`;
visible ⇒ 422 provenance verbatim (unchanged). The
`list_company_skill_sources` call in the gate is replaced
by the E35-4 computation (which itself uses that op).
Mutation pin: deleting the binding row (or deactivating
the actor's membership) flips a visible projects-scope
overlap from 422 to 404.

### E35-8 — Project-repositories surface (V2 lane)

`list_project_repositories` (`routes_skill_sources.rs:231+`):
remove the agent `[]` shortcut; compute
`readable_project_ids` over the workspaces' distinct
project ids; skip unreadable projects (upstream
`skill-source-sync.ts:42-44` per-project decide, batched
here via E35-2/E35-3 — many projects, one decide each
upstream; Rust batches through the shared-base loader).
Board/agent parity: same-company agent now sees readable
(open or member) projects' rows. Removed-source reporting
(`sourceId: null`, `status: 'available'`) — lane checks
the current Rust row builder against upstream `:47-50`
and aligns ONLY if it diverges today (record evidence;
no drive-by redesign).

### E35-9 — Activity skill/source arms (V2 lane)

`GET /api/companies/{cid}/activity` (`routes_issues.rs`):
post-filter loaded rows through `skill_visibility`:
- `entity_type == 'company_skill'`: keep iff the entity
  skill is visible (load skill row by id; absent skill ⇒
  drop — upstream EXISTS arm `:64-66`).
- `entity_type == 'company_skill_source'`: keep iff
  entity id ∈ visible ids (unrestricted ⇒ keep all;
  DenyAll ⇒ drop all).
- `entity_type == 'project'`: NOT in this slice (upstream
  `:68-70` rides `projectReadSqlCondition`, the issue/
  project read-privacy slice — §7/§8). Other entity types
  pass through unchanged.
No-actor internal path: the HTTP handler always has an
actor; upstream no-actor⇒true is unreachable here (pin
comment, no fake branch tested).

## 3. Slice P — sources.create producers (pins E35-10..E35-13)

### E35-10 — Worker producer: VERIFIED landed, not re-landed

`process_pending_project_skill_source_bindings` inserts
`access_scope='projects'` source rows + guarded link +
stamps `access_source_id` iff projects
(`lib.rs:15144-15219` area, Phase 33/34). Phase 35 does
NOT touch it. Recorded divergence stands (URL-parse only;
no scan/publish/entries/versions/audit/notify) — widening
is the standing worker scan/publish lane (§8).

### E35-11 — Fork retain clone (DB lane; the one landing producer)

In `fork_skill_db_only` (`lib.rs:24381+`), inside the
existing tx, replacing the verbatim copy-through
(`:24426` area):

1. Read the in-tx source skill row's `access_source_id`
   (already read `:24389` — this IS the upstream in-tx
   recheck, `company-skills.ts:4719-4724`, against the
   tx-visible row; no second route read).
2. `retain` decision mirroring `skill-access.ts:78-97`:
   - `access_source_id` NULL ⇒ fork binds NULL (today).
   - Source row absent, or `removed_at IS NOT NULL`, or
     `access_scope != 'projects'` ⇒ fork binds the
     ORIGINAL id verbatim (upstream `:83` returns
     `sourceId`).
   - Else (projects-scope, live): INSERT clone source row
     — new id, same company/repository_id/repository_url/
     full_name/tracking_ref, `access_scope='projects'`,
     `removed_at = now`, `enabled = 0`,
     `automatic_updates = 0` (upstream `:87-89`; other
     columns per house defaults of the existing source
     insert — lane mirrors the worker insert column list
     at `lib.rs:15144+` and pins by test) — then INSERT
     snapshot bindings: one `project_skill_sources` row
     per DISTINCT origin project of the ORIGINAL source
     (`active = 0`, `status = 'ready'`, same
     company/repository_url/tracking_ref, `source_id =
     clone id`; upstream `:90-94`). Fork binds the CLONE id.
3. Snapshot-not-live invariant (upstream comment `:75-77`):
   later attachments to the origin source grant the fork
   nothing — structurally true once snapshot rows are
   copied at fork time; pinned by test (attach-after-fork
   does not make the fork visible via the new project).
4. Second-generation fork: the clone is `removed_at`-stamped,
   so retaining FROM a forked skill hits the removed
   branch ⇒ fork binds the clone id verbatim (no clone-of-
   clone). Pin by test (upstream `:83`).

No route change: `fork_skill` (`routes_skills.rs:1921+`)
already gates board + `resolve_skill` (E35-5 assert makes
the fork source visibility-checked pre-tx; the DB in-tx
read is the recheck). No notify (upstream retain has none,
`:80` own tx). Files: `lib.rs` fork op only (+ tests).

### E35-12 — Manual `POST /skill-sources` create: BLOCKED

Upstream `create()` (`skill-sources.ts:229-260`): authorize
`skills.import` + per-candidate, tx insert
`onConflictDoNothing`→409, binding FOR UPDATE lease check,
`publish()` (scan → entries/versions/stamps), notify, audit.
Rust has NO scan/publish/entries substrate (grep §1).
BLOCKED — exact missing facts: (a) GitHub skill scan
(`scanGitHubSkills`) Rust equivalent; (b) `publish()` entry/
version writer + `accessSourceId` stamp (`:171`); (c) entries
table substrate for `detail()`. Phase 35 lands NO partial
create (a source row without publish is a divergent fake).
Route stays unregistered. Unblock: worker scan/publish lane.

### E35-13 — `importFromUrl` managed-GitHub arm: BLOCKED

Upstream upsert (`skill-sources.ts:501-503`: existing →
`refresh(union selected)`, else `create(staged scan)`).
BLOCKED on the same three missing facts as E35-12 (staged
scan is the publish substrate). Rust Remote arm keeps the
loud `REMOTE_IMPORT_DEFERRED` validation
(`routes_skills.rs:2883`) — unchanged, not a fake success.

## 4. Slice L — loader user-existence (pins E35-14, E35-15)

### E35-14 — Principal existence: stored + board gate (hardening divergence)

- DB: `AuthorizationInputs` gains
  `pub principal_user_exists: Option<bool>` — `Some(true/
  false)` when `principal_type == "user"`: UUID-parseable
  ⇒ `get_user` success (NotFound⇒`Some(false)`, other
  errors propagate, mirroring `:14132-14139`); unparseable
  ⇒ `Some(false)`. `principal_type != "user"` ⇒ `None`
  (agent existence already rides `agent_company_id`).
  The loader ALSO reuses this one `get_user` result for
  `is_instance_admin` (no second read; hazard: today's
  `:14106-14114` read folds into the existence read).
- `decide()` board branch (`authorization.rs` decide_base
  board arm): AFTER the `LocalImplicit` short-circuit
  (nil-UUID local board never consults existence — E34-2),
  BEFORE the instance-admin arm: `principal_user_exists
  == Some(false)` ⇒ deny `deny_missing_membership`,
  explanation "This user is not an active member of this
  company." (house pinned string; NO new reason invented).
  PINNED DIVERGENCE: upstream board arms never check
  principal existence (§1) — this is stricter, discharging
  Phase-34 LOW (1) (`:1251-1253`: "verify in loader before
  a delete op lands"; membership `principal_id` has no FK,
  §1, so an orphaned membership row for a deleted user
  passes today). Instance-admin stored setups with a live
  user row are unaffected; a deleted instance admin's
  stale extractor flag is now denied at decide (inputs
  flag already false via `get_user`).
- Pure-decide tests pin: `Some(false)` + active membership
  + instance-admin actor flag ⇒ deny; `Some(false)` +
  `LocalImplicit` ⇒ allow (unchanged); `None` (agent
  inputs) ⇒ board branch unreachable.

### E35-15 — Responsible existence: zeroing mirrors upstream snapshot

- DB loader: when responsible `user_exists == false`, set
  `ResponsibleSnapshot.membership = None` and `grants =
  []` (today loaded regardless, `lib.rs:14142-14150`).
  Mirrors upstream `user ? membership : null`
  (`authorization.ts:1051`) + grants were never consulted
  for a missing user upstream (board re-decide only runs
  when `userExists && activeMembership`, `:2917`).
- `decide()` skill exception (E34-8 step 1): add
  `inputs.responsible.user_exists` to the exception
  conditions so HAND-BUILT inputs (pure tests, future
  callers) match the loader contract — upstream reaches
  the same result through the nulled membership
  (exception consumes `activeMembership` only,
  `:859-877`). Behavior change vs today: deleted
  responsible user + orphan membership row + agent direct
  grant ⇒ NO exception ⇒ board re-decide unavailable ⇒
  `deny_missing_membership` +
  `RESPONSIBLE_USER_UNAVAILABLE` (upstream `:2898` code
  selection). Pin by pure + store tests.

## 5. Lane assignments + file ownership (disjoint, sequential gates)

Order: **DB lane alone first** (E35-2 batch loader +
shared-helper refactor, E35-14/E35-15 loader fields,
E35-11 fork retain; mechanical `principal_user_exists`
field additions at server construction sites ONLY where
compilation forces it — no behavior there), **then A lane**
(E35-3/E35-4 + E35-14 decide gate + E35-15 exception
guard), **then V1 ∥ V2 in parallel** (both consume A's
API; disjoint route files). P has no server lane (E35-11
is DB-lane; E35-12/E35-13 BLOCKED).

| Lane | Owns (create/edit) | Must NOT touch |
|---|---|---|
| DB | `crates/paperclip-db/src/lib.rs` (shared loader helper, batch op, responsible zeroing, `principal_user_exists`, fork retain); `crates/paperclip-db/tests/phase35_store.rs` (new); mechanical caller fixes in db tests | server crate beyond mechanical field additions |
| A | `crates/paperclip-server/src/services/authorization.rs` (E35-3, E35-14 gate, E35-15 guard + tests); `crates/paperclip-server/src/services/skill_access.rs` (new, E35-1/E35-4); `services/mod.rs` (+1 line) | route files, db crate |
| V1 | `crates/paperclip-server/src/routes_skills.rs` (resolve_skill actor+assert, provenance gate E35-7); `routes_mcp5.rs` (list filter E35-5.1); `routes_catalog.rs` (detail assert E35-5.3); counts route if HTTP (E35-5.4) or BLOCKED evidence; tests for these files | `routes_skill_sources.rs`, `routes_issues.rs`, `authorization.rs`, `skill_access.rs` |
| V2 | `crates/paperclip-server/src/routes_skill_sources.rs` (list/settings/projects-repositories E35-6/E35-8); `routes_issues.rs` (activity arms E35-9); tests for these files | `routes_skills.rs`, `routes_mcp5.rs`, `routes_catalog.rs`, `authorization.rs`, `skill_access.rs` |

Shared-type freeze: A's `SkillVisibility`/`decide_reads`
signatures above are the contract; V1/V2 disagreements are
coordinator amendments, not lane inventions (Phase-32 §11
protocol).

## 6. Test plan (per slice; mutation-sensitive cases mandatory)

Standing rules: fake fixtures only (seeded users/
memberships/grants/projects/sources/bindings via existing
store ops, `insert_project_access_member` for privacy
rows); in-memory/temp SQLite; `CARGO_HOME=/tmp/pl-cargo-home`.
Every visibility case names its mutation: the case must
FAIL if the binding row is deleted, the membership is
deactivated, or the decide result is stubbed allow-all.

**DB `phase35_store.rs`** (E35-2/E35-11/E35-14/E35-15):
- batch loader: 3 projects (open, private+member,
  private+non-member) ⇒ visibility/subjects per project,
  base fields identical; cross-company id ⇒ `None` fields;
  duplicate ids align 1:1; empty list ⇒ empty + (assert
  no base load via companies with bogus principal still
  succeeding — empty early-return).
- single/batch parity: same principal+project through both
  ops ⇒ equal `AuthorizationInputs` (field-wise).
- principal existence: live user ⇒ `Some(true)`; deleted/
  absent UUID with orphan active membership row ⇒
  `Some(false)`; unparseable ⇒ `Some(false)`; agent
  principal ⇒ `None`.
- responsible zeroing: absent user + orphan membership +
  orphan grant ⇒ `user_exists=false, membership=None,
  grants=[]`; live user ⇒ snapshot loaded (regression).
- fork retain (E35-11): company-scope origin ⇒ verbatim
  id, no clone row; projects-scope live origin ⇒ clone
  row (removed/enabled=0/automatic=0, copied locators) +
  snapshot bindings (distinct projects, active=0,
  status ready) + fork stamped clone id; missing origin
  source row ⇒ verbatim dangling id; removed origin ⇒
  verbatim; fork-of-fork ⇒ clone id verbatim, no second
  clone; attach-after-fork ⇒ fork visibility unchanged
  (store-level: no new snapshot row for the new project).

**A lane unit tests** (`authorization.rs`, `skill_access.rs`
pure parts):
- `decide_reads`: order preserved over mixed allow/deny;
  empty ⇒ empty; length mismatch panics (assert).
- E35-14: `Some(false)` denies member + instance-admin
  flag; `LocalImplicit` still allows; `Some(true)` passes
  through (existing arms).
- E35-15: hand-built responsible `user_exists=false` +
  active membership + agent direct grant + non-viewer ⇒
  exception does NOT fire ⇒ `RESPONSIBLE_USER_UNAVAILABLE`.
- visibility predicate (pure over Value rows): null
  `access_source_id` visible; company id in set visible;
  projects id only-with-binding visible; `''` id hidden;
  DenyAll hides null rows too.

**V1 route tests** (fake fixtures):
- skills list: bound+readable project skill VISIBLE only
  with binding+read (mutation: remove binding ⇒ hidden;
  deactivate membership ⇒ hidden); company-scope skill
  visible without binding; null-source skill visible;
  private-project member visible / non-member hidden;
  agent same-company open visible, private delegate-
  inactive hidden (responsible snapshot path).
- resolve surfaces (detail via catalog, files GET, fork):
  invisible projects-scope skill ⇒ 404 `Skill not found`
  (same body as absent — assert byte-equal messages);
  visible ⇒ 200.
- provenance gate: overlapping restricted projects-scope
  skill + readable binding ⇒ 422 provenance verbatim;
  binding removed ⇒ 404 `Skill not found`; company-scope
  overlap ⇒ 422 (regression of Phase-27 test).

**V2 route tests**:
- sources list: projects-scope source appears iff ≥1
  readable bound project (mutations as V1); two bound
  projects (one readable) ⇒ visible; removed source ⇒
  absent even when readable; agent same-company sees
  permitted projects source (was `[]`/company-only before).
- settings PATCH: invisible projects source ⇒ 404
  `Skill source not found`; absent ⇒ 404 `Skill source
  not found.` (period — pin both strings); visible
  projects source ⇒ CAS applies (200).
- project-repositories: board sees open+member projects,
  not private-nonmember; agent sees open project rows
  (shortcut removed); unreadable ⇒ row absent (not 403).
- activity: `company_skill` row for invisible skill
  dropped, visible kept; `company_skill_source` row for
  invisible source dropped; unrelated entity rows kept.

**Gates** (coordinator): fmt, clippy, full workspace test
suite, enumeration count delta recorded (new tests only,
no route-count change expected — catalog 285/370 must
stay EXACT; E35-12/E35-13 add NO route), both smokes.

## 7. Non-goals (explicit)

- `decideReadsForActors` multi-actor batch + issue/company
  resource actions (`issue:read`, `company_scope:read`) —
  actions do not exist in the Rust tranche (E34-1);
  `decide_reads` is project-only (E35-3).
- Upstream batch memoization/concurrency machinery
  (`batchRead`, `mapWithConcurrency`, SQL readable-array
  pushdown): Rust reduction is shared-base loader + sync
  pure decide (E35-2/E35-3). N+1 is bounded by the single
  base load; per-project overlay is 2 chunked queries.
- Skill-source `detail()` route + `entries`/`projects[]`
  payloads (no entries substrate; E35-6.3). `projects: []`
  loud divergence stands.
- Activity `project` entity arm (rides the issue-read
  privacy slice; E35-9).
- Manual create / `importFromUrl` producers (BLOCKED,
  E35-12/E35-13) and worker widening (scan/publish lane).
- Waterfall of internal upstream consumers without a
  verified Rust HTTP surface (native runtime skill tools,
  heartbeat run-preparation assert, skill-execution-content,
  live-events assert, responsibility dashboard): §8 BLOCKED
  register — not silently skipped, not fake-ported.
- Shadow/off privacy + responsible-shadow env modes
  (E34-8/E34-11 stands: enforce-only = upstream default).
- Authorizing-user intersection (E34-9), keyScope/low-trust
  arms (E34-22): unchanged deferrals.

## 8. Blocked register

| Pin | Missing fact / substrate | Unblock |
|---|---|---|
| E35-12 manual create | GitHub scan (`scanGitHubSkills`), `publish()` entry/version writer + stamp (`skill-sources.ts:127-171`), entries substrate — no Rust equivalents (grep §1) | worker scan/publish lane |
| E35-13 `importFromUrl` | staged scan for the create/refresh upsert (`skill-sources.ts:501-503`) — same substrate | worker scan/publish lane |
| §7 native/heartbeat/execution/live consumers | Whether Rust counterparts exist for `native-skill-library-tools.ts:80-145`, `run-preparation.ts:780`, `skill-execution-content.ts:20`, `live-events-ws.ts:371-373` asserts — not verified this phase (no Rust surface opened) | per-surface discovery lane; V-lane MUST NOT invent surfaces |
| E35-5.4 category counts | Whether an HTTP counts route with actor exists in Rust — lane greps and either wires (E35-5.4) or records evidence here | V1 lane evidence |
| Activity project arm | `projectReadSqlCondition` Rust equivalent (issue/project read privacy) | issue-read slice |
| Prior-result index | Handoff index path did not exist; R-V1/R-V2/R-R1/R-R2/R-T complete bodies unavailable — mitigated by direct re-open (§1), residual risk: an unopened consumer body contradicts a pin | lane contradiction protocol (Phase-32 §11): stop, coordinator amendment |

## 9. Close-out placeholders (coordinator fills at landing)

- Enumeration delta, catalog 285/370 exactness, gate results.
- E35-14 divergence ratification record (upstream-parity
  deviation, fail-closed direction).
- §8 BLOCKED rows carried or discharged with evidence.

## 10. Close-out dispositions (coordinator, 0.1.37)

- **V PASS (E35-1..E35-9).** `decide_reads` wrapper +
  batch loader (`load_authorization_inputs_for_projects`,
  shared base, 500-chunks, 1:1 order incl duplicates) +
  `skill_access` service (can_read_company, readable ids,
  visible ids, assert messages verbatim). Consumers
  landed: skills list filter, `resolve_skill` choke point
  (all callers actor-threaded), catalog detail + categories
  counts over visible subset only (E35-5.4 DISCHARGED —
  HTTP surface exists and is now visibility-filtered),
  provenance gate actor-aware (422 visible / 404
  invisible), sources list/settings (period vs no-period
  404 strings upstream-faithful), project-repositories
  readable-skip parity, activity skill/source arms.
  Undefined-actor (unrestricted) kept distinct from
  explicit none (denied) per upstream.
- **P PARTIAL (E35-10/E35-11 landed; E35-12/E35-13
  BLOCKED).** Worker producer verified landed, not
  re-landed. Fork retain clone LANDED in
  `fork_skill_db_only` (live projects origin mints
  removed/disabled clone + inactive ready snapshot
  bindings; missing/removed/company verbatim;
  fork-of-fork no second clone). Manual create +
  `importFromUrl` stay BLOCKED on the scan/publish/
  entries substrate (§8 rows stand, Remote arm loud).
- **L PASS (E35-14/E35-15).** `principal_user_exists`
  loader field + decide board gate after LocalImplicit —
  pinned stricter-than-upstream divergence RATIFIED
  (fail-closed direction; Phase-34 LOW-1 discharged).
  Responsible zeroing mirrors upstream
  `user ? membership : null`; skill-exception guard
  requires existence on hand-built inputs.
- **MEDIUM FIXED inline by coordinator (both reviewers).**
  UUID-ref absent body (`company skill {id}` store
  NotFound) distinguished absent from invisible-restricted
  skills — an existence oracle on known UUIDs. Gap-fix
  lane was skipped AGAIN by the script's findings-in-notes
  blind spot (Phase-33 recurrence; synthesis recovered
  both reviews). Coordinator remapped NotFound →
  `Skill not found` at the `resolve_skill` UUID arm and
  catalog detail, and extended the visibility test to
  byte-match an absent UUID. Recorded loud; script fix
  owned by coordinator tooling hygiene (findings must be
  read from notes fallback — already in findingsOf;
  lanes still returned them only via notes).
- **Coordinator clippy fix:** DB lane's overlay map type
  tripped `clippy::type_complexity` under `-D warnings`
  (SRV-V had noted it warning-only). Factored into
  `ProjectVisibilityOverlay` alias; behavior-identical,
  phase35_store rerun green.
- **Carried LOWs loud:** visibility-None pass-through
  (upstream parity; soft-archive projects still deny);
  binding-insert admits source id with no source row
  (unreachable — no hard-delete op); `skill_visibility`
  None→Unrestricted fallback (upstream undefined-actor
  parity, unreachable via HTTP callers); `decide_reads`
  Project-only pin is `debug_assert` (sole caller builds
  Project only); activity project entity arm unfiltered
  (E35-9 deferral, pre-existing); `can_read_company`
  precedence divergence (unreachable via extractors);
  activity computes visibility in two lazy loads
  (mutation window vs upstream single snapshot);
  E35-2 empty-batch zero-query pin code-inspected only.
- **Gates (0.1.37):** fmt clean; enumeration exactly
  1418; full workspace 1418 passed / 0 failed; clippy
  clean (after alias); audit 1 allowed chrono; catalog
  unchanged 285/370 exact (no `.route` changes); both
  smokes PASS; scenarios 10/10. Disk: pre-gate
  `cargo clean` per Phase-34 lesson (31G borderline) —
  gates green with no ENOSPC.
- Standing: scan/publish/entries substrate lane
  (unblocks E35-12/E35-13 + worker publish parity),
  issue/project read-privacy slice (activity project
  arm), connection CRUD/routes/grants, Blockers A–D,
  D1, D6, OAuth-AS, PG proof 0006–0053.
