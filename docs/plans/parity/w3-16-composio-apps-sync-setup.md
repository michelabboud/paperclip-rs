# W3-16 — Composio apps sync and account setup

Plan: frozen from the W3-16 research workflow (5 primaries + critic +
synthesis, coordinator rulings applied). TS: `server/src/routes/tool-access.ts:2463-2493`
(5 legacy routes under `/api`), `server/src/services/tool-access/catalog/aggregator-accounts.ts:441-566`
+ `:91-251` (legacy list/sync/refresh/manage/setup), parser
`server/src/services/composio-app-setup.ts`, shared schemas
`packages/shared/src/composio-app-setup.ts`, tests
`server/src/__tests__/composio-add-account-link.test.ts`. Prerequisite
W3-15 landed. **No migration** (0095 tables reused unchanged; re-verify tip
at build start). Generic `/aggregator/*` composio parity is deferred to
W3-16b (D1); the W3-15 arcade handlers and their 404 pins stay unchanged.

Copy pattern: `crates/paperclip-server/src/routes_tool_arcade.rs`
(registration, gate shape, lease lifecycle, FakeHttp test pattern);
secondary `crates/paperclip-server/src/ssrf.rs` trio as-is.

## Frozen decisions

- **OD-1 no migration.** 0095 snapshots/syncs are provider-free and reused
  unchanged: no MIGRATIONS edit, no phase13_store.rs edit, never edit older
  migrations.
- **OD-2 architecture:** NEW module `crates/paperclip-server/src/routes_tool_composio.rs`,
  NOT in-place generalization of the arcade handlers. Legacy surface
  diverges: validate-before-manager precedence, strict manager, legacy
  `{apps,sync}` envelope, no-prune bounded sync job, three-way refresh.
- **OD-3 gate order (all 5 legacy routes):** (1) unauthenticated -> 401
  house; (2) strict body validation -> 400 `{error:'Validation error'}`
  (details[] dropped, D2) — bad body beats manager/company errors;
  (3) actor without responsible user -> 403 `{error:'Connection management
  requires a responsible user'}`; (4) connection missing/cross-company ->
  404 `{error:'Connection management resource not found'}` (guard text,
  same freeze as W3-15); (5) STRICT manager: local_implicit or
  instanceAdmin bypass, else responsible user must hold
  `tools:manage_connections` (owner/admin role alone FAILS; do NOT reuse
  `is_manager_quiet` here) -> 403 `{error:'Only a connection manager can
  configure apps and grant agent access'}`. Other users' rows scoped out
  by user_id, never leaked. (Guard-internal precedence is TS-undetermined;
  D9.)
- **OD-4 provider/gateway gates:** GET list: `sourceTemplateKey!='composio'`
  -> 404 `{error:'Composio gateway not found'}` (no transport/active check
  at list). All upstream paths: not(sourceTemplateKey=composio AND
  transport=mcp_remote AND status=active AND enabled) -> 422
  `{error:'Connect your Composio gateway first'}`; no active
  `COMPOSIO_MANAGE_CONNECTIONS` catalog entry for the connection (DB
  `tool_catalog_entries`, status active) -> 422 `{error:'Refresh your
  Composio gateway's actions before configuring this app'}`. Missing
  endpoint (config url/endpoint/remoteUrl chain empty) counts as gateway
  not open (422 first text). Credential-key drift mid-operation -> 409.
  Path `:toolkit` catalog check -> 404 `{error:'This Composio app is not
  in the catalog'}` (membership per OD-6).
- **OD-5 validation (strict, unknown keys rejected):** sync
  `{force?:bool=false}`; refresh `{toolkits?:string[]}` each 1..200 chars,
  max 64, default []; accounts discriminated `{action:'add'}` |
  `{action:'rename',accountId 1..200,alias trimmed 1..100}` |
  `{action:'remove',accountId 1..200}`; setup `{action:'start'|'status'|
  'complete'}` only. Missing body on sync/refresh = {} defaults.
