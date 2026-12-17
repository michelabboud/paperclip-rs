# W3-41: plugin read views

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 5 GET routes, 4 existing files, zero migrations.
Dev mode: production. Builder: small. The coordinator starts the next authorized task when this lane passes its checks.

**Goal.** Board users can discover plugin UI contributions and inspect a plugin's registration, health, saved public
company config, and scheduled job definitions. All five views are read-only.

**Threat sketch.** An anonymous caller, an agent, or a board user from another company can request these URLs. The
board gate protects the instance registry and job definitions. The company gate precedes config lookup, and only a
public config projection leaves the server. Bind all SQL inputs. Use stored metadata and one in-memory worker lookup.

**Copy from** `crates/paperclip-server/src/routes_plugins.rs` for handlers, `ApiError`, and router test setup.

**Prerequisites and ownership.** W3-36 owns the registry and W3-39 owns scheduled jobs. Both must land before the
coordinator dispatches this builder. Neither the `plugins` nor the `plugin_jobs` table exists at plan writing time.
The column lists below are the read contract for those prerequisite migrations. The coordinator verifies the lists
against the landed migrations before dispatch and updates this plan if the contract changed. One builder owns all four
files in order. Return the guide's check output to the coordinator through the lane's final reply.
The coordinator commissions the task-level deep review of the company guard and config projection before acceptance.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Read rows and methods in step 1 |
| `crates/paperclip-server/src/plugin_worker.rs` | Cached capability lookup and its in-memory test |
| `crates/paperclip-server/src/routes_plugins.rs` | Five GET handlers, query types, config projection, and route tests |
| `crates/paperclip-server/src/lib.rs` | Four new `ROUTE_CATALOG` paths and one existing path update |

## Step 1: store reads

Add the following row types before the `PluginEntityRow` documentation and methods next to `get_plugin_config`.
Use the existing `text`, `opt_text`, `int`, `opt_int`, `parse_uuid`, `json_text`, and `opt_json` readers. Keep these rows
internal to the store and handlers. Build the response objects explicitly in step 3.

```rust
pub struct PluginReadRow {
    pub id: Uuid,
    pub plugin_key: String,
    pub package_name: String,
    pub version: String,
    pub api_version: i64,
    pub categories: Value,
    pub manifest_json: Option<Value>,
    pub status: String,
    pub install_order: Option<i64>,
    pub package_path: Option<String>,
    pub last_error: Option<String>,
    pub installed_at: String,
    pub updated_at: String,
}
pub struct PluginConfigReadRow {
    pub config_json: Value,
    pub created_at: String,
    pub updated_at: String,
}
pub struct PluginJobReadRow {
    pub id: Uuid,
    pub plugin_id: Uuid,
    pub job_key: String,
    pub schedule: String,
    pub status: String,
    pub last_run_at: Option<String>,
    pub next_run_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}
```

| New `pub async fn` on `Store` | Query |
|---|---|
| `list_ready_plugin_reads(&self) -> StoreResult<Vec<PluginReadRow>>` | Registry columns below, `WHERE status = ?` bound to `ready`. Order by `CASE WHEN install_order IS NULL THEN 1 ELSE 0 END, install_order, id` |
| `get_plugin_read_by_id(&self, id: Uuid) -> StoreResult<Option<PluginReadRow>>` | Same columns, `WHERE id = ?`, bind `id.to_string()` |
| `get_plugin_read_by_key(&self, key: &str) -> StoreResult<Option<PluginReadRow>>` | Same columns, `WHERE plugin_key = ?`, bind exact key |
| `get_plugin_config_read(&self, key: &str, company_id: Uuid) -> StoreResult<Option<PluginConfigReadRow>>` | `SELECT config_json, created_at, updated_at FROM plugin_configs WHERE plugin_id = ? AND company_id = ?`. Bind manifest key and company UUID text |
| `list_plugin_job_reads(&self, plugin_id: Uuid, status: Option<&str>) -> StoreResult<Vec<PluginJobReadRow>>` | Job columns below, `WHERE plugin_id = ?`, and `AND status = ?` only for `Some(status)`. Use two fixed query strings. Both end with `ORDER BY job_key, id` |

