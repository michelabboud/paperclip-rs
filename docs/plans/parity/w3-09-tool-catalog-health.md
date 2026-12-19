# W3-09 — Tool catalog discovery and connection health (Phase A: offline substrate)

Status: ready. Size: 1 migration, store reads/writes + publication
core + 3 routes. Builder: small (muse-ember-1.1), production mode.
First: W3-06 (built). Next free migration: **0077**.

## Goal

Land the catalog/health substrate with zero outbound I/O:
`tool_catalog_entries` table, the six deferred health columns
on `tool_connections`, store health/catalog writes, the offline
publication algorithm (risk classification, stable hashing,
change/quarantine cascade, removal sweep) driven by injected
descriptors, and the three routes. POST refresh/health-check
run behind discovery/probe seams whose built-in implementation
answers the sanitized unsupported-integration error (never a
faked `ok`); the outbound probes are Phase B.

Deferred loudly (Phase B, separate plan): SSRF-guarded fetch
and MCP `tools/list` client, per-transport probes with
credential resolution (vault/OAuth/vercel), lazy refresh-on-read
(15-min TTL + single-flight), connector-specific risk branches
(google-workspace, memory connectors, aggregators, browser-use,
fireflies, gmail, posthog, superagent, ditto, shopify, notion),
Paperclip-defined-tool release and title-only-change detection,
Google/Railway provider blocking, runtime-slot mirror,
health-change notifications, skills reconcile, default-profile
sync, TS audit-table parity, the faithful
`connections:configure`/`connections:read` management guard
(board-only masked gate below), and `credential_source` /
`external_credential` columns with their one-of CHECK.

## Threat model

- No outbound calls in this phase: there is no SSRF surface to
  guard yet, and no probe can fabricate a healthy status.
- Cross-company: catalog reads/writes fence by connection's
  company; single-connection routes load-first + masked gate
  (404 `Tool connection not found`, no oracle), house pattern.
- Publication writes go through chunked transactions matching
  TS partial-commit semantics (a failed chunk leaves earlier
  chunks committed); counts are return/audit values, never
  persisted.

## Copy-from

- Store: `crates/paperclip-db/src/lib.rs` —
  `ToolConnectionRow` (:10153), `TOOL_CONNECTION_COLUMNS`
  (:10180), `tool_connection_from`, `update_provider_config_health`
  (:13562, health-write precedent), `begin_write`.
- Routes: `crates/paperclip-server/src/routes_tool_connections.rs`
  — `load_connection` (:816), `require_company_board_masked`,
  `connection_json` (:222), `log_connection_activity` (:760),
  test harness.
- TS: schema `packages/db/src/schema/tool_access.ts:142-147`
  (health cols), `:375-417` (catalog entries); enums
  `constants.ts:1242-1276`; hashes
  `server/src/services/tool-catalog-hash.ts` (`stableHash`,
  `descriptorHash`); classifier
  `catalog/descriptors.ts:114-201` (generic core) + `verbMatches`
  (:36-44); publication `catalog/publication.ts:82-406`;
  reader `catalog/reader.ts:20-91`; projection
  `catalog/projection.ts:4-40`; health `catalog/health.ts:153-367`;
  failures `catalog/failures.ts:36-57,122-201`; routes
  `routes/tool-access.ts:2758-2815`; types
  `packages/shared/src/types/tool-access.ts:640-675,1081-1091`.
  Tests: `tool-catalog-publication.test.ts`,
  `tool-access-service.test.ts` (:2592,:2631,:2636,:2656,:3333,:3408).

