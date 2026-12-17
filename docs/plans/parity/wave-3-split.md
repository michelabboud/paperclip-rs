# Wave 3 split: tools and permissions, 216 routes in 42 plans

Written 2026-12-15 against checkpoint 0.1.52, from section 3 of
[the route gap report](../../reports/2026-12-14-route-gap.md). Every route of that section is in exactly one plan below.
Addresses are the original's, under `/api` (except `/_plugins/:pluginId/ui/*filePath`, which is mounted at root).

**Prerequisites (approved plans).** The approved plans for
[GitHub sign-in](../2026-12-13-github-sign-in-plan.md) (contract
[2026-12-14-github-sign-in-contract.md](../2026-12-14-github-sign-in-contract.md)) and
[run identity](../2026-12-13-run-identity-plan.md) come first in Wave 3. `W3-01` delivers the 5 Section-3 routes in the
GitHub sign-in contract; plans that depend on `heartbeat_runs.responsible_user_id` or `run_identity_contexts` wait for
the `run identity plan` in their "First" column.

**Builder.** *Small* means `muse-ember-1.1` builds it from a plan a strong model writes. *Strong* means a strong model
builds it too, because it touches rights, grants, OAuth/sign-in, secrets, outside HTTP requests, files on disk,
plugin/skill execution, or agent wakes. Any read-only view that filters per caller capability (`managementGuard` /
`filterConnectionManagementRows`), reads live worker diagnostics, or fetches external resources is *strong*; only pure
read-only catalog/list/detail views that reuse existing auth rules (`require_company`, `require_board_org_access`) are
*small*.

**Order.** First the approved GitHub sign-in and run-identity prerequisites, agent permissions, and `tool_applications`
widening; then OAuth/sign-in variants, catalog, profiles, policies, and the tool gateway; then connection intents,
public MCP, MCP skills/apps, company skill sources/tests, plugins, and prompt injection prevention. A plan waits only
for the plans in its "First" column.

| Plan | Title | Routes | Builder | First |
|---|---|---|---|---|
| W3-01 | GitHub sign-in and core connection grants | 5 | strong | none (approved GitHub sign-in plan) |
| W3-02 | Connection grant delegations, installations, and shared agents | 4 | strong | W3-01, run identity plan |
| W3-03 | Agent permission grants | 1 | strong | run identity step 1 |
| W3-04 | Agent interaction permissions | 2 | strong | none |
| W3-05 | Agent project access | 2 | strong | none |
| W3-06 | Tool applications management | 3 | strong | none |
| [W3-07](w3-07-tool-applications-list.md) | Tool applications list | 1 | small | W3-06 |
| W3-08 | Tool gallery, preflight, probe, MCP import preview, and connect | 5 | strong | W3-01, W3-06 |
| W3-09 | Tool catalog discovery and connection health | 3 | strong | W3-06 |
| W3-10 | Personal and agent OAuth handoff and runtime token broker | 3 | strong | W3-01, W3-02, run identity plan |
| W3-11 | Machine sign-in, AWS OIDC setup, and Railway SSH | 7 | strong | W3-01 |
| W3-12 | Cloud connector, Paperclip ID, and Vercel Connect OAuth | 6 | strong | W3-01 |
| W3-13 | Connector event wake | 1 | strong | W3-12 |
| W3-14 | Stored content deletion for tool connections | 3 | strong | W3-06 |
| W3-15 | Aggregator (Arcade) apps sync and discovery | 4 | strong | W3-01 |
| W3-16 | Composio apps sync and account setup | 5 | strong | W3-15 |
| W3-17 | Tool profiles and profile entries | 12 | strong | W3-09 |
| W3-18 | Tool profile bindings, connection installs, and effective access | 5 | strong | W3-17 |
| W3-19 | Tool policies, trust rules, and policy test | 9 | strong | W3-18 |
| W3-20 | Connection onboarding finish, reconnect, cancel, and examples | 6 | strong | W3-08, W3-09, W3-18, W3-19 |
| W3-21 | Tool gateway named gateways, tokens, and MCP protocol | 10 | strong | W3-18 |
| W3-22 | Tool gateway sessions, execution, approvals, and audit | 8 | strong | W3-19, W3-21 |
| W3-23 | Tool connection test calls, trust-rule promotion, and audit views | 8 | strong | W3-22 |
| [W3-24](w3-24-tool-connection-read-views.md) | Tool examples, icons, review counts, and usage read views | 4 | small | W3-09, W3-17, W3-22 |
| W3-25 | Stdio command templates | 3 | strong | W3-06 |
| W3-26 | Tool runtime slots and runtime health | 7 | strong | W3-22, W3-25 |
| W3-27 | Connection intents and runtime tools | 9 | strong | W3-01, W3-02, run identity plan |
| W3-28 | Public MCP assistant OAuth and connections | 6 | strong | W3-01 |
| W3-29 | MCP connection skills review and agent files | 5 | strong | W3-22 |
| W3-30 | MCP Apps views, context, messages, and tool calls | 6 | strong | W3-23 |
| W3-31 | Skill sources discovery, GitHub sync, and updates | 10 | strong | W3-01 |
| W3-32 | Skill catalog files, install, workspace scan, audit, and reset | 6 | strong | W3-01 |
| W3-33 | Skill test inputs and test run templates | 6 | strong | none |
| W3-34 | Skill test runs execution, cancel, and delete | 3 | strong | W3-33, run identity plan |
| [W3-35](w3-35-skill-test-reads.md) | Skill test inputs, templates, and runs read views | 4 | small | W3-34 |
| W3-36 | Plugin registry, lifecycle, examples, and UI static alignment | 7 | strong | none |
| W3-37 | Plugin config mutations, bridge RPC, and SSE stream | 7 | strong | W3-36 |
| W3-38 | Plugin tool discovery and execution | 2 | strong | W3-22, W3-36 |
| W3-39 | Plugin jobs, webhooks, logs, and dashboard | 5 | strong | W3-36 |
| W3-40 | Plugin trusted local folders | 4 | strong | W3-36 |
| [W3-41](w3-41-plugin-read-views.md) | Plugin UI contributions, detail, health, config, and jobs views | 5 | small | W3-36, W3-39 |
| W3-42 | Prompt injection prevention | 4 | strong | W3-01 |

