# W3-06 — Tool applications management (migration + store + POST/PATCH/DELETE)

Status: ready. Size: 1 migration, 3 store methods, 1 route file
(3 routes). Builder: small (muse-ember-1.1), production mode.
First: none (0054 substrate exists). Next free migration: **0076**.
This plan exists because W3-07 (list), W3-08, W3-09, W3-14, W3-25
wait on the widened `tool_applications` columns and lifecycle.

## Goal

Own `tool_applications` management end to end: widen the table
to the TS 14-column shape, standalone create/update/hard-delete
store ops, and the three management routes projecting the exact
TS read model. Deferred loudly: GET list + GET single (W3-07;
no GET single upstream), the faithful `connections:configure`
guard (provider scope, creator-self, agent+responsible
intersection — board-only divergence below), plugin existence
validation (no `plugins` catalog table in this port), the
`archived_at` revival/clear paths of connection revival, and
the auto-archive activity event.

## Threat model

- Cross-company leakage: every read/write is company-fenced;
  single-item routes load-first + masked gate so cross-company
  answers the same 404 `Tool application not found` as missing
  (no existence oracle), exactly like `routes_tool_connections`.
- Delete safety: hard delete only when zero connections exist
  (all statuses counted); the FK backstop maps a racing insert
  to the same 409 without a count.
- Board-only divergence is fail-closed: same-company agents
  answer 403, never unfiltered writes (documented in module
  header, mirroring `routes_tool_connections.rs` E36-6).

## Copy-from

- Store patterns: `crates/paperclip-db/src/lib.rs` —
  `get_tool_application` (:14946), `tool_application_from`
  (:10108), `ToolApplicationRow` (:10097), `NewToolApplication`
  (:10316), `TOOL_ACCESS_NAME_CONFLICT` +
  `tool_access_unique_conflict` (:10378-10384), auto-create arm
  inside `create_tool_connection` (:14978), `begin_write`,
  decoders `text`/`opt_text`/`parse_uuid`.
- Route pattern: `crates/paperclip-server/src/routes_tool_connections.rs`
  — `parse_company` (404 `company not found`), `require_company_board`
  (+masked), `board_user_id`, `normalize_key` (:253, port of
  TS `identifiers.ts:4-13`), `object_json` lenient parse,
  `log_connection_activity` best-effort shape (:760-794),
  `connection_json` projection style, test harness.
- TS originals (coordinator refs, do not copy blindly):
  `packages/db/src/schema/tool_access.ts:85-109`,
  `packages/shared/src/constants.ts:1233-1237` (enums),
  `packages/shared/src/validators/tool-access.ts:113,173-190`,
  `server/src/services/tool-access.ts` create `:4543-4571`,
  update `:4588-4638`, delete `:4640-4683`, duplicate mapper
  `:5320-5369`, routes `server/src/routes/tool-access.ts:1959-2019`,
  projection `services/tool-access/projection.ts:4-23`,
  `archived_at` writer `connections/removal.ts:614-638`.
  Tests: `server/src/__tests__/tool-access-service.test.ts`
  (PATCH :19706/:19741/:19764/:19787, DELETE :20048/:20087/:20297).

