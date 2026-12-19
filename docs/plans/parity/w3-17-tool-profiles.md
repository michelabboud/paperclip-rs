# W3-17 — Tool profiles (12 routes, migration 0079, endpoint-inert)

Builder plan. Follow `docs/guides/small-model-lanes.md`. TS source of truth:
`/home/michel/projects/paperclip` HEAD `d3d3628`. Research: workflow W3-17
(A–F reports + synthesis; coordinator anchors in `wave-3-split.md:44,223-237`
verified exact for route lines, incomplete for migration shape).

## Scope decision (frozen)

**Endpoint-only-inert.** Migration `0079_tool_profiles.sql` (final TS shape:
0149 + 0157 column, no CHECKs), store CRUD + review-stamp writer, all 12
routes with a bounded house guard. NOT shipped (named follow-ups):
effective-profiles route + resolver + bind/unbind + installs (W3-18),
`app:` managed-profile writer (W3-09B/W3-20), connection-intent profiles
(W3-27), policy decide tail + gateway invocation (W3-19/W3-21), heartbeat
`native:` profiles, token broker, cache-invalidation triggers (0444).
Module header must state inertness + non-goals where a reader will see them.
The 0159 gateway RESTRICT FK is deferred until `tool_mcp_gateways` exists.

## TS facts (exact, from synthesis §1)

12 routes (`server/src/routes/tool-access.ts:2840-3034`), all guarded by
`managementGuard("connections:profiles", {personal:true})`:
1. GET `/companies/{cid}/tools/profiles` → 200 `{profiles: WithDetails[]}`
2. GET `/companies/{cid}/tools/profiles/summary` → 200 `{profiles: ListItem[]}`
   (items only `{id,name,status,updatedAt,newToolsPendingCount,summary}`)
3. GET `/tool-connections/{id}/profile-configuration` → 200 `{profiles: Configuration[]}` (no summary keys)
4. GET `/tool-profiles/{id}/new-tools` → 200 bare `{profileId,reviewedAt,pendingCount,tools[]}`
5. POST `/companies/{cid}/tools/profiles` → 201 bare profile-with-details
6. PATCH `/tool-profiles/{id}` → 200 bare profile
7. POST `/tool-profiles/{id}/duplicate` → 201 bare profile
8. DELETE `/tool-profiles/{id}` → 200 `{profile,summary,reassignedToProfileId,reassignedBindingCount}`
9. POST `/tool-profiles/{id}/new-tools/review` → 200 `{profile,reviewedAt,allowedCount,keptBlockedCount,entriesCreated,reviewedCatalogEntryIds}`
10. POST `/tool-profiles/{id}/entries` → 201 bare entry
11. PATCH `/tool-profile-entries/{id}` → 200 bare entry
12. DELETE `/tool-profile-entries/{id}` → 200 bare deleted entry (no body validation)

Order: profiles `updated_at DESC`, entries `created_at ASC, id ASC`,
bindings `priority ASC, created_at ASC`. Activity actions (post-success):
`tool_profile.created{name,entryCount}`, `.updated{status,entryCount}`,
`.duplicated{sourceProfileId,name,entryCount,assignmentCount}`,
`.deleted{name,summary,reassignedToProfileId,reassignedBindingCount}`,
`.new_tools_reviewed{allowedCount,keptBlockedCount,reviewedCatalogEntryIds}`,
`tool_profile_entry.created|updated{profileId,selectorType,effect}`,
`tool_profile_entry.deleted{profileId}`.

