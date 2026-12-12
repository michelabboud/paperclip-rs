# Phase 36 contract — connection WRITES slice (CW) + scan/publish discovery summary (DL) (0.1.38)

Base: `checkpoint/0.1.37` (Phase 35 close-out; catalog
285 paths / 370 ops exact,
`docs/plans/2026-12-09-phase35-contract.md:866-867`).
Migrations through 0053. Zero new dependencies (standing
rule). Phase 32 landed migration `0052_tool_connections`
(6 columns) + apply op; Phase 33 landed board-only
list/get reads with the 6-key projection
(`docs/plans/2026-12-09-phase33-contract.md` E33-11/E33-12).
This contract takes CW whole: migration 0054 widening
bounded to the columns create/update read or write,
company-scoped create/update/archive store ops, and
POST/PATCH/DELETE routes. DL is a discovery SUMMARY
only (§10): substrate inventory + sizing + recommended
Phase-37 chunking, no pins to implement.

## 1. Substrates (opened bodies; lanes re-verify by symbol)

Rust landed state:

- 0052 exact DDL: `tool_connections(id TEXT PK, company_id
  TEXT NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
  credential_refs TEXT NOT NULL DEFAULT '[]',
  credential_secret_refs TEXT NOT NULL DEFAULT '[]',
  created_at/updated_at TEXT NOT NULL,
  UNIQUE(company_id,id))` + `tool_connections_company_idx`
  (`crates/paperclip-db/migrations/0052_tool_connections.sql:16-26`);
  header defers every other column loud and forbids
  `application_id` without its `tool_applications` parent
  (`:8-15`). E33-13 repeats the parent rule for the CRUD
  slice (`phase33-contract.md:550-556`) — this phase is
  that slice.
- Store today: `ToolConnectionRow` 6 fields verbatim TEXT
  (`crates/paperclip-db/src/lib.rs:7104-7111`), reads
  `list_tool_connections` ORDER BY `created_at,id`
  (`:11189-11202`), UNSCOPED `get_tool_connection_by_id`
  (`:11208-11223`), `count_tool_connections` (`:11229-11236`).
  No INSERT/UPDATE/DELETE on `tool_connections` exists.
- Apply op: `apply_connection_credential_bindings(&self,
  company_id, connection_id, grant_refs)` company-scoped
  (`lib.rs:10888`); ZERO server callers. CW does not
  invoke it (E36-8) — signature allows either; pin below.
- Routes today: GET-only merge
  (`crates/paperclip-server/src/routes_tool_connections.rs:36-46`;
  merged `lib.rs:174`), `require_company_board` =
  require_company (cross 404) then require_board (agent
  403) (`routes_tool_connections.rs:61-64`), 6-key
  `connection_json` + lenient `refs_json` (`:70-89`),
  get handler row-load-before-gate 404
  `Tool connection not found` (`:111-131`).
- Errors: `ApiError::{NotFound→404, Conflict→409,
  Forbidden→403, Validation→422, Unauthorized→401}`
  wire `{"error": msg}` only
  (`crates/paperclip-server/src/error.rs:16-71,95-101`);
  `StoreError::NotFound/Conflict` pass through,
  Database/InvalidData/InvalidJson → generic 500
  (`error.rs:74-84`). NO 400 variant exists today.
  Handler-local structured bodies have precedent:
  environments DELETE 409 `{error, deleteBlockedReasons}`
  (`routes_environments.rs:740-750`) and handler-local
  `BAD_REQUEST` replies (`routes_environments.rs:314-320`).
- Create-op precedent: `create_environment` = tx
  pre-check `Conflict` + `new_id()` + `fmt_time(now())`
  + insert + unique-violation backstop (`lib.rs:15779-15837`).
  PATCH precedent gate-first → 404 precheck → validation
  (`routes_skill_sources.rs:488-567`). Activity:
  `Store::log_activity(...)` with `redact_value` on
  details (`lib.rs:5338-5368`).
- Secret lookup seam: `get_secret(id)` unscoped returns
  `SecretRow{company_id,...}` (`lib.rs:6511,9179-9189`) —
  same-company check = row exists AND `company_id`
  matches (upstream `assertSecretRefs` shape, below).
- Migration rebuild precedent: rename-old / create-new /
  backfill / drop-old in one tx with FK ON
  (`migrations/0037_case_annotations.sql:1-11,23-25`);
  no table carries an FK referencing `tool_connections`
  (grep over `migrations/*.sql`: only a comment in 0034).
- Latest-version asserts to bump for 0054 (mechanical,
  L-DB owns): `lib.rs:232-233` registry;
  `tests/phase32_store.rs:187-198`, `phase19_store.rs:176`,
  `phase31_store.rs:228`, `phase27_store.rs:110`,
  `tests/store.rs:1007`, `phase13_store.rs:301`
  (`versions[52]` index assert — lane re-derives index).

Upstream (read-only `/home/michel/projects/paperclip`,
all opened this phase):

- POST `/companies/:companyId/tools/connections`:
  managementGuard(`connections:configure`) +
  `validate(createToolConnectionSchema)` →
  `assertToolAppMutationAccess` →
  `svc.createConnection` → activity
  `tool_connection.created` → bare `201` `toConnection(row)`
  (unenriched) (`server/src/routes/tool-access.ts:2048-2067`;
  create body `server/src/services/tool-access.ts:4960-5058`).
- PATCH `/tool-connections/:connectionId`: same guard +
  `validate(updateToolConnectionSchema)` → accessible-
  resource 404 → configure-access → aiRouter pluginKey
  400 `"Update this connection pool through its pool settings."`
  → `svc.updateConnection` → bare `200` (`routes:2591-2634`;
  service write set `tool-access.ts:5124-5142`).
- DELETE `/tool-connections/:connectionId`: same guard →
  pluginKey 400 `"Remove this connection pool through its
  revision-checked pool settings."` → `?deleteStoredContent=true`
  (exact string) asserts board BEFORE archive →
  `svc.archiveConnection` (SOFT archive, see below) →
  `200 {...toConnection, removal, contentDeletion?}`
  (`routes:2637-2679`; removal `connections/removal.ts` via
  prior-lane evidence — counts body NOT opened this phase,
  see BLOCKED register).
- Validators: create schema fields/defaults/enums
  (`packages/shared/src/validators/tool-access.ts:194-212`,
  opened): `name` trim 1..160 required; defaults
  purpose `tool`, authKind `none`, ownership `customer`,
  kind `managed`, secretRefs `[]`; transport purpose
  enums `:47-49`, status enum `:84`. Update =
  `create.omit(applicationId).partial()` defaults-stripped
  + refine ≥1 key (`:216-219`). Ref shapes: credentialRefs
  `{name 1..120, secretId guid, version?, placement
  header|env|url, key 1..160, prefix? ≤120 nullable}`
  (`:154-161`); secretRefs `{secretId guid, configPath
  1..200, versionSelector?, required?, label?, ...}`
  (`:142-152`). Sensitive-key refine: anchored
  case-insensitive exact-key pattern, recursive, message
  `Tool access config cannot persist sensitive field: {key}.
  Use credentialSecretRefs instead.` (`:114-140`).
  `agentInstructions` object `{enabled, text 1..2000,
  template?{id,version}}` nullable
  (`packages/shared/src/connection-instructions.ts:15-22`).
  Schemas are NON-STRICT: unknown keys stripped, not
  rejected — `credentialParts` does not exist upstream.
