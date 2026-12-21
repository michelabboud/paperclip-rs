# W3-15 — Aggregator (Arcade) apps sync and discovery

Plan: frozen from the W3-15 research workflow (5 primaries + critic +
synthesis, coordinator rulings applied). TS: `server/src/routes/tool-access.ts:2441-2461`
(4 routes), `server/src/services/tool-access/catalog/aggregator-accounts.ts`
(sync/discovery service), `server/src/services/aggregator-app-discovery.ts:31-92`
(Arcade client + paging), `packages/shared/src/aggregator-apps.ts:17-50`,
`packages/db/src/schema/tool_connection_app_snapshots.ts` +
`tool_connection_app_syncs.ts`, tests `server/src/__tests__/aggregator-app-sync.test.ts`
+ `aggregator-app-discovery.test.ts`. Migration 0095 (expected next free;
re-verify tip at build start). Prerequisite W3-01 landed; tables designed
for W3-16 (Composio) reuse with no W3-16 migration. Composio and Executor
provider branches are NOT implemented here (W3-16 / deferred).

Copy patterns: primary `crates/paperclip-server/src/routes_tool_cloud_connector.rs`
Vercel half (ssrf trio `guard_remote_endpoint`+`pinned_client`+`guarded_request`
in `ssrf.rs:104/157/185`, vault credential_secret_refs merge, inline
`#[cfg(test)]` local_state/respond setup); secondary
`crates/paperclip-server/src/routes_tool_connections.rs:129-141` (routes()
registration) and its `KINDS` validator at `:50`. Registration anchors:
`crates/paperclip-server/src/lib.rs:85` (pub mod), `:335` (.merge),
`:846` ROUTE_CATALOG — catalog rows INCLUDED for all 4 routes (coordinator
ruling over the W3-12 waiver precedent).

## Frozen decisions

- **OD-1 migration 0095** (additive only, NO CHECK rebuild): create
  `tool_connection_app_snapshots` and `tool_connection_app_syncs` (SQL in
  S0). Snapshots unique `(company_id,connection_id,user_id,toolkit)` —
  `credential_key` NOT in the unique, overwritten on upsert. Syncs unique
  `(company_id,connection_id,user_id,credential_key)`. Both composite FK
  `(company_id,connection_id) -> tool_connections(company_id,id)` CASCADE
  plus company FK CASCADE. No other indexes. Three edits only: new
  `migrations/0095_aggregator_app_snapshots.sql`; MIGRATIONS tail tuple in
  `crates/paperclip-db/src/lib.rs`; `phase13_store.rs` len 94->95 +
  versions[94]. SQLite-only; PG mirror deferred (D8).
- **OD-2 substrate identity:** no new connection_kind, no
  `credential_source='arcade'`, no external_credential. Reuse
  `connection_kind='managed'`; Arcade iff `config.sourceTemplateKey='arcade'`
  AND `transport='mcp_remote'`. No provider column — provider derived from
  the connection ('arcade' this slice), so W3-16 reuses both tables
  unchanged. Discovery key = per-responsible-user vault secret
  (configPath `aggregatorDiscovery.apiKey`, definitionKey
  `arcade_discovery.{connectionId}`); `config.aggregatorDiscovery[userId]`
  holds only `{userId, secretId}`.
- **OD-3 gate order (all 4 routes):** (1) unauthenticated -> 401 house;
  (2) agent/board actor without a responsible user -> 403
  `{error:'Connection management requires a responsible user'}`;
  (3) connection missing/cross-company -> 404
  `{error:'Connection management resource not found'}` (guard text preempts
  any handler 404); (4) in-company actor lacking `tools:manage_connections`
  (local_implicit/instanceAdmin bypass, NO creator bypass) -> 403
  `{error:'Only a connection manager can configure apps and grant agent access'}`.
  Delegated agent passes iff its responsible user is a manager; secret
  owner = responsible userId. Other users' rows are scoped out by user_id,
  never 403-leaked.
