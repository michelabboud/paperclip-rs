# W3-20b Connection reconnect + tool examples install/smoke

Frozen 2026-12-21 from a 6-lane research workflow + critic (research refs in
session 01a25bf0, workflow-run 01a299fb). TS source:
`server/src/routes/tool-access.ts` (routes :1909 install, :1930 smoke,
:2766 reconnect), `server/src/services/tool-access.ts`
(`reconnectGalleryApp` :3933, `installExample` :4366, `smokeExample` :4460,
`exampleRows` :1148, `smokeActor` :1520), services under
`server/src/services/tool-access/catalog/` (health.ts, publication.ts,
discovery.ts, failures.ts), `connections/setup-policy.ts`,
`connections/personal-identity.ts`, `connections/agent-grant.ts`,
`connection-credentials.ts`, `connection-credential-bindings.ts`,
`oauth/credential-store.ts`, `packages/shared/src/validators/tool-access.ts:557`.
Migration: NONE (all tables exist incl. `tool_runtime_slots` 0088).
Predecessor W3-20a landed (`routes_tool_onboarding.rs` finalize/finish/cancel).
Do not edit any `phase*_store.rs` ledger test, `VERSION`, or other docs.

Copy pattern: W3-20a module itself (guards, `sync_connection_bindings`,
`create_promoted_company_secret`, activity logging, in-module tests);
`routes_tool_gallery.rs` (`mcp_probe_tools` :815, `insert_catalog_entries` :2489);
`routes_tool_catalog.rs` (`publish_catalog` :278, health recorders);
`routes_tool_profiles.rs` (`decide_tool_access` :5518, policy_test audit
pairing :7047/:7104); `routes_secrets.rs` provider pattern.

## Frozen decisions

- OD-1 Extend `routes_tool_onboarding.rs` (same module, `routes()` gains 3
  routes) + 3 catalog entries in `lib.rs`. Promote to `pub(crate)` as needed:
  `sync_connection_bindings`, `create_promoted_company_secret` (same module,
  no-op), `publish_catalog` (routes_tool_catalog.rs), `write_policy_decision_audit`
  (routes_tool_profiles.rs). No new dependency.
- OD-2 Probe seam on AppState (W3-16 pattern): trait
  `ToolProbeHttp: Send+Sync` with
  `probe_tools(&self, endpoint: &GuardedEndpoint, headers: &[(String,String)]) -> ProbeFuture<Result<ProbeOutcome, ProbeFailure>>`
  where `ProbeOutcome { tools: Vec<Value>, suggested_name: Option<String> }`,
  `ProbeFailure { code: String, message: String, status: Option<u16> }`.
  Prod impl wraps gallery `mcp_probe_tools` (AuthChallenge → failure code
  `auth_challenge` w/ status; raw error → code from message). AppState gains
  one slot field defaulting to prod in `AppState::new`; tests inject fakes.
  ESCALATE if AppState literal constructions outside `new` break.
- OD-3 Health+refresh scope: `mcp_remote` probes live via OD-2 with decrypted
  header/url credential refs from connection+active grants (resolve like
  W3-16 `resolved_headers`; url from remote.url credential on connection
  config, sensitive-param-stripped). `local_stdio` with builtin synthetic
  template (`templateId == "paperclip.synthetic-todo-kv"`) returns the static
  synthetic descriptors (OD-6). `ai` purpose: health early-return, refresh
  422 `AI connections do not have a tool catalog`. `voice`: health repair
  early-return per TS health.ts:194 (builder reads exact write). All other
  transports (REST/native/BrowserUse/plugin/GitHub/AgentMail/generic stdio):
  probe/publish degrade to failure code `tool_connection_transport_unsupported`
  (422) — deferred loud to W3-09 Phase B (D14). No OAuth refresh-token
  exchange (D15).
- OD-4 Runtime slot: `tool_runtime_slots` table does NOT exist in Rust yet
  (W3-26 owns it; adding it now would need a migration off the frozen
  numbering). `runtimeSlot` is therefore `null` in every W3-20b response
  (D20). TS only materializes slots for local_stdio anyway; ensure/health
  mirror writes to slots are skipped with it.
- OD-5 Publish reuse: call promoted `publish_catalog` with tool descriptors
  from OD-2/OD-6 and the TS option semantics: reconnect
  `enableAllByDefault=true`, install none. After publish:
  `record_catalog_refresh_success` + audit `catalog_refresh` success
  `{discoveredCount, quarantinedCount}`. Audit rows via existing
  `insert_audit_event` (`NewToolAccessAuditEvent`, actor user from actor).
  Health audit `health_check` success `{transport}`.