Total 216. Small: 4 plans, 14 routes. Strong: 38 plans, 202 routes.

## Data this port does not record yet

- **Existing substrates to build on:** `tool_applications` and `tool_connections` (`0054`, with 8 runtime/health/catalog columns deferred loud); `connection_grants` and `connection_grant_members` (`0057`, with `connection_grant_delegations` and `external_credential` deferred loud); `principal_permission_grants` (`0035`); `project_access_members` (`0053`); `plugin_configs` (`0013`) and disk-discovered `plugin_host`/`plugin_worker` (`routes_plugins.rs`); `routes_cimd.rs` (`GET /api/tools/oauth/client-metadata`).
- **Connection management capability guard:** Rust has `services/authorization.rs` (`DecideAction`) but no `connectionManagementGuard` / `filterConnectionManagementRows` / `assertToolsRuntimeManage` / `assertToolsAdmin` capability layer yet; `W3-01`..`W3-26` must introduce and share this authz module rather than duplicating ad-hoc checks.
- **OAuth states, token issuances, and delegations:** No `tool_oauth_states`, `connection_grant_delegations`, `connection_token_issuances`, `cloud_connector_enrollments`, or `tool_machine_sign_ins` tables exist yet (`W3-01`, `W3-02`, `W3-10`, `W3-11`, `W3-12`).
- **Catalog, profiles, policies, gateway, and runtime:** None of `tool_catalog_entries`, `tool_profiles`, `tool_profile_entries`, `tool_profile_bindings`, `tool_connection_installs`, `tool_policies`, `tool_access_audit_events`, `tool_mcp_gateways`, `tool_mcp_gateway_tokens`, `tool_mcp_gateway_bindings`, `tool_gateway_sessions`, `tool_invocations`, `tool_action_requests`, `tool_call_events`, `tool_stdio_command_templates`, `tool_runtime_slots`, `tool_connection_content_deletions`, `tool_connection_app_snapshots`, or `tool_connection_app_syncs` exist in `crates/paperclip-db`.
- **MCP & connection intents:** No `connection_intent_interactions` (or widened `issue_thread_interactions` runtime-tool tokens), `mcp_oauth_clients`/`mcp_oauth_requests`/`mcp_oauth_tokens`, `company_mcp_skills`, or `tool_mcp_app_views` tables exist.
- **Skill testing and repository snapshots:** `company_skill_sources` and `company_skill_source_entries` exist (`0051`/`0055`), but `company_skill_repository_snapshots`, `company_skill_package_snapshots`, `company_skill_test_inputs`, `company_skill_test_run_templates`, and `company_skill_test_runs` do not.
- **Plugin registry and operational tables:** `routes_plugins.rs` discovers plugins from disk only; `plugins`, `plugin_company_settings`, `plugin_jobs`, `plugin_job_runs`, `plugin_webhook_deliveries`, and `plugin_logs` do not exist yet.
- **Agent interaction permissions and prompt injection settings:** Neither `agent_interaction_permissions` nor `prompt_injection_prevention_settings` exists yet.

## Security findings to fix during porting

1. **Org-grant OAuth callback authority (`routes/tool-access.ts:1429-1433, 1583-1587` vs `1691-1694`):** When `subjectUserId` is null (organization grant), `cloud-connector/callback`, `paperclip-id/callback`, and `vercel-connect/callback` fall back to `assertToolConnectionConfigureAccess` (allowing a non-manager `createdByUserId`), whereas `GET /tools/oauth/callback` requires `isToolConnectionManagerQuiet`. Require connection-manager authority on all organization-grant OAuth callbacks.
2. **Runtime health permission gap (`routes/tool-access.ts:3098-3103` vs `3082`):** `GET /companies/:companyId/tools/runtime-health` omits `assertToolsRuntimeManage` (`tools:manage_runtime`), allowing any board company member including viewers to read runtime health. Enforce `tools:manage_runtime` consistently with `runtime-slots`.
3. **Draft connection visibility on sub-resources (`routes/tool-access.ts:2078` vs `2098/2309/2318/2810/2831/2855`):** Sub-resource routes load `getConnection(connectionId)` without applying `filterVisibleToolConnections` (`viewerUserId`), exposing other users' draft connections that `GET /companies/:companyId/tools/connections` hides. Enforce draft-connection visibility on every connection sub-resource route.
4. **Test-call status agent-scope check (`routes/tool-access.ts:2569-2588` vs `2552`):** `GET /tool-connections/:connectionId/test-calls/:actionRequestId` does not call `assertCanTestAsAgent` in the route handler (unlike `POST /test-calls`). Enforce caller/agent test-call scope explicitly.
5. **MCP JSON import preview viewer gap (`routes/tool-access.ts:3336-3351`):** `POST /companies/:companyId/tools/mcp/import-json` checks only `assertBoard` + `assertCompanyAccess` without `managementGuard("connections:configure")` or `activeToolMembership` (viewer block), allowing viewers to trigger activity logs. Require active non-viewer membership and `connections:configure`.
6. **Plugin local-folder host filesystem access (`routes/plugins.ts:2926-3067`):** `local-folders` read/validate/put routes check `assertBoardOrgAccess` + `assertCompanyAccess` without `assertInstanceAdmin` or blocking `viewer` membership before inspecting or persisting host filesystem paths. Restrict host folder validation/configuration to authorized non-viewer admins / instance admins and enforce canonical path safety.
7. **Gateway session revocation viewer gap (`routes/tool-gateway.ts:617-652`):** `POST /tool-gateway/sessions/:sessionId/revoke` checks only `assertCompanyAccess` for board callers without blocking `viewer` membership or checking `agent:wake` / `tools:manage_runtime`. Enforce non-viewer mutation permission on session revocation.
8. **Plugin UI static `devUiUrl` SSRF guard (`routes/plugin-ui-static.ts:288-310`):** Never enable unguarded `devUiUrl` proxying in Rust `serve_plugin_ui`; keep strict canonical path containment inside the plugin UI directory.