- Schema: `toolConnections` 30 cols
  (`packages/db/src/schema/tool_access.ts:114-175`, opened):
  `applicationId` NOT NULL FK `tool_applications` NO ACTION
  (`:124` + comment block `:117-123`); CHECKs ownership
  `:154`, transport 7 values `:155`, purpose `:156`,
  channel-transport `:157-163`, authKind `:164`,
  credentialSource pair `:166-170`, credentialPolicy `:171`;
  uniques `(company,uid)` `:175`, `(company,id)` `:176`.
  `toolApplications` (`:86-107`): id, company FK CASCADE,
  `application_key` nullable, `name` NOT NULL, `type`
  NOT NULL (values `rest_api|mcp_http|mcp_stdio|
  paperclip_plugin|a2a|chat`, `constants.ts:1233`),
  `status` default `active`, `metadata` default `{}`;
  uniques `(company,name)`, `(company,applicationKey)`.
  Connection kinds = `["managed"]` (`constants.ts:1239`).
- Create service: transport absent → `badRequest`
  `"Tool connection transport is required"` (`:4965`);
  purpose≠tool → `unprocessable` (`:4969-4970`);
  chat_sdk|voice → `unprocessable` (`:4971-4972`);
  secretRefs same-company → `unprocessable`
  `"Tool connection credential secrets must belong to
  the same company"` (`connections/credential-validation.ts:63-72`,
  class3 allowlist `:15-39`); applicationId → 404
  `"Tool application not found"` (`tool-access.ts:961-972`)
  + transport/type mismatch → `unprocessable`
  `"Connection transport must match application type"`
  (`:4993-5000`); absent applicationId → auto-insert
  application `{key=normalizeKey(applicationName??name),
  name same, type rest_api|mcp_http|mcp_stdio, status
  active, metadata {}}` (`:5001-5013`); insert writes 19
  cols incl. `uid=connectionUid(ns,name,id)`,
  `createdByAgentId/createdByUserId` (`:5020-5048`;
  `identifiers.ts:14-17` normalizeKey/uid);
  tx side-effects grant+binding-sync+runtime-slot
  (`:5050-5052`) — substrates absent in Rust (E36-8).
  Duplicate-name 409: route catch maps PG 23505 /
  `tool_applications` constraint → `conflict`
  `"A tool access record with that name already exists"`
  (`routes:2068-2070`, `tool-access.ts:5358-5367`).
- Update service: write set ONLY name/status/enabled/
  agentInstructions(if-sent)/config/transportConfig/
  credentialRefs/credentialSecretRefs/credentialPolicy/
  updatedAt (`:5124-5142`); validated-but-ignored:
  applicationName/connectionPurpose/transport/authKind/
  ownership/connectionKind. Merge `??existing` except
  agentInstructions `!==undefined` (null clears)
  (`:5130`). Config cascade `:5100-5102,5131-5134`.
  PATCH `status=archived` bypasses teardown entirely.
- Projection `toConnection`: 31 fields incl.
  `credentialSource/externalCredential`, `health*`,
  `last*`, `createdBy*` (`connections/projection.ts:7-42`);
  retired-Composio masking `:9,25,31-32`.
- Errors: `badRequest=400`, `unprocessable=422`,
  `conflict=409`, `notFound=404`
  (`server/src/errors.ts:12-40` opened).

## 2. Slice map

| Slice | Lane | Change | Inventory slice id |
|---|---|---|---|
| CW | L-DB (alone first), then L-SRV | Migration 0054 (minimal `tool_applications` parent + `tool_connections` rebuild widening); widened `ToolConnectionRow`; company-scoped create/update/archive ops; POST/PATCH/DELETE routes (board-only); projection widened 6→22 keys; catalog +0 paths/+3 ops | access Tier C — connections write surface |
| DL | — (discovery only, §10) | No implementation. Scan/publish substrate inventory + sizing + Phase-37 chunking | skills-import-install — scan/publish substrate |

CW is ONE lane chain (DB alone first, then server):
the widened row type is shared, so no disjoint parallel
split exists inside CW. DL adds no code, no migration,
no routes this phase.

## 3. Pins (normative, Phase 36 CW)

### E36-1 — Migration 0054: parent decision + rebuild DDL

DECISION: minimal `tool_applications` parent lands in
0054 (discharges the 0052/E33-13 parent rule). The
FK-less-nullable-`application_id` alternative is
REJECTED: it would null-stuff `applicationId` in every
projection, break uid-namespace derivation, and force
duplicate-name detection off the upstream uniques.
Columns are bounded to what create reads/writes plus
the identity/status fields list/get echo; upstream
`description/pluginId/ownerAgentId/ownerUserId/archivedAt`
stay deferred (no CW reader/writer; `plugin_id` FK
target substrate not opened).

`0054_tool_connections_widening.sql`, one tx (runner
applies whole-file; 0037 precedent), house TEXT style:

```sql
CREATE TABLE tool_applications (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  application_key TEXT,
  name TEXT NOT NULL,
  type TEXT NOT NULL CHECK (type IN
    ('rest_api','mcp_http','mcp_stdio','paperclip_plugin','a2a','chat')),
  status TEXT NOT NULL DEFAULT 'active',
  metadata TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, name),
  UNIQUE (company_id, application_key)
);
CREATE INDEX tool_applications_company_idx
  ON tool_applications (company_id);
CREATE INDEX tool_applications_company_status_idx
  ON tool_applications (company_id, status);

ALTER TABLE tool_connections RENAME TO tool_connections_old;
CREATE TABLE tool_connections (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  application_id TEXT NOT NULL REFERENCES tool_applications (id),
  name TEXT NOT NULL,
  uid TEXT NOT NULL,
  connection_kind TEXT NOT NULL DEFAULT 'managed'
    CHECK (connection_kind IN ('managed')),
  connection_purpose TEXT NOT NULL DEFAULT 'tool'
    CHECK (connection_purpose IN ('tool','channel','ai')),
  ownership TEXT NOT NULL DEFAULT 'customer'
    CHECK (ownership IN ('platform_shared','platform_provisioned','customer','dcr')),
  transport TEXT NOT NULL
    CHECK (transport IN ('mcp_remote','rest_api','local_stdio','chat_sdk','voice','runtime_auth','plugin')),
  auth_kind TEXT NOT NULL DEFAULT 'none'
    CHECK (auth_kind IN ('oauth','api_key','none')),
  credential_policy TEXT NOT NULL DEFAULT 'shared'
    CHECK (credential_policy IN ('shared','per_user','per_user_with_fallback','per_agent')),
  status TEXT NOT NULL DEFAULT 'draft',
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0,1)),
  agent_instructions TEXT,
  config TEXT NOT NULL DEFAULT '{}',
  transport_config TEXT NOT NULL DEFAULT '{}',
  credential_refs TEXT NOT NULL DEFAULT '[]',
  credential_secret_refs TEXT NOT NULL DEFAULT '[]',
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, uid),
  UNIQUE (company_id, id)
);
-- Legacy backfill (0052 rows are substrate-only seeds;
-- deterministic, no invented identity beyond the row id):
INSERT INTO tool_applications
  (id, company_id, application_key, name, type, status, metadata, created_at, updated_at)
SELECT id, company_id, 'legacy-' || substr(id, 1, 8),
  'Tool connection ' || substr(id, 1, 8), 'rest_api', 'active', '{}',
  created_at, updated_at FROM tool_connections_old;
INSERT INTO tool_connections
  (id, company_id, application_id, name, uid, connection_kind,
   connection_purpose, ownership, transport, auth_kind,
   credential_policy, status, enabled, config, transport_config,
   credential_refs, credential_secret_refs, created_at, updated_at)
SELECT id, company_id, id, 'Tool connection ' || substr(id, 1, 8),
  'legacy/tool-connection-' || substr(id, 1, 8), 'managed', 'tool',
  'customer', 'rest_api', 'none', 'shared', 'draft', 0, '{}', '{}',
  credential_refs, credential_secret_refs, created_at, updated_at
FROM tool_connections_old;
DROP TABLE tool_connections_old;
CREATE INDEX tool_connections_company_idx ON tool_connections (company_id);
CREATE INDEX tool_connections_application_idx ON tool_connections (application_id);
CREATE INDEX tool_connections_company_enabled_idx ON tool_connections (company_id, enabled);
```

Deferred columns (8, loud in the file header): `credential_source`,
`external_credential` (+ its one-of CHECK — ported only when the
credential-source cols land), `health_status`, `health_message`,
`health_checked_at`, `last_health_at`, `last_catalog_refresh_at`,
`last_error` (runtime-only writers). The upstream
channel-transport CHECK (`tool_access.ts:157-163`, needs
`config->>'provider'` JSON extraction) is NOT ported: API writes
gate purpose/transport in the route layer (E36-7/E36-8); raw seeds
only could violate it. PG mirror sealed deferred (standing,
0052 pattern). No CHECK on `status` (none upstream; validator
owns the enum).

### E36-2 — Store rows + reads widened (DB lane)

```rust
pub struct ToolApplicationRow {
    pub id: Uuid, pub company_id: Uuid,
    pub application_key: Option<String>, pub name: String,
    pub type_: String, pub status: String, pub metadata: String,
    pub created_at: String, pub updated_at: String,
}
pub struct ToolConnectionRow {  // widens the 6-field row in place
    pub id: Uuid, pub company_id: Uuid, pub application_id: Uuid,
    pub name: String, pub uid: String,
    pub connection_kind: String, pub connection_purpose: String,
    pub ownership: String, pub transport: String, pub auth_kind: String,
    pub credential_policy: String, pub status: String,
    pub enabled: bool,                       // INTEGER 0/1
    pub agent_instructions: Option<String>,  // JSON text verbatim
    pub config: String, pub transport_config: String,  // JSON text verbatim
    pub credential_refs: String, pub credential_secret_refs: String,
    pub created_by_agent_id: Option<Uuid>, pub created_by_user_id: Option<String>,
    pub created_at: String, pub updated_at: String,
}
get_tool_application(company_id, id) -> StoreResult<Option<ToolApplicationRow>>
```
`list/get_by_id/count` keep signatures; SELECT lists gain the
new columns (explicit-column house style). Store never parses
JSON text (E33-10 stands): refs/config/agent_instructions
round-trip verbatim. `enabled` decodes INTEGER→bool via the
existing house bool parse used by other `*_row` mappers.
Every constructor/matcher on `ToolConnectionRow` in-crate
updates mechanically (server routes + tests are the only
consumers; grep-verified at landing).

### E36-3 — Store create op (DB lane)

```rust
pub struct NewToolApplication {
    pub id: Uuid, pub application_key: Option<String>,
    pub name: String, pub type_: String,
}
pub struct NewToolConnection {
    pub id: Uuid, pub application_id: Uuid,
    pub application_to_create: Option<NewToolApplication>,
    pub name: String, pub uid: String,
    pub connection_kind: String, pub connection_purpose: String,
    pub ownership: String, pub transport: String, pub auth_kind: String,
    pub credential_policy: String, pub status: String, pub enabled: bool,
    pub agent_instructions: Option<String>,
    pub config: String, pub transport_config: String,
    pub credential_refs: String, pub credential_secret_refs: String,
    pub created_by_agent_id: Option<Uuid>, pub created_by_user_id: Option<String>,
}
create_tool_connection(&self, company_id: Uuid, new: &NewToolConnection)
    -> StoreResult<ToolConnectionRow>
```
One tx: if `application_to_create` — pre-check
`(company,name)` and `(company,application_key)` (key check
skipped when key is None) → `StoreError::Conflict`
`"A tool access record with that name already exists"`
(upstream verbatim); insert application
(`status='active'`, `metadata='{}'`, stamps now). Insert
connection; unique-violation backstop (uid or application
uniques, sqlx error string scan per `create_environment`
precedent `lib.rs:15838+`) → same `Conflict` verbatim.
Commit, return the inserted row re-read in-tx (or mapped
from bound values — lane picks the house-nearest shape).
Route layer owns ALL body validation, uid derivation, and
the applicationId existence/type checks (E36-7) BEFORE
calling; the op trusts its typed params (house split:
`create_environment` doc `lib.rs:15788-15789`). Route
supplies `id=new_id()`, timestamps inside the op.

### E36-4 — Store update op (DB lane)

```rust
pub struct ToolConnectionPatch {
    pub name: Option<String>, pub status: Option<String>,
    pub enabled: Option<bool>,
    /// Outer None = unchanged; Some(None) = clear to NULL;
    /// Some(Some(json)) = set. (agentInstructions parity.)
    pub agent_instructions: Option<Option<String>>,
    pub config: Option<String>, pub transport_config: Option<String>,
    pub credential_refs: Option<String>,
    pub credential_secret_refs: Option<String>,
    pub credential_policy: Option<String>,
}
update_tool_connection(&self, company_id: Uuid, id: Uuid,
    patch: &ToolConnectionPatch) -> StoreResult<Option<ToolConnectionRow>>
```
Single company-scoped UPDATE (`WHERE company_id=? AND id=?`,
zero rows ⇒ `Ok(None)` — cross-company and missing are
indistinguishable, route maps both to its 404);
`updated_at = fmt_time(now())` unconditionally (upstream
bumps even for ignored-only PATCHes); re-read + return in
the same tx. No CAS/revision (upstream has none here).
Route computes merged `config`/`transport_config` and
merged refs before the call (E36-9); op applies present
fields only.