- Registry projection from W3-36 `plugins`: `id, plugin_key, package_name, version, api_version, categories,
  manifest_json, status, install_order, package_path, last_error, installed_at, updated_at`. Select the two integer
  columns as `CAST(api_version AS BIGINT) AS api_version` and `CAST(install_order AS BIGINT) AS install_order`.
- Job projection from W3-39 `plugin_jobs`: `id, plugin_id, job_key, schedule, status, last_run_at, next_run_at,
  created_at, updated_at`. Bind the registry UUID as text. These are instance definitions. Read no run history.
- Add `plugin_read_from(row: &sqlx::any::AnyRow) -> StoreResult<PluginReadRow>` for the three registry reads and
  `plugin_job_read_from(row: &sqlx::any::AnyRow) -> StoreResult<PluginJobReadRow>` for job rows. Read JSON text as JSON,
  nullable text as `Option`, and existing UTC timestamps as text. `plugin_configs` from migration `0013` stores
  config by manifest key and company. Keep the existing `get_plugin_config` behavior used by workers.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 2: worker capability from memory

Add `pub(crate) async fn instance_supports_method(&self, plugin_key: &str, method: &str) -> bool` next to
`PluginManager::state`. Lock `self.workers` once and query `WorkerKey::instance(plugin_key)`. Return true only when
there is a `WorkerRecord` with `state == WorkerState::Running`, `session.is_some()`, and an exact match in
`supported_methods`. The handler passes `"validateConfig"`. A company worker alone gives false. This sends no message
to the worker and does no discovery, filesystem reads, or lifecycle work.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3: routes

Add handlers returning `Result<Json<Value>, ApiError>` to `routes_plugins.rs`. Use `State<AppState>`, `Actor`, and
`Result<Path<String>, axum::extract::rejection::PathRejection>` on plugin addresses. Run
`actor.require_board_org_access()?` first on all five. Map a path extractor failure to the plugin 404 when the route
reaches plugin lookup. For the query routes use
`Result<Query<ConfigReadQuery>, axum::extract::rejection::QueryRejection>` or its `JobsReadQuery` counterpart. Add two
`Deserialize` structs with `company_id: Option<String>` (camelCase) or `status: Option<String>`. Handle the extractor
result in the handler after the board gate and, for jobs, after plugin lookup. Ignore unknown query keys and GET bodies.

The contributions handler takes state and actor. Detail and health take state, actor, and the deferred path. Config and
jobs take those same three parameters plus their deferred query extractors.

| Route | Handler | 200 body |
|---|---|---|
| `GET /api/plugins/ui-contributions` | `get_plugin_ui_contributions` | Array of contribution objects |
| `GET /api/plugins/{id}` | `get_plugin_detail_view` | Detail object |
| `GET /api/plugins/{id}/health` | `get_plugin_health_view` | Health object |
| `GET /api/plugins/{id}/config?companyId={cid}` | `get_plugin_config_view` | Config object or JSON `null` |
| `GET /api/plugins/{id}/jobs?status={status}` | `get_plugin_jobs_view` | Array of job objects. `status` is optional |

Add `async fn resolve_plugin_read(store: &paperclip_db::Store, id: &str) -> Result<paperclip_db::PluginReadRow, ApiError>`.
If `id` is the 36-byte hyphenated UUID spelling, with version `1` through `5` (byte 14) and variant `8`, `9`, `a`, or
`b` (byte 19, case insensitive), parse and look up by UUID first. On a miss, or for any other spelling, look up the exact
key, with no trim or case fold. Accept any registered status for these lookups. A miss is 404 `Plugin not found`.

**Contributions.** Read the ready registry rows in store order. Skip rows with no manifest object, and rows whose
`ui.slots`, top-level `launchers`, and `ui.launchers` are all empty. A missing, null, or non-array declaration reads as
empty. Copy the stored declaration objects as-is, with launcher order top-level first and then `ui.launchers`, keeping
duplicates. Use the stored manifest's string `displayName` or `null`, the row's version, and the fixed UI entry name.

```json
[{"pluginId":"uuid","pluginKey":"acme.example","displayName":"Example","version":"1.0.0","updatedAt":"UTC timestamp","uiEntryFile":"index.js","slots":[],"launchers":[]}]
```