- OD-6 Synthetic descriptors (install/smoke/local_stdio refresh): static
  six tools from TS :299 — list_items/get_value (readOnlyHint true),
  create_item/mark_done/set_value (write), delete_item (destructiveHint) —
  with descriptions/inputSchemas/annotations copied from TS bodies.
  Risk via TS `classifyRisk` port (descriptors.ts:197,217): name-based as
  research states; builder reads and replicates exactly.
- OD-7 Reconnect credential writes are sequential store ops (W3-20a D10),
  except all URL-placement match checks run BEFORE any write (D13).
  `writeConnectionCredential` port per field (connection-credentials.ts:56):
  existing secret found by seed ref secretId; user-scope + owner mismatch
  (ownerUserId = per_user fixed subject, else None) → 422 code
  `grant_credential_invalid` text `Reconnect this connection as its credential owner.`;
  rotate in place when scope matches mode (user+definition, or company when
  no owner) via `rotate_secret`; else create: company →
  `create_promoted_company_secret`-equivalent company secret
  (key `tool_app.<uuid>.<sanitized configPath>`); per-user → user secret via
  definition create-or-find by TS key derivation (builder reads
  createCurrentUserSecretValue), missing definition after create attempt →
  422 code `grant_credential_invalid` text
  `Reconnect this connection to restore its credential definition.`
- OD-8 Coded errors use the existing ApiError details variant (builder
  locates it in `error.rs`; body `{error, code, details:{code, ...}}`).
  If no such variant exists, ESCALATE with the finding.

## Contracts

### POST /tool-connections/{connectionId}/reconnect

Guard order (house D1): validate body → load accessible (missing/cross →
404 `Tool connection not found`; NOTE TS guard-internal pre-validate 404
`Connection management resource not found` is NOT replicated, D16) →
configure-access (W3-20a `require_configure_access`). Body strict:
`{credentialValues: {string(trim,min1,max200): string(min1)}}`, may be empty
object; invalid → 400 `{error:"Validation error"}` (house shape, no details).
Service order:
1. Retired Composio (rest_api + sourceTemplateKey=composio, or
   config.provider=composio) → 422 code `composio_broker_retired`, text
   `This legacy Composio connection is no longer supported. Add a new Composio MCP connection from Connectors, then remove this connection. Existing credentials and permissions are not migrated.`
2. Setup policy (W3-20a `assert_setup_enabled`, incl. memory-connector draft
   gate) → 403 texts/codes `connector_disabled` / `memory_connectors_disabled`.
3. status archived → 409 `Archived app connections cannot be reconnected`.
4. credentialSource vercel_connect → 409 code `vercel_connect_managed_externally`,
   text `Manage this connector in Vercel Connect, then run a Paperclip health check to verify it.`,
   details.manageUrl `https://vercel.com/connect`.
5. Field resolution: gallery tier (asset methods credentialFields via
   connection method for connection; no available method → 422
   `This app does not have an available connection method`) > stored tier
   (credentialRefs header/url mapped: label url=`MCP server URL`,
   Bearer key=`App key`, else key??name; configPath via
   `credentialRefConfigPath`; required=false) > fallback single
   `{label:"App key", configPath:"credentials.authorization", placement:header, key:"Authorization", prefix:"Bearer ", required:false}`.
   credentialConfigPath: `env.<key>` only local_stdio env placement else
   `credentials.<key>`. Provided = resolved fields with trimmed value
   non-empty; none → 400 `Enter a replacement credential to reconnect this app`.
6. per_user identity (personal-identity.ts): no actor user id → 403
   `Reconnect this personal connection as the user it belongs to`;
   fixed subject (`created_by_user_id` ?? retained personal-grant subject)
   != actor → 403 `Board users may only reconnect their own personal connection`;
   fixed subject != existing grant subject where TS distinguishes → 403
   `Only the existing personal identity can reconnect this connection`
   (builder follows TS :54-68 exactly). per_agent: exactly-one active agent
   grant else 409 code `connection_subject_agent_required` text
   `This connection has no agent to update. Connect it again and choose its agent.`
7. URL match pre-check (D13): any provided url-placement field failing
   `remoteUrlCredentialMatchesPublicUrl` → 400 code
   `mcp_remote_url_credential_mismatch` text
   `The replacement server URL must use the same endpoint as this connection.`
8. Writes (OD-7 per provided field, trimmed): accumulate
   credentialSecretRefs (replace by configPath, entry
   `{secretId, versionSelector:"latest", configPath, required:field.required??true, label}`)
   and credentialRefs for header-with-key/url fields (entry
   `{name:configPath, secretId, version:"latest", placement, key:field.key??"url", prefix:field.prefix??null}`).
   Grant writes: per_user upsert personal grant (refs, status active, clear
   revoked stamps; insert kind=user subject=fixed if absent); per_agent
   update agent grant refs + reauthorize authorizer fields (builder reads
   agent-grant.ts:48-69; delegations delete when externalId/authorizer
   changed); shared: neither. Connection: credentialRefs always replaced;
   credentialSecretRefs replaced only when no grant identity; lastError
   cleared. Then `sync_connection_bindings` with grant refs extra when
   grant identity present.