### E36-5 — Store delete-by-id = ARCHIVE op (DB lane)

DECISION: DELETE is a soft archive, not a hard delete
(upstream parity `removal.ts` status write; the row is
retained so a later grants/installs substrate can attach
FKs, and audit history survives). Named for what it does:

```rust
archive_tool_connection(&self, company_id: Uuid, id: Uuid)
    -> StoreResult<Option<ToolConnectionRow>>
```
One tx: UPDATE `status='archived', enabled=0,
credential_refs='[]', credential_secret_refs='[]',
updated_at=now WHERE company_id=? AND id=?` (any prior
status matches — re-archive is idempotent, returns the
row again; zero rows ⇒ `Ok(None)`). Then application
auto-archive (upstream `removal.ts:614-638`): if no OTHER
connection with `status<>'archived'` references the same
`application_id`, UPDATE `tool_applications SET
status='archived', updated_at=now` for that application.
Return the post-archive connection row. NOT done (no
substrates): grant revocation, binding/install deletion,
runtime/gateway teardown, OAuth-state/token cleanup,
inline-token stripping from config (CW writes reject
sensitive keys at the door, E36-7 — raw seeds only),
`removal` summary counts. All deferred loud (E36-10).

### E36-6 — Routes + gates (server lane)

`routes()` gains exactly:

- `POST /api/companies/{companyId}/tools/connections`
  (same list path as GET) → `create_tool_connection` handler.
- `PATCH /api/tool-connections/{connectionId}` → `update_…`.
- `DELETE /api/tool-connections/{connectionId}` → `delete_…`.

Gates: board-only `require_company_board` continues
(E33-11 divergence stands for writes: upstream
`connections:configure` admits permitted agents/creators;
Rust has no capability substrate — fail-closed, never
unfiltered agent writes). Orderings pin house precedent
(E31-7), NOT upstream express-middleware order (recorded
divergence: shape-400 vs load-404 order):

- POST: `parse_company` (malformed ⇒ 404 `company not found`)
  → `require_company_board` → body shape 400s (E36-7) →
  semantic 422/404 (secretRefs, application) in upstream
  service order → store create (409 Conflict passthrough)
  → activity (E36-14) → `201` bare widened projection.
- PATCH: parse id (malformed ⇒ 404 `Tool connection not found`)
  → `get_tool_connection_by_id` (None ⇒ same 404) →
  `require_company_board(row.company_id)` →
  body shape 400s → aiRouter pluginKey guard 400 (E36-9) →
  secretRefs merged 422 → store update (None ⇒ 404 race
  backstop) → activity → `200` bare projection.
- DELETE: parse id → load (None ⇒ 404) → board gate →
  pluginKey guard 400 (remove message verbatim) →
  `archive_tool_connection` (None ⇒ 404) → activity →
  `200` bare archived projection. `deleteStoredContent`
  query param: accepted and IGNORED (E36-10).

Success statuses upstream-verbatim: POST 201, PATCH 200,
DELETE 200 (never 204).

### E36-7 — Validation split 400 / 422 / 409 / 404

New `ApiError::BadRequest(String)` variant in `error.rs`
(status 400, `{error}` wire shape, two match arms) —
house `error.rs` gains its first 400 carrier; handler-local
tuple replies (environments precedent) are REJECTED here
because every CW 400 body is the plain `{error}` shape and
the variant serves later phases. Body `details` arrays
(upstream Zod issues) are NOT ported — house wire shape
stands; the message carries the upstream text.

| Class | Status | Cases (upstream anchor) |
|---|---|---|
| Shape | 400 `BadRequest` | body not a JSON object; `name` missing/empty-after-trim/>160; any enum field outside its Zod enum; `applicationId`/`secretId` not a UUID; ref item shape violations (lengths, placement enum, version kind); `agentInstructions` not `{enabled:bool, text:1..=2000, template?{id,version}}`; sensitive config key anywhere in `config`/`transportConfig` (anchored exact-key list, message verbatim with key named); PATCH zero recognized keys → `"At least one tool connection field is required"` |
| Semantic badRequest | 400 `BadRequest` | POST transport absent → `"Tool connection transport is required"`; aiRouter `config.aiRouter.pluginKey` string on PATCH/DELETE → upstream messages verbatim (E36-9/E36-10) |
| Semantic unprocessable | 422 `Validation` | POST purpose sent ≠ `tool` → `"Only tool connections can be created here"`; POST transport `chat_sdk`/`voice` → `"Chat and voice connections cannot be created here"`; any merged credential `secretId` not owned by the company → `"Tool connection credential secrets must belong to the same company"`; supplied application transport/type mismatch → `"Connection transport must match application type"` |
| Not found | 404 | malformed/unknown/cross-company connection id → `Tool connection not found`; malformed company → `company not found`; supplied `applicationId` unknown/cross-company → `"Tool application not found"` |
| Conflict | 409 | auto-application `(company,name)`/`(company,applicationKey)` duplicate, `(company,uid)` backstop → `"A tool access record with that name already exists"` |
| Forbidden | 403 | same-company agent on any CW route → `board access required` (house) |

Shape details pinned: trim `name`/`applicationName`/
ref `name`/`key`/`configPath` before store (Zod `.trim()`);
unknown body keys STRIPPED incl. `credentialParts`
(non-strict parity — test asserts it is neither stored nor
echoed); `projectionClass`/`expiresAt` on secretRefs checked
as strings only (enum membership BLOCKED, register §9);
optional ref fields wrong-typed → 400 shape. Enum sets:
transport create `{mcp_remote,rest_api,local_stdio,chat_sdk,voice}`
(DB CHECK admits 7; shape layer is the 5); purpose
`{tool,channel}`; authKind `{oauth,api_key,none}`;
ownership 4; credentialPolicy 4; status
`{draft,active,disabled,archived}`; kind `{managed}`.
Sensitive-key list = the anchored upstream pattern
enumerated as exact lowercase key strings compared
case-insensitively (access-key[-id], api-key, authorization,
bearer, client-secret, credential, credentials, jwt,
password, passwd, private-key, refresh-token, secret,
secret-access-key, secret-key, session-token, token) —
substring matching (environments `SECRET_LIKE` precedent)
is WRONG here and must not be reused.

### E36-8 — POST semantics (server lane)

