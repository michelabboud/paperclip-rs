# W3-20a Connection onboarding finish + first-sign-in cancel

Frozen 2026-12-21 from a 6-lane research workflow + critic (research refs in
session 01a25bf0, workflow-run 01a299b9). TS source: `server/src/routes/tool-access.ts`,
`server/src/services/tool-access.ts`, `server/src/services/tool-access/oauth/access-finalization.ts`,
`server/src/services/tool-access/connections/first-sign-in.ts` + `removal.ts`,
`packages/shared/src/validators/tool-access.ts`, `packages/shared/src/types/tool-access.ts`.
Split: W3-20b = reconnect + example install + smoke (own plan, after this lands).
Migration: NONE (wave-3-split.md:268). Tip at freeze: 0095. Re-verify at S0;
if any step proves a migration/column is needed, stop and ESCALATE. Do not edit
`crates/paperclip-db/tests/phase13_store.rs` or any other ledger test.

Copy pattern: primary `crates/paperclip-server/src/routes_tool_gallery.rs`
(guards `is_manager_quiet`/`require_active_non_viewer`, validate shape, activity
writes, in-module test setup). Secondary `crates/paperclip-server/src/routes_tool_profiles.rs`
(profile/policy JSON projections, binding shapes). DB op style:
`crates/paperclip-db/src/lib.rs` existing profile/policy/secret ops; writes via
`self.begin_write().await?`, `?` binds, `fmt_time(now())`, `new_id()`.

## Frozen decisions

- OD-1 New module `crates/paperclip-server/src/routes_tool_onboarding.rs`;
  routes via one `.merge(...)` + one catalog entry per address in
  `crates/paperclip-server/src/lib.rs` (3-edit rule). Activity rows via existing
  `log_activity` db op. No new dependency.
- OD-2 Guards map to house substitutes (standing W3-08 D3 divergence):
  `managementGuard("connections:configure",{personal:true})` is NOT ported; use
  board gate (`require_company_board`-style masked helpers from gallery) +
  `is_manager_quiet` + `permission_held("tools:manage_connections")` +
  `require_active_non_viewer`. Configure-access check (all 3 routes), in order:
  active membership (403 `User does not have active company access`), non-viewer
  (403 `Viewer access is read-only`), then creator-or-manager else 403
  `Only the connection creator or a connection manager can configure, reconnect, or delete this connection`.
  Manager = local-implicit/instance-admin or `tools:manage_connections`;
  creator = board caller with `created_by_user_id == actor user id`.
- OD-3 Order per route: house board gate → validate body → load connection →
  configure-access. TS runs managementGuard (incl. board 403) before validate;
  Rust validate-before-load still beats the masked 404 for guard-passing callers.
  Divergence D1 records the board-403-vs-404 swap. Invalid body → 400
  `{error:"Validation error", details:[...]}` (copy gallery validate shape).
- OD-4 `grantKind=agent` is schema-valid in TS and falls through to the
  organization/share branch in both vercel and non-vercel paths. Replicate
  exactly; do not reject.
- OD-5 Secret promotion (finalize org branch) is a MOVE: resolve user secrets →
  create company secrets pre-tx → tx rewires grants/connection → post-tx delete
  old user secrets. On tx failure, delete already-created company secrets
  (best-effort, ignore errors) and rethrow (copy TS :364).
- OD-6 Telemetry `emitConnectionUpdated`, `notifyToolConnectionHealth`,
  `notifyGitHubCredentialChange`, pg_notify delivery-work signals, and live
  activity publish are NOT implemented (no Rust substrate); defer loud per D2.
  `log_activity` DB rows ARE written.
- OD-7 Cancel: DB removal legs implemented in full (Contracts). Provider HTTP
  externals (managed Google, Antigravity, Vercel revoke, BrowserUse stop) and
  runtime-slot stop defer loud to W3-20c (D3). Counters for deferred externals
  report as not-performed in activity details only; response envelope unchanged.

## Contracts

Shared load: finalize/finish load by (companyId, connectionId); missing or
cross-company → 404 `Tool connection not found`. Connection JSON = existing
`connection_json` projection (reuse from `routes_tool_connections.rs`).

### POST /companies/{companyId}/tools/apps/{connectionId}/finalize-oauth-access