**Detail.** Return the registry data and the cached capability from step 2, looked up by `pluginKey`. `manifestJson` is
the stored manifest snapshot or null. `installOrder` and `packagePath` may be null. For `lastError`, return
`"Plugin has a recorded error"` for a nonempty stored error and null otherwise. Never serialize the stored error text.

```json
{"id":"uuid","pluginKey":"acme.example","packageName":"@acme/example","version":"1.0.0","apiVersion":1,"categories":[],"manifestJson":{},"status":"ready","installOrder":null,"packagePath":null,"lastError":null,"installedAt":"UTC timestamp","updatedAt":"UTC timestamp","supportsConfigTest":false}
```

**Health.** Use the resolved row. `healthy` is true exactly when `manifestJson.id` is a nonempty string, `status`
is `ready`, and there is no nonempty `lastError`. `pluginId` is the registry UUID. Checks always appear in this order.

| `name` | `passed` | `message` |
|---|---|---|
| `registry` | `true` | `Plugin found in registry` |
| `manifest` | nonempty manifest id | `Manifest is valid` or `Manifest is invalid or missing` |
| `status` | status is `ready` | `Current status: <stored status>` |
| `error_state` (only with a nonempty stored error) | `false` | `Plugin has a recorded error` |

```json
{"pluginId":"uuid","status":"ready","healthy":true,"checks":[{"name":"registry","passed":true,"message":"Plugin found in registry"},{"name":"manifest","passed":true,"message":"Manifest is valid"},{"name":"status","passed":true,"message":"Current status: ready"}],"lastError":null}
```

For a nonempty error, `lastError` is the same fixed message as detail. Health uses no worker lookup or probe.

**Config.** Require one nonempty trimmed `companyId` query value. Parse it as a hyphenated UUID. Run
`actor.require_company(cid)?`, then `state.store.get_company(cid).await?`, and only then resolve the plugin. Query the
config by `(plugin.plugin_key, cid)` regardless of the spelling in the path. The response uses the resolved registry
UUID. A missing row returns `200 null`. A saved row includes `id: null` and `lastError: null` because the port's table
has neither column. The timestamps are the row's original values. `configJson` is a display projection. A complete
replacement write cannot use the projection as its source of saved values.

```json
{"id":null,"pluginId":"uuid","companyId":"uuid","configJson":{"enabled":true},"lastError":null,"createdAt":"UTC timestamp","updatedAt":"UTC timestamp"}
```

Add `fn public_plugin_config(config: &Value, schema: Option<&Value>) -> Value` and a private recursive
`fn project_config_value(value: &Value, schema: &Value) -> Option<Value>`. The schema is the stored manifest's
`instanceConfigSchema`, used only to select public fields. Apply these rules in order.

1. Drop any object whose `type` is `secret_ref`, even with a malformed or absent `secretId`. Drop a schema node if its
   `format` is `secret-ref` or `password`, or its `writeOnly` is true. This also drops marked fields saved as plain text
   or legacy UUID strings. Omit dropped properties entirely.
2. Drop nodes with `$ref`, `$dynamicRef`, `allOf`, `anyOf`, `oneOf`, `not`, `if`, `then`, `else`, `dependentSchemas`,
   or `prefixItems`. Treat unsupported shapes as private. Never fetch schemas, guess branches, or use schema defaults.
3. For an object, visit only its actual keys present in the node's `properties` object. Before recursing, lowercase the
   ASCII letters in the key and remove non-ASCII-alphanumeric characters. Drop the key if the normalized form contains
   `secret`, `password`, `passwd`, `passphrase`, `token`, `credential`, `apikey`, `privatekey`, `authorization`,
   `connectionstring`, or `cookie`, or is exactly `pin`. Use the original key for schema lookup and output.
4. For an array, require an object `items` schema and recursively project each item, dropping excluded items and keeping
   order. For a scalar, require the matching explicit schema `type` (`boolean`, `string`, `number`, `integer`, or
   `null`). Treat an integer as a JSON number representable as `i64` or `u64`. Return strings only when the value equals
   an explicit `const` or `enum` entry in that schema node. Free-form stored text can carry credentials even when its
   field has a public name. The permitted string literals are already present in the installed manifest.