## The plans

Files: every plan adds or extends `crates/paperclip-server/src/routes_<name>.rs` and registers routes in
`crates/paperclip-server/src/lib.rs`; a plan with new tables/columns adds one migration, its entry in
`crates/paperclip-db/src/lib.rs`, and the assertion in `crates/paperclip-db/tests/phase13_store.rs`. Only notable
shared files are named below.

**W3-01 GitHub sign-in and core connection grants.**
`POST /tools/oauth/:connectionId/start` (`tool-access.ts:1274`),
`GET /tools/oauth/callback` (`tool-access.ts:1667`),
`GET /tool-connections/:connectionId/grants` (`tool-access.ts:2098`),
`PUT /tool-connections/:connectionId/grants/:grantId/members` (`tool-access.ts:2134`),
`DELETE /tool-connections/:connectionId/grants/:grantId` (`tool-access.ts:2194`).
Migration: `tool_oauth_states` and `connection_grants` expiry/lease columns per
[2026-12-14-github-sign-in-contract.md](../2026-12-14-github-sign-in-contract.md). Touches `routes_tool_connections.rs`
(to support `oauth` setup/revocation cleanup) and introduces `services/connection_management_authz.rs`. Strong: OAuth
state/PKCE, encrypted tokens, renewal lease, and personal-grant visibility filtering.

**W3-02 Connection grant delegations, installations, and shared agents.**
`POST /tool-connections/:connectionId/grants/installations` (`tool-access.ts:2168`),
`POST /tool-connections/:connectionId/grants/:grantId/delegations` (`tool-access.ts:2218`),
`DELETE /tool-connections/:connectionId/grants/:grantId/delegations/:delegationId` (`tool-access.ts:2273`),
`PUT /tool-connections/:connectionId/grants/:grantId/shared-agents` (`tool-access.ts:2243`).
Migration: `connection_grant_delegations` (deferred from `0057`). Strong: personal grant delegation, dedicated
agent-account sharing, and secret-company ownership checks.

**W3-03 Agent permission grants.**
`PATCH /agents/:id/permission-grants` (`agent-permission-grants.ts:14`).
No migration (`principal_permission_grants` exists in `0035_access_invites.sql`). Strong: mutates agent permission
grants gated on `users:manage_permissions` and active agent membership.

**W3-04 Agent interaction permissions.**
`GET /agents/:id/interaction-permissions` (`agent-interaction-permissions.ts:20`),
`PATCH /agents/:id/interaction-permissions` (`agent-interaction-permissions.ts:25`).
Migration: `agent_interaction_permissions`. Strong: reads and mutates agent-to-agent / board interaction rights.

**W3-05 Agent project access.**
`GET /agents/:id/project-access` (`agent-project-access.ts:11`),
`POST /agents/:id/project-access` (`agent-project-access.ts:18`).
No migration (`project_access_members` exists in `0053_project_access_members.sql`). Strong: grants and inspects
private-project membership for agents.

**W3-06 Tool applications management.**
`POST /companies/:companyId/tools/applications` (`tool-access.ts:1966`),
`PATCH /tool-applications/:applicationId` (`tool-access.ts:1985`),
`DELETE /tool-applications/:applicationId` (`tool-access.ts:2005`).
Migration: widen `tool_applications` (deferred columns from `0054`: `description`, `plugin_id`, `owner_agent_id`,
`owner_user_id`, `archived_at`) with active-connection conflict guard on delete. Strong: `connections:configure`
management guard and application lifecycle.

**W3-07 Tool applications list.**
See [w3-07-tool-applications-list.md](w3-07-tool-applications-list.md).
`GET /companies/:companyId/tools/applications` (`tool-access.ts:1959`).
No migration. Small: pure read-only list of `tool_applications` reusing `require_company`.