- **OD-6 toolkit catalog data:** generate Rust const data in S0 from TS
  `packages/shared/src/composio-search-catalog.json` +
  `arcade-app-catalog.json`, replicating `aggregator-app-catalog.ts`
  add()/identity logic exactly: `COMPOSIO_APP_TOOLKITS` = composio
  toolkits[][0] (1581 entries) for the full sync set; membership set =
  aliases ∪ route toolkits of entries holding a composio route, for
  catalog checks. Generated file header states provenance + TS source
  commit files. Test pins count >1500 and alias membership.
- **OD-7 external transport (MCP, not REST):** POST JSON-RPC tools/call
  `{name:'COMPOSIO_MANAGE_CONNECTIONS', arguments:{toolkits:[{name,
  action:list|add|rename|remove, account_id?, alias?}]}}`, id
  `paperclip-app-setup-{uuid}`, batches of 32, to endpoint
  `config.url ?? config.endpoint ?? config.remoteUrl` (no Rust host
  allowlist, no env). Via ssrf trio as-is. No tools/list in this path;
  catalog-refresh remoteTools is out of scope (OD-4 DB gate instead).
  Retired REST broker connections stay rejected by OD-4 gates.
- **OD-8 headers/session/timeout/retry:** headers = projected headers
  (credential_secret_refs `headers.*` resolved values; plain
  credential_refs values) UNION oauth.access_token ref ->
  `Authorization: Bearer <token>` only if unset; URL-placement credential
  (`remote.url` ref): public URL must match secret public URL exactly
  (origin+path+non-sensitive query) else 422
  `{error:'mcp_remote_url_credential_mismatch'}`... frozen wire: 422 with
  error text `URL credential does not match the connection endpoint`
  is NOT frozen — use ApiError validation with code text
  `mcp_remote_url_credential_mismatch` as the error string (D11).
  Per-call timeout 30s. Retry ONLY list batches on HTTP 400/404:
  re-initialize session (POST initialize, capture Mcp-Session-Id,
  notifications/initialized) and retry once with same id; mutations never
  retry. Non-ok HTTP -> 502 `{error: <list|mutation text>, code:
  'composio_app_setup_failed'}` list text 'Composio could not check this
  app. Reconnect the gateway if its sign-in expired.' vs mutation text
  'Composio has not confirmed this change. Refresh the accounts before
  trying again.'; HttpError envelope code field: house ApiError has no
  code field — freeze `{error}` only plus status (D2-class divergence,
  recorded D11). Upstream body never exposed.
- **OD-9 parsers (port `composio-app-setup.ts` exactly):** payloadsFrom
  accepts root/structuredContent/content-text-JSON; root
  error/isError/success===false/successful===false/error -> 422
  'Composio could not configure this app. Check the app in Composio and
  try again.'. `composioAppAccounts` (depth<=12, visited<=20000;
  selection EXCLUDES entry.name) keeps only {id (string 1..200 else whole
  result incomplete), alias (slice 100 else null), status (upper slice 40
  else UNKNOWN), isDefault}; incomplete/unobserved -> 422 'Composio did
  not return a complete account list. Refresh the accounts before trying
  again.'; selected-node error -> 422 'Composio could not check this app.
  Refresh its accounts before trying again.'. `composioAppSetupResult`
  (selection INCLUDES entry.name) connected iff selected AND
  ((status==ACTIVE) OR connected===true); else authorization_required iff
  trusted link, else not_connected. Trusted link = first redirect_url
  only, https, host exactly connect.composio.dev, path prefix /link/, no
  embedded credentials/fragment, walker depth<=10 visited<=500 max 8.
- **OD-10 credential_key (composio only):** sha256 hex over grant id +
  sorted vault grant refs with secret versions + discovery record if
  present + resolved endpoint + credentialPolicy + oauth.connectedAt;
  EXCLUDES projected headers/managementUrl. Opaque: byte-equality with TS
  not required; rotation must hide old snapshots while rows persist.
  Grant source: shared-policy non-oauth connections use connection refs
  (grant null, as TS usesConnectionRefs); otherwise resolve the
  connection grant via existing grant ops filtered by connection —
  if no grant substrate can identify it at S2, ESCALATE and stop, do
  not silently fall back to the arcade fingerprint.