Evaluation order after shape (E36-7 pins):
1. transport absent → 400 (semantic row above).
2. purpose sent and ≠ `tool` → 422.
3. transport `chat_sdk`|`voice` → 422.
4. secretRefs company ownership over
   `credentialRefs ++ credentialSecretRefs` → 422.
5. applicationId supplied: `get_tool_application`
   None → 404 `Tool application not found`; mismatch
   (`mcp_remote`↔app.type≠`mcp_http`, `local_stdio`↔
   app.type≠`mcp_stdio`) → 422. Namespace =
   `application_key ?? name` of that row.
   Absent: auto-create params — `key =
   normalizeKey(applicationName ?? name)` (port
   `identifiers.ts:5-13` exactly: trim, lowercase,
   `[^a-z0-9._:-]+`→`-`, strip edge `-`, `take(160)`
   chars, empty→`tool`), `name = applicationName ??
   name`, type mapping PINNED BOUNDED:
   `mcp_remote→mcp_http`, `local_stdio→mcp_stdio`,
   `rest_api→rest_api`. Upstream first checks
   browser-use/native-catalog/rest-connector detectors
   (app-definition substrate, absent) and falls back to
   `mcp_stdio` for unmatched `rest_api` — recorded
   divergence, revisit with the app-definition lane.
   Namespace = `applicationName ?? name`.

Defaults (upstream `tool-access.ts:5027-5044` +
validator defaults): status `draft` (or sent),
enabled `false` (or sent), credentialPolicy sent ??
(`authKind==oauth ? per_user : shared`) with authKind
defaulted `none` first, ownership `customer`, kind
`managed`, purpose `tool`, refs `[]`/`[]`.
Config cascade: `config = body.config ??
body.transportConfig ?? {}`; stored
`transportConfig = body.transportConfig ?? config`.
Google-Sheets normalization/special-casing DEFERRED
(register §9 — sheets substrate absent; stored verbatim).
agentInstructions: sent value (object or explicit null)
stored; OMITTED → NULL (upstream template-default from
app definitions deferred — no app-definition substrate).
`uid = normalizeKey(namespace) + "/" +
normalizeKey(name) + "-" + id[..8]` (`identifiers.ts:15-17`).
`created_by_agent_id = NULL` (board-only);
`created_by_user_id = board_user_id(actor)` (house
helper, `routes_skill_sources.rs` precedent).

Side-effects NOT performed (substrates absent, loud):
`ensureDefaultOrganizationGrant`, `syncCredentialBindings`,
`ensureRuntimeSlot`, `apply_connection_credential_bindings`
invocation, health-change wrapper. CW writes the
connection (+auto-application) rows ONLY; Phase-32 apply
stays a separately-triggered sync. Recorded divergence:
a CW-created connection has no grant/binding/runtime
until those substrates land.

Response: `201` + bare widened projection (E36-11) —
upstream create is unenriched `toConnection` (no
installs/firstSignIn/GitHub/OAuth annotations); CW
matches that subset exactly.

### E36-9 — PATCH semantics (server lane)

Recognized keys = create fields minus `applicationId`
(`applicationId` in a PATCH body is an unknown key →
stripped). After stripping unknowns, zero recognized
keys → 400 `"At least one tool connection field is
required"` (upstream refine verbatim). Ignored-but-
recognized keys (`applicationName`, `connectionPurpose`,
`transport`, `authKind`, `ownership`, `connectionKind`)
are shape-validated (bad enum → 400) then NEVER written;
a PATCH carrying only ignored keys still succeeds `200`
and bumps `updated_at` (upstream parity).

Write set + merge (upstream `:5124-5142`): `name`,
`status`, `enabled`, `credentialPolicy` via `??existing`;
`agentInstructions`: absent ⇒ keep, explicit `null` ⇒
clear, value ⇒ set; refs whole-array replace when sent
(`[]` clears), keep when omitted; config cascade:
`merged_config = body.config ?? body.transportConfig ??
existing.config`, stored `transport_config =
body.transportConfig ?? merged_config` — including the
upstream quirk that a PATCH sending NEITHER config field
rewrites `transport_config := existing.config` (test pins
it with config≠transport_config seeds). Sheets branch
deferred as E36-8. Merged refs re-validated for company
ownership (422) before the store call.

Guards shipped: aiRouter pluginKey — existing row
`config.aiRouter.pluginKey` is a string ⇒ 400
`"Update this connection pool through its pool settings."`
BEFORE secretRefs validation (route-level upstream).
Guards DEFERRED loud (register §9): ai-purpose service
guard (no `ai` rows creatable via CW; raw-seed only),
channel+agent guard (board-only gate is strictly
stronger), remote-endpoint/stdio-template/Sheets-ownership
re-validation on update, methodConfig normalization.
PATCH `status:"archived"` writes status ONLY — refs are
NOT cleared, no teardown (upstream parity; test pins the
PATCH-archive vs DELETE-archive difference).

Response: `200` bare widened projection.

### E36-10 — DELETE semantics (server lane)

Archive via E36-5; `200` + bare widened projection of the
archived row (`status:"archived"`, `enabled:false`, refs
`[]`). Upstream `{...connection, removal, contentDeletion?}`
wrapper is NOT reproduced: `removal` counts need
grants/installs/bindings/runtime substrates (absent) and
fabricating zero counts is fake — recorded divergence,
wrapper lands with the removal substrate. aiRouter
pluginKey ⇒ 400 `"Remove this connection pool through
its revision-checked pool settings."` (before archive;
row untouched). `deleteStoredContent=true`: CW is
board-only already (upstream's pre-archive board assert
is subsumed), but stored-content deletion itself has no
substrate — param accepted, IGNORED, no `contentDeletion`
key in response; fail-safe direction (deletes less than
asked), loud in contract + handler comment. Re-DELETE of
an archived row: `200`, same archived projection
(idempotent archive, E36-5).

### E36-11 — Projection widening DECISION: widen 6 → 22 keys

DECISION: WIDEN list/get/POST/PATCH/DELETE through the
single `connection_json`. Keeping the 6-key read
projection would make write responses unverifiable
(no name/uid/status echo) and diverge from upstream's
bare-object shape more than widening diverges by
absence. Keys EXACTLY (22):

`id, companyId, applicationId, name, uid, connectionKind,
connectionPurpose, ownership, transport, authKind,
credentialPolicy, status, enabled, agentInstructions,
config, transportConfig, credentialRefs,
credentialSecretRefs, createdByAgentId, createdByUserId,
createdAt, updatedAt`