**W3-08 Tool gallery, preflight, probe, MCP import preview, and connect.**
`GET /companies/:companyId/tools/gallery` (`tool-access.ts:956`),
`GET /companies/:companyId/tools/apps/:galleryKey/preflight` (`tool-access.ts:1012`),
`POST /companies/:companyId/tools/apps/probe-mcp` (`tool-access.ts:1140`),
`POST /companies/:companyId/tools/mcp/import-json` (`tool-access.ts:3336`),
`POST /companies/:companyId/tools/apps/connect` (`tool-access.ts:1036`).
No migration (reuses `tool_applications`, `tool_connections`, `tool_oauth_states`, `connection_grants`). Strong:
outbound SSRF-guarded MCP/OAuth discovery, capability checks (`tools:manage_connections`), manager gate for org/agent
grants, and secret header extraction on import preview (fix finding 5: require non-viewer `connections:configure`).

**W3-09 Tool catalog discovery and connection health.**
`GET /tool-connections/:connectionId/catalog` (`tool-access.ts:2810`),
`POST /tool-connections/:connectionId/catalog/refresh` (`tool-access.ts:2791`),
`POST /tool-connections/:connectionId/health-check` (`tool-access.ts:2758`).
Migration: `tool_catalog_entries` plus deferred health/refresh columns on `tool_connections` (`0054`). Strong:
outbound SSRF-guarded MCP/REST refresh, tool-change quarantine, and live health probe (fix finding 3: draft visibility).

**W3-10 Personal and agent OAuth handoff and runtime token broker.**
`POST /companies/:companyId/tools/connections/:connectionId/start-authorization` (`tool-access.ts:1252`),
`POST /agents/me/connections/:connectionId/start-authorization` (`tool-access.ts:908`),
`POST /agents/me/connections/:connectionId/token` (`tool-access.ts:927`).
Migration: `connection_token_issuances`. Strong: run-token + `X-Paperclip-Run-Id` binding, secret resolution,
non-exportable provider enforcement, and agent OAuth initiation.

**W3-11 Machine sign-in, AWS OIDC setup, and Railway SSH.**
`POST /companies/:companyId/tools/machine-sign-in` (`tool-access.ts:1164`),
`GET /tool-connections/:connectionId/machine-sign-in` (`tool-access.ts:1184`),
`POST /tool-connections/:connectionId/machine-sign-in/test` (`tool-access.ts:1200`),
`POST /tool-connections/:connectionId/machine-sign-in/rotate` (`tool-access.ts:1220`),
`POST /tool-connections/:connectionId/machine-sign-in/rotate/complete` (`tool-access.ts:1236`),
`GET /tool-connections/:connectionId/aws-setup` (`tool-access.ts:1191`),
`POST /tool-connections/:connectionId/railway/ssh` (`tool-access.ts:2085`).
Migration: `tool_machine_sign_ins` (client-credentials key rotation and workload-identity metadata). Strong: key
generation/rotation, outbound token test, IAM/OIDC setup, and SSH credential configuration.

**W3-12 Cloud connector, Paperclip ID, and Vercel Connect OAuth.**
`GET /tools/oauth/cloud-connector/enrollment` (`tool-access.ts:1303`),
`POST /tools/oauth/cloud-connector/enrollment` (`tool-access.ts:1315`),
`GET /tools/oauth/cloud-connector/enrollment-callback` (`tool-access.ts:1350`),
`GET /tools/oauth/cloud-connector/callback` (`tool-access.ts:1561`),
`GET /tools/oauth/paperclip-id/callback` (`tool-access.ts:1562`),
`GET /tools/vercel-connect/callback` (`tool-access.ts:1564`).
Migration: `cloud_connector_enrollments` and `external_credential` columns (`0054`/`0057`). Strong: instance-admin
enrollment, OAuth claim redemption, Google revocation hook, and finding 1 fix (require manager authority for org grants).

**W3-13 Connector event wake.**
`POST /instance/connector-events/wake` (`connection-event-wake.ts:6`).
No migration. Strong: `cloud_control` actor check and background connector event receiver wake.

**W3-14 Stored content deletion for tool connections.**
`GET /tool-connections/:connectionId/stored-content` (`tool-access.ts:2734`),
`POST /tool-connections/:connectionId/stored-content/deletion` (`tool-access.ts:2742`),
`GET /tool-connections/:connectionId/stored-content/deletion` (`tool-access.ts:2750`).
Migration: `tool_connection_content_deletions`. Strong: board-only stored-content inventory and destructive deletion
job orchestration across runs, invocations, and assets.

**W3-15 Aggregator (Arcade) apps sync and discovery.**
`GET /tool-connections/:connectionId/aggregator/apps` (`tool-access.ts:2441`),
`POST /tool-connections/:connectionId/aggregator/apps/sync` (`tool-access.ts:2447`),
`POST /tool-connections/:connectionId/aggregator/apps/refresh` (`tool-access.ts:2452`),
`PUT /tool-connections/:connectionId/aggregator/discovery` (`tool-access.ts:2457`).
Migration: `tool_connection_app_snapshots` and `tool_connection_app_syncs`. Strong: manager-only external Arcade API
calls and toolkit discovery configuration.

**W3-16 Composio apps sync and account setup.**
`GET /tool-connections/:connectionId/composio/apps` (`tool-access.ts:2463`),
`POST /tool-connections/:connectionId/composio/apps/sync` (`tool-access.ts:2469`),
`POST /tool-connections/:connectionId/composio/apps/refresh` (`tool-access.ts:2475`),
`POST /tool-connections/:connectionId/composio/apps/:toolkit/accounts` (`tool-access.ts:2481`),
`POST /tool-connections/:connectionId/composio/apps/:toolkit/setup` (`tool-access.ts:2487`).
No migration (reuses `W3-15` snapshot/sync tables). Strong: manager-only external Composio API calls and connected
account/toolkit provisioning.