9. Health (OD-3): ai/voice early paths; else probe. Success:
   `record_connection_health(ok, <TS ok message>, now)` + slot ensure +
   audit success; continue. Failure: sanitize code →
   `record_connection_health(error,...)` + audit failure; throw coded error
   status via OD-8 mapping (422 codes list from failures.ts else 502),
   details `{code, connection, runtimeSlot, setupUrl?, reconnectUrl?}`
   (omit urls when unavailable, D17). Rotation already committed stays.
10. Refresh (OD-5, enableAllByDefault=true): probe again via OD-2 (or reuse
    health probe tools? TS discovers twice — builder reads; reuse health
    tools when same probe to avoid double call ONLY if TS-equivalent
    observable state matches; default: probe once, publish once, D18).
    Failure: record health error + audit `catalog_refresh` failure; throw
    coded error details `{code, setupUrl?, reconnectUrl?}` (NO connection/
    runtimeSlot). Success: 200 `{connection, runtimeSlot}` (connection from
    refresh re-read, runtimeSlot from health). Activity AFTER success only:
    `tool_app.reconnected` details `{healthStatus}`.

### POST /companies/{companyId}/tools/examples/{exampleId}/install

Guard: board gate + mutation access = active non-viewer (W3-20a helpers;
agent actor → 403 `An authorized connection management operation is required`).
Service: unknown example id → 404 `Tool example not found` (only
`safe-read-only-todo-kv` exists). Blocker (read-view semantics: not
local-trusted && public exposure) → 422
`Local stdio examples require a trusted MCP runtime host in authenticated public deployments.`
Sequence: upsert application (key
`paperclip.examples.safe-read-only-todo-kv`, type mcp_stdio, status active,
metadata {source:paperclip_example, exampleId, safeDefault:true}) → upsert
connection (name per read-view consts, transport local_stdio, status active,
enabled, config {templateId:`paperclip.synthetic-todo-kv`, exampleId,
safeDefault:true, quarantineNewEntries:true} for config+transport_config,
refs [], uid/connectionKind managed on insert) + ensure default org grant →
refresh via OD-6 synthetic publish (no opts) → promote
read-risk catalog entries to active+reviewed (stamps, quarantine cleared) →
upsert profile (key const, active, default deny, metadata
{source:paperclip_example, exampleId, safeDefault:true}) → replace profile
entries with read+active entries only (selector catalog_entry, include,
conditions {source:paperclip_example}) → upsert company binding (priority
100, metadata {source:paperclip_example, safeDefault:true}; update
priority/metadata only when present) → re-read summary.
Envelope `{example, created, application, connection, profile,
profileEntries, profileBinding, catalog}`; created = any created-or-no-prior-
binding; HTTP 201 if created else 200. `example` = read-view example row
shape; application/connection/profile projections = existing projectors.
Activity `tool_example.installed` details
`{created, applicationId, connectionId, profileId, profileEntryCount}`.

### POST /companies/{companyId}/tools/examples/{exampleId}/smoke

Guard: board-only pattern — `board_membership` + `require_active_non_viewer`
(viewer 403 `Viewer access is read-only`; NOT manager-gated, D19).
Service: unknown id → 404 `Tool example not found`. exampleRows lookup;
missing connection/profile/binding → 409
`Install this tool example before running smoke checks`. Catalog: stored
entries; empty → refresh (OD-6 synthetic publish) then re-read. readEntry =
first risk=read && status=active (toolName asc); deniedEntry = first
risk in (write,destructive) any status (toolName asc); either missing → 422
`Example smoke requires at least one read tool and one denied write/destructive tool`.
smokeActor: first company agent (list order) → agent actor; else board user
actor. Per check (allow_read_tool on readEntry expected allow;
deny_write_tool on deniedEntry expected deny): `decide_tool_access` with
sample arguments (replaceValue map: get_value {key:"project"},
set_value {key:"project",value:"paperclip"}, create_item {title:"Smoke test item"},
mark_done/delete_item {id:"todo-1"}, else {}) → `write_policy_decision_audit`
+ `insert_call_event` policy_decision pairing (copy policy_test fields).
Decide/audit throw → propagate as 500 (ApiError::internal from StoreError).
Check fields `{name, ok, toolName, expectedDecision, decision, reasonCode,
explanation, auditEventId, toolCallEventId}`; third check `audit_written`
`{name, ok, details:{auditEventIds, toolCallEventIds}}` ok iff both checks
have both ids. Envelope `{exampleId, ok, actor, connection, profile,
checks}` HTTP 200 even when ok=false. Activity `tool_example.smoke_run`
details `{ok, actor, connectionId, profileId, checks:[{name,ok,toolName,
decision,reasonCode}]}`.