5. Accept an object node with `type: "object"` or with `properties` and no `type`, and an array node with
   `type: "array"` or with object `items` and no `type`. Any shape mismatch drops that value. A missing schema, a
   non-object root result, or an entirely excluded config yields `{}`. Do not resolve secrets, log raw config, copy
   unknown fields, or change the saved JSON. Missing optional fields in the response envelope are null.

**Jobs.** Resolve plugin, then accept no status or exactly `active`, `paused`, or `failed`. Use the registry UUID and
the optional filter in the store read. A known plugin with no matching definition returns `[]`. Scheduled job
definitions are instance-wide. Their `lastRunAt` and `nextRunAt` come from the definition row only. No runs or logs.

```json
[{"id":"uuid","pluginId":"uuid","jobKey":"sync","schedule":"0 * * * *","status":"active","lastRunAt":null,"nextRunAt":null,"createdAt":"UTC timestamp","updatedAt":"UTC timestamp"}]
```

**Rights**, evaluated before query errors or data lookups.

| Caller | Contributions, detail, health, jobs | Config |
|---|---|---|
| Nobody signed in | 401 `authentication required` | same |
| Agent of this company | 403 `board access required` | same |
| Agent of another company | 403 `board access required` | same |
| Viewer of selected company | allowed | allowed |
| Member of selected company | allowed | allowed |
| Effective instance administrator | allowed | allowed for any existing company |
| Local board | allowed | allowed for any existing company |
| Board with no membership and no instance administration | 403 `Company membership or instance admin access required` | same |
| Board with access only to another company, including a company-scoped board key | allowed | 404 `resource not found` |

The existing actor extractor populates `read_only_companies` only for mutations, so a viewer can use `require_company`
on GET. Data is shared by authorized board people in the same company. There is no user selector or user data here.

**Errors.** All use `ApiError` and body `{"error":"…"}`. The rights table specifies authentication and access errors.

| Input or failure | Status and text |
|---|---|
| Config `companyId` missing, blank, or repeated | 400 `"companyId" is required and must be a non-empty string` |
| Config company UUID malformed, unknown, or inaccessible | 404 `resource not found` |
| Plugin path cannot be decoded or plugin unresolved after preceding guards | 404 `Plugin not found` |
| Jobs single invalid status, including blank | 400 `Invalid status '<value>'. Must be one of: active, paused, failed` |
| Jobs repeated status or query extraction failure | 400 `Invalid status. Must be one of: active, paused, failed` |
| Unexpected store or row decoding failure | 500 `internal server error` |

Register in `routes_plugins::routes()`. Put `ui-contributions` alongside the other static paths and register the
four plugin paths in that same router. Add `.get(get_plugin_config_view)` to the existing config method router, keeping
its methods. In `lib.rs`, put four `get` entries after the `/api/plugins` entry in `ROUTE_CATALOG` (use the paths above
without query strings). Add `"get"` to the existing `/api/plugins/{id}/config` entry and describe both config methods.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4: tests

Add route tests under `routes_plugins.rs` `tests`, using `Store::connect_memory`, `AppState::new`, `routes().with_state`,
`send`, and `peered` from the pattern. Use `Config::from_getter(|_| None)` and no plugin directory. Seed registry and job
fixtures with bound SQL through `store.pool()` using the columns in step 1. Use JSON text `null` for a missing manifest
fixture. Use `create_company` and
`set_plugin_config` for config fixtures. For role checks use `Actor` values as in `plugin_scope_requires_the_matching_company_or_instance_authority`
and call the handlers directly. The viewer GET actor has the company in `memberships` and an empty `read_only_companies`.