**W3-17 Tool profiles and profile entries.**
`GET /companies/:companyId/tools/profiles` (`tool-access.ts:2840`),
`GET /companies/:companyId/tools/profiles/summary` (`tool-access.ts:2847`),
`GET /tool-connections/:connectionId/profile-configuration` (`tool-access.ts:2855`),
`GET /tool-profiles/:profileId/new-tools` (`tool-access.ts:2864`),
`POST /companies/:companyId/tools/profiles` (`tool-access.ts:2871`),
`PATCH /tool-profiles/:profileId` (`tool-access.ts:2902`),
`POST /tool-profiles/:profileId/duplicate` (`tool-access.ts:2922`),
`DELETE /tool-profiles/:profileId` (`tool-access.ts:2947`),
`POST /tool-profiles/:profileId/new-tools/review` (`tool-access.ts:2968`),
`POST /tool-profiles/:profileId/entries` (`tool-access.ts:2988`),
`PATCH /tool-profile-entries/:entryId` (`tool-access.ts:3004`),
`DELETE /tool-profile-entries/:entryId` (`tool-access.ts:3020`).
Migration: `tool_profiles`, `tool_profile_entries`, and `tool_profile_bindings`. Strong: permission profile rules,
`connections:profiles` capability filtering, and finding 3 fix on `profile-configuration`.

**W3-18 Tool profile bindings, connection installs, and effective access.**
`POST /companies/:companyId/tools/profiles/:profileId/bind` (`tool-access.ts:3036`),
`POST /companies/:companyId/tools/profiles/:profileId/unbind` (`tool-access.ts:3060`),
`GET /companies/:companyId/tools/profiles/effective/agents/:agentId` (`tool-access.ts:2890`),
`GET /tool-connections/:connectionId/installs` (`tool-access.ts:2318`),
`PUT /tool-connections/:connectionId/installs` (`tool-access.ts:2325`).
Migration: `tool_connection_installs`. Strong: binds profiles and connection installs to agents/companies and resolves
effective agent tool access across referenced profiles/connections.

**W3-19 Tool policies, trust rules, and policy test.**
`GET /companies/:companyId/tools/policies` (`tool-access.ts:3120`),
`POST /companies/:companyId/tools/policies` (`tool-access.ts:3147`),
`POST /companies/:companyId/tools/policies/reorder` (`tool-access.ts:3129`),
`POST /companies/:companyId/tools/policies/:policyId/duplicate` (`tool-access.ts:3166`),
`PATCH /companies/:companyId/tools/policies/:policyId` (`tool-access.ts:3196`),
`DELETE /companies/:companyId/tools/policies/:policyId` (`tool-access.ts:3220`),
`GET /companies/:companyId/tools/trust-rules` (`tool-access.ts:3113`),
`POST /companies/:companyId/tools/trust-rules/:policyId/revoke` (`tool-access.ts:3268`),
`POST /companies/:companyId/tools/policy/test` (`tool-access.ts:3353`).
Migration: `tool_policies` and `tool_access_audit_events`. Strong: authorization policy evaluation engine, selector
delegation checks, and trust-rule revocation.

**W3-20 Connection onboarding finish, reconnect, cancel, and examples.**
`POST /companies/:companyId/tools/apps/:connectionId/finalize-oauth-access` (`tool-access.ts:1829`),
`POST /companies/:companyId/tools/apps/:connectionId/finish` (`tool-access.ts:1853`),
`POST /tool-connections/:connectionId/reconnect` (`tool-access.ts:2766`),
`POST /tool-connections/:connectionId/sign-in/cancel` (`tool-access.ts:2682`),
`POST /companies/:companyId/tools/examples/:id/install` (`tool-access.ts:1909`),
`POST /companies/:companyId/tools/examples/:id/smoke` (`tool-access.ts:1930`).
No migration. Strong: provisions initial grants/profiles/policies on onboarding completion, abandons/revokes first
sign-in, and installs/smoke-tests built-in example apps.

**W3-21 Tool gateway named gateways, tokens, and MCP protocol.**
`GET /companies/:companyId/tools/gateways` (`tool-gateway.ts:409`),
`POST /companies/:companyId/tools/gateways` (`tool-gateway.ts:418`),
`PATCH /tool-gateway/gateways/:gatewayId` (`tool-gateway.ts:447`),
`POST /tool-gateway/gateways/:gatewayId/tokens` (`tool-gateway.ts:468`),
`POST /tool-gateway/gateway-tokens/:tokenId/reveal` (`tool-gateway.ts:516`),
`POST /tool-gateway/gateway-tokens/:tokenId/revoke` (`tool-gateway.ts:537`),
`GET /mcp/gateways/:gatewayPublicId` (`tool-gateway.ts:272`),
`POST /mcp/gateways/:gatewayPublicId` (`tool-gateway.ts:275`),
`GET /tool-gateway/gateways/:gatewayId/mcp` (`tool-gateway.ts:552`),
`POST /tool-gateway/gateways/:gatewayId/mcp` (`tool-gateway.ts:556`).
Migration: `tool_mcp_gateways`, `tool_mcp_gateway_tokens`, and `tool_mcp_gateway_bindings`. Strong: `tools:admin`
management, one-time token reveal restricted to board persons, and external MCP gateway protocol handler.

