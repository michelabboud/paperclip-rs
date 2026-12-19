# W3-18 — Tool profile bindings, connection installs, and effective access

Wave-3 plan. Research: workflow lanes 1–5 (TS `paperclip`
schema/routes/services/tests, Rust post-W3-17/W3-39 state).
Depends on W3-17 (`0079_tool_profiles`). Next migration: **0085**.

## Scope

Build: migration 0085 (`tool_connection_installs` only — the
bindings table already exists, see Q1), bind/unbind store ops
+ routes, installs list/replace store ops + routes, and the
listing effective-access resolver + route, at TS
parameter/gate/response parity under the bounded Rust guard
(Q2). Routes: `POST .../profiles/:profileId/bind`
(`server/src/routes/tool-access.ts:3036-3058`), `POST
.../profiles/:profileId/unbind` (`tool-access.ts:3060-3078`),
`GET .../profiles/effective/agents/:agentId`
(`tool-access.ts:2890-2900`), `GET
/tool-connections/:connectionId/installs`
(`tool-access.ts:2318-2323`), `PUT` same
(`tool-access.ts:2325-2371`), per `wave-3-split.md:239-246`.

**What effective access here does and does not enforce.**
It *does* compute the TS listing view
(`profiles/resolution.ts:141-221`): company+agent bindings
only, narrowest-scope collapse with additive managed
profiles, active profiles/catalog only, the connection-install
boundary filter, per-profile exclude-first union, and the
`{agentId,profiles,entries,bindings,allowedTools,
allowedToolNames,installedConnections}` response (Q8–Q12).
It does *not* enforce anything at call time: no runtime
per-call allow/deny (`tool-access-policy.ts:1618-1827` is
W3-19), no entry `conditions` evaluation (listing matcher
ignores them, `profiles/projection.ts:118-134`; Rust stores
them verbatim for W3-19, `crates/paperclip-db/src/lib.rs:13608-13609`),
no policies/trust rules/explicit grants, no disabled-connection
denial (listing applies no connection `status`/`enabled`
filter, `profiles/resolution.ts:106-144`; runtime denial is
W3-19/W3-22), and no project/routine/issue/gateway scope
resolution (those bindings are invisible to listing,
`profiles/resolution.ts:68-110`). A profile resolved here
grants and denies nothing at runtime until W3-19/W3-21,
same inertness line as W3-17
(`crates/paperclip-server/src/routes_tool_profiles.rs:5-11`).

**Deferred loudly:** full `managementGuard` evaluator —
responsible-user/personal handling, `authorize` decide,
per-row delegated filtering, self-service agent installs
(`routes/connection-management-authz.ts:78`, `:253-258`,
`:393-395`, `:456-467`) — replaced by the bounded board
guard (Q2); PUT-installs conditional diff gates (creator/
manager/grant/`agent_config:update`,
`tool-access.ts:682-718`, `services/connection-management.ts:46-58`)
and the agent interaction guard
(`services/connection-management.ts:60-67`); the PUT
app-profile cascade — `agentAccessConfigured` marker merge,
find-or-create `app:<connectionId>` profile + binding sync,
legacy-entry deletion, `connection_installs.changed` audit
(`connections/installs.ts:148-368`, `:175-204`, `:250-321`;
`tool_access_audit_events` arrives with W3-19) — to W3-20
with the gallery-finish writer (`tool-access.ts:3459`);
`ensureAgentConnectionInstalls` additive helper and the
scoped assignment getters
(`connections/installs.ts:369-461`,
`profiles/resolution.ts:222-264`) — no Rust caller yet;
connection-intent grant writer to W3-27
(`services/connection-agent-access.ts:12-73`); gateway
target existence + 0159 RESTRICT FK to W3-21; runtime
assignment journaling/wakes on bind/uninstall changes;
TS `uid` connection lookup (UUID-only here, W3-17
precedent); draft-connection visibility filtering
(`wave-3-split.md:88` finding 3 — parity divergence as in
W3-17).

## Frozen decisions (synthesis Q1–Q14)