Body strict: `{grantKind: "organization"|"user"|"agent"}` only.
Service order (access-finalization.ts):
1. `authKind != "oauth"` → 400 `This connection does not use browser sign-in`.
2. `status == "archived"` → 409 `Archived app connections cannot be finished`.
   Sign-in-cancelled lock (`lastError == "oauth_sign_in_cancelled"`, not archived)
   → 409 `This sign-in was cancelled. Start the connection again.` code
   `oauth_sign_in_cancelled`. (Builder: verify exact TS order at :54-60 and follow it.)
3. No actor user id → 400 `Finishing browser sign-in requires a signed-in user`.
4. Vercel branch (`credentialSource == "vercel_connect"`): default org grant must
   exist, be active, have `external_credential`, else 409
   `The selected Vercel Connect identity is missing. Authorize this connection again.`
   `credentialPolicy` must equal `per_user` when grantKind=user else `shared`,
   else 409 `Vercel Connect identity scope is fixed when the connector is attached. Create a new connection to change it.`
   No promotion writes; go to finish delegation (step 7) with `setupAccess` from
   connection config as TS does.
5. grantKind=user: active personal grant (`kind=user`, subject=actor) with
   `credential_secret_refs` non-empty else 409
   `Your connected identity is missing. Connect this app again before choosing Just me.`
   If `credentialPolicy == "shared"` and connection refs non-empty → 409
   `This connection already uses a company identity`. Tx: lock connection;
   set `credentialPolicy=per_user`, strip refs whose configPath is
   `oauth.access_token`/`oauth.refresh_token` from `credential_secret_refs` and
   ref named `oauth.access_token` from `credential_refs`; `status=active`,
   `enabled=true`; sync secret bindings to personal grant refs.
6. grantKind=organization|agent (non-vercel): if already `shared` with refs,
   skip promotion. Else: active personal grant with refs else 409
   `Your connected identity is missing. Connect this app again before sharing it.`
   For each personal ref: secret row must be `scope=user`, `owner_user_id==actor`,
   `user_secret_definition_id` present else 403
   `Only your own connected identity can be shared with the company`;
   configPath in {`oauth.access_token`,`oauth.refresh_token`,`oauth.client_secret`}
   else 400 `The connected identity contains an unsupported OAuth credential`;
   resolve value via user-secret substrate, null → 422
   `The connected identity could not be read`. Create company-scoped secrets
   pre-tx (key = TS `createOrRotateOAuthSecret` naming; builder copies from TS
   store code). No promoted `oauth.access_token` → 422
   `The connected identity is missing its OAuth access token` (delete created
   company secrets first). Tx (locks grants by id, application, connection):
   upsert default org grant {promoted refs, status active, clear revoked fields};
   DELETE org grant members; DELETE personal grant delegations; revoke personal
   grant (refs=[], status revoked, revoked_at/by_user=actor); connection
   `credentialPolicy=shared`, refs = promoted + non-oauth existing,
   `credential_refs=[{name:"oauth.access_token",secretId:<access ref id>,version:"latest",placement:"header",key:"Authorization",prefix:"Bearer "}]`,
   status active, enabled true. Post-tx: sync bindings; delete old user secrets.
7. Finish delegation (all branches): enabled = all active `tool_catalog_entries`
   ids for connection; askFirst = entries whose riskLevel is in TS
   `recommendedDefaultsForApp.askFirstRiskLevels` (builder reads TS list);
   access = `setupAccess` (from connection config.oauth per TS :414) else
   `{agentIds:[requestingAgentId]}` when set else `"all_agents"`;
   `preserveExistingAccess = requestingAgentId.is_some()`. Run finish service
   (below) with that input. Then, when no setupAccess: INSERT install
   (target agent requestingAgentId else company) ON CONFLICT DO NOTHING.
8. 200 FinishToolAppResult (below). Activity `tool_app.oauth_access_finalized`
   details `{grantKind, profileId, profileEntryCount}`.

### POST /companies/{companyId}/tools/apps/{connectionId}/finish