**W3-22 Tool gateway sessions, execution, approvals, and audit.**
`POST /tool-gateway/sessions` (`tool-gateway.ts:560`),
`POST /tool-gateway/sessions/:sessionId/revoke` (`tool-gateway.ts:617`),
`GET /tool-gateway/tools` (`tool-gateway.ts:654`),
`POST /tool-gateway/tools/call` (`tool-gateway.ts:668`),
`POST /tool-gateway/action-requests/:id/approve` (`tool-gateway.ts:704`),
`POST /tool-gateway/action-requests/:id/decline` (`tool-gateway.ts:731`),
`GET /companies/:companyId/tools/action-requests` (`tool-access.ts:1898`),
`GET /tool-gateway/audit` (`tool-gateway.ts:832`).
Migration: `tool_gateway_sessions`, `tool_invocations`, `tool_action_requests`, and `tool_call_events`. Strong:
session token issuance/revocation (fix finding 7), live remote/MCP tool execution, policy/approval enforcement, and
`tools:view_audit` cursor-paginated audit feed.

**W3-23 Tool connection test calls, trust-rule promotion, and audit views.**
`GET /tool-connections/:connectionId/test-agents` (`tool-access.ts:2373`),
`GET /tool-connections/:connectionId/test-agents/:agentId/access` (`tool-access.ts:2414`),
`POST /tool-connections/:connectionId/test-calls` (`tool-access.ts:2543`),
`GET /tool-connections/:connectionId/test-calls/:actionRequestId` (`tool-access.ts:2569`),
`POST /companies/:companyId/tools/action-requests/:actionRequestId/trust-rule` (`tool-access.ts:3239`),
`GET /companies/:companyId/tools/runs/:runId/decisions` (`tool-access.ts:3105`),
`GET /tool-connections/:connectionId/activity` (`tool-access.ts:2831`),
`GET /companies/:companyId/tools/apps/attention` (`tool-access.ts:1883`).
No migration. Strong: `tasks:assign` test-as-agent checks (fix finding 4 on `GET test-calls/:actionRequestId`),
trust-rule policy promotion, and `connections:audit` filtered decision/attention views (fix finding 3).

**W3-24 Tool examples, icons, review counts, and usage read views.**
See [w3-24-tool-connection-read-views.md](w3-24-tool-connection-read-views.md).
`GET /companies/:companyId/tools/examples` (`tool-access.ts:1876`),
`GET /companies/:companyId/tool-icons` (`tool-access.ts:2820`),
`GET /tool-connections/:connectionId/review-counts` (`tool-access.ts:2301`),
`GET /tool-connections/:connectionId/usage` (`tool-access.ts:2309`).
No migration. Small: pure read-only summary, icon, and 7d/30d count views over tables added by `W3-09`, `W3-17`, and
`W3-22`, reusing existing company/connection read rules with no tokens, secrets, or grants exposed.

**W3-25 Stdio command templates.**
`GET /companies/:companyId/tools/stdio-templates` (`tool-access.ts:3288`),
`POST /companies/:companyId/tools/stdio-templates` (`tool-access.ts:3294`),
`POST /companies/:companyId/tools/stdio-templates/:templateId/disable` (`tool-access.ts:3316`).
Migration: `tool_stdio_command_templates`. Strong: `tools:admin` board-only allowlist governing local OS command
execution templates.

**W3-26 Tool runtime slots and runtime health.**
`GET /companies/:companyId/tools/runtime-slots` (`tool-access.ts:3080`),
`POST /companies/:companyId/tools/runtime-slots/:id/stop` (`tool-access.ts:3086`),
`POST /companies/:companyId/tools/runtime-slots/:id/restart` (`tool-access.ts:3092`),
`GET /companies/:companyId/tools/runtime-health` (`tool-access.ts:3098`),
`GET /tool-gateway/runtime-slots` (`tool-gateway.ts:758`),
`POST /tool-gateway/runtime-slots/:slotId/stop` (`tool-gateway.ts:776`),
`POST /tool-gateway/runtime-slots/:slotId/restart` (`tool-gateway.ts:804`).
Migration: `tool_runtime_slots`. Strong: manages local stdio/MCP child processes under `tools:manage_runtime` and
`connections:runtime` (fix finding 2 on `runtime-health`).

**W3-27 Connection intents and runtime tools.**
`POST /runtime-tools/github/credentials` (`connection-intents.ts:48`),
`GET /mcp/runtime-tools` (`connection-intents.ts:61`),
`POST /mcp/runtime-tools` (`connection-intents.ts:66`),
`POST /runtime-tools/connections/search` (`connection-intents.ts:131`),
`POST /runtime-tools/connections/request` (`connection-intents.ts:135`),
`GET /connection-intents/:interactionId/setup-options` (`connection-intents.ts:183`),
`POST /connection-intents/:interactionId/phase` (`connection-intents.ts:190`),
`POST /connection-intents/:interactionId/complete` (`connection-intents.ts:204`),
`POST /connection-intents/:interactionId/decline` (`connection-intents.ts:228`).
Migration: `connection_intent_interactions` (or widened `issue_thread_interactions` + runtime-tools JWT verifier).
Strong: runtime capability tokens, GitHub credential handoff, addressee checks, and agent wake on resolution.