1. **Q1** Migration 0085 = `tool_connection_installs` only,
   TEXT house style, no CHECK (W3-17/0079 precedent: zod
   `$type` owns enums). Columns/indexes per TS
   (`packages/db/src/schema/tool_access.ts:322-345`):
   `id`, `company_id` FK→companies CASCADE,
   `connection_id` FK→tool_connections CASCADE,
   `target_type`, `target_id` (no FK, polymorphic),
   `created_by_agent_id` FK→agents SET NULL,
   `created_by_user_id`, `created_at` (no `updated_at`).
   Indexes `(company_id,target_type,target_id)`,
   `(company_id,connection_id)`, UNIQUE
   `(company_id,connection_id,target_type,target_id)`.
   No bindings migration: `tool_profile_bindings` already
   shipped in `0079_tool_profiles`
   (`crates/paperclip-db/migrations/0079_tool_profiles.sql:43-57`,
   UNIQUE `(company_id,target_type,target_id,profile_id)`
   at `:57`), matching TS `tool_access.ts:468-492`.
   Verified absent in Rust today: no installs table, no
   bind/unbind store op, no effective resolver/route.
2. **Q2** Bounded board guard replaces TS
   `managementGuard("connections:profiles",{personal:true})`
   (`tool-access.ts:626`) for all five routes, following
   W3-17 frozen decision 1: reuse `mutation_gate`
   (`routes_tool_profiles.rs:125-154`: `require_board` +
   masked `require_company` + instance-admin/local-implicit
   OR `tools:manage_profiles` OR `tools:admin`) for
   bind/unbind/PUT-installs, and `read_gate` +
   `require_company` for effective/GET-installs.
   Agent actors are denied (403 via `require_board`) —
   TS delegated-agent surface deferred (Q2 deferred list
   above). Recorded divergences: no `reauthorize()`, no
   dual `connections:configure` authorization
   (`connection-management-policy.ts:6-7`), layer-1 404
   `"Connection management resource not found"`
   (`connection-management-authz.ts:142-146`) not
   reproduced (masked layer-2 strings only, W3-17
   decision 2). No new dependencies.
3. **Q3** Gate order per route (first check → …), mirroring
   TS order collapsed onto Q2. Bind/unbind: `path_uuid`
   company (404 house) → mutation gate (masked
   `"Tool profile not found"`) → `load_profile`
   (`parse_resource_id` non-UUID → 400
   `"Expected a resource identifier"`, missing → 404
   `"Tool profile not found"`) → body validation →
   target-exists 422 → write. TS order is guard →
   `validate` → `assertToolAppMutationAccess`
   (`tool-access.ts:951-954`) → `svc.getProfile`
   (`profiles/service.ts:553`) at
   `tool-access.ts:3036-3058`, `:3060-3078`. Effective:
   `path_uuid` company → read gate → `require_company`
   (unmasked, W3-17 read pattern) → agent 422 (Q8).
   TS: guard → `assertBoardOrAgent` →
   `assertCompanyAccess` (`tool-access.ts:2890-2900`).
   GET installs: connection parse (unparseable/missing/
   cross-company → single masked 404
   `"Tool connection not found"`) → masked company fence
   → list. TS: guard → `assertBoardOrAgent` →
   `getAccessibleResource(...,"Tool connection not found")`
   (`tool-access.ts:2318-2323`). PUT installs: connection
   404 fence → mutation gate on connection company →
   body validation → target 422s → replace. TS adds the
   conditional diff gates between fence and service
   (`tool-access.ts:2332-2345`) — deferred per Scope.
   Viewer/no-permission mutation → 403 (TS pin:
   `tool-access-service.test.ts:19925`, bind/unbind
   `:19999`, `:20002`).