- **OD-11 response shapes:** GET 200 `{apps, sync}` ONLY (no
  provider/discovery/freshness/appSlug). Snapshot `{connectionId,
  toolkit, status:'connected'|'not_connected', accounts:[{id, alias,
  status, isDefault}], checkedAt, errorAt}`; connected iff any account
  ACTIVE. Sync `{status:'idle|syncing|ready|error',
  coverage:'supported_catalog', checked, total, failed, lastCompletedAt,
  error}`; interrupted (syncing lease >4min) -> error 'App checks were
  interrupted. Refresh to try again.'; stored error/unsupported -> error
  'Couldn’t finish checking Composio apps. Refresh to try again.' (curly
  apostrophe verbatim). GET sets `Cache-Control: private, no-store`.
  Apps ORDER BY toolkit ASC (D5). Accounts/setup responses carry NO sync
  block: setup `{status, authorizationUrl?}`; accounts add
  `{status:'authorization_required', authorizationUrl, apps}`; rename/
  remove `{...setupResult, apps}`; apps = cached snapshot list (full,
  key-filtered).
- **OD-12 sync lifecycle (POST /composio/apps/sync, async):** OD-4 gates
  run synchronously (422s are HTTP errors). Toolkit set =
  dedup(cached-with-accounts ∪ COMPOSIO_APP_TOOLKITS). Lease via existing
  acquire op (4min/5min predicate; force does NOT steal fresh syncing).
  No lease -> 200 current. Lease -> spawn, 200 immediately (may show
  syncing). Job per batch of 32: re-open gateway, credential-key drift
  aborts as conflict, manage(list) tolerateErrors=true (per-toolkit
  failure stamps that snapshot's errorAt preserving accounts via single
  stamp op, failed++ continue), upsert per toolkit (disconnected app
  written empty accounts/not_connected by its list result; NEVER prune),
  4min deadline at batch boundary -> error finish. Whole-batch throw:
  bounded stamp (error_at=now only on snapshots checked_at<=started_at),
  finish error. Finish ready iff failed==0 else error.
- **OD-13 refresh/setup/accounts:** POST /refresh is SYNCHRONOUS:
  catalog-check each requested toolkit FIRST -> 404 (before gateway
  422s); set = dedup(requested ∪ cached-with-accounts ∪ audit-history
  toolkits: last <=128 `tool_connection.upstream_app_setup` audit events
  for the actor on this connection); empty toolkits[] still refreshes
  that known set (NOT full catalog); sequential batches of 32,
  tolerate=false (first failure aborts, prior batches persisted, manage
  error propagated as HTTP response); no lease touched; 200 after.
  POST /{toolkit}/setup: catalog 404; ALWAYS manage(list) first (writes
  snapshot); start + not connected -> manage(add); add result
  not_connected -> 422 `{error:'Composio did not return a sign-in link
  for this app. Manage it in Composio to check its setup requirements.',
  code:'composio_sign_in_link_missing'}` (code dropped per D11 freeze,
  error text verbatim); else setup result. status = list only. complete
  = list only; !=connected -> 409 'Finish connecting this app in
  Composio, then check again'; gateway no longer active/enabled -> 409
  'The gateway is no longer active. Restore it before connecting this
  app.'. Start when connected is idempotent (no add). Success writes
  audit `tool_connection.upstream_app_setup {toolkit,action,status}`
  (feeds refresh union; failed starts write none). POST
  /{toolkit}/accounts: catalog 404; rename/remove pre-list must contain
  accountId else 404 'This account is no longer available in the
  selected Composio app' (pre-list failure writes nothing); activity
  `tool_connection.upstream_account_<action>_requested` before mutation;
  single mutation; add -> trusted link else 422 'Composio did not return
  a sign-in link. Check the app in Composio.' and returns
  authorization_required even if ACTIVE exists; rename/remove post-list
  verify (removed absent / alias matches) else 409 'Composio has not
  confirmed this change. Refresh the accounts before trying again.';
  audit failure `provider_unconfirmed` ONLY on manage() throw (add
  link-missing 422 writes no audit); success activity
  `tool_connection.upstream_account_<action>`. No composio path creates
  grants, connections, allowedTools, or config writes.