## Files

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/0077_tool_catalog_health.sql` | 6 health cols + catalog table |
| `crates/paperclip-db/src/lib.rs` | MIGRATIONS; connection row/cols/decoder +6; health methods; catalog row type + list/upsert/sweep methods |
| `crates/paperclip-db/tests/phase13_store.rs` | ledger 76→77, `versions[76]` |
| `crates/paperclip-db/tests/tool_catalog_store.rs` | new store tests |
| `crates/paperclip-server/src/routes_tool_catalog.rs` | publication core + 3 routes + tests |
| `crates/paperclip-server/src/routes_tool_connections.rs` | `connection_json` +6 health keys; update 22-key test pins |
| `crates/paperclip-server/src/lib.rs` | pub mod, merge, 3 ROUTE_CATALOG rows |

## Pinned contracts

### Migration 0077

`tool_connections` ADD COLUMN: `health_status TEXT NOT NULL
DEFAULT 'unchecked'`, `health_message TEXT`,
`health_checked_at TEXT`, `last_health_at TEXT`,
`last_catalog_refresh_at TEXT`, `last_error TEXT`.

New table `tool_catalog_entries` (31 cols, TEXT/INTEGER house
style, booleans INTEGER 0/1): `id TEXT PK`, `company_id TEXT
NOT NULL REFERENCES companies(id) ON DELETE CASCADE`,
`application_id TEXT REFERENCES tool_applications(id) ON DELETE
CASCADE`, `connection_id TEXT NOT NULL REFERENCES
tool_connections(id) ON DELETE CASCADE`, `entry_kind TEXT NOT
NULL DEFAULT 'tool'`, `name TEXT NOT NULL`, `tool_name TEXT NOT
NULL`, `title TEXT`, `description TEXT`, `input_schema TEXT NOT
NULL DEFAULT '{}'`, `output_schema TEXT`, `annotations TEXT NOT
NULL DEFAULT '{}'`, `ui_meta TEXT`, `icons TEXT`, `risk_level
TEXT NOT NULL DEFAULT 'read'`, `is_read_only INTEGER NOT NULL
DEFAULT 1`, `is_write INTEGER NOT NULL DEFAULT 0`,
`is_destructive INTEGER NOT NULL DEFAULT 0`, `status TEXT NOT
NULL DEFAULT 'active'`, `version TEXT`, `version_hash TEXT NOT
NULL`, `schema_hash TEXT`, `first_seen_at TEXT NOT NULL`,
`last_seen_at TEXT NOT NULL`, `reviewed_at TEXT`,
`reviewed_by_agent_id TEXT REFERENCES agents(id) ON DELETE SET
NULL`, `reviewed_by_user_id TEXT`, `quarantined_at TEXT`,
`quarantine_reason TEXT`, `created_at TEXT NOT NULL`,
`updated_at TEXT NOT NULL`. `UNIQUE(connection_id, name)`;
indexes `(company_id)`, `(application_id)`, `(connection_id)`,
`(company_id, status)`. No CHECKs (TS parity).

### Store API

`ToolConnectionRow` gains `health_status: String`,
`health_message: Option<String>`, `health_checked_at:
Option<String>`, `last_health_at: Option<String>`,
`last_catalog_refresh_at: Option<String>`, `last_error:
Option<String>`; `TOOL_CONNECTION_COLUMNS` + decoder extended.
`connection_json` gains the 6 keys (`healthStatus`, …,
`lastError`) — 28 total; update the 22-key pins in
`routes_tool_connections.rs` tests.

```rust
record_connection_health(company_id, id, status: &str, message: &str, at: &str)
  -> StoreResult<Option<ToolConnectionRow>>
// sets health_status/message, health_checked_at=last_health_at=updated_at=at,
// last_error = None if status=="ok" else Some(message); None if missing/cross.
record_catalog_refresh_success(company_id, id, at: &str)
  -> StoreResult<Option<ToolConnectionRow>>
// health_status='ok', health_message='Tool catalog refreshed.',
// health_checked_at=last_health_at=last_catalog_refresh_at=updated_at=at, last_error=NULL.
```

Catalog row + methods:

```rust
pub struct ToolCatalogEntryRow { /* 31 fields; booleans as bool */ }
list_tool_catalog_entries(company_id, connection_id) -> Vec<Row>
  // ORDER BY updated_at DESC, id DESC (id tiebreak: deterministic Difference)