## Files

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/0076_tool_applications_columns.sql` | 5 ALTER ADD COLUMNs |
| `crates/paperclip-db/src/lib.rs` | MIGRATIONS entry; Row +5 fields; decoder; select lists; 3 methods + outcome enum; archive stamp |
| `crates/paperclip-db/tests/phase13_store.rs` | ledger 75→76, `versions[75]` |
| `crates/paperclip-db/tests/tool_applications_store.rs` | new store tests |
| `crates/paperclip-server/src/routes_tool_applications.rs` | new routes + tests |
| `crates/paperclip-server/src/lib.rs` | pub mod, merge, 2 ROUTE_CATALOG rows |

## Pinned contracts

### Migration 0076

`ALTER TABLE tool_applications ADD COLUMN`:
`description TEXT`, `plugin_id TEXT` (**no FK — Difference:**
this port has no `plugins` catalog table, only
`plugin_state`/`plugin_entities` keyed by manifest id; the FK
and the 422 existence check arrive with the plugin substrate),
`owner_agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL`,
`owner_user_id TEXT` (deliberately no FK, TS parity),
`archived_at TEXT`. No defaults (NULL on existing rows, like
TS). Existing uniques/indexes from 0054 unchanged.

### Store API

`ToolApplicationRow` gains: `description: Option<String>`,
`plugin_id: Option<String>`, `owner_agent_id: Option<Uuid>`,
`owner_user_id: Option<String>`, `archived_at: Option<String>`.
`tool_application_from` decodes them; every select list gains
the 5 columns (add a `TOOL_APPLICATION_COLUMNS` const and use
it in `get_tool_application` + new methods). `NewToolApplication`
(auto-create arm) is unchanged — its insert leaves the new
columns NULL.

```rust
pub struct NewToolApplicationFull {
    pub application_key: Option<String>, pub name: String,
    pub type_: String, pub status: String,
    pub description: Option<String>, pub plugin_id: Option<String>,
    pub owner_agent_id: Option<Uuid>, pub owner_user_id: Option<String>,
    pub metadata: String, // serialized JSON object text
}
#[derive(Default)]
pub struct ToolApplicationPatch {
    pub name: Option<String>, pub description: Option<String>,
    pub status: Option<String>, pub plugin_id: Option<String>,
    pub owner_agent_id: Option<Uuid>, pub owner_user_id: Option<String>,
    pub metadata: Option<String>,
}
pub enum DeleteToolApplicationOutcome {
    Deleted(ToolApplicationRow),
    Blocked(Option<i64>), // Some(count) pre-check; None FK race backstop
    NotFound,
}
create_tool_application(company_id, &NewToolApplicationFull) -> StoreResult<ToolApplicationRow>
update_tool_application(company_id, id, &ToolApplicationPatch) -> StoreResult<Option<ToolApplicationRow>>
delete_tool_application(company_id, id) -> StoreResult<DeleteToolApplicationOutcome>
find_tool_application(id) -> StoreResult<Option<ToolApplicationRow>>  // any company, for load-first masking
```

- Create (one `begin_write` tx): pre-check `(company,name)` and
  `(company,application_key)` when key Some → `Conflict(
  TOOL_ACCESS_NAME_CONFLICT)`; insert with `new_id()` + stamps;
  unique violation → `tool_access_unique_conflict`. Re-read in-tx.
- Update (one tx): load by company+id → `None` ⇒ `Ok(None)`
  (missing or cross-company). When `patch.name` is Some and ≠
  existing name, pre-check another row in company with that
  name → Conflict. Apply `COALESCE` per field (None keeps
  existing — TS null-never-clears is decided at the ROUTE by
  only setting Some for non-null JSON), `updated_at = now`.
  Unique backstop same mapper. `type`/`application_key` are not
  patchable (route ignores them; TS parity quirk).
- Delete (one tx): load by company+id → `NotFound`. Count ALL
  `tool_connections` for the application (any status) → >0 ⇒
  `Blocked(Some(count))`. DELETE; SQLite FK violation ⇒
  `Blocked(None)` (detect via error text `FOREIGN KEY`).
  Commit ⇒ `Deleted(row)`.
- `archive_tool_connection` auto-archive UPDATE additionally
  sets `archived_at = stamp` when it sets `status='archived'`
  (TS `removal.ts:614-638` parity; revival clearing deferred).

Closed sets are validated at the ROUTE (connections-route
precedent); the store trusts typed params except name/key
uniqueness. `type` keeps the 0054 DB CHECK (stricter than
TS — existing Difference, unchanged).

### Routes (`routes_tool_applications.rs`)

Module header documents: board-only divergence (agents 403
`board access required`, viewers 403 via `require_company`),
deferred faithful `connections:configure` guard + provider
scope, plugin existence check (no catalog table), GET list
(W3-07), `archived_at` revival paths, auto-archive activity.

Gates copied from `routes_tool_connections.rs`:
`parse_company` → 404 `company not found`; `require_company_board`;
single-item load-first via `find_tool_application` then masked
gate mapping cross-company 404 to `Tool application not found`.
Anonymous → 401 `authentication required` (via require_company).

| Route | Success | Body |
|---|---|---|
| `POST /api/companies/{cid}/tools/applications` | 201 bare projection | below |
| `PATCH /api/tool-applications/{id}` | 200 bare projection | below |
| `DELETE /api/tool-applications/{id}` | 200 bare deleted row | — |

Projection `application_json` (14 keys, TS order):
`id, companyId, applicationKey (key OMITTED when null — TS
`?? undefined` drops it), name, description (null), type,
status, pluginId (null), ownerAgentId (null), ownerUserId
(null), metadata (parsed object, lenient `{}` fallback),
archivedAt (null), createdAt, updatedAt` (stored TEXT verbatim).

Validation (400 `ApiError::bad_request`, house messages
`{field} must be a string` style; unknown keys stripped —
TS Zod non-strict parity):
- Body must be a JSON object.
- POST: `name` required string, trim, 1–160 chars; `type`
  required string in `rest_api|mcp_http|mcp_stdio|paperclip_plugin|a2a|chat`;
  `applicationKey` optional-null → else string trim 1–160 +
  regex `^[a-z0-9][a-z0-9._:-]*$` case-insensitive (first char
  alphanumeric; implement by chars, no regex dep); absent/null
  → `normalize_key(name)` (copied helper);
  `description` optional-null string ≤4000 chars, verbatim;
  `status` optional-null string in `draft|active|disabled|archived`
  (default `active`); `pluginId` optional-null string parseable
  as UUID (stored normalized); `ownerAgentId` same;
  `ownerUserId` optional-null string verbatim;
  `metadata` optional-null → else must be JSON object,
  serialized compact (absent/null → `{}`).
- PATCH: same field rules, all optional. Refine: at least one
  KNOWN key present (`name,type,applicationKey,description,
  status,pluginId,ownerAgentId,ownerUserId,metadata` — nulls
  and `type`/`applicationKey` count) else 400
  `At least one tool application field is required`.
  `null` never clears (route sets patch field only for
  non-null values; `type`/`applicationKey` validated for
  shape when present non-null but never written — TS quirks
  replicated). `""` description DOES apply.
- 422 (raw response, `ApiError` unwidened — W4-01 precedent):
  `ownerAgentId` present → agent must exist in same company,
  else 422 `Tool application owner agent must belong to the same company`.
  Plugin existence check deferred (no catalog table).
- 409 name/key conflict (raw response):
  `409 {"error":"A tool access record with that name already exists","code":"tool_access_name_conflict"}`
  — both name and key collisions (StoreError::Conflict maps here).
- DELETE blocked: `409 {"error":"This application still has connections. Remove its connections or archive the application instead of deleting it.","details":{"connectionCount":n}}`
  with details only on the pre-check path (`Blocked(Some(n))`);
  `Blocked(None)` → same error without `details`.
- Activity (best-effort swallowed, connections shape):
  `tool_application.created {type,name}` (POST),
  `tool_application.updated {status,name}` (PATCH, post-update
  values), `tool_application.deleted {type,name}` (DELETE),
  entity `tool_application`, company entity scope.

Differences from TS (documented in module header): board-only
gate instead of `connections:configure` (agents/creators
403; provider scope ignored); POST unknown company 404
`company not found`/`resource not found` instead of TS 403
`assertCompanyAccess`; guard pre-resolve 404 string
`Connection management resource not found` replaced by the
service-visible `Tool application not found`; validation
failures carry house `{error}` bodies instead of TS
`{error:"Validation error", details:[...]}`; pluginId
existence unchecked (no catalog table).

## Steps

1. Migration 0076 + MIGRATIONS entry + phase13 bump (75→76,
   versions[75]). Check: `cargo test -j 8 -p paperclip-db --test phase13_store`
   (other eight ledger files are coordinator-owned; ESCALATE).
2. Store changes (Row/decoder/selects, 3 methods + outcome,
   find-by-id, archive stamp). Check: `cargo check -j 8 -p paperclip-db`,
   then `cargo test -j 8 -p paperclip-db --test tool_applications_store`
   and the existing tool-connection store tests (auto-create
   regression — find their file under `crates/paperclip-db/tests/`).
3. Route file + wiring (pub mod beside `routes_tool_connections`,
   merge beside it, 2 ROUTE_CATALOG rows beside the connection
   rows). Check: `cargo check -j 8 -p paperclip-server`.
4. Tests. Check: store tests (step 2) +
   `cargo test -j 8 -p paperclip-server --lib routes_tool_applications`,
   then scoped rustfmt + clippy `-D warnings` on touched crates.

## Tests

Store (`tool_applications_store.rs`, in-memory):
create round-trips all 14 fields; duplicate name → Conflict
exact message; duplicate key → Conflict; update applies
Some fields, keeps None fields, bumps `updated_at`; update
rename onto existing name → Conflict; update same name (no
pre-check) Ok; update missing/cross-company → None; delete
with connections → `Blocked(Some(n))` counting ALL statuses
(archived connection included) and row kept; delete clean →
`Deleted(row)` and row gone; delete missing → `NotFound`;
archive last connection stamps `archived_at` (via existing
`archive_tool_connection` fixture shape) while a live sibling
leaves the app active with `archived_at` null.

Route (in-module, harness copied from routes_tool_connections):
POST happy 201 (key normalized from name, status default
active, metadata {}, nulls explicit, applicationKey present);
POST explicit key kept; POST duplicate name and duplicate key
→ 409 exact body incl `code`; POST validation matrix (missing
name, empty-after-trim name, bad type, bad key shape,
description >4000, non-object metadata, non-UUID ownerAgentId)
→ 400; POST ownerAgentId of another company → 422 exact;
POST agent 403 / anon 401 / viewer 403 (direct call);
PATCH happy (rename applied, `type` in body ignored and
unchanged, activity `tool_application.updated` with new name);
PATCH `{}` → 400 exact refine message; PATCH only-`type` →
200, only `updated_at` changed; PATCH `description:null`
keeps old value, `description:""` applies; PATCH duplicate
name → 409 exact; PATCH missing + cross-company → identical
404 `Tool application not found`; DELETE happy → 200 bare
row, row gone, activity logged; DELETE with connections →
409 exact + `details.connectionCount`, row kept; DELETE
missing/cross → 404.