JSON-text fields parsed leniently house-style: refs
malformed/non-array ⇒ `[]` (E33-12 stands); `config`/
`transportConfig` malformed/non-object ⇒ `{}`;
`agentInstructions` NULL or malformed ⇒ `null`.
`enabled` echoes the stored bool; retired-Composio
masking (`projection.ts:9,25`) NOT ported (no detector
substrate — divergence loud). ABSENT (no columns, no
null-stuffing): `credentialSource`, `externalCredential`,
`healthStatus`, `healthMessage`, `healthCheckedAt`,
`lastHealthAt`, `lastCatalogRefreshAt`, `lastError`,
plus all enrichment (`installs`, firstSignIn, AI-grant,
GitHub, `hasSavedOAuthClientSecret`). List envelope
unchanged: `{connections, hiddenCount}` computed from
count (E33-12); archived rows are INCLUDED in list/get
(no hiding filter in CW — upstream agent draft-hiding is
the deferred capability substrate; board list including
archived rows is the pinned CW behavior).

### E36-12 — Deferred validations register (normative deferrals)

Each item below is DEFERRED LOUD with its missing
substrate; none may be silently half-implemented:
remote `mcp_remote` endpoint/SSRF guard (no scrub/port
decision — stored-config-only risk accepted because CW
never fetches; runtime lane must gate before any fetch);
`local_stdio` approved-template requirement + typed-host
enabled gate (no template/host substrate);
Google-Sheets normalization, spreadsheet cross-company
409, methodConfig normalization (no Sheets substrate);
connector-setup gate 403 (no connector-policy substrate);
class-3 static-lease allowlist (allowlist constant +
projection-class substrate, §9 BLOCKED);
`assertToolAppMutationAccess`/configure-access beyond
board (no capability substrate, E36-6);
management-context reauthorize (no substrate; house
gate composition stands); `connectionPurposeTransportSchema`
parse in projection (echo stored values instead).

### E36-13 — Catalog: +0 paths / +3 ops (methods widen)

Existing rows gain methods (summaries updated to drop
"(read subset)" for these two rows):
`"/api/companies/{companyId}/tools/connections"` →
`["get","post"]`; `"/api/tool-connections/{connectionId}"`
→ `["get","patch","delete"]`. Counts DERIVED (285 paths
unchanged, 370→373 ops); INT recounts by enumeration.

### E36-14 — Activity logging (best-effort, counts only)

After successful commit, handler logs via
`Store::log_activity` best-effort (failure never fails
the request; `routes_access.rs:1064` helper precedent):
POST `tool_connection.created`, PATCH
`tool_connection.updated`, DELETE `tool_connection.archived`,
entity `tool_connection`, details counts-only
(`transport`, `status`, `enabled`, `credentialRefCount`
= refs+secretRefs lengths; DELETE also `removal`-free per
E36-10) — never secret names/values. Upstream lifecycle
split-rows on PATCH (paused/resumed/allowlist) NOT
ported (single updated row; divergence loud).
Application auto-archive activity row deferred with the
removal substrate.

## 4. Lanes (disjoint ownership; DB alone first)

| Lane | Runs | Owns (only these files) |
|---|---|---|
| L-DB | FIRST, alone (0054 + store ops; server lane compiles against E36-2/E36-3/E36-4/E36-5 signatures) | `crates/paperclip-db/migrations/0054_tool_connections_widening.sql` (new), `crates/paperclip-db/src/lib.rs` (registry entry, row widening, app row/read, create/update/archive ops), `crates/paperclip-db/tests/phase36_store.rs` (new), mechanical latest-version bumps ONLY in `tests/phase32_store.rs`, `tests/phase19_store.rs`, `tests/phase31_store.rs`, `tests/phase27_store.rs`, `tests/store.rs`, `tests/phase13_store.rs` |
| L-SRV | after L-DB | `crates/paperclip-server/src/routes_tool_connections.rs`, `crates/paperclip-server/src/error.rs` (`BadRequest` variant only), `crates/paperclip-server/src/lib.rs` (catalog rows E36-13 ONLY — merge already exists), `crates/paperclip-server/tests/routes_tool_connections.rs` |
| L-INT | last | No source edits; verification only (gates §8, catalog recount E36-13, enumeration). Any fix it finds goes back to the owning lane. |

Sequencing rationale: Phase-28/29/33 lesson (DB alone
first). Lanes do NOT commit (coordinator close-out).

## 5. Test plan (per slice; fake fixtures, in-memory SQLite only)

Counts: base = enumerated at `checkpoint/0.1.37`
(coordinator recounts at close-out). Final = base + new;
migration-version assert bumps are mechanical (no test
deletions). Harnesses reuse Phase-33 verbatim:
routes `setup/request/send/seed_connection/seed_agent`
(`tests/routes_tool_connections.rs:49-153` — `send()`
drops headers; CW asserts no `Location` header exists
upstream, so no `send_raw` variant needed);
DB `run()=test_block_on + connect_memory`
(`phase32_store.rs:31-46`).

DB (`tests/phase36_store.rs`, new):
- Migration: fresh DB reaches 0054; PRAGMA table_info
  shows both tables; CHECKs reject bogus transport/
  ownership at SQL level.
- Create round-trip: auto-application path (app row
  `active`, connection fields verbatim incl. JSON text,
  `enabled` bool); supplied-application path (no new app
  row); duplicate `(company,name)` auto ⇒ `Conflict`
  verbatim AND zero connection rows committed (tx
  rollback — mutation-sensitive); duplicate
  `(company,application_key)` ⇒ Conflict; cross-company
  same name OK.
- Update: field patch round-trip; `agent_instructions`
  outer-None keeps / Some(None) clears / Some(Some) sets;
  cross-company update ⇒ `None`, row byte-identical;
  unknown id ⇒ `None`; `updated_at` bumps.
- Archive: archived/enabled/refs-cleared; sibling-alive
  ⇒ application stays `active`; last-connection archived
  ⇒ application `archived`; re-archive idempotent;
  cross-company ⇒ `None`.
- Regression: Phase-32 apply tests + Phase-33 store
  reads stay green against the widened row (refs
  semantics unchanged); legacy-row migration shape
  covered by construction (fresh-DB only — recorded).

Routes (`tests/routes_tool_connections.rs` extension;
PROJECTION_KEYS/ABSENT_KEYS updated to E36-11 22-key set):
- POST happy: 201, exact 22 keys, defaults matrix
  (status draft/enabled false/policy shared vs oauth
  per_user), uid shape `ns/name-<id8>`, config cascade
  (config-only ⇒ transportConfig=config; neither ⇒ {};
  transportConfig-only ⇒ both = it), GET round-trip
  equal. Auto-app: second POST same name ⇒ 409 verbatim
  AND list count still 1 (no orphan); supplied
  applicationId same connection name ⇒ 201 (parity);
  unknown applicationId ⇒ 404 `Tool application not
  found`; type mismatch ⇒ 422.
- POST rejections (each asserts row NOT created):
  transport absent 400; purpose channel 422; chat_sdk
  422; bad enum / empty name / name 161 chars 400;
  malformed secretId guid 400; unknown-company secretId
  422; cross-company secretId 422; sensitive key nested
  2 levels in config 400 naming the key; `credentialParts`
  key stripped (201, absent from response + stored row);
  agent same-company 403; cross-company board 404;
  malformed company 404.