apply_catalog_chunk(Vec<ToolCatalogEntryRow>) -> ()  // one tx per chunk (caller chunks at 500)
  // INSERT ... ON CONFLICT(connection_id,name) DO UPDATE all mutable cols;
  // id/first_seen_at/created_at preserved from the stored row on conflict.
mark_catalog_entries_removed(company_id, connection_id, ids: &[Uuid], status, reason, at)
```

### Publication core (routes_tool_catalog.rs, offline)

Descriptor (injected; Phase B discovery produces these):
`{name, title, description, input_schema: Value, annotations:
Value, ui: Option<Value>, icons: Option<Value>}` (ui/icons
stored serialized; icons excluded from hashes).

- `stable_hash(value)`: recursively key-sorted compact JSON →
  sha256 hex (sha2 crate already a workspace dep). **Difference:**
  byte-parity with TS `JSON.stringify` number formatting is not
  guaranteed for exotic numbers; hashes are only ever compared
  within this port's own refreshes, so change-detection
  semantics are identical.
- `descriptor_hash(desc, risk)`: stable_hash over
  `{name, title|null, description|null, inputSchema|{},
  annotations|{}, riskLevel}` (icons/ui excluded, TS pin).
- `classify_risk(desc)`: generic core only —
  `annotations.destructiveHint===true || annotations.destructive===true`
  → `destructive`; `readOnlyHint===false || writeHint===true`
  → `write`; verbMatches(`delete|remove|destroy|unpublish`)
  → `destructive`; verbMatches(`create|update|write|set|send|
  publish|post|mutate|mark|archive`) → `write`; else `read`.
  `verbMatches`: camelCase `[a-z0-9][A-Z]` → `_`, lowercase,
  verb bounded by word edge or one of `[:._-]` on each side.
  Connector-specific branches deferred (above).
- `publish_catalog(connection, descriptors, refreshed_at)`:
  dedupe by name last-wins; existing keyed by `tool_name`;
  `quarantine_on_refresh = config.quarantineNewEntries===true
  && connection.status==="active"` (**Difference:** TS also
  preserves reviewed catalogs on draft connections and
  posthog/managed-OAuth exceptions — registry substrates
  deferred); `safe_default = config.safeDefault===true`;
  per descriptor: risk, `versionHash`, `schemaHash =
  stableHash(inputSchema|{})`, `changed = existing &&
  (versionHash≠new || schemaHash≠new)` (title-only/Paperclip
  exceptions deferred — a title-only change counts as changed);
  `should_quarantine = quarantine_on_refresh &&
  (!existing || changed) && existing?.status !== "disabled" &&
  (!safe_default || risk !== "read")`; status cascade:
  should_quarantine → `quarantined` (`pending_review`,
  quarantinedAt refreshed) > existing `disabled` with reason ≠
  `mcp_tool_removed` → `disabled` (preserve) > quarantine_on_refresh
  && existing `quarantined` → `quarantined` (preserve
  quarantinedAt/reason) > `active` (quarantine fields cleared).
  `isReadOnly/isWrite/isDestructive` from risk. Row identity:
  existing id/`first_seen_at`/`created_at` preserved; `name` =
  existing name or descriptor name; new rows `updated_at =
  refreshed_at`. **Difference:** TS stamps new rows with a
  fresh `now()`; same-instant in practice.
  Removal sweep: only `transport === "plugin"` in Phase A →
  undiscovered existing rows with status ≠ `removed` get
  `status="removed"`, `quarantine_reason="provider_tool_removed"`,
  `updated_at=refreshed_at` (other TS sweep conditions need
  connector registries — deferred).
  Order: removal sweep first (own tx via publish helper),
  then upsert chunks of 500 (each chunk own tx; earlier chunks
  stay committed on later failure — TS parity). Returns
  `(discovered_count, quarantined_count)`; quarantined counts
  only newly-quarantined rows.
- Refresh success connection write:
  `record_catalog_refresh_success` (config normalization
  deferred — Difference).

### Failure classifier (pure, routes_tool_catalog.rs)

- `failure_http_status(code) -> u16`: 422 for
  `missing_secret` status or code/message mapping —
  implement the TS table shape: a code is 422 when it is in
  {`oauth_challenge`, `oauth_refresh_missing`,
  `oauth_reauthorization_required`, `oauth_insufficient_scope`,
  `slack_mcp_access_disabled`, `user_authorization_required`,
  `agent_authorization_required`, `agent_authorization_ambiguous`,
  `github_installation_required`, `composio_broker_retired`,
  `tool_connection_transport_unsupported`,
  `cognee_access_unverified`,
  `memory_api_key_rejected`, `oauth_client_not_configured`},
  ends with `_endpoint_rejected`, or starts with `aws_` but is
  not `aws_unavailable`; else 502. (Phase A exercises only
  `tool_connection_transport_unsupported`; table lands ready
  for Phase B probes.)
- `sanitize_failure_message(code, raw) -> String`: remaps
  `oauth_challenge`→`This app needs you to sign in.`;
  `oauth_refresh_missing`→`OAuth credentials have expired and
  need to be reconnected.`; `oauth_reauthorization_required`
  →`Access to this app ended. Reconnect to continue.`;
  secret codes (`missing_secret` family incl.
  `memory_api_key_rejected` handling per TS) →
  `A configured credential secret could not be resolved.`;
  generic → truncate 240 chars; unsupported →
  `This connection has no supported tool integration. Add a
  supported account or MCP connection from Connectors.`
  Keep the remap arms data-driven and unit-tested.

### Routes (routes_tool_catalog.rs)

Gates: load-first masked board gate copied from
`routes_tool_connections.rs` (`load_connection` equivalent via
`get_tool_connection_by_id`, `require_company_board_masked`
mapping to 404 `Tool connection not found`; 401/403 pass
through). **Difference:** TS `connections:read` admits any
active member incl. agents/viewers for GET and
`connections:configure` admits permitted agents/creators for
POSTs — board-only masked gate here (documented E36-6-style
divergence). `:connectionId` is UUID-only (TS also accepts
uid — deferred Difference, house precedent).

| Route | Behaviour |
|---|---|
| `GET /api/tool-connections/{id}/catalog` | 200 `{"catalog":[...]}`; rows stored as-is (all statuses), `updated_at DESC, id DESC`; no lazy refresh (Phase B) |
| `POST /api/tool-connections/{id}/catalog/refresh` | `ai` purpose → 422 `{"error":"AI connections do not have a tool catalog"}`; else discovery seam (default impl) → unsupported error path (below); success → 200 `{"connection":…,"catalog":[…],"discoveredCount":n,"quarantinedCount":m}` + activity `tool_connection.catalog_refresh {discoveredCount,quarantinedCount}` |
| `POST /api/tool-connections/{id}/health-check` | `ai` purpose → 200 `{"connection":<unchanged>,"runtimeSlot":null}`, no writes; else probe seam (default impl) → unsupported error path; success → 200 `{"connection":…,"runtimeSlot":null}` + activity `tool_connection.health_check {transport}` |

Unsupported error path (both POSTs): persist via
`record_connection_health(status="error", message=UNSUPPORTED_MSG)`,
4xx mapping via classifier (422 for
`tool_connection_transport_unsupported`), body
`{"error":<sanitized>,"code":"tool_connection_transport_unsupported","details":{"code":…,"connection":<connection_json>}}`
(**Difference:** TS details also carry setup/reconnect URLs and
runtimeSlot — Phase B), failure activity log
(`tool_connection.catalog_refresh` / `.health_check` with
`{status}` / `{status,transport}` details), all best-effort
swallowed like `log_connection_activity`.

Catalog projection (31 keys, TS `projection.ts`): `id,
companyId, applicationId, connectionId, entryKind, name,
toolName, title, description, inputSchema ({} fallback),
outputSchema (null fallback), annotations ({} fallback),
icons (null fallback), riskLevel, isReadOnly, isWrite,
isDestructive, status, addedAt (=firstSeenAt), version,
versionHash, schemaHash, firstSeenAt, lastSeenAt, reviewedAt,
reviewedByAgentId, reviewedByUserId, quarantinedAt,
quarantineReason, createdAt, updatedAt`. Note: `uiMeta` is
stored but NOT projected (TS parity).

Catalog rows in ROUTE_CATALOG beside the connection rows:
GET catalog, POST catalog/refresh, POST health-check.

## Steps

1. Migration 0077 + MIGRATIONS entry + phase13 bump (76→77,
   versions[76]). Check: `cargo test -j 8 -p paperclip-db --test phase13_store`
   (other ledger files are coordinator-owned; ESCALATE).
2. Store: connection health cols (row/const/decoder/methods),
   catalog row type + list/apply-chunk/sweep methods.
   Check: `cargo check -j 8 -p paperclip-db`, then
   `cargo test -j 8 -p paperclip-db --test tool_catalog_store`.
3. `connection_json` +6 keys in routes_tool_connections.rs +
   route file (publication core, classifier, 3 routes) + wiring.
   Check: `cargo check -j 8 -p paperclip-server`.
4. Tests. Check: store tests (step 2) +
   `cargo test -j 8 -p paperclip-server --lib routes_tool_catalog`
   and `--lib routes_tool_connections` (22→28 key pins), then
   scoped rustfmt + clippy `-D warnings`.

## Tests

Store (`tool_catalog_store.rs`, in-memory): existing connection
reads `health_status='unchecked'` defaults after migration;
`record_connection_health` stamps checked/last/updated and
last_error (error status sets it, `ok` clears);
`record_catalog_refresh_success` sets all four timestamps +
`ok` + message + clears last_error; health write on missing/
cross-company → None; catalog chunk upsert inserts then
conflict-updates preserving id/first_seen_at/created_at while
replacing mutable fields; list order `updated_at DESC, id DESC`
incl. quarantined/disabled rows; removal sweep marks only
given ids with status/reason/at.

Publication pure tests (in routes_tool_catalog.rs):
classify_risk table (read verb, create verb incl. namespaced
`github:create_issue` and camelCase `postMessage`, delete verb
→ destructive, destructiveHint wins over readOnlyHint,
writeHint → write even for get-named tools); stable_hash
key-order independence; descriptor_hash ignores icons/ui but
changes on description change; publish: quarantine opt-in
(config flag) marks every new entry `quarantined` +
`pending_review` with count == discovered; changed entry
re-quarantines while unchanged stays `active`; operator
`disabled` preserved across refresh (reason kept); previously
quarantined preserved when still quarantining; dedupe
last-wins by name; identity/first_seen preserved on
toolName-matched rename; plugin-transport removal sweep marks
undiscovered `removed`/`provider_tool_removed`; chunk failure
leaves earlier chunk committed (store-level).

Route tests: GET catalog empty `[]`; GET returns seeded rows
in order with exact 31-key projection (`addedAt` alias,
`uiMeta` absent); GET cross-company/missing → identical 404;
POST refresh `ai` → 422 exact; POST refresh non-ai → 422
`tool_connection_transport_unsupported` + health persisted
(`error`, verbatim message, checked stamps) + failure activity;
POST health-check `ai` → 200 unchanged connection +
`runtimeSlot:null` + no health write; POST health-check
non-ai → 422 unsupported + persisted error health; agent 403
/ anon 401 passthrough; classifier unit table (422 codes list,
502 default, suffix/prefix rules, sanitizer remaps incl.
240-char truncation).