- **OD-14 store ops:** REUSE unchanged: list_app_snapshots,
  app_snapshot_statuses, upsert_app_snapshot, get_app_sync,
  acquire_app_sync_lease, finish_app_sync, insert_audit_event,
  list_company_catalog_entries (filter in route layer). ADD (no
  migration): `stamp_app_snapshot_errors_bounded(company,connection,
  user,credential_key,now,cutoff)`; `stamp_app_snapshot_error(company,
  connection,user,credential_key,toolkit,now)` (existing rows only);
  `list_app_setup_audit_toolkits(company,connection,actor_user_id,
  limit=128)->Vec<String>` recent-first deduped from
  tool_access_audit_events action='tool_connection.upstream_app_setup'
  details.toolkit.

## Contracts

### GET /api/tool-connections/{connectionId}/composio/apps (connections:read, strict manager)
200 OD-11 from credential_key-filtered snapshots+sync row; read-only.

### POST /api/tool-connections/{connectionId}/composio/apps/sync (connections:configure)
Body OD-5; OD-4 gates synchronous; lease-or-current OD-12; 200 OD-11
immediately.

### POST /api/tool-connections/{connectionId}/composio/apps/refresh (connections:configure)
Body OD-5; synchronous OD-13; 200 OD-11 after all batches succeed.

### POST /api/tool-connections/{connectionId}/composio/apps/{toolkit}/accounts (connections:configure)
Body OD-5; OD-13; 200 `{status, authorizationUrl?, apps}`, no sync block.

### POST /api/tool-connections/{connectionId}/composio/apps/{toolkit}/setup (connections:configure)
Body OD-5; OD-13; 200 `{status, authorizationUrl?}`.

### Registration + CI
lib.rs: `pub mod routes_tool_composio;` alphabetical, `.merge(...)` after
arcade merge, AppState slot `composio_http: Arc<dyn ComposioMcpHttp>`
(prod SsrfComposioMcpHttp::new(allow_private)), ROUTE_CATALOG +5 rows.
ci.yml: `--test tool_composio_store` on db ledger line + line
`cargo test -j 8 -p paperclip-server --lib routes_tool_composio`.
FORBIDDEN never-edit/ESCALATE: older migrations; VERSION/CHANGELOG/
README; db tests store.rs, phase19_store.rs, phase27_store.rs,
phase31_store.rs, phase32_store.rs, phase36_store.rs, phase37_store.rs,
phase44_store.rs; phase13_store.rs (no migration); routes_tool_arcade.rs
handlers/tests; routes_tool_gallery.rs; ssrf.rs.

## Steps

- **S0** Catalog data generation + 3 db ops + store tests + registration
  wiring (module file with full handlers lands across S3-S6; S0 adds
  module skeleton ONLY with transport trait/client types so registration
  compiles — no placeholder handlers). Check: cargo check both crates;
  `composio_store_bounded_stamp_respects_cutoff`,
  `composio_store_stamp_single_preserves_accounts`,
  `composio_store_audit_history_filters_company_connection_actor_action_limit128`,
  `composio_store_cross_company_fk_rejects`,
  `composio_catalog_membership_alias_and_route_toolkit`.
- **S1** MCP client + parsers (OD-7/OD-8/OD-9). Check:
  `composio_parser_nested_structured_and_text_shapes`,
  `composio_parser_incomplete_account_id_is_422`,
  `composio_parser_truncates_alias_status_drops_oversize`,
  `composio_parser_connected_true_unselected_does_not_count`,
  `composio_parser_entry_name_only_in_setup_result`,
  `composio_link_trusted_host_only_untrusted_rejected`,
  `composio_link_iserror_throws_could_not_configure`,
  `composio_client_list_400_retries_once_mutation_never`,
  `composio_client_non_ok_is_502_no_body_leak`.
- **S2** credential_key + endpoint/headers (OD-8/OD-10; ESCALATE gate on
  grant substrate). Check: `composio_key_rotates_on_secret_version_endpoint_and_grant_swap`,
  `composio_key_excludes_projected_headers_and_management_url`,
  `composio_rotation_hides_snapshots_rows_persist`,
  `composio_url_credential_mismatch_422`,
  `composio_oauth_bearer_only_when_unset`.