- **OD-4 provider gate:** after OD-3, `sourceTemplateKey!='arcade'` or
  `transport!='mcp_remote'` -> 404 `{error:'Aggregator gateway not found'}`
  (GET/sync/refresh); PUT discovery non-arcade or archived -> 404
  `{error:'Arcade gateway not found'}`.
- **OD-5 validation (strict, unknown keys rejected):** sync body
  `{force?:bool=false}`; refresh body `{toolkits?:string[]}` each 1..200
  chars, max 64 items, default [] (validated then IGNORED for Arcade);
  discovery PUT `{apiKey, userId}` required, trimmed apiKey 1..8192 chars,
  userId 1..500. Failure -> 400 `{error:'Validation error'}` (TS zod
  details array dropped, D4). Missing body on POST sync/refresh = {}
  defaults.
- **OD-6 Arcade client contract:** base = origin ONLY of the connection
  endpoint (config `url ?? endpoint ?? remoteUrl`, resolved per-connection,
  NOT env; no ARCADE_* env exists). Hard gate `endpoint == https://api.arcade.dev`
  else the async job fails (OD-11). Parallel GETs:
  `/v1/admin/user_connections?user[id]=<enc>&limit=100&offset=N` and
  `/v1/tools?user_id=<enc>&limit=100&offset=N`; header `Authorization: Bearer <key>`
  ONLY (Arcade-User-ID is never a REST header; discovery key never joins
  MCP/invocation headers); 30s timeout; ssrf trio; NO retries. Key
  precedence: (1) stored discovery pair `config.aggregatorDiscovery[userId]`
  -> vault resolve by secretId+company+owner=responsibleUserId, missing
  secret -> job-fail 403-class, NO header fallback; (2) only if stored pair
  incomplete AND authKind api_key: key = resolved Authorization Bearer
  [REDACTED], userId = Arcade-User-ID resolved header. Missing either ->
  job-fail 'Set up Arcade account sync first'.
- **OD-7 paging + mapping:** `pages()` expects `{items:[objects],
  total_count?, total?, offset?}`; stop when collected>=total; page.offset
  must strictly increase (offset 0 with no total = done); short page ends
  only if total undefined/met; limit=100, max 100 pages else 'Provider
  inventory exceeded the discovery limit'; violations 'Incomplete provider
  inventory'. Tools filtered to `requirements.authorization.provider_id`
  present + toolkit (`tool.toolkit.name` ?? qualified_name prefix before
  `[._]`); accounts filtered `user_id==userId && provider_id==tool.provider_id`,
  id = `account.id ?? connection_id` else 'Malformed Arcade account';
  status ACTIVE iff `connection_status in {active,connected} &&
  requirements.met==true && token_status=='completed'`, else
  pending->INITIATED / failed->EXPIRED / else UNVERIFIED. Account JSON
  `{id, alias:provider_user_info.email??name??null, status, isDefault:false,
  appSlug, appName, managementUrl:'https://app.arcade.dev/'}`; access_token
  stripped. Dedupe (toolkit,id) prefer ACTIVE.
- **OD-8 MCP precondition dropped:** TS fires MCP tools/list first and
  filters to gateway-exposed tools. W3-15 ships REST-only (all inventoried
  tools kept), no MCP call. Deferred named slice W3-15b (D1).
- **OD-9 sync lifecycle:** DB status `syncing|ready|error|unsupported` ->
  wire `idle|syncing|ready|error` (unsupported/interrupted map to error;
  Arcade failures always 'error'). Lease: upsert sync row on
  UNIQUE(company,connection,user,credentialKey) only if (not syncing OR
  updated_at older than 4min) AND (force OR status!=ready OR
  last_completed_at null OR older than 5min TTL); lease_id=new_id(). No
  lease -> return current response, no job. POST sync/refresh and PUT
  discovery return 200 IMMEDIATELY with current snapshot (may show
  syncing); job runs async (tokio spawn); tests poll GET until
  status!=syncing. Forced sync still NO-OPS when discovery!=available
  (early return before lease).