Body: `agentInstructions?` (null or {enabled, text 1..2000 trimmed,
template?{id 1..160, version positive int}}), `preserveExistingAccess?` bool,
`enabledCatalogEntryIds` guid[] max500 default [], `askFirstCatalogEntryIds`
guid[] max500 default [], `reviewedCatalogEntryIds?` guid[] max500,
`access` required `"all_agents" | {agentIds: guid[] max250}`.
Service (`finishGalleryAppConnection`, tool-access.ts:3468+):
1. `status == archived` → 409 `Archived app connections cannot be finished`.
2. Fast path when `config.mcpPreserveAccess == true`: profile `app:<id>` must
   exist else 409 `The saved connection permissions could not be found`. Tx:
   strip `mcpPreserveAccess` from config+transport_config; status active,
   enabled true; agentInstructions if provided (tri-state: present replaces);
   application status active. Return existing profile/entries/bindings/policies.
3. Duplicate ids in reviewed → 400
   `Action review decisions must not contain duplicate catalogEntryId values`.
4. Any enabled id whose entry is disabled → 400 `Disabled actions cannot be enabled`.
   (Builder reads TS :3527 for exact blocked set; entries not found for this
   connection follow TS assert behavior.)
5. Reviewed set must exactly cover all quarantined entries for the connection
   (excluding status removed) else 400
   `Action review decisions must cover every currently quarantined action exactly once`.
6. `access.agentIds` must all exist in company (TS `assertAgentsInCompany`;
   builder copies its status/text).
7. Main tx (lock application, connection, managed profiles, app policies,
   assignment agents — SQLite write tx suffices): upsert `tool_profiles`
   key `app:<connectionId>` {name = next available vs other profile names in
   company, description `Access profile for <connection name>.`, status active,
   default_action deny, metadata {source:"app_gallery_finish", connectionId}};
   diff `tool_profile_entries` to enabled set (DELETE removed, INSERT
   {selector_type:"catalog_entry", effect:"include", applicationId,
   connectionId, catalogEntryId}); when preserveExistingAccess, union prior
   entries/bindings except provider-removed (entry status removed).
   When `connection_purpose == "tool"`: sync `tool_connection_installs` to
   access targets; iff changed insert audit `tool_access_audit_events`
   {action:"connection_installs.changed", outcome:"success",
   reason_code:"installs_changed", details:{added,removed}}.
   Sync `tool_profile_bindings`: all_agents → one {target_type:"company",
   target_id:companyId}; else one per agentId deduped; priority 100,
   metadata {source:"app_gallery_finish"}.
   Reviewed entries → status active, reviewed_at/by stamps, quarantine cleared.
   Enabled entries → status active + same review stamps.
   Ask-first policies: upsert require_approval policies (priority 50, config
   {source:"app_gallery_finish", connectionId, catalogEntryId}) for askFirst ids
   offered; disable stale enabled app_gallery_finish policies for this
   connection when !preserveExistingAccess.
   Connection: status active, enabled true; config/transport_config strip
   `mcpPreserveAccess`, set `agentAccessConfigured:true` (and
   `mcpAgentAccessConfigured:true` when transport mcp_remote) when purpose tool;
   agentInstructions tri-state. Application: status active.
8. 200 `{connection, profile, profileEntries, profileBindings, policies}`
   (existing profile projections). Activity `tool_app.finished` details
   {profileId, profileEntryCount, profileBindingCount, askFirstPolicyCount,
   reviewedCatalogEntryCount, access}.

### POST /tool-connections/{connectionId}/sign-in/cancel

No body. Load: missing or actor has no access to connection's company → 404
`Tool connection not found`. Then configure-access (OD-2).
Awaiting-first-sign-in (first-sign-in.ts:44): already cancelled
(`lastError == "oauth_sign_in_cancelled"`) OR (`status=draft` AND
`authKind=oauth` AND `config.oauth.grantType != "client_credentials"` AND
`lastError != "connection_identity_rollback_failed"` AND no OAuth credential
evidence: config.oauth.connectedAt/reauthorizationRequiredAt, oauth-path
connection secret refs, credential_refs named oauth.access_token/refresh_token,
inline token config fields, any grant external_credential /
provider_tenant.oauth.consentedAt / grant oauth refs).
Tx1: DELETE `tool_oauth_states` for (company, connection); lock connection;
if !awaiting → rollback (states restored), 200 `{abandoned:false, connection}`,
no activity row. If awaiting and not already cancelled: connection
status disabled, enabled false, `lastError="oauth_sign_in_cancelled"`.
Removal (post-commit, only when abandoned), DB legs:
- revoke non-revoked grants (status revoked, is_default false, revoked stamps
  by actor type);