**W3-28 Public MCP assistant OAuth and connections.**
`GET /mcp/setup` (`public-mcp.ts:240`),
`GET /mcp/device` (`public-mcp.ts:207`),
`POST /mcp/device/consent` (`public-mcp.ts:212`),
`POST /mcp/requests/:id/consent` (`public-mcp.ts:235`),
`GET /mcp/connections` (`public-mcp.ts:244`),
`DELETE /mcp/connections/:id` (`public-mcp.ts:245`).
Migration: `mcp_oauth_clients`, `mcp_oauth_requests`, and `mcp_oauth_tokens`. Strong: OAuth device/request consent,
same-origin checks, rate limits, and assistant token management.

**W3-29 MCP connection skills review and agent files.**
`GET /companies/:companyId/mcp-skills` (`mcp-skills.ts:62`),
`GET /companies/:companyId/mcp-skills/:skillId/content` (`mcp-skills.ts:70`),
`POST /companies/:companyId/mcp-skills/:skillId/approve` (`mcp-skills.ts:87`),
`POST /companies/:companyId/mcp-skills/:skillId/decline` (`mcp-skills.ts:99`),
`GET /agents/me/mcp-skills/:skillId/files` (`mcp-skills.ts:112`).
Migration: `company_mcp_skills`. Strong: `skill_config:update` + `skills.install` policy checks, live MCP resource
reading, and active agent run-token file reads.

**W3-30 MCP Apps views, context, messages, and tool calls.**
`GET /issues/:issueId/mcp-app-views` (`mcp-apps.ts:174`),
`GET /issues/:issueId/mcp-app-views/:viewId` (`mcp-apps.ts:179`),
`GET /issues/:issueId/tool-call-progress` (`mcp-apps.ts:169`),
`PUT /issues/:issueId/mcp-app-views/:viewId/model-context` (`mcp-apps.ts:110`),
`POST /issues/:issueId/mcp-app-views/:viewId/messages` (`mcp-apps.ts:141`),
`POST /issues/:issueId/mcp-app-views/:viewId/tool-calls` (`tool-access.ts:2499`).
Migration: `tool_mcp_app_views`. Strong: private-task `issue:read` / `issue:comment` gates, interactive-user check,
remote MCP resource reading, and live MCP tool execution.

**W3-31 Skill sources discovery, GitHub sync, and updates.**
`GET /companies/:companyId/skill-sources/repositories` (`company-skills.ts:399`),
`GET /companies/:companyId/skill-sources/:sourceId/branches` (`company-skills.ts:390`),
`POST /companies/:companyId/skill-sources/discover` (`company-skills.ts:412`),
`POST /companies/:companyId/skill-sources/preview` (`company-skills.ts:455`),
`PATCH /companies/:companyId/skill-sources/:sourceId` (`company-skills.ts:468`),
`POST /companies/:companyId/skill-sources/:sourceId/refresh` (`company-skills.ts:472`),
`DELETE /companies/:companyId/skill-sources/:sourceId` (`company-skills.ts:476`),
`GET /companies/:companyId/skills/:skillId/update-status` (`company-skills.ts:1208`),
`GET /companies/:companyId/skills/:skillId/update-diff` (`company-skills.ts:1231`),
`POST /companies/:companyId/skills/:skillId/install-update` (`company-skills.ts:1810`).
Migration: `company_skill_repository_snapshots` and `company_skill_package_snapshots` (closing `0055` deferred FKs).
Strong: outbound GitHub API requests using user/org grants, NDJSON streaming scans, and skill policy gates.

**W3-32 Skill catalog files, install, workspace scan, audit, and reset.**
`GET /skills/catalog/:catalogId/files` (`company-skills.ts:494`),
`POST /companies/:companyId/skills/install-catalog` (`company-skills.ts:1635`),
`POST /companies/:companyId/skills/browse-project` (`company-skills.ts:1686`),
`POST /companies/:companyId/skills/scan-projects` (`company-skills.ts:1697`),
`POST /companies/:companyId/skills/:skillId/audit` (`company-skills.ts:1774`),
`POST /companies/:companyId/skills/:skillId/reset` (`company-skills.ts:1870`).
No migration. Strong: outbound GitHub catalog fetches with SHA-256 pinning, host project workspace disk scans, skill
content security audit, and `skills.*` policy authorization.

**W3-33 Skill test inputs and test run templates.**
`POST /companies/:companyId/skills/:skillId/test-inputs` (`company-skills.ts:589`),
`PATCH /companies/:companyId/skills/:skillId/test-inputs/:inputId` (`company-skills.ts:614`),
`DELETE /companies/:companyId/skills/:skillId/test-inputs/:inputId` (`company-skills.ts:644`),
`POST /companies/:companyId/skill-test-run-templates` (`company-skills.ts:676`),
`PATCH /companies/:companyId/skill-test-run-templates/:templateId` (`company-skills.ts:700`),
`DELETE /companies/:companyId/skill-test-run-templates/:templateId` (`company-skills.ts:729`).
Migration: `company_skill_test_inputs` and `company_skill_test_run_templates`. Strong: `skills.edit` company skill
policy evaluation on test fixtures.

**W3-34 Skill test runs execution, cancel, and delete.**
`POST /companies/:companyId/skills/:skillId/test-runs` (`company-skills.ts:777`),
`POST /companies/:companyId/skills/:skillId/test-runs/:runId/cancel` (`company-skills.ts:884`),
`DELETE /companies/:companyId/skills/:skillId/test-runs/:runId` (`company-skills.ts:927`).
Migration: `company_skill_test_runs`. Strong: creates/cancels private harness issues, checks agent `project:read` and
`skills.test` policy, and wakes/cancels agent runs via heartbeat.