- **S3** GET legacy route (OD-3/OD-4/OD-11). Check:
  `composio_get_requires_strict_manager_owner_alone_refused`,
  `composio_get_cross_company_masked_404`,
  `composio_get_other_person_empty`,
  `composio_get_non_composio_404_composio_gateway_not_found`,
  `composio_get_read_only_no_upstream_no_writes`,
  `composio_get_interrupted_and_stored_error_texts`,
  `composio_get_cache_control_private_no_store`,
  `composio_get_coverage_supported_catalog`.
- **S4** POST sync async job (OD-12). Check:
  `composio_sync_success_batches_of_32_upserts_connected`,
  `composio_sync_partial_failure_retains_stale_counts_failed`,
  `composio_sync_catch_stamps_only_cutoff_rows`,
  `composio_sync_disconnect_empties_accounts_not_connected_never_prunes`,
  `composio_sync_repeated_force_does_not_steal_fresh_lease`,
  `composio_sync_ttl_skip_and_expired_lease_reclaim`,
  `composio_sync_deadline_exceeded_finishes_error`,
  `composio_sync_gateway_gates_422_first_connect_and_refresh_actions`,
  `composio_sync_other_user_isolated_no_grants_created`,
  `composio_sync_credential_drift_aborts`.
- **S5** POST refresh synchronous (OD-13). Check:
  `composio_refresh_requested_union_cached_union_audit128`,
  `composio_refresh_empty_uses_known_set_not_full_catalog`,
  `composio_refresh_bad_toolkit_404_before_gateway_422`,
  `composio_refresh_first_failure_aborts_prior_batches_persisted`,
  `composio_refresh_touches_no_lease`,
  `composio_refresh_validation_bounds_extra_key_oversize_toolkit`.
- **S6** POST accounts + setup (OD-13). Check:
  `composio_setup_start_list_then_add_returns_trusted_link`,
  `composio_setup_start_missing_link_422_code_composio_sign_in_link_missing`,
  `composio_setup_start_connected_idempotent_no_second_add`,
  `composio_setup_status_list_only`,
  `composio_setup_complete_not_connected_409`,
  `composio_setup_complete_gateway_inactive_409`,
  `composio_accounts_add_active_still_returns_link`,
  `composio_accounts_add_missing_or_untrusted_link_422_no_audit`,
  `composio_accounts_rename_remove_prelist_404`,
  `composio_accounts_rename_remove_postlist_unconfirmed_409`,
  `composio_accounts_mutation_never_retried_on_400`,
  `composio_setup_accounts_bad_input_strict_and_catalog_404`,
  `composio_setup_accounts_other_company_masked_and_other_person_refused`,
  `composio_accounts_repeated_add_calls_upstream_each_time_not_idempotent`,
  `composio_setup_accounts_create_no_grants_or_config_writes`.
- **S7** Close-out: scoped rustfmt + fmt --check; clippy db+server
  --all-targets -D warnings; regressions routes_tool_arcade (incl. generic
  404 pins unchanged), phase13_store, tool_composio_store, new lane;
  commit/push/CI.

## Divergences

D1 generic /aggregator/* composio DEFERRED to W3-16b (composio connections
keep Rust 404 'Aggregator gateway not found' there; pins unchanged). D2
validation details[] + HttpError code fields dropped (house {error}).
D3 strict manager frozen for legacy composio only; arcade quiet-manager
divergence pre-existing, retro-fix out of scope. D4 credential_key opaque
simplification (OD-10). D5 apps toolkit-ASC order frozen (TS unordered);
legacy accounts store only {id,alias,status,isDefault}. D6 telemetry
app_linked/requested NOT emitted (no emitter); DB audit + activity_log
writes implemented. D7 live MCP call-through implemented but inert in
tests (fake only); live envelopes unverified. D8 SQLite-only on 0095.
D9 managementGuard internal precedence TS-undetermined; handler-layer
order frozen in OD-3. D10 stateless-per-call session initialize accepted
(re-init + retry-once list semantics hold). D11 URL-credential mismatch
wire text uses code string as error (TS 422 code envelope not ported).