- DELETE `company_secret_bindings` target_type tool_connection target=connection;
- DELETE `tool_connection_installs` for connection;
- app profile `app:<id>`: DELETE entries+bindings; DELETE profile, or if gateway
  tokens/sessions reference its bindings archive it (status archived,
  default_action deny) + revoke those tokens/sessions (builder follows TS :408);
- connection_intent profiles for connection: delete entries/bindings, delete profile;
- catalog entries → status removed;
- DELETE `tool_oauth_states`;
- `connection_token_issuances.token_hash = NULL` for connection;
- open `tool_invocations` → status cancelled, error_code `connection_removed`,
  error_message `The connection was removed before this tool call finished.`,
  completed_at now (builder: use existing W3-22 tables; ESCALATE if absent);
- connection status archived enabled false; application archived iff no other
  non-archived connection remains for it;
- strip inline oauth fields (access_token, refresh_token, accessToken,
  refreshToken, client_secret, clientSecret) from config+transport_config;
  connection credential_refs/secret_refs = []; revoked grants refs = [];
- owned-secret delete: secrets whose key starts `tool_app.` or user-secret
  definition key starts `tool_app.` / equals `tool_oauth.<connectionId>.`, AND
  no other consumer bindings → delete secret row; others retained.
200 `{abandoned:true, connection}` (archived projection; removal counters NOT
in envelope). Activity `tool_connection.sign_in_cancelled` details
{transport, secretsRevoked, secretsRetainedShared, credentialRefsCleared,
secretBindingsRemoved, grantsRevoked, installsRemoved, appProfile,
appProfileEntriesRemoved, appProfileBindingsRemoved, catalogEntriesMarkedRemoved,
oauthStatesDiscarded, tokenIssuanceHashesCleared, applicationArchived,
openToolCallsClosed, externalCredentialCleanup:"deferred_w3_20c"}; plus
`tool_application.archived` reason `sign_in_cancelled` iff application archived.

### Registration + CI

`crates/paperclip-server/src/lib.rs`: `pub mod routes_tool_onboarding;`,
`.merge(routes_tool_onboarding::routes())`, 3 catalog entries in
`ROUTE_CATALOG` (copy neighboring entry shape). `.github/workflows/ci.yml`:
add lane `cargo test -j 8 -p paperclip-server --lib routes_tool_onboarding -- --test-threads=4`.
FORBIDDEN files untouched: all `phase*_store.rs` ledger tests, `store.rs`,
`VERSION`, docs (other than this plan), `Cargo.toml`/`Cargo.lock`.

## DB ops

Reuse first (verify at S0): `list_tool_profiles`, `create_tool_profile`,
`update_tool_profile`, `add_profile_entry`, `delete_profile_entry`,
`list_profile_entries`, `create_profile_binding`, `delete_profile_bindings`,
`list_profile_bindings`, `list_policies`, `create_policy`, `update_policy`,
`create_secret_wide`, `delete_secret`, `get_user_secret_value`,
`insert_connection_grant`, `replace_connection_installs`.
Add only if missing (names fixed): `find_tool_profile_by_key(company_id,
profile_key)`, `list_connection_grants(company_id, connection_id)`,
`update_connection_grant(company_id, id, patch_json)`,
`delete_connection_grant_members(company_id, grant_id)`,
`delete_connection_grant_delegations(company_id, grant_id)`,
`delete_oauth_states_for_connection(company_id, connection_id)`,
`list_catalog_entries_for_connection(company_id, connection_id)`,
`update_catalog_entry_review(company_id, id, status, reviewed_by_user_id)`,
`clear_connection_token_hashes(company_id, connection_id)`,
`cancel_open_invocations_for_connection(company_id, connection_id, now)`,
`sync_connection_secret_bindings_tx(...)` only if existing sync op cannot run
inside the finish/finalize tx (else reuse). ESCALATE if a needed table/column
does not exist — do not add a migration.

## Steps