**W3-35 Skill test inputs, templates, and runs read views.**
See [w3-35-skill-test-reads.md](w3-35-skill-test-reads.md).
`GET /companies/:companyId/skill-test-run-templates` (`company-skills.ts:670`),
`GET /companies/:companyId/skills/:skillId/test-inputs` (`company-skills.ts:582`),
`GET /companies/:companyId/skills/:skillId/test-runs` (`company-skills.ts:754`),
`GET /companies/:companyId/skills/:skillId/test-runs/:runId` (`company-skills.ts:764`).
No migration. Small: pure read-only lists and detail views reusing `require_company`.

**W3-36 Plugin registry, lifecycle, examples, and UI static alignment.**
`GET /plugins/examples` (`plugins.ts:926`),
`POST /plugins/install` (`plugins.ts:1199`),
`POST /plugins/:pluginId/enable` (`plugins.ts:2106`),
`POST /plugins/:pluginId/disable` (`plugins.ts:2145`),
`POST /plugins/:pluginId/upgrade` (`plugins.ts:2317`),
`DELETE /plugins/:pluginId` (`plugins.ts:2069`),
`GET /_plugins/:pluginId/ui/*filePath` (`plugin-ui-static.ts:233`).
Migration: `plugins` and `plugin_company_settings`. Touches `routes_plugins.rs` and `plugin_host.rs`. Strong:
instance-admin package install/upgrade/uninstall, bundled plugin disk scanning, worker lifecycle, and static UI asset
serving (fix finding 8).

**W3-37 Plugin config mutations, bridge RPC, and SSE stream.**
`POST /plugins/:pluginId/config` (`plugins.ts:2399`),
`POST /plugins/:pluginId/config/test` (`plugins.ts:2532`),
`POST /plugins/:pluginId/bridge/data` (`plugins.ts:1460`),
`POST /plugins/:pluginId/bridge/action` (`plugins.ts:1553`),
`POST /plugins/:pluginId/data/:key` (`plugins.ts:1647`),
`POST /plugins/:pluginId/actions/:key` (`plugins.ts:1737`),
`GET /plugins/:pluginId/bridge/stream/:channel` (`plugins.ts:1829`).
No migration (`plugin_configs` exists in `0013`). Touches `routes_plugins.rs` and `plugin_worker.rs`. Strong: secret-ref
validation, worker `validateConfig`/`getData`/`performAction` RPC execution, and SSE streaming.

**W3-38 Plugin tool discovery and execution.**
`GET /plugins/tools` (`plugins.ts:1014`),
`POST /plugins/tools/execute` (`plugins.ts:1061`).
No migration. Touches `routes_plugins.rs` and `plugin_worker.rs`. Strong: agent tool-gateway filtering, run-context
binding validation, and plugin worker tool execution.

**W3-39 Plugin jobs, webhooks, logs, and dashboard.**
`POST /plugins/:pluginId/jobs/:jobId/trigger` (`plugins.ts:2732`),
`GET /plugins/:pluginId/jobs/:jobId/runs` (`plugins.ts:2680`),
`POST /plugins/:pluginId/webhooks/:endpointKey` (`plugins.ts:2789`),
`GET /plugins/:pluginId/logs` (`plugins.ts:2255`),
`GET /plugins/:pluginId/dashboard` (`plugins.ts:3085`).
Migration: `plugin_jobs`, `plugin_job_runs`, `plugin_webhook_deliveries`, and `plugin_logs`. Strong: unauthenticated
webhook ingestion, manual job triggers, multi-company operational scoping (`pluginOperationalReadCompanyIds`), and worker
process diagnostics.

**W3-40 Plugin trusted local folders.**
`GET /plugins/:pluginId/companies/:companyId/local-folders` (`plugins.ts:2926`),
`GET /plugins/:pluginId/companies/:companyId/local-folders/:folderKey/status` (`plugins.ts:2957`),
`POST /plugins/:pluginId/companies/:companyId/local-folders/:folderKey/validate` (`plugins.ts:2980`),
`PUT /plugins/:pluginId/companies/:companyId/local-folders/:folderKey` (`plugins.ts:3013`).
No migration (uses `W3-36` `plugin_company_settings`). Strong: inspects and saves host filesystem folder paths (fix
finding 6).

**W3-41 Plugin UI contributions, detail, health, config, and jobs views.**
See [w3-41-plugin-read-views.md](w3-41-plugin-read-views.md).
`GET /plugins/ui-contributions` (`plugins.ts:971`),
`GET /plugins/:pluginId` (`plugins.ts:2039`),
`GET /plugins/:pluginId/health` (`plugins.ts:2187`),
`GET /plugins/:pluginId/config` (`plugins.ts:2367`),
`GET /plugins/:pluginId/jobs` (`plugins.ts:2634`).
No migration. Small: pure read-only metadata, health, config, and job-list views reusing `require_board_org_access`
and `require_company`.

**W3-42 Prompt injection prevention.**
`GET /companies/:companyId/prompt-injection-prevention` (`prompt-injection-prevention.ts:17`),
`PUT /companies/:companyId/prompt-injection-prevention` (`prompt-injection-prevention.ts:24`),
`GET /companies/:companyId/prompt-injection-prevention/models` (`prompt-injection-prevention.ts:30`),
`POST /companies/:companyId/prompt-injection-prevention/test` (`prompt-injection-prevention.ts:39`).
Migration: `prompt_injection_prevention_settings` (or columns on `ai_routing_policies`). Strong: AI connection
permission checks, outbound OpenRouter model fetch, and live classifier probe.