### Registration + CI

`routes_tool_onboarding::routes()` gains the 3 POSTs; `lib.rs` catalog
entries ×3. CI: store lane already covers `tool_onboarding_store`; server
lane `routes_tool_onboarding` already added (W3-20a). Add store test only
if OD-4 op is new. Forbidden files untouched.

## DB ops

Reuse: `publish_catalog` internals (apply_catalog_chunk),
`record_connection_health`, `record_catalog_refresh_success`,
`rotate_secret`, `create_secret_wide`, `get_secret`, `list_secrets_by_ids`,
`insert_connection_grant` + grant update paths (add
`update_connection_grant_fields` only if no fit exists — builder inventories),
`create_tool_application`, `update_tool_application`, connection create op
used by W3-08 connect (builder locates), profile ops, `insert_audit_event`,
`insert_call_event`, `get_user_secret_value`, user-secret definition ops.
Add nothing for slots (OD-4/D20: table lands with W3-26).
ESCALATE if a needed table/column is missing — no migration.

## Steps

Each step: run its check; continue only on pass. Env prefix every cargo
command: `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0`.
Builder reads cited TS bodies before coding each step.

- S0 Promotions + fake-probe AppState slot + Detailed error variant. Check:
  `cargo check -j 8 -p paperclip-db -p paperclip-server`.
- S1 Reconnect (guard/body/service/health/refresh/activity). Tests
  `reconnect_*`: empty values 400 text; whitespace-only 400; archived 409;
  vercel 409 code; retired composio 422 code; shared rotate happy (secret
  rotated in place same id, connection refs replaced, secretRefs replaced,
  health ok via fake probe, catalog published enableAll, envelope keys
  {connection, runtimeSlot:null}, activity row); per_user happy (grant refs
  updated, connection secretRefs preserved verbatim, other-user 403 texts ×3
  cases); per_user foreign secret owner 422 code; per_agent happy + missing
  grant 409 code; url mismatch 400 code with zero writes; health probe
  failure → 502 (or 422 listed code) with rotation committed + health error
  persisted + no activity; viewer 403; non-creator member 403; cross-tenant
  404; bad body 400. Check:
  `cargo test -j 8 -p paperclip-server --lib routes_tool_onboarding -- --test-threads=4`.
- S2 Example install. Tests `install_*`: unknown id 404; blocker 422 text
  (seed deployment settings public+untrusted per read-view inputs);
  happy create (201, created true, envelope keys, app/conn/profile/binding
  rows, entries [get_value, list_items], read entries active, write entries
  quarantined, activity row); repeat install (200,
  created false, idempotent counts); viewer 403.
  Check: same lane.
- S3 Example smoke. Tests `smoke_*`: not installed 409; missing denied/read
  422 (seed catalog lacking write entries post-install state manipulation);
  happy (200 ok true, checks allow/deny/audit_written, audit+call-event rows
  written, activity row); viewer 403; unknown id 404.
  Check: same lane.
- S4 Registration already in S1-S3 code; verify catalog entries + fmt check
  scoped. Check: `cargo check -j 8 -p paperclip-server`.
- S5 Close-out (coordinator): clippy db+server `-D warnings`; regressions
  `routes_tool_onboarding routes_tool_catalog routes_tool_gallery
  routes_tool_connections routes_tool_connection_read_views
  routes_tool_profiles` + db `tool_onboarding_store tool_catalog_store`;
  commit, push `lane/w2-42-recovery-actions`, dispatch CI, confirm terminal.

## Divergences

- D13 Reconnect URL-match pre-check runs before any credential write
  (TS rolls back inside tx); observable only in vault side effects on
  multi-field failure.
- D14 Health/refresh probe+publish implemented for mcp_remote and builtin
  synthetic local_stdio only; other transports fail with
  `tool_connection_transport_unsupported` (422) — W3-09 Phase B owns the
  per-transport discovery substrate.
- D15 No OAuth refresh-token exchange before probe (TS refreshes when due);
  stored token used as-is.
- D16 Reconnect guard-internal pre-validate 404 text not replicated;
  house validate → 404 `Tool connection not found` → configure order (D1 family).
- D17 Health/refresh failure details omit setupUrl/reconnectUrl when the
  gallery definition provides none (TS always includes keys, possibly null —
  builder matches TS null-vs-absent per body read).
- D18 Health and refresh share one probe result (TS probes twice); failure
  text/code and DB writes equivalent for mcp_remote.
- D20 Runtime slot always `null` (OD-4): `tool_runtime_slots` lands with
  W3-26; TS only materializes slots for local_stdio connections.
- D19 Smoke viewer block uses house active-membership helper (same 403 text);
  cross-company smoke yields house 404 where TS yields 403 (D1 family).