Each step: run its check; continue only on pass. Env prefix every cargo command:
`CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0`.
Tests in-module (`#[cfg(test)] mod onboarding_tests`) with in-memory store +
`sqlx::test_block_on` style copied from gallery tests; no network. Builder must
read the cited TS bodies before coding each step (route handlers, service fns,
validators) — this plan is the contract, TS is the detail source.

- S0 Inventory + ops. Verify reuse list; add missing ops above with unit tests
  in `crates/paperclip-db/tests/tool_onboarding_store.rs` (one test per op:
  happy path + cross-company isolation). Check:
  `cargo test -j 8 -p paperclip-db --test tool_onboarding_store -- --test-threads=4`
  and `cargo check -j 8 -p paperclip-db`.
- S1 Finalize route (all branches + finish delegation stubbed to S2 service fn
  in same module). Tests: non-oauth 400; archived 409; cancelled-lock 409;
  no-user 400; vercel missing 409; vercel scope 409; user happy (policy per_user,
  oauth refs stripped, bindings synced, profile created via delegation);
  user missing identity 409; already-shared 409; org happy (default org grant
  upserted, members/delegations deleted, personal revoked, company secrets
  created, user secrets deleted, connection refs exactly the Bearer header ref);
  org non-own secret 403; org unsupported configPath 400; org unreadable 422;
  org missing access token 422; grantKind=agent behaves as org; viewer 403;
  non-creator non-manager 403; cross-company 404; bad body 400 before 404.
  Check: `cargo test -j 8 -p paperclip-server --lib routes_tool_onboarding -- --test-threads=4`
  (finalize tests named `finalize_*`).
- S2 Finish route + fast path. Tests: archived 409; fast-path happy (markers
  stripped, profile returned unchanged); fast-path missing profile 409;
  duplicate reviewed 400; disabled enable 400; incomplete quarantine 400;
  happy all_agents (profile `app:<id>` created, entries diffed, company binding,
  connection active + agentAccessConfigured, application active, envelope keys);
  happy agentIds (per-agent bindings, installs synced + audit row iff changed);
  preserveExistingAccess unions prior entries; ask-first policy upserted +
  stale disabled; reviewed entries activated with stamps; idempotent re-finish.
  Check: same lane, tests named `finish_*`.
- S3 Cancel route. Tests: awaiting draft → abandoned true, archived, oauth
  states deleted, grants revoked + refs cleared, installs/bindings/profile
  entries gone, catalog removed, token hashes nulled, activity rows;
  not-awaiting (active connection) → abandoned false, zero writes (oauth state
  row survives), no activity; client_credentials draft → abandoned false;
  legacy inline-token draft → abandoned false; already-cancelled →
  abandoned true; cross-company 404; viewer 403; repeat cancel after abandon
  → abandoned true again with no errors (already-cancelled arm).
  Check: same lane, tests named `cancel_*`.
- S4 Registration + CI lane (above). Check:
  `cargo check -j 8 -p paperclip-server` + fmt check scoped:
  `rustfmt --edition 2024 --check crates/paperclip-server/src/routes_tool_onboarding.rs crates/paperclip-db/src/lib.rs crates/paperclip-server/src/lib.rs`.
- S5 Close-out (coordinator): clippy db+server `--all-targets -D warnings`;
  regressions `routes_tool_connections routes_tool_gallery routes_tool_profiles
  routes_tool_catalog routes_tool_connection_read_views` + db lanes
  `tool_profiles_store tool_policies_store tool_catalog_store`; commit, push
  `lane/w2-42-recovery-actions`, dispatch CI, confirm terminal.

## Divergences

- D1 Guard substrate: TS `managementGuard` board-403 before validate becomes
  house masked board gate + validate + 404 load (OD-2/OD-3). Cross-company on
  finalize/finish becomes indistinguishable 404 (TS: 403 for board callers,
  404 only for guard-passing cross-company). Reconnect family already 404 in TS.
- D2 Deferred loud: telemetry emit, notify* pub-sub, pg_notify delivery-work
  signals, live activity publish. DB activity/audit rows written.
- D3 Deferred loud (W3-20c): cancel provider HTTP externals + runtime-slot stop.
- D4 `withPluginApps` wrapper (TS finish/reconnect) not applied; follows
  W3-08/W3-09 house pattern of no plugin-app availability gate on these routes.
- D5 Reconnect, example install, example smoke are W3-20b, not this plan.