- **OD-10 success write (single tx, lease+credentialKey still current else
  abort silently):** verify connection active+enabled; PRUNE-BY-UPDATE all
  snapshots for (company,connection,user,credential_key) ->
  accounts='[]', status='not_connected', checked_at=now, error_at=NULL
  (absent toolkits persist as empty rows, never DELETE); per app UPSERT on
  (company,connection,user,toolkit) setting accounts,
  status(ACTIVE->connected else not_connected), checked_at, error_at=NULL,
  credential_key=newKey; sync row -> ready, checked=total=apps.len(),
  failed=0, last_completed_at=now (guarded by lease_id). Old-credentialKey
  rows never pruned; hidden by key-filtered reads.
- **OD-11 failure write (job catch tx, lease still current else silent
  return):** stamp error_at=now on all snapshots for credential_key
  PRESERVING accounts/status; sync row status='error', failed=1. Upstream
  non-ok (401/403/429/5xx indistinguishable, body cancelled, never
  propagated/logged with token) maps internally to 502 text 'Arcade could
  not list your accounts. Check the project API key and Arcade user ID.';
  host/source errors 422 'Account sync requires an Arcade Cloud gateway',
  422 'Set up Arcade account sync first', 403 'Your Arcade discovery
  credential is unavailable' — all surface ONLY as later GET
  sync.status='error' + sync.error='Couldn’t finish checking Arcade apps.
  Refresh to try again.' (curly apostrophe verbatim).
- **OD-12 credential key:** sha256 hex of canonical JSON frozen as: sorted
  credential refs + discovery pair + endpoint origin + resolved-header
  fingerprint (hash only, never stored raw). Rotation changes key ->
  filtered reads empty until resync; old rows retained (test-pinned).
- **OD-13 discovery state (computed per GET, never stored):** connection
  !active||!enabled -> `{availability:'disabled',message:'Restore this
  gateway to check its accounts.'}`; else if !(stored pair complete) &&
  !(Arcade-User-ID header present && authKind=='api_key') ->
  `{availability:'setup_required',message:'Set up account sync to see your
  Arcade apps here.'}`; else `{availability:'available',message:null}`.
  Hostname NOT consulted here.
- **OD-14 response shape (all 4 routes 200 unless gate/validation/provider
  error):** `{provider:'arcade', apps:[{connectionId, toolkit,
  status:'connected'|'not_connected', accounts:[...], checkedAt, errorAt,
  provider:'arcade', appSlug, appName, freshness:'fresh'|'stale'}],
  discovery:{availability,message}, sync:{status:'idle'|'syncing'|'ready'|
  'error', coverage:'gateway_tools', checked, total, failed,
  lastCompletedAt, error:string|null}}`. freshness=stale iff
  discovery!=available || errorAt!=null || sync.error!=null ||
  !active||!enabled || checkedAt older than 5min. appSlug =
  `arcade:{connectionId}:{toolkit}`, appName=toolkit (D2). apps ORDER BY
  toolkit ASC (D3). No sync row -> sync idle/zeros/nulls. GET apps sets
  `Cache-Control: private, no-store` (GET only).

## Contracts

### GET /api/tool-connections/{connectionId}/aggregator/apps (manager, connections:read)
200 OD-14 body from key-filtered snapshots+sync row only; NO upstream call,
NO writes. Interrupted sync (syncing but lease expired >4min) reported wire
'error' with generic sync.error; row not mutated on read.

### POST /api/tool-connections/{connectionId}/aggregator/apps/sync (manager, connections:configure)
Body OD-5. discovery!=available -> 200 current OD-14, no lease/job. Else
acquire lease (OD-9), spawn job (OD-6..OD-11), 200 current OD-14
immediately. Repeated non-force within TTL on ready -> no-op 200.