4. **Q4** Bind/unbind bodies + target types. Bind
   (`validators/tool-access.ts:705-715`, not strict):
   `targetType` ∈ `company|agent|project|routine|issue|
   gateway` (`constants.ts:1297`), `targetId` trim 1–200,
   `priority` int 0–10000 default 100, `metadata` optional
   nullable record. Unbind (`validators/tool-access.ts:719-724`):
   `targetType`+`targetId` only. Unknown keys stripped
   (house validator pattern, W3-17). Target-exists 422s
   verbatim (`profiles/service.ts:324-400`): company
   mismatch `"Company profile bindings must target the
   same company id"` (`:331-335`), else `"Tool profile
   <type> binding target must belong to the same company"`
   per type (agent `:343-345`, project `:356-358`,
   routine `:369-371`, issue `:380-382`, gateway
   `:396-398`). Rust getters exist for agent/project
   (`lib.rs:3785`)/routine (`lib.rs:11232`)/issue; gateway
   rows cannot be checked until `tool_mcp_gateways`
   (W3-21) — gateway binds write the row after shape
   checks only (no FK in 0079, recorded divergence).
   Trim before validation/storage.
5. **Q5** Bind/unbind semantics + conflict. Bind one tx
   (`profiles/service.ts:915-954`): lock/check profile
   exists (any status, no active check), target 422s,
   plain insert `priority ?? 100`, `metadata ?? {}`,
   creator from actor, bump profile `updated_at`, return
   201 bare binding (`profiles/projection.ts:40-56` =
   existing `binding_json`, `routes_tool_profiles.rs:264`).
   NOT idempotent: duplicate violates UNIQUE
   `(company_id,target_type,target_id,profile_id)`
   (0079:57) → route maps to 409
   `{error:"A tool access record with that name already
   exists", code:"tool_access_name_conflict"}`
   (`tool-access.ts:5320-5370`); Rust pre-checks inside
   the tx (W3-17 `profile_name_conflict_on` pattern,
   `lib.rs:6229-6252`). Activity
   `"tool_profile_binding.created"` post-success.
   Unbind (`profiles/service.ts:956-992`): target 422s
   FIRST (deleted target → 422, not no-op), delete
   matching rows regardless of `metadata.source`, bump
   `updated_at` only when rows > 0, 200 `{unbound:n}`
   (0 is silent success when target exists). Activity
   `"tool_profile_binding.deleted"` with
   `{targetType,targetId,unbound}`. No TS test pins
   duplicate-bind or HTTP unbind-success (lane 4 gaps,
   U1) — semantics above are the frozen pick.
6. **Q6** GET installs. 200 `{connectionId, installs}`
   (`tool-access.ts:2318-2323`), install shape
   `toConnectionInstall` (`connections/projection.ts:51-64`):
   `{id,companyId,connectionId,targetType,targetId,
   createdByAgentId,createdByUserId,createdAt}` (no
   `updatedAt`). Ordered `targetType, targetId`
   (`connections/installs.ts:85-104`). UUID-only
   connection id (TS id-or-uid at
   `tool-access.ts:1060-1065` diverged, W3-17 decision 5).
7. **Q7** PUT installs = full-set replace with diff
   preservation (`connections/installs.ts:148-368`).
   Body strict top-level (`validators/tool-access.ts:288-293`):
   unknown keys → 400, `installs` ≤1000 (validation 400),
   each `{targetType:"company"|"agent", targetId trim
   1–200}`. Duplicate input keys collapse last-wins via
   Map (`installs.ts:155-160`). One tx: removals = existing
   − requested deleted by id, additions = requested −
   existing inserted, retained rows keep
   id/`created_at`/creator; empty array uninstalls
   everyone; identical set is a no-op. 422s verbatim:
   company target ≠ connection company →
   `"Company installs must target the connection company"`
   (`installs.ts:162-166`); cross-company/missing agent →
   `"Tool connection install agent must belong to the same
   company"` (`installs.ts:168-172`). Company scope derives
   from the connection row (`installs.ts:154`). Success
   200 re-listed `{connectionId, installs}` snapshot
   (`installs.ts:361-367`), activity
   `"tool_connection.installs_synced"` details
   `{installs:[{targetType,targetId}]}`. Deferred inside
   the same TS tx (Scope): marker merge, app-profile
   cascade, audit row, interaction guard.