- PATCH: name/status/enabled/policy merge; omitted refs
  keep, `[]` clears; agentInstructions omitted keeps /
  null clears / value sets; ignored-only body
  (`transport`) ⇒ 200 + `updated_at` bump + transport
  unchanged; bad enum on ignored field ⇒ 400; empty body
  and unknown-keys-only body ⇒ 400; neither-config ⇒
  transportConfig := existing.config quirk; pluginKey
  config ⇒ 400 and row unchanged; `status:"archived"`
  ⇒ refs NOT cleared; cross-company 404; agent 403;
  malformed id 404.
- DELETE: 200 archived projection (status/enabled/refs),
  GET after shows archived+tombstoned refs, list still
  contains row; re-DELETE 200; pluginKey ⇒ 400 row
  untouched; `?deleteStoredContent=true` ⇒ 200, no
  `contentDeletion` key; agent 403; cross-company 404.
- Activity: created/updated/archived rows present with
  counts-only details (no secretId strings in details).

## 6. Non-goals / deferred loud (explicit)

- Grants/delegations/members/installs, test-calls/
  test-agents, health/catalog/activity-embeddings beyond
  E36-14, gallery/apps/preflight, profiles/runtime/
  gateway, OAuth callbacks, machine-sign-in, stored-content
  deletion, aggregator/composio — ALL deferred (substrates
  absent). CW = connection (+auto-application) row writes only.
- Full upstream DELETE teardown + `removal` summary +
  `contentDeletion` (E36-10); hard delete (rejected E36-5).
- Agent/capability writes and reads beyond board-only
  (E36-6/E36-11); creator/manager configure-access.
- Credential-source columns, health runtime columns,
  channel-transport CHECK, trigger/enrichment surfaces
  (E36-1/E36-11/E36-12).
- DL (§10): zero implementation this phase.
- Standing: PG proof through 0053 sealed (0054 mirror
  deferred), Blockers A–D/D1/D6/OAuth-AS per Phase-33 §6.

## 7. Inventory block (verbatim append to phase11-inventory §31)

### 31. Phase 36 addendum (2026-12-09-phase36-contract)

| Slice id | Routes | Phase-36 classification |
|---|---|---|
| access Tier C — connection writes (CW) | 3 new ops (POST list, PATCH one, DELETE one) | PRESENT DIVERGENT-BOUNDED (0054 minimal tool_applications parent + widened connections; board-only gates; grants/bindings/runtime side-effects, removal teardown, Sheets/remote/stdio guards ABSENT-DEFERRED loud; 22-key projection vs upstream 31) |
| skills-import-install — scan/publish substrate (DL) | 0 new | DISCOVERY ONLY (inventory + sizing §10; Phase-37 chunking DL-A..DL-D recommended; no code) |

## 8. Acceptance gates (normative, Phase 36)

Coordinator runs gates at close-out; lanes keep tests
green and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base enumerated at
   `checkpoint/0.1.37`, 0 failed. Final = base + new (§5).
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes. 5. Both smokes PASS.
6. Catalog exactly 285 paths / 373 ops (E36-13 recount).

## 9. Blocked / unresolved register (exact missing facts)

- BLOCKED (deferred-validation arm only): `projectionClass`
  enum membership on secretRefs — `SECRET_PROJECTION_CLASSES`
  values were not opened in any lane; CW checks string type
  only. Unblocks: open the constant (shared package) in the
  lane that lands class-3 allowlist validation.
- BLOCKED (deferred-validation arm only): class-3 static-lease
  allowlist — `CLASS3_STATIC_LEASE_ALLOWLIST` constant and
  secret projection-class substrate not opened/mapped.
  Unblocks: substrate lane mapping secret projection classes.
- BLOCKED (deferred arm): Google-Sheets normalization +
  spreadsheet-ownership 409 + browser-use/native/rest
  app detectors + agentInstructions template default —
  app-definition/Sheets bodies (`APP_DEFINITIONS`,
  `isGoogleSheetsConnectionConfig`, `normalizeGoogleSheets…`)
  not opened; no catalog substrate in Rust. Unblocks:
  app-definition substrate lane.
- BLOCKED (deferred arm): DELETE `removal` summary +
  teardown counts + `contentDeletion` — removal body
  counts not fully opened this phase AND counting
  substrates (grants/installs/bindings/runtime/gateway)
  absent in Rust. Unblocks: those substrate lanes.
- BLOCKED (deferred arm): remote-endpoint SSRF guard and
  local_stdio template approval — guard/template bodies
  not ported this phase (stored-config-only CW never
  fetches). Unblocks: runtime lane MUST gate before fetch.
- UNRESOLVED FACT (non-blocking): upstream
  `assertRemoteHttpUrlAllowed` inner codes, Sheets
  detector bodies — status-level pins only; CW defers arms.
- All other contested decisions are pinned above
  (E36-1..E36-14); none is left to lane discretion.
  Contradiction found by a lane against an opened body
  ⇒ stop, name it, coordinator amendment first.

## 10. DL discovery SUMMARY — scan/publish substrate (no pins)

Sizing verdict: the substrate is BUILDABLE behind two
trait seams with fake fixtures first; real network/git
adapters are separable follow-ups. Upstream scan core has
NO direct network: injected `GitHubRead.apiPath` +
`openSnapshot` (`github-skill-source.ts:13-19,43-46`).