Storage: `tool_profiles` (11 cols incl. `new_tools_reviewed_at`), UNIQUE
`(company_id,profile_key)`, UNIQUE `(company_id,name)`, idx `(company_id,status)`;
`tool_profile_entries` (13 cols, FKs cascade to profile/company/application/
connection/catalog_entry, NO unique, effect default `'include'`, conditions
free JSON verbatim); `tool_profile_bindings` (11 cols, target_id text NO FK,
priority default 100, UNIQUE `(company_id,target_type,target_id,profile_id)`,
`created_by_agent_id` FK agents SET NULL). NO DB CHECKs (parity).
Meta: profile `{id,companyId,profileKey,name,description,status,defaultAction,
newToolsReviewedAt,metadata,createdAt,updatedAt}` + details `entries,bindings,
summary,newToolsPendingCount`; summary `{accessMode,allowedToolCount,
allowedApplicationCount,excludedToolCount,totalToolCount,assignmentCount,
appliesToAgentCount,isCompanyDefault}` (port projection bodies from TS
`profiles/projection.ts` while building Step 3; follow service `status=active`
for pending, not projection's `active|quarantined`).

Validation/service strings (verbatim): name-conflict 409
`"A tool access record with that name already exists"` code
`tool_access_name_conflict`; entries-changed 409
`"Tool profile entries changed during replacement"` `{retryable:true}`;
shape 400s `"Application profile entries require applicationId"` /
`"Connection profile entries require connectionId"` /
`"Catalog-entry profile entries require catalogEntryId"` /
`"Tool-name profile entries require toolName"` / `"Risk-level profile entries require riskLevel"`;
refs app 404 `"Tool application not found"`, conn 404 `"Tool connection not found"`,
catalog 422 `"Tool profile catalog entry selector must belong to the same company"`;
delete: force+reassign 400 `"Use either force or reassignToProfileId when deleting a tool profile, not both"`,
company-default 422 `"Cannot delete the company default tool profile. Reassign the default profile or pass force=true to delete it."`,
self-reassign 400 `"reassignToProfileId must reference a different tool profile"`,
inactive-reassign 422 `"Tool profile assignments can only be reassigned to an active profile"`;
review 400s `"No new tools are pending review for this profile"`,
`"New-tools review decisions must not contain duplicate catalogEntryId values"`,
`"New-tools review decisions must cover every currently pending tool exactly once"`;
non-UUID profile/entry id 400 `"Expected a resource identifier"`.
Zod bounds: profileKey trim 1..160 `/^[a-z0-9][a-z0-9._:-]*$/i`, name 1..160,
description ≤4000, entries ≤250, toolName 1..240, priority 0..10000 default
100, decisions 1..250. Unknown keys stripped. `??` merge (PATCH null = keep).
Entries replace on PATCH when `entries` present (`[]` wipes). Every
entry/binding write bumps parent `updated_at`. Duplicate:
`profileKey=normalizeKey(name+"-"+uuid8)`, status forced `active`, bindings
copied only if `includeAssignments`. Review: insert include entries for
`allow` (denormalize applicationId/connectionId from catalog row), stamp
catalog `reviewed_at`/by, set profile `new_tools_reviewed_at`. Pending:
active+deny profile, catalog `first_seen_at > (newToolsReviewedAt ?? createdAt)`,
in include scope, not explicitly matched.

## Frozen divergence decisions

1. Guard (bounded, W3-09 precedent): masked-404 company fence
   (`require_company` with NotFound→resource-string). Mutations additionally
   require instance-admin/local-implicit OR `tools:manage_profiles` OR
   `tools:admin` held (TS owner/admin `tools:admin` fallback mirrored;
   role-default lists lack `tools:manage_profiles` for owner/admin).
   Agents denied (403) — TS delegated-agent management surface deferred.
   Dual `connections:configure` authorization NOT reproduced (recorded).
   Reads require company access only (TS reads are member+filtered; row
   filtering deferred — all company rows visible to company members, recorded).
2. Masked 404 strings: profile routes `"Tool profile not found"`, entry
   routes `"Tool profile entry not found"`, connection route
   `"Tool connection not found"` (TS layer-2 strings; layer-1
   `"Connection management resource not found"` not reproduced — recorded).
3. Finding-3 (route 3 draft leak): parity (no draft filter exists in Rust
   connections; recorded as named divergence).
4. Duplicate + review wrapped in ONE tx each (TS non-tx; invisible absent
   failure injection — recorded). Name-conflict detected by pre-check select
   inside tx → coded 409 body at route.
5. `connectionId` UUID-only (uid divergence recorded, W3-09 precedent).
   Conditions stored verbatim. Metadata wholesale replace (parity).
   Pending = active-only service definition.
6. Activity logged post-success via `store.log_activity` propagated with `?`
   (TS throw-after-commit ≈ 500; same observable).

## Steps

### Step 1 — Migration 0079 + registry + ledger
`crates/paperclip-db/migrations/0079_tool_profiles.sql`: create the 3 tables
in final shape (TEXT timestamps house style, `TEXT ... DEFAULT '{}'` for
metadata/conditions, FKs cascade, indices/uniques as above, NO CHECKs;
`created_by_agent_id` FK agents SET NULL). Register in `lib.rs` migrations
after 0078. Bump `phase13_store.rs` ledger `[78]="0079_tool_profiles"` +
latest assert 79 (only ledger file this plan edits).
Check: `cargo test -p paperclip-db --test phase13_store` green.

### Step 2 — Store layer (`crates/paperclip-db/src/lib.rs`)
Row structs `ToolProfileRow`, `ToolProfileEntryRow`, `ToolProfileBindingRow`
(+ `to_json` in server or store? follow ToolApplicationRow precedent: store
rows expose fields; server serializes). Methods:
- `list_tool_profiles(company_id)` (updated_at DESC, id tiebreak),
  `get_tool_profile(id) -> Option<Row>`, `list_profile_entries(profile_id)`,
  `list_profile_bindings(profile_id)`, `get_profile_entry(id)`,
  `company_default_profile_id(company_id) -> Option<Uuid>` (binding
  target_type='company' AND target_id=company_id).
- `create_tool_profile(company_id, NewProfile{..}, entries: &[NewEntry])
  -> StoreResult<ToolProfileRow>` tx: name/key conflict pre-check →
  `StoreError::Conflict("A tool access record with that name already exists")`;
  insert profile+entries. Callers validate shape/refs first (route/server
  step) — ref checks need app/conn/catalog existence: store exposes
  `profile_refs_exist(...)` helpers or route queries tables via store
  `get_tool_application`/`get_tool_connection_row`/`get_catalog_entry` —
  reuse existing getters where present (check names while building).
- `update_tool_profile(id, patch fields, entries: Option<Vec<..>>)`,
  `duplicate_tool_profile(id, name, include_assignments)`,
  `delete_tool_profile(id, force, reassign_to) -> DeleteOutcome` (typed
  outcomes for the 4 guard errors → route maps statuses),
  `add_profile_entry(profile_id, entry)`, `update_profile_entry(id, patch)`,
  `delete_profile_entry(id) -> Option<Row>`,
  `apply_profile_new_tools_review(profile_id, actor.., decisions) ->
  ReviewOutcome` (pending computation inside: needs catalog scan +
  profile scope matching — implement pending set in store from
  `tool_catalog_entries` + entries; stamp reviewed_at/by via UPDATE).
  Every entry/binding write bumps parent `updated_at` (same stamp).
  Entry shape validation (400 strings) lives in server (pure fn) — store
  receives validated entries.

Check: `cargo test -p paperclip-db --test tool_profiles_store` (Step 4).

### Step 3 — Server module (`crates/paperclip-server/src/routes_tool_profiles.rs`, new)
Header: inertness + non-goals (W3-18/W3-09B/W3-19/W3-21/W3-27) + divergences.
- Projections in-module: `profile_json(row)`, `details_json(row, entries,
  bindings, summary, pending_count)`, `summary_json(...)` ported from TS
  projection bodies (read `server/src/services/tool-access/profiles/projection.ts`
  in TS repo while writing; counts from catalog rows loaded via store
  `list_tool_catalog_entries(company)` per connection… company-wide list may
  need a store query `list_company_catalog_entries(company_id)` — add if absent).
- Validators per route (Zod bounds above, unknown keys STRIPPED not rejected,
  `??` semantics: explicit null = absent/keep; description/metadata null =
  keep; entries null treated as absent).
- 12 handlers per table: codes 201 create/duplicate/entry-create, 200 rest.
- Guard helper: `require_profile_mutation(state, actor, company_id)` =
  masked require_company + permission set (decision 1); reads use masked
  require_company only. Anon → 401 via require_board? Reads: actor None →
  `401 "authentication required"` (house; TS guard 401 `"Unauthorized"` —
  recorded). Agent actor → 403 (decision 1).
- Activity: after success, `store.log_activity(..., "user", actor_id, action,
  "tool_profile"/"tool_profile_entry", id, None, None, details)` with `?`.
  Actor id: board user or `"local-board"`.
- Name-conflict coded body: route catches Conflict with that exact message →
  raw 409 `{"error": msg, "code": "tool_access_name_conflict"}`.
  Entries-changed 409 `{retryable:true}`: store update_profile returns typed
  outcome if entries-replace detects concurrent change (optimistic: compare
  entry count/ids snapshot) —simplify: skip optimistic loop; single tx
  replace cannot observe mid-flight change in SQLite serializable writes.
  Record divergence; do not fabricate the 409 path.

Check: `cargo test -p paperclip-server --lib routes_tool_profiles` (Step 4).

### Step 4 — Wiring + tests
`pub mod` + merge + 12 ROUTE_CATALOG rows in server `lib.rs`. CI: add
`--test tool_profiles_store` + server filter.
Store tests (`tests/tool_profiles_store.rs`): create+entries round-trip,
unique key/name conflicts, update replace/wipe entries, `??` keep on null,
duplicate (key normalize, forced active, bindings opt-in), delete guards
(force+reassign, company-default, self, inactive), reassign copies bindings,
entry CRUD + parent updated_at bump, review flow (pending set, allow inserts
entry + stamps, coverage errors), cross-company NotFound on reads by id.
Route tests (in-module): create 201 shape + activity row; duplicate-name
409 coded; cross-company profile PATCH → masked 404 `"Tool profile not found"`
body identical to unknown; shape-guard 400s (5 strings); missing refs
404/422 strings; viewer member POST → 403, GET list 200; owner member POST
201 (tools:admin fallback pin); agent actor POST → 403; summary shape keys
exact; profile-configuration has no summary keys; new-tools pending list +
review coverage 400s; entry PATCH/DELETE round-trip; non-UUID id →
400 `"Expected a resource identifier"`; effective route absent (404 from
router fallthrough — assert status only).

Checks: both suites; clippy `-D warnings` db+server; scoped rustfmt;
`cargo fmt --check` clean; phase13 green. Full db suite fails only in the
eight coordinator ledger files beyond phase13 — ESCALATE names.

## Out of scope (named follow-ups)
W3-18 (effective route, resolver, bind/unbind endpoints, installs),
W3-09B/W3-20 (`app:` managed writer), W3-27 (connection-intent),
W3-19/W3-21 (policy decide tail, gateway invocation), heartbeat `native:`
profiles, token broker, trigger invalidation, row filtering/delegated-agent
management guard, 0159 gateway FK (until gateways table exists).
