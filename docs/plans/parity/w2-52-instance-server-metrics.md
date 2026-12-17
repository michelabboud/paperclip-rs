# W2-52 · Instance server metrics

Dev mode: production. Size: 1 route, no migration, 1 new Rust file.

**Goal.** An instance administrator can read a snapshot of the server process answering the request.

**Threat sketch.** Metrics describe an entire deployment. Authorize before sampling and send an uncached, allowlisted response of counts and timings. Process configuration, filesystem paths, and request data stay inside the server.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for handler and in-memory test setup. The existing `Actor::require_instance_admin` in `auth.rs` provides the instance gate.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-server/src/config.rs` | Add `pub server_metrics_enabled: bool` next to `cloud_managed`, default off |
| `crates/paperclip-server/src/lib.rs` | Add `server_metrics: Option<routes_instance_server_metrics::ServerMetrics>` to `AppState`, initialize in `AppState::new`, add the module, merge its router after `routes_core::routes()`, and add the address to `ROUTE_CATALOG` after `/api/instance/settings/experimental` |
| `crates/paperclip-server/src/routes_instance_server_metrics.rs` | Handler, snapshot, and tests |
| `crates/paperclip-db/src/lib.rs` | Add one aggregate next to `Store::pool` |

The builder runs the steps and hands back check output. The coordinator admits the next ready task when this task closes. There is no build prerequisite.

## Step 1 · Runtime and store

Populate `server_metrics_enabled` in `Config::from_getter_and_file` from `PAPERCLIP_SERVER_METRICS`. Blank or absent is off. Use `parse_bool_env` for other values, mapping invalid input to `ConfigError::InvalidBoolEnv` with a fixed redaction marker in place of its second argument. Tests supply the getter directly.

Add `#[derive(Clone)] pub(crate) struct ServerMetrics` with `started_at: std::time::Instant` and `process_id: String`. Add `pub(crate) fn new() -> Self` using `Instant::now()` and the first 16 lowercase hex digits of a new `Uuid::new_v4().simple()` string as an opaque app-instance ID. Create it once in `AppState::new` when enabled and clone that value with app state. The route requires no sampling task or background timer.

Add `pub async fn sqlite_user_table_count(&self) -> StoreResult<Option<i64>>` on `Store`. Return `None` if `self.sqlite` is false. Otherwise use `SELECT COUNT(*) FROM sqlite_schema WHERE type = ? AND name NOT LIKE ? ESCAPE '!'`, binding `table` and `sqlite!_%`. This counts user schema tables and excludes SQLite internal tables without reading their rows. Map an unexpected error to the normal generic 500.

In the routes file add `async fn resident_memory_bytes() -> Option<u64>`. On Linux read the fixed kernel pseudo-file `/proc/self/status` with `tokio::fs::read_to_string`. For the `VmRSS:` line accept exactly an unsigned integer and `kB`, and multiply by 1024 with checked arithmetic. Return `None` on other platforms or if this probe is unavailable or malformed. The handler emits only the resulting number. Make the parser a pure `fn parse_resident_memory_bytes(status: &str) -> Option<u64>` for fixture tests.

Check `cargo check -j 8 -p paperclip-server`.

## Step 2 · Route

`GET /api/instance/server-metrics` uses `State<AppState>` and `Actor`. Run `actor.require_instance_admin()?` first. If `state.server_metrics` is absent, return 404 `resource not found`. Set `Cache-Control: no-store` on 200. Ignore query keys and request bodies. Encode timestamps using `time::OffsetDateTime::now_utc()` and `time::format_description::well_known::Rfc3339`.

| Success key | Value |
|---|---|
| `schema` | `"paperclip.server-metrics.v1"` |
| `processId` | The 16-character opaque ID |
| `buildRevision` | `null` |
| `uptimeSec` | Whole seconds from the stored monotonic start |
| `sampledAt` | RFC 3339 UTC string sampled for each request |
| `windowMs`, `mainThreadCpu`, `processCpu` | `null` |
| `eventLoopUtilization`, `eventLoopDelayP99Ms`, `statementsPerSecond` | `null` |
| `runEventLatenessP99Ms`, `runEventLatenessSamples` | `null` |
| `agentApiPreHandlerP99Ms`, `agentApiPreHandlerSamples` | `null` |
| `leaseRenewalsMissed`, `dedicatedConnections` | `null` |
| `residentMemoryBytes` | Probe result as an integer, or `null` |
| `databasePool` | `{"size":4,"idle":2}` shape. Read live integers from `state.store.pool().size()` and `.num_idle()` before acquiring the connection for the count. |
| `sqliteTableCount` | The SQLite aggregate, or `null` on PostgreSQL |

These are all response keys. Errors use `{"error":"<text>"}`. A database or formatting error gives 500 `internal server error`. Use a fixed internal message for formatting and avoid including inputs in errors.

**Rights**

| Caller | Result |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 403 `board access required` |
| Agent of another company | 403 `board access required` |
| Viewer | 403 `Instance admin required` |
| Member | 403 `Instance admin required` |
| Administrator | Effective instance administrator allowed. Company administrator alone gets 403 `Instance admin required`. |
| Local board | Allowed on the existing loopback-only path |

Check `cargo check -j 8 -p paperclip-server`.

## Step 3 · Tests

| Test | Input | Expected |
|---|---|---|
| `server_metrics_is_opt_in` | Default/disabled config and instance admin | 404 `resource not found` |
| `only_instance_admins_read_server_metrics` | Signed-out caller, agents in two companies, two different people with only company roles, scoped board key, instance admin, local board | Rights above, including 403 for the scoped key when the extractor strips instance authority |
| `metrics_are_uncached_and_have_fixed_keys` | Enabled in-memory app, then two GETs | 200, `no-store`, exact key set. Stable ID, nondecreasing uptime and valid timestamps, populated pool and SQLite count. |
| `metrics_ignores_request_inputs` | GET with unexpected query keys and inert payload | Same response fields, no request data or configuration values echoed |
| `resident_memory_parser_is_bounded` | Valid KiB line, missing line, malformed unit and overflowing size | Byte count on valid input, `None` for the rest |
| `sqlite_count_excludes_internal_tables` | In-memory store, create one disposable table in the test | Count increases by one and ignores internal names. Exercise a cloned store with `sqlite` false for the `None` path without querying a database in that branch. |

Check `cargo test -j 8 -p paperclip-server --lib routes_instance_server_metrics`, then format and run clippy from the guide.

## Differences from the original

- Upstream samples Node's event loop, process CPU, statement rate, and request/run timings. The Rust snapshot keeps the corresponding keys nullable until the port has equivalent instrumentation. App-state age supplies uptime and the identifier lasts for that app instance.
- Rust adds resident memory, current pool occupancy, and SQLite schema-table count as requested in the wave split. There is no substitute for upstream dedicated-connection counters.
- The route uses the existing Rust authorization statuses and checks instance authority even when the metrics flag is off.

Coordinator reference `server/src/routes/instance-server-metrics.ts:8`, `server/src/services/server-metrics.ts:22,194`, and `server/src/__tests__/instance-server-metrics-routes.test.ts:90`.