### POST /api/tool-connections/{connectionId}/aggregator/apps/refresh (manager, connections:configure)
Body OD-5 validated, toolkits ignored. Identical to sync with force=true
(incl. discovery!=available early return).

### PUT /api/tool-connections/{connectionId}/aggregator/discovery (manager, connections:configure)
Body OD-5. Tx: require arcade && !archived else 404 'Arcade gateway not
found'; vault-write secret (definitionKey `arcade_discovery.{connectionId}`,
configPath `aggregatorDiscovery.apiKey`, reuse existing ref, owner =
responsible userId — if the Rust vault helper cannot take an owner, ESCALATE
at S6 and stop, do not improvise); merge
`config.aggregatorDiscovery[userId]={userId,secretId}`; plaintext never in
config/refs; disabled-but-not-archived still vault-writes then sync
early-returns; activity `tool_connection.account_sync_configured`
`{provider:'arcade'}`; then forced sync; 200 current OD-14.

### Store ops (crates/paperclip-db/src/lib.rs; begin_write for writes, ?-binds, fmt_time(now())/new_id())
`ToolConnectionAppSnapshotRow{id,company_id,connection_id,user_id,
credential_key,toolkit,status,accounts,checked_at,error_at}`;
`ToolConnectionAppSyncRow{id,company_id,connection_id,user_id,credential_key,
lease_id,status,checked:i64,total:i64,failed:i64,last_completed_at,updated_at}`;
`list_app_snapshots(company,connection,user,credential_key)->Vec<Row>` ORDER
toolkit; `upsert_app_snapshot(row)->Row`;
`prune_app_snapshots(company,connection,user,credential_key,now)`;
`stamp_app_snapshot_errors(company,connection,user,credential_key,now)`;
`get_app_sync(company,connection,user,credential_key)->Option<Row>`;
`acquire_app_sync_lease(company,connection,user,credential_key,lease_id,now,
force)->Option<Row>`; `finish_app_sync(sync_id,lease_id,status,checked,total,
failed,last_completed_at,now)->bool` (lease-guarded).

### Shared-edit ledger
(1) migration 3 edits OD-1 (phase13 len 94->95, versions[94]); (2) server
lib.rs: `pub mod routes_tool_arcade;` alphabetical block, `.merge(...)`
after cloud-connector merge, 4 ROUTE_CATALOG rows; (3) CI
`.github/workflows/ci.yml`: explicit --test entry for the new db store test
file + one line `cargo test -j 8 -p paperclip-server --lib routes_tool_arcade`.
New files: `crates/paperclip-server/src/routes_tool_arcade.rs`,
`crates/paperclip-db/tests/tool_arcade_store.rs`. FORBIDDEN never-edit /
ESCALATE: db tests store.rs, phase19_store.rs, phase27_store.rs,
phase31_store.rs, phase32_store.rs, phase36_store.rs, phase37_store.rs,
phase44_store.rs.

## Steps

- **S0** Migration 0095 + registration + catalog + CI lines. SQL:
  snapshots(id TEXT PK, company_id TEXT NOT NULL REFERENCES companies(id)
  ON DELETE CASCADE, connection_id TEXT NOT NULL, user_id TEXT NOT NULL,
  credential_key TEXT NOT NULL, toolkit TEXT NOT NULL, status TEXT NOT NULL
  CHECK(status IN ('connected','not_connected')), accounts TEXT NOT NULL
  DEFAULT '[]', checked_at TEXT NOT NULL, error_at TEXT,
  UNIQUE(company_id,connection_id,user_id,toolkit),
  FOREIGN KEY(company_id,connection_id) REFERENCES
  tool_connections(company_id,id) ON DELETE CASCADE);
  syncs(id TEXT PK, company_id NOT NULL REFERENCES companies(id) CASCADE,
  connection_id TEXT NOT NULL, user_id TEXT NOT NULL, credential_key TEXT
  NOT NULL, lease_id TEXT NOT NULL, status TEXT NOT NULL
  CHECK(status IN ('syncing','ready','error','unsupported')), checked
  INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0, failed
  INTEGER NOT NULL DEFAULT 0, last_completed_at TEXT, updated_at TEXT NOT
  NULL, UNIQUE(company_id,connection_id,user_id,credential_key), same
  composite FK CASCADE). Check: cargo check -p paperclip-db -p
  paperclip-server; phase13_store green (len 95, versions[94]); migration
  replay + cross-company composite-FK reject test.