| Substrate | Upstream anchor | Rust state | Size |
|---|---|---|---|
| Entries table `company_skill_source_entries` (unique source+path, selection state) | `company_skill_sources.ts:76-91` | ABSENT (0051 deferred; detail answers `entries:[]`) | M (1 table + indexes) |
| Sources partial uniques + NOT-NULL hardening | `company_skill_sources.ts:9-47` | 0051 producer cols nullable; uniques absent | M (decision + migration) |
| Versions widening (repositorySnapshotId, repositorySkillPath, packageSnapshotId, packageFileMap, migrationAt) | `company_skills.ts:164-189` | 0028 versions lack all 5; `create_skill_version_snapshot` exists (`lib.rs` ~23865) | S-M migration; gap M |
| Repository snapshots table | `company_skills.ts:138-156` | ABSENT; only repository packageMode needs it | defer S / full M |
| Scan core (ref→40-hex commit, SKILL.md roots, nearest-root, limits 1000pkg/10000files/100MB/1MB) | `github-skill-source.ts:78-155` (242 lines) | — | L, pure over fake snapshot |
| Scan fallback chain + audit omission | `github-skill-source.ts:49-63,261-267` | — | M (fake oversize trees) |
| Per-skill inspect (link/reference scan, 79 lines) | `skill-package-inspection.ts:44-79` | — | S |
| Per-skill audit (tempdir + delegate) | `company-skills.ts:2725-2740` | delegate body NOT sized | M-L provisional |
| GitHubRead real adapter (board candidate loop, GH_TOKEN, 401 retry/fallthrough, 429/422/404 mapping) | `skill-source-github-access.ts:18-117` | reqwest dep exists | M-L |
| Git snapshot subprocess (bare init, fetch --depth=1, ls-tree, cat-file) + cache (TTL 10m/max4/max2) | `skill-source-git-snapshot.ts:29-32,76-81,194-264` | — | L (cache S-M separable) |
| Publish tx (skills insert-or-update by snapshotHash, versions, entries upsert, sources stamp revision+1/nextSync+5m) | `skill-sources.ts:128-225` | store tx exists | M-L |
| Publish selection state machine (selected/excluded/new/removed) | `skill-sources.ts:156-216` | pure rule | M (fake-tx tests) |
| Package store (tar-gzip/manifest/storage receipts, 726 lines, env escape hatch) | `skill-package-store.ts:40-61` | upstream-sanctioned disabled mode: inline fileInventory | full L / v1 S |
| create() flow (authorize→scan→dup-check→authorize-per-skill→prepare→tx→publish) | `skill-sources.ts:229-262` | worker today links only (`skill_source_worker.rs:68`) | M after scan+publish |
| importFromUrl (longest-ref loop, prefix filter) | `skill-sources.ts:463-506` | — | M |
| newSkillKey + publish metadata stamps | `skill-sources.ts:121-126,165-175` | pure | S (golden vectors) |
| Scan limiter (process-local buckets) | `skill-source-scan-limit.ts:8-15` | — | S (Mutex<HashMap>, fake clock) |

Recommended Phase-37 chunking (sequenced, each independently
testable on fake fixtures in temp SQLite, zero network/git):
- DL-A: trait seams (`GitHubRead`, `Snapshot`) + fake
  reader/snapshot + scan pure core + inspect + limiter. (L)
- DL-B: schema (entries table, versions widening; snapshots
  table DEFERRED) + publish tx on fake scan results,
  package store DISABLED (inline inventory, upstream-
  sanctioned v1). (M-L)
- DL-C: create/importFromUrl wiring over DL-A+DL-B with
  fake reader (404 refloop) + activity/audit stamps. (M)
- DL-D: real adapters — GitHubRead auth reader (M-L),
  git-snapshot subprocess (L), then full package store (L)
  only if repository-mode parity is demanded.
Unresolved DL facts (name them, do not guess): audit
delegate body unsized; package-store internals skimmed
only; `skillSnapshotHash` algorithm (`skill-snapshot.ts:16`
only — stamp parity needs the body); URL/frontmatter
parser bodies unopened (assumed S-M).

## 11. Close-out dispositions (coordinator, 0.1.38)

- **CW PASS as bounded (E36-1..E36-14)** with two
  coordinator fixes below. Migration 0054 (minimal
  `tool_applications` parent — FK-less alternative
  rejected at pin time; connections rebuild + legacy
  backfill + indexes; 8 runtime/credential cols deferred
  loud in header). Store: create one-tx with verbatim
  duplicate Conflict + rollback, update COALESCE/tri-state,
  archive soft-delete with last-sibling application
  cascade. Routes: POST/PATCH/DELETE board-only, upstream
  validation order and 400/422/409/404 split (new
  `ApiError::BadRequest`), 22-key projection (upstream 31;
  health/enrichment cols deferred). DELETE is
  soft-archive (200 bare projection, idempotent);
  removal wrapper/teardown counts + stored-content
  deletion deferred loud (E36-10). Grants/bindings/
  runtime side-effects on create NOT performed (apply op
  not invoked; substrates absent) — recorded loud.
  Catalog recounted exact: **285 paths / 373 ops**.
- **DL DISCOVERY-ONLY discharged.** Scan/publish
  substrate sized in §10: schema widening M, scan core L,
  GitHubRead auth adapter M-L, git snapshot subprocess L,
  publish tx M-L, create/importFromUrl wiring M, package
  store full L / storage-disabled v1 S. Recommended
  Phase-37 chunking DL-A (trait seam + fake snapshot +
  storage-disabled versions) → DL-B (publish tx) →
  DL-C (create/import wiring) → DL-D (real adapters).
  No code landed for DL.
- **Reviews:** correctness COMPLIANT E36-1..E36-14, no
  BLOCKER; one MEDIUM (PATCH merged-secret 422 untested)
  FIXED inline by coordinator (foreign-secret case added
  to the PATCH rejection loop + refs-unchanged assert).
  Security: no BLOCKER; MEDIUM body-level oracle on
  load-before-gate surfaces FIXED inline (cross-company
  404 masked to `Tool connection not found` at GET/PATCH/
  DELETE; test extended to assert the body). Gap-fix lane
  skipped a THIRD time via the script notes blind spot
  (findings again only in review notes despite explicit
  evidence-prefix instructions); coordinator dispositioned
  inline and records it loud. Security MEDIUM-2
  (soft-deleted secret attachable) ACCEPTED loud:
  correctness verified upstream `assertSecretRefs` has no
  `deleted_at` filter either — upstream parity, latent
  until a runtime resolver lands. MEDIUM-3
  (`deleteStoredContent` ignored) is contract pin E36-10.
- **Coordinator scenario note:** first scenario runs
  failed S6/S7 (8/10) because the coordinator's selective
  rebuild after `cargo clean` built only
  `paperclip-server`, not the `paperclipai` CLI binary S6
  spawns. After building `paperclip-cli`: 10/10.
  Coordinator error, not a Phase-36 regression. Standing
  rule: after any clean, build BOTH binaries before
  scenarios.
- **Carried LOWs loud:** sensitive-key screen exact-match
  only (upstream parity); archive sibling queries inherit
  PK uniqueness (no company scope); no
  `UNIQUE(company_id,name)` (supplied-app duplicate names
  allowed — upstream parity via uid uniqueness);
  soft-deleted-secret ownership (above); pluginKey
  empty-string guard divergence (pin wins); expiresAt
  string-only (pin); rest_api auto-app type divergence
  (pin); GUID accepts 32-hex (Zod hyphenated-only);
  non-JSON bodies get axum default 400; legacy 0054
  backfill construction-only over empty table; PG mirror
  sealed deferred (through 0054).
- **Gates (0.1.38):** fmt clean; enumeration exactly
  1431; full workspace 1431 passed / 0 failed; clippy
  clean; audit 1 allowed chrono; catalog 285/373 exact;
  both smokes PASS; scenarios 10/10. Disk: pre-gate
  `cargo clean` freed 22.9G; suite ended at 1.6G free
  (100%) but green — second clean before clippy.
- Standing: DL-A scan/publish chunk (Phase 37),
  connection grants/runtime substrates, removal
  teardown + stored-content, Blockers A–D, D1, D6,
  OAuth-AS, PG proof 0006–0054.