| Test | Input | Expected |
|---|---|---|
| `plugin_reads_refuse_unsigned_and_agent_callers` | All five routes, no peer or credentials, then agent from A and B, with invalid query or missing plugin | Exact 401 or 403 before lookup or query validation |
| `plugin_reads_apply_board_and_company_rights` | Empty-membership board, viewer and member of A, effective administrator, local board, and A-scoped key. Request existing A, existing B, and nonexistent company config | Exact rights table. Unknown and inaccessible give identical 404. Viewer reads A over GET |
| `plugin_config_is_company_shared_and_person_independent` | Two distinct users who can reach A, and third user only in B. Different fixture configs for A and B | A users get identical A response, B user gets only B data. Supplying `userId` has no effect |
| `plugin_contributions_use_ready_manifests_and_declared_order` | Ready slot, legacy and nested launchers including duplicate, ready empty and null manifest, disabled slot, installation orders 1, 2 and null | Only ready contributors in install order, with the fixed UI entry name and declaration order. Empty registry gives `[]`. Static path never resolves as a key |
| `plugin_detail_resolves_uuid_before_key_with_key_fallback` | Real UUID also used as another row's key, UUID-like key with no matching UUID, plain key, unknown key, uninstalled row | UUID wins, both keys resolve where applicable, unknown gives exact 404 and uninstalled is readable. Assert full detail shape with false without worker |
| `plugin_health_uses_saved_checks_and_public_error` | Ready valid, ready missing manifest id, disabled with an error canary | Exact ordered check objects, healthy only for valid ready, null for no error and fixed text for error. Canary absent from both detail and health |
| `plugin_config_projects_only_public_fields_without_writing` | A's row with enabled flag, public enum, schema-marked plaintext and UUID, malformed nested ref, array with secret ref and public item, `writeOnly`, sensitive key, free-form string with a credential canary, unsupported schema branch, and undeclared field | Exact public projection and envelope. Read by key and UUID twice. Raw stored config and timestamps equal their pre-read values. No schema yields `{}` and no row yields `null` |
| `plugin_config_rejects_bad_company_before_plugin_lookup` | Missing, blank and duplicate `companyId`, malformed UUID, other company with a missing plugin, then usable company with a missing plugin | Exact 400 and 404 bodies in the specified order |
| `plugin_jobs_filter_only_the_resolved_plugins_definitions` | A plugin with active, paused, failed jobs and another plugin with a job. Call unfiltered, each filter, unknown, blank and repeated status, and unknown plugin with invalid status | Exact arrays and null timestamps, stable order on repeat, exact 400 for bad filter and 404 for missing plugin, no company run history |
| `instance_method_uses_only_a_running_instance` | In `plugin_worker.rs` `tests`, seed `WorkerRecord` with a test `Session` (`mpsc::channel`, `Shared::new()`, `pid: None`) and advertised `validateConfig`. Check company-only, stopped, running and unadvertised | False, false, true, false. The channel receives no request. No process spawns |

Check: `cargo test -j 8 -p paperclip-server --lib routes_plugins`, `cargo test -j 8 -p paperclip-server --lib instance_method_uses_only_a_running_instance`,
`cargo fmt --all -- --check`, and clippy from the guide.

## Differences from the original

- Original config GET returns the raw `configJson`, including secret-reference objects and any plaintext saved in those
  fields. Omit secret fields and reference objects. Project only declared public keys, and omit ambiguous schema shapes
  and free-form strings because legacy config may carry unclassified credentials.
- The existing Rust config row uses the manifest key internally and lacks a config UUID and error column. Return those
  two fields as null and use the registry UUID for the public `pluginId`.
- Use the port's board error bodies, effective administrator access and company-scoped key rules. Original anonymous
  denial is 403, agent denial carries remediation, and original config requires company membership even for a session
  administrator. Malformed and inaccessible company IDs use the port's 404. Both must leave plugin existence hidden.
- Detail uses the running instance worker only, because Rust isolates company incarnations. Detail and health use a
  fixed error message so instance views cannot echo arbitrary diagnostic text. Health uses null for an absent error.
- Job definitions are readable from the store even when scheduling is paused. The original has a 501 when optional job
  dependencies are absent, but supplies them in the app. Job lists have stable order, and database errors use the port's
  generic 500 body. Repeated status gives a fixed 400 body. Contributions break install-order ties by UUID.

For the coordinator's check in the original, see `server/src/routes/plugins.ts:382,787,971,2039,2187,2367,2634`,
`routes/authz.ts:185,212`, `services/plugin-loader.ts:1124`, `services/plugin-registry.ts:137,346`,
`services/plugin-job-store.ts:217`, `services/plugin-config-validator.ts`, `packages/shared/src/validators/plugin.ts`,
and `server/src/__tests__/plugin-routes-authz.test.ts:284,324`, `board-access-denial.test.ts:49`, and
`plugin-operational-reads-tenant-scope.test.ts:196`.