- **S1** Store rows/ops per Contracts. Check: `arcade_store_roundtrip_
  upsert_prune_stamp`, `arcade_store_lease_guards` (second acquire None;
  expired lease reclaimable; force/TTL predicate),
  `arcade_store_cross_company_fk_rejects` — in-memory DB only.
- **S2** Arcade client in routes_tool_arcade.rs: transport fn injectable
  (default ssrf-trio impl; tests inject fake returning fixture JSON keyed
  by path, asserting Bearer header and that discovery key never appears on
  non-Arcade calls), pages()+mapping OD-6/OD-7, credential_key OD-12.
  Check: `arcade_client_paginates_101_and_strips_token`,
  `arcade_client_incomplete_pages_rejected`,
  `arcade_client_non_ok_is_generic_502`,
  `arcade_client_filters_foreign_user_and_tool`,
  `arcade_client_status_derivation`.
- **S3** GET apps route + gate OD-3/OD-13/OD-14. Check:
  `arcade_apps_get_requires_manager`, `arcade_apps_get_cross_company_404_masked`,
  `arcade_apps_get_other_user_empty`, `arcade_apps_get_cache_control_private`.
- **S4** POST sync + async job OD-9..OD-11. Check:
  `arcade_sync_success_prunes_absent_toolkits_and_upserts`,
  `arcade_sync_failure_retains_stale_stamps_error_at_no_token_leak`,
  `arcade_sync_wrong_host_async_error`,
  `arcade_sync_repeated_nonforce_dedupes`,
  `arcade_sync_discovery_unavailable_no_job`.
- **S5** POST refresh (=forced sync, toolkits ignored). Check:
  `arcade_refresh_forces_ready_sync_and_ignores_toolkits`,
  `arcade_refresh_validation_bounds`.
- **S6** PUT discovery (vault write, config merge, activity, forced sync).
  Check: `arcade_discovery_put_vaults_key_never_plaintext`,
  `arcade_discovery_put_refused_non_manager_and_agent_without_responsible`,
  `arcade_discovery_validation_empty_oversize_extra_key`,
  `arcade_discovery_put_non_arcade_404`,
  `arcade_discovery_rotation_hides_then_resyncs`.
- **S7** Close-out. Check: scoped rustfmt on touched files + `cargo fmt
  --check`; clippy db+server --all-targets -D warnings; regressions
  routes_tool_connections + phase13_store + new lanes green; commit/push/CI.

## Divergences

D1 MCP tools/list precondition + gateway-tool filtering dropped (deferred
W3-15b; sync may include non-gateway tools). D2 appSlug/appName identity
form (no TS catalog ported; known-slug mapping deferred to W3-15b). D3
apps[] toolkit-ASC order frozen (TS select unordered). D4 validation
details[] dropped (house single {error}). D5 manager 403 text frozen at
handler layer (TS guard authorize() may preempt in-company; text
TS-undetermined). D6 credential_key fingerprint simplified (OD-12). D7
live Arcade REST transport implemented but inert in tests (injected fake
only, no network; host gate api.arcade.dev rejects loopback stubs). D8
SQLite-only migration (PG mirror deferred). Deferred named: W3-15b (MCP
precondition/filtering + catalog slug map); W3-16 Composio branches reuse
tables; Executor branch deferred unnamed-lane.