8. **Q8** Effective inputs + agent gate. First check:
   agent absent/cross-company → 422 `"Tool profile
   effective agent must belong to the same company"`
   (`tool-access.ts:975-986`, `profiles/resolution.ts:69-73`).
   Non-UUID `agentId` → 400 `"Expected a resource
   identifier"` (`parse_resource_id`, TS guard at
   `connection-management-authz.ts:391`). Read bindings
   company-scoped `(company,targetId=companyId) OR
   (agent,targetId=agentId)` ordered priority/createdAt
   (`profiles/resolution.ts:68-110`) — project/routine/
   issue/gateway bindings never enter listing. Candidate
   profiles company-scoped; only `status="active"`
   profiles proceed (`resolution.ts:104-108`); catalog
   only `status="active"` (`resolution.ts:277`, `:292`
   getters). No install-row status exists (pure row
   existence, `tool_access.ts:322-345`).
9. **Q9** Precedence core ported pure
   (`tool-profile-binding-precedence.ts:17-113`), shared
   later with W3-19 decide: scope ranks gateway 0, issue
   1, routine 2, agent 3, project 4, company 5 (`:17-26`);
   `narrowestScopeBindings` keeps min-rank bindings sorted
   priority asc, createdAt asc, profileId asc (`:36-46`).
   `isConnectionAccessProfile` (`:64-77`): intent =
   `metadata.source="connection_intent"` + key
   `connection-intent:<conn>:<agent>`; app =
   `metadata.source ∈ (app_gallery_finish,
   tool_connection_install)` + key `app:<conn>`.
   `effectiveToolProfileBindings` (`:86-113`): narrowest
   ordinary bindings + ALL managed-profile bindings
   (additive, any scope), deduped by
   `targetType:targetId:profileId`. Listing calls it with
   `connectionId=undefined` (`resolution.ts:96-99`), so
   every app/intent binding for any connection carries.
   Inactive-profile bindings stay in the returned
   `bindings` array even when no profile is active
   (`resolution.ts:148-161`). TS pins:
   `tool-profile-binding-precedence.test.ts:10,20,47,77,108`;
   agent-beats-company `tool-access-service.test.ts:4986,5084`.
10. **Q10** Install-boundary filter
    (`profiles/resolution.ts:112-139` +
    `connection-access-boundary.ts:49-184`): catalog entry
    removed iff its connection ∉ installed set AND
    `requiresInstall && !installedForAgent`.
    `installedForAgent` = company install
    (`targetId=companyId`) OR agent install
    (`targetId=agentId`). `requiresInstall` =
    `transport="plugin"` OR connection has any installs
    OR `agentAccessConfigured`/`mcpAgentAccessConfigured`
    marker true (`connection-access-boundary.ts:27-35`)
    OR `hasUnboundManagedProfile` (active managed
    app/intent profile with zero bindings, `:88-154`).
    Legacy non-plugin connection with none of these is
    NOT blocked — profile allow alone suffices. Installed
    set from `resolveInstalledConnectionsForAgent`
    (`connections/installs.ts:106-144`: company-scoped
    rows, connections ordered by name, installs attached,
    no `status`/`enabled` filter — parity, Q8/Scope).
11. **Q11** Allow computation (listing only). Per active
    profile over boundary-filtered catalog: any matching
    `exclude` entry skips that profile; profile allows iff
    `defaultAction="allow"` OR any `include` matches
    (`profiles/resolution.ts:20-65`). Union across
    profiles — exclude in A never vetoes allow in B
    (pin `tool-effective-assignments.test.ts:79`). Matcher
    ORs five selectors — applicationId, connectionId,
    catalogEntryId, toolName, riskLevel
    (`profiles/projection.ts:118-134`, existing Rust
    `entry_matches_catalog` `routes_tool_profiles.rs:280-289`);
    entry `conditions` IGNORED here. Unresolved
    `tool_name` includes (no catalog row) still contribute
    to `allowedToolNames` unless same profile excludes
    that name (`resolution.ts:53-62`; pin
    `tool-effective-assignments.test.ts:93`).
12. **Q12** Effective response (200 bare, no wrapper):
    `{agentId, profiles:[WithDetails], entries,
    bindings, allowedTools, allowedToolNames,
    installedConnections}` (`resolution.ts:210-220`;
    empty case same keys `resolution.ts:149-160`).
    `profiles` = active effective profiles as W3-17
    details (profile+entries+bindings+summary+
    newToolsPendingCount via `load_details`
    `routes_tool_profiles.rs:357-373`), summaries computed
    against the install-filtered catalog
    (`resolution.ts:193-220`). `entries` = active-profile
    entries createdAt ASC; `bindings` = Q9 effective
    bindings (incl. inactive profiles'); `allowedTools`
    = eligible active catalog allowed by Q11;
    `allowedToolNames` sorted asc incl. unresolved
    tool_names (Q11); `installedConnections` = Q10
    connections each with `installs` attached (Q6 shape).
13. **Q13** Store ops beside the tool-profile block
    (`crates/paperclip-db/src/lib.rs:6096-6760`, row types
    `:13593-13641`): `ToolConnectionInstallRow` +
    `NewToolConnectionInstall` + columns/mapper beside
    `ToolProfileBindingRow`; `list_connection_installs`
    (Q6 order); `create_profile_binding` (tx, dup
    pre-check → Conflict with
    `TOOL_PROFILE_NAME_CONFLICT` `lib.rs:14063`, parent
    bump); `delete_profile_bindings` → count (bump iff
    >0); `list_bindings_for_agent_scope(company, agent)`
    (Q8 read); `list_install_rows_for_agent(company,
    agent)`; `replace_connection_installs(connection,
    requested, creator)` one-tx diff (Q7; retained-row
    preservation in SQL/tx, no cascade). Target-exists
    checks live in server via existing getters (W3-17
    `ref_check` pattern `routes_tool_profiles.rs:501-537`).
    `company_default_profile_id` (`lib.rs:6181`) unchanged.
14. **Q14** Tests temp/in-memory SQLite only (no new deps).
    Extend `crates/paperclip-db/tests/tool_profiles_store.rs`;
    route tests inline in `routes_tool_profiles.rs`.
    Ported pins: narrowest tier + agent-over-company
    (`tool-access-service.test.ts:4986,5084`), five-selector
    + per-profile exclusion + unresolved tool_name
    (`tool-effective-assignments.test.ts:61,79,93`),
    precedence additive/narrowest pure cases
    (`tool-profile-binding-precedence.test.ts:10-108`),
    PUT replace/retain-order + uninstall
    (`tool-access-service.test.ts:21640,21728`), viewer
    403 (`:19925`), cross-company installs 404 (`:5491`).
    New pins for lane gaps: duplicate-bind 409,
    GET-installs happy path, PUT duplicate-key collapse,
    company-mismatch 422, unbind `{unbound:0}`.

## Open questions (lanes left UNKNOWN — builder resolves from TS/Rust bodies, records the pick)

- **U1** Duplicate-bind mapping condition: no TS test pins
  it (lane 4); builder reads `ensureNoDuplicateNameError`
  (`tool-access.ts:5320-5370`) for which constraint/SQLSTATE
  shapes map to 409 vs rethrow. Default frozen in Q5.
- **U2** GET installs happy path has no direct TS HTTP pin
  (lane 4 gap; coverage is 404 + PUT snapshot + embedded
  installs). Shape frozen in Q6 from
  `tool-access.ts:2318-2323`; builder pins it fresh.
- **U3** `targetId` UUID enforcement scope in the TS guard
  (`connection-management-authz.ts:391`): builder reads
  which bind/install target fields are UUID-checked (400)
  vs passed to service 422s. Default: UUID parse → 400
  `EXPECTED_ID` for agent/company/project/routine/issue
  targets; gateway per U4.
- **U4** Gateway bind targets: `tool_mcp_gateways` does
  not exist in Rust until W3-21, and TS gateway branch
  falls through after its check
  (`profiles/service.ts:385-399`). Builder confirms no
  Rust gateway getter exists; default is Q4 (row written,
  existence deferred). If a getter exists, check it.
- **U5** PUT entry-level strictness: top-level `.strict()`
  is pinned (`validators/tool-access.ts:288-293`); entry
  unknown-key handling and `installs` item schema body
  are not quoted by lanes. Builder reads the validator
  body; default: reject unknown entry keys 400.
- **U6** `allowedTools` item shape: TS maps via
  `toAllowedTool` (`profiles/resolution.ts:193-220`,
  schema-trimming unconfirmed by lanes). Builder diffs
  against existing Rust catalog JSON; record pick.
- **U7** `installedConnections` connection shape: TS
  returns full connection rows with installs attached
  (`connections/installs.ts:106-144`). Builder reuses the
  existing Rust connection projection if present, else
  adds the minimal one beside Q6 shape. Record pick.
- **U8** Agent interaction guard substrate:
  `assertAgentToolAssignmentInteractions`
  (`services/connection-management.ts:60-67`) needs
  interaction-permission data absent in Rust (W3-04).
  Builder confirms absence; default deferred under Q2
  board gate (already in Scope deferred list).
- **U9** Global ordering inside effective response
  (`entries`, `allowedTools`) beyond Q12 anchors:
  builder pins from `profiles/resolution.ts:163-220`
  load order and records any tie-break like
  (`routes_tool_profiles.rs` sort style).

## Steps (each with its check)

1. **Migration 0085** (`tool_connection_installs`) +
   register after 0084 (`crates/paperclip-db/src/lib.rs:396-399`);
   `phase13_store.rs:279` count 84→85. *Check:*
   `cargo test -p paperclip-db --test phase13_store`.
2. **Store ops** beside the tool-profile block (Q13):
   install row/new/columns/mapper, list/replace installs
   (one tx diff), create/delete binding, agent-scope
   binding + install reads. *Check:*
   `cargo test -p paperclip-db --test tool_profiles_store`
   — install unique/FK cascades, replace retains row
   ids/creators, duplicate-bind Conflict, unbind count
   + bump-only-on-delete, scope reads company-fenced.
3. **Resolver pure core** in `routes_tool_profiles.rs`:
   precedence (Q9), boundary (Q10), matcher reuse +
   per-profile union (Q11), effective assembly (Q12)
   over store reads (Q8). *Check:*
   `cargo test -p paperclip-server routes_tool_profiles`
   — narrowest vs additive app/intent tiers, boundary
   legacy-unblocked vs flagged-blocked, exclude-locality,
   unresolved tool_name kept, inactive profile/catalog
   excluded, empty-case same keys.
4. **Routes ×5** in `routes_tool_profiles.rs` (+ module
   header: bindings/installs/effective shipped,
   enforcement still inert until W3-19; register
   `effective/agents` route without colliding `summary`;
   ROUTE_CATALOG rows in server `lib.rs` profiles block).
   *Check:* inline tests — gate matrix (viewer/agent
   403, cross-company masked 404s identical to missing,
   non-UUID 400), bind 201 shape + dup 409 coded +
   target 422 strings per type, unbind `{unbound:1/0}`
   + deleted-target 422, effective 200 shape + agent
   422, GET installs 200 order, PUT 200 snapshot +
   strict/max1000 400s + company/agent 422s + retain
   preservation + empty-uninstall.
5. **Close-out**: CI filters, clippy `-D warnings`,
   fmt, regression (`tool_profiles_store`, `phase13`,
   server profile tests). *Check:* targeted suites
   green; commit/push/CI dispatched.

## ESCALATE triggers

- TS handler/service bodies contradict lane summaries on
  gate order, 422 strings, or response shapes → stop,
  name the divergence.
- `replace_connection_installs` diff cannot preserve
  retained rows atomically in one SQLite tx → stop,
  name the constraint.
- Existing W3-17 profile tests break under header/route
  additions beyond test adaptation → stop, name tests.
- A Rust caller turns out to need the deferred PUT
  app-cascade or agent guards now (not W3-20) → stop,
  name the caller before widening scope.
