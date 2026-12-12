# Phase 11 route inventory audit — upstream vs Rust (migration completeness oracle)

Lane R1 (Phase 11). Upstream tree READ-ONLY: `/home/michel/projects/paperclip`.
Rust tree: `/home/michel/projects/paperclip-rs` at `checkpoint/0.1.11` (`8509c57`, VERSION 0.1.11).

Evidence paths below are upstream-repo-relative (`server/src/...`, `packages/...`) unless prefixed
`paperclip-rs/`. Every classified route row carries its upstream `file:line` evidence.
Rust catalog evidence is `paperclip-rs/crates/paperclip-server/src/lib.rs` ROUTE_CATALOG (lines 450-1199).

## 1. Counting method (stated, reproducible)

Upstream universe = every `router.<verb>(` registration call in `server/src/routes/*.ts`
excluding `*.test.ts`, verb in {get, post, put, patch, delete, all, head}:

```bash
grep -rEho 'router\.(get|post|put|patch|delete|all|head)[[:space:]]*\(' \
  /home/michel/projects/paperclip/server/src/routes/*.ts --exclude='*.test.ts' | wc -l
# -> 1222 registration calls in 131 non-test files (113 files carry routes; 18 carry none)
```

Reconciliation with the prior claim of ~1222: exact. The Phase 10 review claim (1222,
`docs/reviews/2026-12-09-phase10-review.md:94`) counts the same calls including the two
`router.head` calls (`server/src/routes/liveness.ts:17`, `server/src/routes/ready.ts:15`);
excluding `head` gives 1220. No `registerRouter` calls and no `.route()` chains exist in
`server/src/routes/*.ts` (verified by scan; routes register on `const router = Router()`).

1222 calls expand to **1282 method-paths**:

- 1213 calls have a literal, template, array, or resolvable-constant first argument
  (array calls expand: public-mcp setup + management pair routes, +4 paths).
- 9 calls are loop registrations expanded from their bodies (all read, none guessed):
  - `server/src/routes/muse.ts:80` (2 calls: get/post branches over `MUSE_PUBLIC_ROUTES`,
    48 entries at `packages/shared/src/muse-protocol.ts:7-54`) -> 48 routes.
  - `server/src/routes/public-mcp.ts:74` (1 discovery call over `mcpDiscoveryDocuments`,
    `server/src/services/public-mcp/discovery.ts:22-31`, two profile instantiations at
    `server/src/app.ts:1175,1182`) -> 5 document routes.
  - `server/src/routes/public-mcp.ts:76-84` (6 calls over per-profile `oauthPath`/`endpoint`,
    `server/src/routes/public-mcp.ts:46-48`) -> 12 routes (personal + dot variants).
- Constant paths resolved from bodies: `COMPANY_IMPORT_ROUTE_PATH` = `/import`
  (`server/src/routes/company-import-paths.ts:1`), `COMPANY_IMPORT_TRANSFERS_ROUTE_PATH` =
  `/import/transfers` (`packages/shared/src/company-import-transfer.ts:9`), local `path`/`invite*`
  constants in dot-runner.ts:17,31 / grok-bot.ts:20 / muse.ts (board factory) /
  muse-qualification.ts:17, `OAUTH_CLIENT_ID_METADATA_DOCUMENT_PATH`
  (`server/src/services/tool-access/oauth/client-metadata.ts:9-10`, used at tool-access.ts:1030).

Mount prefixes resolved from `server/src/app.ts` (api router mounted at `/api`, app.ts:1191):
default `/api`; `/api/companies` (companies.ts, app.ts:800); `/api/health` (app.ts:785);
`/api/cloud` (app.ts:787); `/api/liveness` + `/api/ready` (app.ts:626-627);
`/api/customer-success/v1` (app.ts:632); `/api/internal/cloud-inference` (app.ts:686);
`/api/auth` (app.ts:701). App-level mounts with already-absolute paths take prefix ``:
museTransportRoutes, publicMcpIngressRoutes, workloadIdentityPublicRoutes,
agentSetupProgressAgentRoutes, runtimeConnectionIntentRoutes, nativeRunMcpRoutes,
voiceWebhookRoutes, emailWebhookRoutes, chatWebhookRoutes, mcpGatewayProtocolRoutes,
pluginUiStaticRoutes (app.ts:635-647,674,717,731,1037,1195). `llmRoutes` is mounted twice
(app.ts:705 at root, app.ts:801 on api); counted once at its reachable `/api/llms/...` shape.
Register-style helpers counted in their own files: `registerAgentProjectAccessRoutes`
(agent-project-access.ts:10, called agents.ts:5238), `registerIssueDocumentBatchRoute`
(issue-document-batch.ts:44, called issues.ts:11645).

Rust side: `ROUTE_CATALOG` at `paperclip-rs/crates/paperclip-server/src/lib.rs:450-1199`
enumerates **169 paths / 225 method-path pairs**. Cross-check against wired axum routes:
171 literal `.route("...")` calls exist in `crates/paperclip-server/src/`; every catalog path
is wired, and exactly 2 wired routes are missing catalog rows (teams installed/preview,
`routes_catalog.rs:54,58`) — classified DIVERGENT-BOUNDED below, flagged for INT.

Matching rule: normalized segment equality (param name/casing ignored; `*`/`{*}` wildcard
segments match positionally). PRESENT = same method + same normalized path in ROUTE_CATALOG.
Handler-semantic parity is NOT proven by a catalog match; families with recorded semantic
divergences are moved to DIVERGENT-BOUNDED with contract citations (section 5).

## 2. Totals per class (1282 expanded upstream method-paths)

| Class | Count | Meaning |
|---|---|---|
| PRESENT | 187 | method+path in ROUTE_CATALOG, no recorded semantic divergence |
| DIVERGENT-BOUNDED | 28 | present in Rust with recorded divergence (section 5) |
| ABSENT-DEFERRED-CLOUD | 11 | cloud-only routes, classified separately (section 3) |
| ABSENT-DEFERRED | 304 | absent with recorded contract/substrate reason (section 4) |
| ABSENT-FEASIBLE | 752 | absent, bounded lane-sized slice exists (section 6) |
| **Total** | **1282** | = 1222 upstream registration calls expanded |

Absent total (all ABSENT-* classes) = 1067. Present-or-divergent coverage = 215 of 1282 (16.8%).

## 3. Cloud-only routes (separate subtotal: 11)

| Method | Path | Evidence |
|---|---|---|
| ALL | `/api/internal/cloud-inference/v1/*subpath` | `server/src/routes/cloud-inference.ts:27` |
| GET | `/api/companies/:companyId/cloud-inference/status` | `server/src/routes/cloud-inference.ts:46` |
| POST | `/api/companies/:companyId/cloud-inference/migrate` | `server/src/routes/cloud-inference.ts:60` |
| POST | `/api/companies/:companyId/cloud-inference/telemetry` | `server/src/routes/cloud-inference.ts:100` |
| GET | `/api/cloud/stacks` | `server/src/routes/cloud.ts:44` |
| GET | `/api/customer-success/v1/run-authority` | `server/src/routes/customer-success.ts:179` |
| POST | `/api/customer-success/v1/read` | `server/src/routes/customer-success.ts:239` |
| POST | `/api/customer-success/v1/read-v2` | `server/src/routes/customer-success.ts:240` |
| POST | `/api/customer-success/v1/read-v3` | `server/src/routes/customer-success.ts:241` |
| POST | `/api/customer-success/v1/run-liveness` | `server/src/routes/customer-success.ts:245` |
| POST | `/api/onboarding/telemetry` | `server/src/routes/onboarding-telemetry.ts:75` |

## 4. Deferred register (304 non-cloud routes)

| Group | Count | Reason (recorded; silent widening forbidden) |
|---|---|---|
| TOOLACCESS-OAUTH-AS | 107 | Tool-access OAuth authorization-server substrate absent (client registration, grants, consent flows in tool-access.ts); bounded CRUD subset gated on an AS substrate decision. Sole exception: the static CIMD document route is ABSENT-FEASIBLE (slice tool-access-cimd). |
| MUSE-PROTOCOL | 59 | External Muse machine protocol: 48-route MUSE_PUBLIC_ROUTES loop (packages/shared/src/muse-protocol.ts:7-54, registered at muse.ts:80) + 8 board binding routes + 3 qualification routes. Exact manifest is consumed by Cloud (server/src/routes/muse.ts:18). No phase contract; needs dedicated protocol contract + broker substrate. |
| PUBLIC-MCP | 31 | Public MCP OAuth ingress/management substrate absent (OAuth issuer, device flow, discovery documents, per-profile endpoints /mcp/paperclip and /mcp/runner instantiated at server/src/app.ts:1175,1182). No phase contract; D6-adjacent distribution decision. |
| PLUGIN-REGISTRY | 27 | Plugin registry prerequisite unmet: registry table/lifecycle, tool dispatch, job scheduler, db.* namespaces (2026-12-09-phase10-contract.md:1543-1546, section 10 S5). Present subset: GET /api/plugins only (plus Rust-shaped spawn/config/API seams, see Rust-only table). |
| D6-RUNNER | 25 | Runner production stays NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652); Phase 10 spike is fake-only (docs/reviews/2026-12-09-phase10-review.md:55-61). Covers dot-runner, grok-bot (requires paperclip_runner + public HTTPS broker), native-run MCP, runtime connection-intents, qualify-runner, issue runner-goal. |
| DEV-ONLY | 16 | Dev-only upstream surface (smoke-lab routes + health dev-server restart control at health.ts:148). Recorded deviation: Rust keeps dev levers out of the production route surface (cf. BACKLOG silent-port-bump note). |
| PTY-LOGIN | 13 | Interactive login-session substrate absent: sandbox PTY lease manager wiring exists upstream only as production transport (server/src/app.ts:852-879). Rust fake-exec suites do not cover live PTY leases. |
| BROWSER-SUBSTRATE | 9 | Browser-use automation runtime substrate absent on the Rust side; needs a substrate decision before a bounded core can be contracted. |
| ENV-IMAGE-SUBSTRATE | 9 | Environment custom-image template/setup-session substrate absent (sandbox image build flow with terminal sessions). |
| D5-TEAMS | 2 | Blocked on catalog-body vendoring decision D5 (2026-12-09-phase10-contract.md:1646-1649). Installing teams/catalog files from stub bodies would fake-install semantics (docs/reviews/2026-12-09-phase10-review.md:48-49). Coordinator leaning (vendor read-only like Phase 9 manifests) is NOT recorded as decided; routes stay deferred until teams-install lane proves bodies exist in the upstream tree. |
| CONDITIONAL-SUBSTRATE | 2 | Mounted upstream only when the operator service is configured (instanceDatabaseBackupRoutes server/src/app.ts:983-985; instanceServerMetricsRoutes app.ts:986). No backup/metrics service substrate on the Rust side. |
| GATEWAY-PROTOCOL | 2 | MCP gateway protocol HTTP endpoint (tool-gateway.ts mcpGatewayProtocolRoutes, mounted server/src/app.ts:1037); Rust gateway-lite is MCP-tool-side only, no HTTP gateway endpoint substrate. |
| WORKLOAD-OIDC | 2 | Public OIDC discovery/JWKS endpoints for workload identity (workload-identity.ts:23,31); no OIDC issuer substrate on the Rust side. |

Full per-route deferred rows are in section 8 (filter ABSENT-DEFERRED*).

## 5. Divergent-bounded register (28 routes)

Method-mismatch (path in Rust catalog, upstream method absent), renamed/nested paths,
wired-but-uncatalogued teams routes, and present routes with recorded semantic divergence:

| Method | Upstream path | Divergence | Evidence |
|---|---|---|---|
| POST | `/api/companies/:companyId/cases` | company-gate authz divergence recorded D3 (retained-source filtering + sourceTrust gate deferred); contract S3.2 (2026-12-09-phase10-contract.md:792), section 12 D3 (:1640-1642) | `server/src/routes/cases.ts:677` |
| GET | `/api/companies/:companyId/cases/types` | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:770` |
| GET | `/api/companies/:companyId/cases` | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:787` |
| POST | `/api/cases/:id/links` | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1398` |
| GET | `/api/cases/:id/events` | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1522` |
| GET | `/api/issues/:issueId/cases` | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1603` |
| GET | `/api/cases/:id` | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1636` |
| PATCH | `/api/cases/:id` | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1652` |
| POST | `/api/companies/:companyId/export` | bounded export scope (company+agents) + stricter scrub; contract S4.2 (2026-12-09-phase10-contract.md:901), review:32-36 | `server/src/routes/companies.ts:531` |
| POST | `/api/companies/:companyId/exports` | bounded export scope (company+agents) + stricter scrub; contract S4.2 (2026-12-09-phase10-contract.md:901) | `server/src/routes/companies.ts:1136` |
| POST | `/api/companies/:companyId/skills/:skillId/versions` | board-only policy substitution pending D4 review; contract section 12 D4 (2026-12-09-phase10-contract.md:1643-1645) | `server/src/routes/company-skills.ts:965` |
| POST | `/api/companies/:companyId/skills/:skillId/fork` | DB-only fork, reassignments rejected loud; review:46-47, contract section 10 S7 (:1549-1551) | `server/src/routes/company-skills.ts:1040` |
| POST | `/api/companies/:companyId/skills` | path present in Rust catalog, method absent (Rust GET only); upstream company-skills.ts:1280 | `server/src/routes/company-skills.ts:1280` |
| PATCH | `/api/companies/:companyId/skills/:skillId` | path present in Rust catalog, method absent (Rust GET only); upstream company-skills.ts:1366 | `server/src/routes/company-skills.ts:1366` |
| DELETE | `/api/companies/:companyId/skills/:skillId` | path present in Rust catalog, method absent (Rust GET only); upstream company-skills.ts:1733 | `server/src/routes/company-skills.ts:1733` |
| GET | `/api/issues/:id/cost-summary` | Rust nests under company: GET /api/companies/{cid}/issues/{issueId}/cost-summary (lib.rs catalog); upstream costs.ts (see per-route table) | `server/src/routes/costs.ts:233` |
| POST | `/api/decisions/:id/decide` | effects execution deferred loud (execution_status NULL + effectsDeferred); contract S2 + section 10 (2026-12-09-phase10-contract.md:1532-1534), review:24-26 | `server/src/routes/decisions.ts:182` |
| POST | `/api/decisions/:id/dismiss` | effects execution deferred loud; contract section 10 (2026-12-09-phase10-contract.md:1532-1534) | `server/src/routes/decisions.ts:191` |
| POST | `/api/decisions/:id/cancel` | effects execution deferred loud; contract section 10 (2026-12-09-phase10-contract.md:1532-1534) | `server/src/routes/decisions.ts:197` |
| GET | `/api/environments/:id/delete-blast-radius` | Rust renames to GET /api/environments/{id}/blast-radius (lib.rs catalog); upstream environments.ts:766 | `server/src/routes/environments.ts:766` |
| PATCH | `/api/execution-workspaces/:id` | path present in Rust catalog, method absent (Rust GET only); upstream execution-workspaces.ts:1195 | `server/src/routes/execution-workspaces.ts:1195` |
| GET | `/api/plugins/:pluginId/config` | path present in Rust catalog as PUT only (plugin spawn-prep config seam); upstream plugins.ts:2367 | `server/src/routes/plugins.ts:2367` |
| POST | `/api/plugins/:pluginId/config` | path present in Rust catalog as PUT only (plugin spawn-prep config seam); upstream plugins.ts:2399 | `server/src/routes/plugins.ts:2399` |
| POST | `/api/routine-triggers/public/:publicId/fire` | webhook none mode stays 422 pending D1 (fail-closed fire); review:51-54, contract section 12 D1 (2026-12-09-phase10-contract.md:1633-1635) | `server/src/routes/routines.ts:816` |
| PATCH | `/api/secrets/:id` | Rust nests under company: PATCH /api/companies/{cid}/secrets/{id} (lib.rs catalog); upstream secrets.ts:1045 | `server/src/routes/secrets.ts:1045` |
| DELETE | `/api/secrets/:id` | Rust nests under company: DELETE /api/companies/{cid}/secrets/{id} (lib.rs catalog); upstream secrets.ts:1119 | `server/src/routes/secrets.ts:1119` |
| GET | `/api/companies/:companyId/teams/catalog/installed` | wired in routes_catalog.rs:54-56 but MISSING ROUTE_CATALOG row (OpenAPI under-reports); upstream teams-catalog.ts:88 | `server/src/routes/teams-catalog.ts:88` |
| POST | `/api/companies/:companyId/teams/catalog/:catalogId/preview` | wired in routes_catalog.rs:58-59 but MISSING ROUTE_CATALOG row; upstream teams-catalog.ts:94 | `server/src/routes/teams-catalog.ts:94` |

## 6. Feasible slices (752 routes in 102 slices)

Top slices by route count (full slice list in section 8 rows; slice = `_slice` per row):

| Slice | Routes |
|---|---|
| chat-channels-management-core | 58 |
| access | 40 |
| responsibilities-widening | 35 |
| secrets-widening | 34 |
| issues-long-tail | 29 |
| headless-queues-events | 20 |
| cases-documents-labels-handoffs | 19 |
| costs | 19 |
| tool-gateway | 18 |
| ai-connections | 17 |
| projects | 15 |
| voice-sessions | 15 |
| email | 14 |
| agents-long-tail | 13 |
| agents-run-observability | 13 |
| skills-sources | 13 |
| skills-test-runs | 13 |
| headless-channels-schemas | 13 |
| decision-queues | 12 |
| routines-triggers-revisions-annotations | 12 |

Slice rules: default slice = upstream file stem; large files split by sub-path cluster
(issues-*, agents-*, skills-*, import-*, cases-*, chat-channels-management-core,
responsibilities-widening). `chat-channels-management-core` (58) and `email` (14) include
their single webhook-ingress route each as bounded-core work (fixture-secret signature
verification, stub provider — the Phase 8 routine-webhook pattern); live provider
delivery inside those slices stays deferred-loud per slice contract, not per route.

## 7. Rust-only catalog paths (no upstream routes/*.ts match) and extra-door routes

Rust ROUTE_CATALOG paths with no upstream method-path match (20 paths). Authentication
sign-up/sign-in/sign-out are covered upstream by the conditional Better Auth wildcard
(section 7.2), not by routes/*.ts; the rest are Rust-shaped bounded subsets or spikes:

| Rust path | Methods | Note |
|---|---|---|
| `/api/auth/board-claim` | POST | Rust create-link POST; upstream exposes only GET/claim under /api/board-claim/:token (access.ts:2653,2664) which ARE present |
| `/api/auth/me` | GET | Rust convenience current-actor (upstream: GET /api/auth/get-session + profile, auth.ts:52,108) |
| `/api/auth/sign-in` | POST | Better Auth wildcard coverage (app.ts:703), explicit Rust subset |
| `/api/auth/sign-out` | POST | Better Auth wildcard coverage (app.ts:703), explicit Rust subset |
| `/api/auth/sign-up` | POST | Better Auth wildcard coverage (app.ts:703), explicit Rust subset |
| `/api/companies/{cid}/events/ws` | GET | upstream equivalent is the live-events WS upgrade outside routes/*.ts (`/api/companies/company-1/events/ws`, server/src/__tests__/live-events-ws.test.ts:57); counted here as Rust-side present-custom, NOT in the 1282 universe |
| `/api/companies/{cid}/issues/{issueId}/cost-summary` | GET | renamed/nested form of upstream GET /api/issues/:id/cost-summary (see divergent register) |
| `/api/companies/{cid}/secrets/resolve` | POST | Rust HTTP exposure of plugin secrets.resolve seam (Phase 10 S5); upstream resolve is plugin-host internal, not an HTTP route |
| `/api/companies/{cid}/secrets/{id}` | DELETE,GET,PATCH | nested form of upstream /api/secrets/:id family (see divergent register) |
| `/api/environments/{id}/blast-radius` | GET | renamed form of upstream delete-blast-radius (see divergent register) |
| `/api/issues/{id}/related-work` | GET | Rust standalone read; upstream embeds relatedWork in issue payloads (issues.ts:10410) |
| `/api/plugins/{id}/api` | GET,POST | Rust plugin scoped-API proxy seam (Phase 9 http.fetch/spawn subset); upstream plugin surface is registry/bridge routes (plugins.ts) — deferred group PLUGIN-REGISTRY |
| `/api/plugins/{id}/api/{*path}` | GET,POST | Rust plugin scoped-API proxy seam; see above |
| `/api/plugins/{id}/companies/{cid}/restart` | POST | Rust per-company spawn trigger (Phase 9); upstream lifecycle is enable/disable (plugins.ts:2106,2145) — deferred |
| `/api/plugins/{id}/companies/{cid}/start` | POST | Rust per-company spawn trigger (Phase 9); upstream enable/disable deferred |
| `/api/plugins/{id}/companies/{cid}/stop` | POST | Rust per-company spawn trigger (Phase 9); upstream enable/disable deferred |
| `/api/plugins/{id}/restart` | POST | Rust spawn trigger (Phase 9); upstream has no start/stop/restart routes |
| `/api/plugins/{id}/start` | POST | Rust spawn trigger (Phase 9); upstream has no start/stop/restart routes |
| `/api/plugins/{id}/stop` | POST | Rust spawn trigger (Phase 9); upstream has no start/stop/restart routes |
| `/api/runner/v1/connect/{runId}` | GET | D6 fake-spike socket (Phase 10 S9, routes_runner.rs); production coordinator NO-GO |

### 7.2 Extra-door upstream routes outside the 1222-call universe (not counted above)

| Route | Evidence | Class if counted |
|---|---|---|
| GET `/api/chat-github/manifest/callback` | `server/src/app.ts:734` | ABSENT-DEFERRED (chat/github wizard substrate, with PUBLIC-MCP group) |
| GET `/api/chat-github/cloud/callback` | `server/src/app.ts:740` | ABSENT-DEFERRED (above) |
| GET `/api/chat-github/identity/callback` | `server/src/app.ts:744` | ABSENT-DEFERRED (above) |
| ALL `/api/auth/{*authPath}` (Better Auth handler, conditional `opts.betterAuthHandler`) | `server/src/app.ts:702-704` | DIVERGENT-BOUNDED family: Rust explicit subset (sign-up/sign-in/sign-out/get-session/profile + Rust-only /me); remaining Better Auth endpoints (OAuth providers, phone, passkey, etc.) absent-feasible as auth-widening slice, NOT enumerated here because the wildcard body lives in the better-auth library, not in routes/*.ts |
| GET `/api/runtime/runner/attachment` | `server/src/services/native-runtime/runner-attachment-download.ts:16,119` (mounted app.ts:647) | ABSENT-DEFERRED (D6-RUNNER: runner attachment grant substrate) |
| PUT/GET `/mcp/files/upload`, `/mcp/files/download` | `server/src/services/public-mcp/file-transfers.ts:36,155,199` (mounted app.ts:1173-1174, only under publicMcpOAuth) | ABSENT-DEFERRED (PUBLIC-MCP) |
| PUT/GET `/mcp/runner/files/upload`, `/mcp/runner/files/download` | `server/src/services/public-mcp/file-transfers.ts:36,155,199` (second instantiation app.ts:1179-1181) | ABSENT-DEFERRED (PUBLIC-MCP/D6) |
| POST dot-principal control endpoint (single `router.use` gate on `dotPrincipalControlPath`, POST-only) | `server/src/modules/external-agents/cloud-principal-http.ts:53-70` (mounted app.ts:621) | ABSENT-DEFERRED-CLOUD (cloud control assertion only) |
| GET `/api/companies/:companyId/events/ws` (WS upgrade) | `server/src/__tests__/live-events-ws.test.ts:57` | PRESENT-custom on Rust side (catalog row exists); outside routes/*.ts universe |

## 8. Full classification table (1282 expanded method-paths, grouped by upstream file)

Zero-route non-test files in `server/src/routes/*.ts` (18, helpers/schemas/mounts only): `authz.ts`, `adapter-login-route-spine.ts`, `agent-person-authz.ts`, `cases-schemas.ts`, `company-import-paths.ts`, `connection-management-authz.ts`, `environment-selection.ts`, `experimental-api-metadata.ts`, `experimental-api-paths.ts`, `index.ts` (re-exports, `server/src/routes/index.ts:1-54`), `issues-checkout-wakeup.ts`, `org-chart-svg.ts`, `posthog-proxy.ts` (proxy mount resolved at app.ts:209,571; router lives outside routes/*.ts), `pull-request-work-product-query.ts`, `readable-issue.ts`, `responsibility-owner.ts`, `workspace-command-authz.ts`, `workspace-runtime-service-authz.ts`.

| File | PRESENT | DIVERGENT | DEF-CLOUD | DEFERRED | FEASIBLE | Total |
|---|---|---|---|---|---|---|
| access.ts | 2 | 0 | 0 | 0 | 40 | 42 |
| activity.ts | 2 | 0 | 0 | 0 | 6 | 8 |
| adapters.ts | 2 | 0 | 0 | 0 | 8 | 10 |
| agent-avatars.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| agent-chat-messages.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| agent-commentary.ts | 0 | 0 | 0 | 0 | 3 | 3 |
| agent-interaction-permissions.ts | 0 | 0 | 0 | 0 | 2 | 2 |
| agent-observability.ts | 0 | 0 | 0 | 0 | 5 | 5 |
| agent-permission-grants.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| agent-profile-avatar.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| agent-project-access.ts | 0 | 0 | 0 | 0 | 2 | 2 |
| agent-setup-progress.ts | 0 | 0 | 0 | 0 | 5 | 5 |
| agents.ts | 22 | 0 | 0 | 14 | 51 | 87 |
| ai-connections.ts | 0 | 0 | 0 | 0 | 17 | 17 |
| announcements.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| approvals.ts | 11 | 0 | 0 | 0 | 0 | 11 |
| assets.ts | 0 | 0 | 0 | 0 | 3 | 3 |
| attention.ts | 0 | 0 | 0 | 0 | 8 | 8 |
| auth.ts | 3 | 0 | 0 | 0 | 0 | 3 |
| board-chat.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| browser-use.ts | 0 | 0 | 0 | 9 | 0 | 9 |
| built-in-agents.ts | 0 | 0 | 0 | 0 | 8 | 8 |
| case-handoffs.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| cases.ts | 0 | 8 | 0 | 0 | 15 | 23 |
| chat-channels.ts | 0 | 0 | 0 | 0 | 58 | 58 |
| cloud-inference.ts | 0 | 0 | 4 | 0 | 0 | 4 |
| cloud.ts | 0 | 0 | 1 | 0 | 0 | 1 |
| companies.ts | 9 | 2 | 0 | 0 | 15 | 26 |
| company-skill-policy.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| company-skills.ts | 14 | 5 | 0 | 1 | 39 | 59 |
| connection-event-wake.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| connection-intents.ts | 0 | 0 | 0 | 5 | 4 | 9 |
| costs.ts | 17 | 1 | 0 | 0 | 19 | 37 |
| customer-success.ts | 0 | 0 | 5 | 0 | 0 | 5 |
| dashboard.ts | 1 | 0 | 0 | 0 | 1 | 2 |
| decision-models.ts | 0 | 0 | 0 | 0 | 5 | 5 |
| decision-queues.ts | 0 | 0 | 0 | 0 | 12 | 12 |
| decision-training.ts | 0 | 0 | 0 | 0 | 7 | 7 |
| decisions.ts | 5 | 3 | 0 | 0 | 1 | 9 |
| dot-runner.ts | 0 | 0 | 0 | 6 | 0 | 6 |
| email.ts | 0 | 0 | 0 | 0 | 14 | 14 |
| environments.ts | 5 | 1 | 0 | 9 | 6 | 21 |
| ephemeral-enrollment.ts | 0 | 0 | 0 | 0 | 3 | 3 |
| execution-workspaces.ts | 1 | 1 | 0 | 0 | 8 | 10 |
| fast-responses.ts | 0 | 0 | 0 | 0 | 6 | 6 |
| file-resources.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| folders.ts | 0 | 0 | 0 | 0 | 7 | 7 |
| goals.ts | 5 | 0 | 0 | 0 | 0 | 5 |
| grok-bot.ts | 0 | 0 | 0 | 10 | 0 | 10 |
| headless-channels-schemas.ts | 4 | 0 | 0 | 0 | 13 | 17 |
| headless-identity.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| headless-queues-events.ts | 0 | 0 | 0 | 0 | 20 | 20 |
| health.ts | 1 | 0 | 0 | 1 | 0 | 2 |
| inbox-agent-policy.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| inbox-dismissals.ts | 0 | 0 | 0 | 0 | 3 | 3 |
| instance-database-backups.ts | 0 | 0 | 0 | 1 | 0 | 1 |
| instance-server-metrics.ts | 0 | 0 | 0 | 1 | 0 | 1 |
| instance-settings.ts | 4 | 0 | 0 | 0 | 8 | 12 |
| issue-document-batch.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| issue-tree-control.ts | 0 | 0 | 0 | 0 | 6 | 6 |
| issues.ts | 43 | 0 | 0 | 2 | 75 | 120 |
| link-previews.ts | 0 | 0 | 0 | 0 | 2 | 2 |
| liveness.ts | 2 | 0 | 0 | 0 | 0 | 2 |
| llms.ts | 0 | 0 | 0 | 0 | 3 | 3 |
| managed-agent-profiles.ts | 0 | 0 | 0 | 0 | 2 | 2 |
| mcp-apps.ts | 0 | 0 | 0 | 0 | 5 | 5 |
| mcp-skills.ts | 0 | 0 | 0 | 0 | 5 | 5 |
| muse-qualification.ts | 0 | 0 | 0 | 3 | 0 | 3 |
| muse.ts | 0 | 0 | 0 | 56 | 0 | 56 |
| native-run-mcp.ts | 0 | 0 | 0 | 1 | 0 | 1 |
| onboarding-chat.ts | 0 | 0 | 0 | 0 | 2 | 2 |
| onboarding-seed.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| onboarding-telemetry.ts | 0 | 0 | 1 | 0 | 0 | 1 |
| openapi.ts | 1 | 0 | 0 | 0 | 0 | 1 |
| plugin-ui-static.ts | 1 | 0 | 0 | 0 | 0 | 1 |
| plugins.ts | 1 | 2 | 0 | 27 | 0 | 30 |
| primary-agent.ts | 0 | 0 | 0 | 0 | 2 | 2 |
| project-tools.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| projects.ts | 5 | 0 | 0 | 0 | 15 | 20 |
| prompt-injection-prevention.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| public-mcp.ts | 0 | 0 | 0 | 31 | 0 | 31 |
| ready.ts | 2 | 0 | 0 | 0 | 0 | 2 |
| recent-tasks.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| remote-agent-profiles.ts | 0 | 0 | 0 | 0 | 2 | 2 |
| resource-memberships.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| responsibilities.ts | 7 | 0 | 0 | 0 | 4 | 11 |
| responsibility-areas.ts | 4 | 0 | 0 | 0 | 0 | 4 |
| responsibility-automation.ts | 0 | 0 | 0 | 0 | 7 | 7 |
| responsibility-bars.ts | 0 | 0 | 0 | 0 | 5 | 5 |
| responsibility-dashboard.ts | 0 | 0 | 0 | 0 | 7 | 7 |
| responsibility-metrics.ts | 0 | 0 | 0 | 0 | 5 | 5 |
| responsibility-runs.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| responsibility-status-reports.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| responsibility-summaries.ts | 0 | 0 | 0 | 0 | 2 | 2 |
| routine-suggestions.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| routines.ts | 7 | 1 | 0 | 0 | 12 | 20 |
| secrets.ts | 2 | 2 | 0 | 0 | 34 | 38 |
| sidebar-badges.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| sidebar-preferences.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| slack-tools.ts | 0 | 0 | 0 | 0 | 7 | 7 |
| smoke-lab.ts | 0 | 0 | 0 | 15 | 0 | 15 |
| status-cards.ts | 0 | 0 | 0 | 0 | 12 | 12 |
| summary-slots.ts | 0 | 0 | 0 | 0 | 4 | 4 |
| tailscale-connections.ts | 0 | 0 | 0 | 0 | 7 | 7 |
| task-workspaces.ts | 0 | 0 | 0 | 0 | 3 | 3 |
| teams-catalog.ts | 2 | 2 | 0 | 1 | 1 | 6 |
| tool-access.ts | 0 | 0 | 0 | 107 | 1 | 108 |
| tool-gateway.ts | 0 | 0 | 0 | 2 | 18 | 20 |
| user-profiles.ts | 0 | 0 | 0 | 0 | 1 | 1 |
| voice-sessions.ts | 0 | 0 | 0 | 0 | 15 | 15 |
| workflows.ts | 0 | 0 | 0 | 0 | 5 | 5 |
| workload-identity.ts | 0 | 0 | 0 | 2 | 2 | 4 |
| workspace-preferences.ts | 2 | 0 | 0 | 0 | 0 | 2 |

### `access.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/board-claim/:token` | PRESENT | ROUTE_CATALOG match | `server/src/routes/access.ts:2653` |
| 2 | POST | `/api/board-claim/:token/claim` | PRESENT | ROUTE_CATALOG match | `server/src/routes/access.ts:2664` |
| 3 | POST | `/api/bootstrap/claim` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:2701` |
| 4 | POST | `/api/cli-auth/challenges` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:2748` |
| 5 | GET | `/api/cli-auth/challenges/:id` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:2772` |
| 6 | POST | `/api/cli-auth/challenges/:id/approve` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:2840` |
| 7 | POST | `/api/cli-auth/challenges/:id/cancel` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:2882` |
| 8 | GET | `/api/cli-auth/me` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:2896` |
| 9 | GET | `/api/board-api-keys` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:2933` |
| 10 | POST | `/api/board-api-keys` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:2951` |
| 11 | DELETE | `/api/board-api-keys/:keyId` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3093` |
| 12 | POST | `/api/cli-auth/revoke-current` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3117` |
| 13 | GET | `/api/skills/available` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3404` |
| 14 | GET | `/api/skills/index` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3409` |
| 15 | GET | `/api/skills/:skillName` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3430` |
| 16 | POST | `/api/companies/:companyId/invites` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3438` |
| 17 | POST | `/api/companies/:companyId/openclaw/invite-prompt` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3494` |
| 18 | GET | `/api/invites/:token` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3549` |
| 19 | GET | `/api/invites/:token/logo` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3581` |
| 20 | GET | `/api/invites/:token/onboarding` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3634` |
| 21 | GET | `/api/invites/:token/onboarding.txt` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3653` |
| 22 | GET | `/api/invites/:token/skills/index` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3676` |
| 23 | GET | `/api/invites/:token/skills/:skillName` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3698` |
| 24 | GET | `/api/invites/:token/test-resolution` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3717` |
| 25 | POST | `/api/invites/:token/accept` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:3760` |
| 26 | POST | `/api/invites/:inviteId/revoke` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4254` |
| 27 | GET | `/api/companies/:companyId/invites` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4295` |
| 28 | GET | `/api/companies/:companyId/join-requests` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4303` |
| 29 | POST | `/api/companies/:companyId/join-requests/:requestId/approve` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4317` |
| 30 | POST | `/api/companies/:companyId/join-requests/:requestId/reject` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4468` |
| 31 | POST | `/api/join-requests/:requestId/claim-api-key` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4516` |
| 32 | GET | `/api/companies/:companyId/members` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4600` |
| 33 | GET | `/api/companies/:companyId/user-directory` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4613` |
| 34 | PATCH | `/api/companies/:companyId/members/:memberId` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4620` |
| 35 | PATCH | `/api/companies/:companyId/members/:memberId/role-and-grants` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4655` |
| 36 | POST | `/api/companies/:companyId/members/:memberId/archive` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4700` |
| 37 | PATCH | `/api/companies/:companyId/members/:memberId/permissions` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4741` |
| 38 | POST | `/api/admin/users/:userId/promote-instance-admin` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4777` |
| 39 | GET | `/api/admin/users` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4788` |
| 40 | POST | `/api/admin/users/:userId/demote-instance-admin` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4849` |
| 41 | GET | `/api/admin/users/:userId/company-access` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4861` |
| 42 | PUT | `/api/admin/users/:userId/company-access` | ABSENT-FEASIBLE | slice access | `server/src/routes/access.ts:4868` |

### `activity.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/activity` | PRESENT | ROUTE_CATALOG match | `server/src/routes/activity.ts:235` |
| 2 | GET | `/api/companies/:companyId/audit/agent-actions` | ABSENT-FEASIBLE | slice activity | `server/src/routes/activity.ts:259` |
| 3 | GET | `/api/companies/:companyId/audit/agent-actions.csv` | ABSENT-FEASIBLE | slice activity | `server/src/routes/activity.ts:299` |
| 4 | POST | `/api/companies/:companyId/activity` | PRESENT | ROUTE_CATALOG match | `server/src/routes/activity.ts:355` |
| 5 | GET | `/api/issues/:id/activity` | ABSENT-FEASIBLE | slice activity | `server/src/routes/activity.ts:367` |
| 6 | GET | `/api/issues/:id/runs` | ABSENT-FEASIBLE | slice activity | `server/src/routes/activity.ts:384` |
| 7 | GET | `/api/issues/:id/context-usage` | ABSENT-FEASIBLE | slice activity | `server/src/routes/activity.ts:404` |
| 8 | GET | `/api/heartbeat-runs/:runId/issues` | ABSENT-FEASIBLE | slice activity | `server/src/routes/activity.ts:414` |

### `adapters.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/adapters` | PRESENT | ROUTE_CATALOG match | `server/src/routes/adapters.ts:274` |
| 2 | POST | `/api/adapters/install` | ABSENT-FEASIBLE | slice adapters | `server/src/routes/adapters.ts:347` |
| 3 | GET | `/api/adapters/:type` | ABSENT-FEASIBLE | slice adapters | `server/src/routes/adapters.ts:472` |
| 4 | PATCH | `/api/adapters/:type` | ABSENT-FEASIBLE | slice adapters | `server/src/routes/adapters.ts:495` |
| 5 | PATCH | `/api/adapters/:type/override` | ABSENT-FEASIBLE | slice adapters | `server/src/routes/adapters.ts:553` |
| 6 | DELETE | `/api/adapters/:type` | ABSENT-FEASIBLE | slice adapters | `server/src/routes/adapters.ts:584` |
| 7 | POST | `/api/adapters/:type/reload` | ABSENT-FEASIBLE | slice adapters | `server/src/routes/adapters.ts:662` |
| 8 | POST | `/api/adapters/:type/reinstall` | ABSENT-FEASIBLE | slice adapters | `server/src/routes/adapters.ts:716` |
| 9 | GET | `/api/adapters/:type/config-schema` | PRESENT | ROUTE_CATALOG match | `server/src/routes/adapters.ts:791` |
| 10 | GET | `/api/adapters/:type/ui-parser.js` | ABSENT-FEASIBLE | slice adapters | `server/src/routes/adapters.ts:831` |

### `agent-avatars.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/agent-avatars/:version/:palette/:file` | ABSENT-FEASIBLE | slice agent-avatars | `server/src/routes/agent-avatars.ts:32` |

### `agent-chat-messages.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/agents/me/chat/messages` | ABSENT-FEASIBLE | slice agent-chat-messages | `server/src/routes/agent-chat-messages.ts:9` |

### `agent-commentary.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/agent-commentary` | ABSENT-FEASIBLE | slice agent-commentary | `server/src/routes/agent-commentary.ts:41` |
| 2 | GET | `/api/companies/:companyId/agent-commentary/:id` | ABSENT-FEASIBLE | slice agent-commentary | `server/src/routes/agent-commentary.ts:56` |
| 3 | POST | `/api/companies/:companyId/agent-commentary` | ABSENT-FEASIBLE | slice agent-commentary | `server/src/routes/agent-commentary.ts:74` |

### `agent-interaction-permissions.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/agents/:id/interaction-permissions` | ABSENT-FEASIBLE | slice agent-interaction-permissions | `server/src/routes/agent-interaction-permissions.ts:20` |
| 2 | PATCH | `/api/agents/:id/interaction-permissions` | ABSENT-FEASIBLE | slice agent-interaction-permissions | `server/src/routes/agent-interaction-permissions.ts:25` |

### `agent-observability.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/observability` | ABSENT-FEASIBLE | slice agent-observability | `server/src/routes/agent-observability.ts:21` |
| 2 | GET | `/api/companies/:companyId/observability/status` | ABSENT-FEASIBLE | slice agent-observability | `server/src/routes/agent-observability.ts:27` |
| 3 | PUT | `/api/companies/:companyId/observability` | ABSENT-FEASIBLE | slice agent-observability | `server/src/routes/agent-observability.ts:33` |
| 4 | DELETE | `/api/companies/:companyId/observability` | ABSENT-FEASIBLE | slice agent-observability | `server/src/routes/agent-observability.ts:37` |
| 5 | POST | `/api/companies/:companyId/observability/test` | ABSENT-FEASIBLE | slice agent-observability | `server/src/routes/agent-observability.ts:42` |

### `agent-permission-grants.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | PATCH | `/api/agents/:id/permission-grants` | ABSENT-FEASIBLE | slice agent-permission-grants | `server/src/routes/agent-permission-grants.ts:14` |

### `agent-profile-avatar.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | PUT | `/api/companies/:companyId/agents/:agentId/avatar` | ABSENT-FEASIBLE | slice agent-profile-avatar | `server/src/routes/agent-profile-avatar.ts:13` |

### `agent-project-access.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/agents/:id/project-access` | ABSENT-FEASIBLE | slice agent-project-access | `server/src/routes/agent-project-access.ts:11` |
| 2 | POST | `/api/agents/:id/project-access` | ABSENT-FEASIBLE | slice agent-project-access | `server/src/routes/agent-project-access.ts:18` |

### `agent-setup-progress.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | PUT | `/api/agent-setup-progress/:id/checklist` | ABSENT-FEASIBLE | slice agent-setup-progress | `server/src/routes/agent-setup-progress.ts:37` |
| 2 | POST | `/api/agent-setup-progress/:id/items/:key` | ABSENT-FEASIBLE | slice agent-setup-progress | `server/src/routes/agent-setup-progress.ts:41` |
| 3 | POST | `/api/agent-setup-progress/:id/finish` | ABSENT-FEASIBLE | slice agent-setup-progress | `server/src/routes/agent-setup-progress.ts:47` |
| 4 | POST | `/api/companies/:companyId/agent-setup-progress` | ABSENT-FEASIBLE | slice agent-setup-progress | `server/src/routes/agent-setup-progress.ts:85` |
| 5 | GET | `/api/agent-setup-progress/:id` | ABSENT-FEASIBLE | slice agent-setup-progress | `server/src/routes/agent-setup-progress.ts:99` |

### `agents.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/agents/:id/qualify-runner` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/agents.ts:1889` |
| 2 | GET | `/api/companies/:companyId/adapters/:type/models` | ABSENT-FEASIBLE | slice agents-adapter-probe | `server/src/routes/agents.ts:3187` |
| 3 | GET | `/api/companies/:companyId/adapters/:type/detect-model` | ABSENT-FEASIBLE | slice agents-adapter-probe | `server/src/routes/agents.ts:3308` |
| 4 | POST | `/api/companies/:companyId/adapters/:type/test-environment` | ABSENT-FEASIBLE | slice agents-adapter-probe | `server/src/routes/agents.ts:3419` |
| 5 | GET | `/api/companies/:companyId/adapters/:type/auth-signal` | ABSENT-FEASIBLE | slice agents-adapter-probe | `server/src/routes/agents.ts:3824` |
| 6 | POST | `/api/companies/:companyId/adapters/:type/login-sessions` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:3864` |
| 7 | GET | `/api/companies/:companyId/adapters/:type/login-sessions/active` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:3951` |
| 8 | GET | `/api/companies/:companyId/adapters/:type/login-sessions/:sessionId` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:3975` |
| 9 | POST | `/api/companies/:companyId/adapters/:type/login-sessions/:sessionId/cancel` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:3996` |
| 10 | GET | `/api/agents/:id/skills` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:4025` |
| 11 | POST | `/api/agents/:id/skills/sync` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:4069` |
| 12 | GET | `/api/companies/:companyId/agents` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:4170` |
| 13 | GET | `/api/instance/scheduler-heartbeats` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:4189` |
| 14 | GET | `/api/companies/:companyId/org` | ABSENT-FEASIBLE | slice agents-org-chart | `server/src/routes/agents.ts:4253` |
| 15 | GET | `/api/companies/:companyId/org.svg` | ABSENT-FEASIBLE | slice agents-org-chart | `server/src/routes/agents.ts:4261` |
| 16 | GET | `/api/companies/:companyId/org.png` | ABSENT-FEASIBLE | slice agents-org-chart | `server/src/routes/agents.ts:4273` |
| 17 | GET | `/api/companies/:companyId/agent-configurations` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:4285` |
| 18 | GET | `/api/agents/me` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:4292` |
| 19 | GET | `/api/agents/me/inbox-lite` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:4329` |
| 20 | GET | `/api/agents/me/inbox/mine` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:4379` |
| 21 | GET | `/api/agents/:id/identity` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:4408` |
| 22 | GET | `/api/agents/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:4414` |
| 23 | GET | `/api/agents/:id/configuration` | ABSENT-FEASIBLE | slice agents-config-revisions | `server/src/routes/agents.ts:4441` |
| 24 | GET | `/api/agents/:id/config-revisions` | ABSENT-FEASIBLE | slice agents-config-revisions | `server/src/routes/agents.ts:4452` |
| 25 | GET | `/api/agents/:id/config-revisions/:revisionId` | ABSENT-FEASIBLE | slice agents-config-revisions | `server/src/routes/agents.ts:4464` |
| 26 | POST | `/api/agents/:id/config-revisions/:revisionId/rollback` | ABSENT-FEASIBLE | slice agents-config-revisions | `server/src/routes/agents.ts:4481` |
| 27 | GET | `/api/agents/:id/runtime-state` | ABSENT-FEASIBLE | slice agents-runtime-state | `server/src/routes/agents.ts:4575` |
| 28 | GET | `/api/agents/:id/task-sessions` | ABSENT-FEASIBLE | slice agents-runtime-state | `server/src/routes/agents.ts:4586` |
| 29 | POST | `/api/agents/:id/runtime-state/reset-session` | ABSENT-FEASIBLE | slice agents-runtime-state | `server/src/routes/agents.ts:4602` |
| 30 | POST | `/api/companies/:companyId/agent-hires` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:5033` |
| 31 | POST | `/api/companies/:companyId/agents` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:5039` |
| 32 | PATCH | `/api/agents/:id/permissions` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:5240` |
| 33 | PATCH | `/api/agents/:id/instructions-path` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:5321` |
| 34 | GET | `/api/agents/:id/instructions-bundle` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5403` |
| 35 | PATCH | `/api/agents/:id/instructions-bundle` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5428` |
| 36 | GET | `/api/agents/:id/instructions-bundle/file` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5476` |
| 37 | PUT | `/api/agents/:id/instructions-bundle/file` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5509` |
| 38 | GET | `/api/agents/:id/instructions-bundle/candidates` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5606` |
| 39 | POST | `/api/agents/:id/instructions-bundle/candidates/:runId/resolve` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5613` |
| 40 | GET | `/api/agents/:id/instructions-bundle/history` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5624` |
| 41 | GET | `/api/agents/:id/instructions-bundle/revision/:revisionId` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5633` |
| 42 | GET | `/api/agents/:id/instructions-bundle/diff` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5642` |
| 43 | POST | `/api/agents/:id/instructions-bundle/restore` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5652` |
| 44 | DELETE | `/api/agents/:id/instructions-bundle/file` | ABSENT-FEASIBLE | slice agents-instructions-bundle | `server/src/routes/agents.ts:5666` |
| 45 | POST | `/api/agents/:id/connection-intents/:interactionId/adopt` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:5705` |
| 46 | PATCH | `/api/agents/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:5738` |
| 47 | POST | `/api/agents/:id/lifecycle/retry` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:6102` |
| 48 | POST | `/api/agents/:id/pause` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6117` |
| 49 | POST | `/api/agents/:id/resume` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6143` |
| 50 | POST | `/api/agents/:id/clear-error` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6178` |
| 51 | POST | `/api/agents/:id/approve` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6210` |
| 52 | POST | `/api/agents/:id/terminate` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6246` |
| 53 | DELETE | `/api/agents/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6302` |
| 54 | GET | `/api/agents/:id/keys` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6334` |
| 55 | POST | `/api/agents/:id/keys` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6346` |
| 56 | DELETE | `/api/agents/:id/keys/:keyId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6376` |
| 57 | POST | `/api/agents/:id/wakeup` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6699` |
| 58 | POST | `/api/agents/:id/heartbeat/invoke` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:6706` |
| 59 | POST | `/api/agents/:id/claude-login` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:6824` |
| 60 | GET | `/api/companies/:companyId/claude-oauth-token-status` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:7043` |
| 61 | POST | `/api/companies/:companyId/setup-token-login-sessions` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:7059` |
| 62 | GET | `/api/companies/:companyId/setup-token-login-sessions/active` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:7183` |
| 63 | GET | `/api/companies/:companyId/setup-token-login-sessions/:sessionId` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:7210` |
| 64 | GET | `/api/companies/:companyId/setup-token-login-sessions/:sessionId/prompt` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:7229` |
| 65 | POST | `/api/companies/:companyId/setup-token-login-sessions/:sessionId/code` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:7262` |
| 66 | POST | `/api/companies/:companyId/setup-token-login-sessions/:sessionId/completion` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:7299` |
| 67 | POST | `/api/companies/:companyId/setup-token-login-sessions/:sessionId/cancel` | ABSENT-DEFERRED | PTY-LOGIN: interactive login PTY lease substrate absent (production setup-token transport app.ts:852-879); fake-only suites pattern does not cover live PTY leases | `server/src/routes/agents.ts:7321` |
| 68 | GET | `/api/companies/:companyId/heartbeat-runs` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:7358` |
| 69 | GET | `/api/companies/:companyId/provider-traces` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7378` |
| 70 | GET | `/api/companies/:companyId/assigned-work-invariant` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:7410` |
| 71 | GET | `/api/companies/:companyId/live-runs` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7418` |
| 72 | GET | `/api/heartbeat-runs/:runId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:7458` |
| 73 | POST | `/api/heartbeat-runs/:runId/cancel` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:7477` |
| 74 | POST | `/api/heartbeat-runs/:runId/runtime-requests/:requestId/resolve` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7516` |
| 75 | POST | `/api/heartbeat-runs/:runId/watchdog-decisions` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7727` |
| 76 | GET | `/api/heartbeat-runs/:runId/provider-trace` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7760` |
| 77 | POST | `/api/heartbeat-runs/:runId/provider-trace/reproject-workspace-diffs` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7787` |
| 78 | POST | `/api/heartbeat-runs/:runId/provider-trace/frames/:frameId/reveal` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7849` |
| 79 | GET | `/api/heartbeat-runs/:runId/provider-trace/download` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7889` |
| 80 | DELETE | `/api/heartbeat-runs/:runId/provider-trace` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7926` |
| 81 | GET | `/api/heartbeat-runs/:runId/events` | PRESENT | ROUTE_CATALOG match | `server/src/routes/agents.ts:7950` |
| 82 | GET | `/api/heartbeat-runs/:runId/log` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:7981` |
| 83 | GET | `/api/heartbeat-runs/:runId/workspace-operations` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:8008` |
| 84 | GET | `/api/workspace-operations/:operationId/log` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:8024` |
| 85 | GET | `/api/issues/:issueId/live-runs` | ABSENT-FEASIBLE | slice agents-run-observability | `server/src/routes/agents.ts:8045` |
| 86 | GET | `/api/issues/:issueId/execution` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:8065` |
| 87 | GET | `/api/issues/:issueId/active-run` | ABSENT-FEASIBLE | slice agents-long-tail | `server/src/routes/agents.ts:8075` |

### `ai-connections.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/ai-connection-pools` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:164` |
| 2 | GET | `/api/companies/:companyId/ai-connection-pools/:poolId/inspection` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:171` |
| 3 | POST | `/api/companies/:companyId/ai-connection-pools` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:178` |
| 4 | DELETE | `/api/companies/:companyId/ai-connection-pools/:poolId` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:185` |
| 5 | POST | `/api/companies/:companyId/ai-connections/local/attempts` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:193` |
| 6 | POST | `/api/companies/:companyId/ai-connections/local/check` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:202` |
| 7 | DELETE | `/api/companies/:companyId/ai-connections/local/attempts/:sessionId` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:210` |
| 8 | POST | `/api/companies/:companyId/ai-connections/local/attempts/:sessionId/code` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:217` |
| 9 | GET | `/api/companies/:companyId/ai-connections` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:232` |
| 10 | GET | `/api/companies/:companyId/ai-connections/:connectionId/usage` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:265` |
| 11 | GET | `/api/companies/:companyId/ai-connections/:connectionId/identity` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:278` |
| 12 | GET | `/api/companies/:companyId/ai-connections/:connectionId/active-runs` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:294` |
| 13 | POST | `/api/companies/:companyId/ai-connections` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:335` |
| 14 | POST | `/api/companies/:companyId/ai-connections/local` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:368` |
| 15 | PUT | `/api/companies/:companyId/ai-connections/default` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:383` |
| 16 | GET | `/api/companies/:companyId/ai-connections/login/:sessionId/setup` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:417` |
| 17 | GET | `/api/companies/:companyId/ai-connections/login/:sessionId` | ABSENT-FEASIBLE | slice ai-connections | `server/src/routes/ai-connections.ts:429` |

### `announcements.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/announcements/current` | ABSENT-FEASIBLE | slice announcements | `server/src/routes/announcements.ts:22` |
| 2 | GET | `/api/announcements/:id/image` | ABSENT-FEASIBLE | slice announcements | `server/src/routes/announcements.ts:27` |
| 3 | GET | `/api/announcements/:id/animation` | ABSENT-FEASIBLE | slice announcements | `server/src/routes/announcements.ts:36` |
| 4 | POST | `/api/announcements/:id/dismiss` | ABSENT-FEASIBLE | slice announcements | `server/src/routes/announcements.ts:47` |

### `approvals.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/approvals` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:380` |
| 2 | GET | `/api/approvals/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:389` |
| 3 | POST | `/api/companies/:companyId/approvals` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:397` |
| 4 | GET | `/api/approvals/:id/issues` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:452` |
| 5 | POST | `/api/approvals/:id/approve` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:461` |
| 6 | POST | `/api/approvals/:id/reject` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:580` |
| 7 | POST | `/api/approvals/:id/request-revision` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:616` |
| 8 | POST | `/api/approvals/:id/cancel` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:649` |
| 9 | POST | `/api/approvals/:id/resubmit` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:666` |
| 10 | GET | `/api/approvals/:id/comments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:701` |
| 11 | POST | `/api/approvals/:id/comments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/approvals.ts:709` |

### `assets.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/assets/images` | ABSENT-FEASIBLE | slice assets | `server/src/routes/assets.ts:116` |
| 2 | POST | `/api/companies/:companyId/logo` | ABSENT-FEASIBLE | slice assets | `server/src/routes/assets.ts:225` |
| 3 | GET | `/api/assets/:assetId/content` | ABSENT-FEASIBLE | slice assets | `server/src/routes/assets.ts:327` |

### `attention.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/attention/summary` | ABSENT-FEASIBLE | slice attention | `server/src/routes/attention.ts:73` |
| 2 | GET | `/api/companies/:companyId/attention/tasks` | ABSENT-FEASIBLE | slice attention | `server/src/routes/attention.ts:84` |
| 3 | GET | `/api/companies/:companyId/attention/run-history` | ABSENT-FEASIBLE | slice attention | `server/src/routes/attention.ts:95` |
| 4 | GET | `/api/companies/:companyId/attention/history` | ABSENT-FEASIBLE | slice attention | `server/src/routes/attention.ts:114` |
| 5 | GET | `/api/companies/:companyId/attention` | ABSENT-FEASIBLE | slice attention | `server/src/routes/attention.ts:143` |
| 6 | POST | `/api/companies/:companyId/attention/:sourceKind/:sourceId/claim` | ABSENT-FEASIBLE | slice attention | `server/src/routes/attention.ts:212` |
| 7 | POST | `/api/companies/:companyId/attention/:sourceKind/:sourceId/close` | ABSENT-FEASIBLE | slice attention | `server/src/routes/attention.ts:253` |
| 8 | POST | `/api/companies/:companyId/attention/:sourceKind/:sourceId/transfer` | ABSENT-FEASIBLE | slice attention | `server/src/routes/attention.ts:340` |

### `auth.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/auth/get-session` | PRESENT | ROUTE_CATALOG match | `server/src/routes/auth.ts:52` |
| 2 | GET | `/api/auth/profile` | PRESENT | ROUTE_CATALOG match | `server/src/routes/auth.ts:108` |
| 3 | PATCH | `/api/auth/profile` | PRESENT | ROUTE_CATALOG match | `server/src/routes/auth.ts:116` |

### `board-chat.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/board/chat/stream` | ABSENT-FEASIBLE | slice board-chat | `server/src/routes/board-chat.ts:99` |

### `browser-use.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/issues/:issueId/browsers` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:43` |
| 2 | GET | `/api/issues/:issueId/browsers/:browserId/viewer` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:52` |
| 3 | POST | `/api/issues/:issueId/browsers/:browserId/presence` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:70` |
| 4 | POST | `/api/issues/:issueId/browsers/:browserId/viewport` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:83` |
| 5 | POST | `/api/issues/:issueId/browsers/:browserId/viewport/release` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:98` |
| 6 | POST | `/api/issues/:issueId/browsers/:browserId/control` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:113` |
| 7 | GET | `/api/companies/:companyId/browser-use-cloud/grants/:grantId/profiles` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:127` |
| 8 | GET | `/api/companies/:companyId/browser-use-cloud/grants/:grantId/settings` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:142` |
| 9 | PUT | `/api/companies/:companyId/browser-use-cloud/grants/:grantId/settings` | ABSENT-DEFERRED | BROWSER-SUBSTRATE: browser automation runtime substrate absent on Rust side; needs substrate decision before bounded core | `server/src/routes/browser-use.ts:157` |

### `built-in-agents.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/built-in-agents` | ABSENT-FEASIBLE | slice built-in-agents | `server/src/routes/built-in-agents.ts:148` |
| 2 | GET | `/api/companies/:companyId/built-in-agents/:key/status` | ABSENT-FEASIBLE | slice built-in-agents | `server/src/routes/built-in-agents.ts:156` |
| 3 | POST | `/api/companies/:companyId/built-in-agents/:key/reconcile` | ABSENT-FEASIBLE | slice built-in-agents | `server/src/routes/built-in-agents.ts:164` |
| 4 | POST | `/api/companies/:companyId/built-in-agents/:key/provision` | ABSENT-FEASIBLE | slice built-in-agents | `server/src/routes/built-in-agents.ts:180` |
| 5 | POST | `/api/companies/:companyId/built-in-agents/:key/reset` | ABSENT-FEASIBLE | slice built-in-agents | `server/src/routes/built-in-agents.ts:216` |
| 6 | POST | `/api/companies/:companyId/built-in-agents/:key/routines/:routineKey/enable` | ABSENT-FEASIBLE | slice built-in-agents | `server/src/routes/built-in-agents.ts:232` |
| 7 | POST | `/api/companies/:companyId/built-in-agents/:key/routines/:routineKey/disable` | ABSENT-FEASIBLE | slice built-in-agents | `server/src/routes/built-in-agents.ts:260` |
| 8 | POST | `/api/companies/:companyId/built-in-agents/:key/routines/:routineKey/run` | ABSENT-FEASIBLE | slice built-in-agents | `server/src/routes/built-in-agents.ts:288` |

### `case-handoffs.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/case-handoffs` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/case-handoffs.ts:15` |
| 2 | GET | `/api/cases/:caseId/handoffs` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/case-handoffs.ts:21` |
| 3 | POST | `/api/cases/:caseId/handoffs/:handoffId/retry` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/case-handoffs.ts:35` |
| 4 | POST | `/api/cases/:caseId/handoffs/:handoffId/cancel` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/case-handoffs.ts:36` |

### `cases.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/cases` | DIVERGENT-BOUNDED | company-gate authz divergence recorded D3 (retained-source filtering + sourceTrust gate deferred); contract S3.2 (2026-12-09-phase10-contract.md:792), section 12 D3 (:1640-1642) | `server/src/routes/cases.ts:677` |
| 2 | GET | `/api/companies/:companyId/cases/types` | DIVERGENT-BOUNDED | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:770` |
| 3 | GET | `/api/companies/:companyId/cases` | DIVERGENT-BOUNDED | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:787` |
| 4 | GET | `/api/cases/:id/documents/:key` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:881` |
| 5 | GET | `/api/cases/:id/documents/:key/annotations` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:890` |
| 6 | GET | `/api/cases/:id/documents/:key/annotations/:threadId` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:903` |
| 7 | POST | `/api/cases/:id/documents/:key/annotations` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:917` |
| 8 | POST | `/api/cases/:id/documents/:key/annotations/:threadId/comments` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:956` |
| 9 | PATCH | `/api/cases/:id/documents/:key/annotations/:threadId` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:993` |
| 10 | PUT | `/api/cases/:id/documents/:key/annotations/:threadId/comments/:commentId/reactions/:reaction` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1076` |
| 11 | DELETE | `/api/cases/:id/documents/:key/annotations/:threadId/comments/:commentId/reactions/:reaction` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1081` |
| 12 | PUT | `/api/cases/:id/documents/:key` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1086` |
| 13 | POST | `/api/cases/:id/documents/:key/lock` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1234` |
| 14 | POST | `/api/cases/:id/documents/:key/unlock` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1257` |
| 15 | POST | `/api/cases/:id/documents/:key/revisions/:revisionId/restore` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1279` |
| 16 | DELETE | `/api/cases/:id/documents/:key` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1377` |
| 17 | POST | `/api/cases/:id/links` | DIVERGENT-BOUNDED | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1398` |
| 18 | POST | `/api/cases/:id/attachments` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1449` |
| 19 | GET | `/api/cases/:id/events` | DIVERGENT-BOUNDED | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1522` |
| 20 | GET | `/api/cases/:id/documents/:key/revisions` | ABSENT-FEASIBLE | slice cases-documents-labels-handoffs | `server/src/routes/cases.ts:1549` |
| 21 | GET | `/api/issues/:issueId/cases` | DIVERGENT-BOUNDED | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1603` |
| 22 | GET | `/api/cases/:id` | DIVERGENT-BOUNDED | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1636` |
| 23 | PATCH | `/api/cases/:id` | DIVERGENT-BOUNDED | company-gate authz divergence D3; contract S3.2 (2026-12-09-phase10-contract.md:792) | `server/src/routes/cases.ts:1652` |

### `chat-channels.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/chat-endpoints` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:190` |
| 2 | POST | `/api/companies/:companyId/chat-endpoints` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:197` |
| 3 | GET | `/api/chat-endpoints/:endpointId` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:214` |
| 4 | GET | `/api/companies/:companyId/chat-slack/setup-options` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:227` |
| 5 | POST | `/api/chat-endpoints/:endpointId/slack/managed/authorize` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:233` |
| 6 | POST | `/api/chat-endpoints/:endpointId/slack/managed/provision` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:239` |
| 7 | DELETE | `/api/companies/:companyId/chat-slack/manager-grants/:grantId` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:244` |
| 8 | GET | `/api/chat-slack/managed/oauth/callback` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:250` |
| 9 | POST | `/api/chat-endpoints/:endpointId/slack/test-message` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:268` |
| 10 | POST | `/api/chat-endpoints/:endpointId/slack/registration` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:273` |
| 11 | POST | `/api/chat-endpoints/:endpointId/slack/install` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:279` |
| 12 | POST | `/api/chat-endpoints/:endpointId/slack/resume` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:285` |
| 13 | GET | `/api/chat-slack/oauth/callback` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:291` |
| 14 | GET | `/api/chat-endpoints/:endpointId/github/configuration` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:316` |
| 15 | PUT | `/api/chat-endpoints/:endpointId/github/configuration` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:320` |
| 16 | POST | `/api/chat-endpoints/:endpointId/github/verify` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:324` |
| 17 | PUT | `/api/chat-endpoints/:endpointId/github/progress` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:328` |
| 18 | GET | `/api/chat-endpoints/:endpointId/github/reviews/:reviewId` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:332` |
| 19 | GET | `/api/chat-endpoints/:endpointId/github/reviews` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:341` |
| 20 | GET | `/api/chat-endpoints/:endpointId/github/personal-connections` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:345` |
| 21 | POST | `/api/chat-endpoints/:endpointId/github/identity` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:349` |
| 22 | POST | `/api/chat-endpoints/:endpointId/github/people/lookup` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:353` |
| 23 | POST | `/api/chat-endpoints/:endpointId/github/registration` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:357` |
| 24 | POST | `/api/chat-endpoints/:endpointId/github/registration/restart` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:365` |
| 25 | PUT | `/api/chat-endpoints/:endpointId/github/draft` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:370` |
| 26 | POST | `/api/chat-endpoints/:endpointId/github/setup` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:375` |
| 27 | POST | `/api/chat-endpoints/:endpointId/github/identity/start` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:382` |
| 28 | POST | `/api/chat-endpoints/:endpointId/github/identity/confirm` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:388` |
| 29 | POST | `/api/chat-endpoints/:endpointId/github/app` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:393` |
| 30 | POST | `/api/chat-endpoints/:endpointId/github/repositories/refresh` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:405` |
| 31 | GET | `/api/chat-endpoints/:endpointId/github/repositories` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:409` |
| 32 | PUT | `/api/chat-endpoints/:endpointId/github/repositories/access` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:415` |
| 33 | PATCH | `/api/chat-endpoints/:endpointId` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:420` |
| 34 | POST | `/api/chat-endpoints/:endpointId/photon/inspect` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:431` |
| 35 | POST | `/api/chat-endpoints/:endpointId/setup` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:437` |
| 36 | POST | `/api/chat-endpoints/:endpointId/setup-secret` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:456` |
| 37 | POST | `/api/chat-endpoints/:endpointId/provider-work/:actionId/retry` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:471` |
| 38 | POST | `/api/chat-endpoints/:endpointId/test` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:476` |
| 39 | POST | `/api/chat-endpoints/:endpointId/finish` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:481` |
| 40 | GET | `/api/chat-endpoints/:endpointId/test-status` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:487` |
| 41 | GET | `/api/chat-endpoints/:endpointId/resources` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:495` |
| 42 | PUT | `/api/chat-endpoints/:endpointId/resources` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:500` |
| 43 | GET | `/api/chat-endpoints/:endpointId/principals` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:516` |
| 44 | POST | `/api/chat-endpoints/:endpointId/principals/:principalId/link-intent` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:521` |
| 45 | DELETE | `/api/chat-endpoints/:endpointId/principals/:principalId/link` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:538` |
| 46 | POST | `/api/chat-identity-links/confirm` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:550` |
| 47 | POST | `/api/chat-identity-links/request-access` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:561` |
| 48 | GET | `/api/chat-identity-links/preview` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:568` |
| 49 | GET | `/api/chat-endpoints/:endpointId/conversations` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:588` |
| 50 | GET | `/api/chat-endpoints/:endpointId/activity` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:593` |
| 51 | POST | `/api/chat-endpoints/:endpointId/deliveries/:deliveryId/replay` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:604` |
| 52 | POST | `/api/chat-endpoints/:endpointId/publications/:publicationId/replay` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:616` |
| 53 | POST | `/api/chat-endpoints/:endpointId/publications/:publicationId/resolve` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:628` |
| 54 | POST | `/api/chat-endpoints/:endpointId/actions/:actionId/resolve` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:646` |
| 55 | POST | `/api/chat-endpoints/:endpointId/conversations/:conversationId/publications` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:663` |
| 56 | GET | `/api/chat-endpoints/:endpointId/conversations/:conversationId/publications/:publicationId/status` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:697` |
| 57 | GET | `/api/issues/:issueId/chat-binding` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:722` |
| 58 | POST | `/api/chat-webhooks/:publicId/:provider` | ABSENT-FEASIBLE | slice chat-channels-management-core | `server/src/routes/chat-channels.ts:801` |

### `cloud-inference.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | ALL | `/api/internal/cloud-inference/v1/*subpath` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/cloud-inference.ts:27` |
| 2 | GET | `/api/companies/:companyId/cloud-inference/status` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/cloud-inference.ts:46` |
| 3 | POST | `/api/companies/:companyId/cloud-inference/migrate` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/cloud-inference.ts:60` |
| 4 | POST | `/api/companies/:companyId/cloud-inference/telemetry` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/cloud-inference.ts:100` |

### `cloud.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/cloud/stacks` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/cloud.ts:44` |

### `companies.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:381` |
| 2 | GET | `/api/companies/stats` | ABSENT-FEASIBLE | slice companies-widening | `server/src/routes/companies.ts:403` |
| 3 | GET | `/api/companies/issues` | ABSENT-FEASIBLE | slice companies-widening | `server/src/routes/companies.ts:418` |
| 4 | GET | `/api/companies/:companyId/artifacts` | ABSENT-FEASIBLE | slice companies-widening | `server/src/routes/companies.ts:424` |
| 5 | GET | `/api/companies/:companyId/timeline` | ABSENT-FEASIBLE | slice companies-widening | `server/src/routes/companies.ts:434` |
| 6 | GET | `/api/companies/:companyId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:488` |
| 7 | GET | `/api/companies/:companyId/feedback-traces` | ABSENT-FEASIBLE | slice companies-widening | `server/src/routes/companies.ts:503` |
| 8 | POST | `/api/companies/:companyId/export` | DIVERGENT-BOUNDED | bounded export scope (company+agents) + stricter scrub; contract S4.2 (2026-12-09-phase10-contract.md:901), review:32-36 | `server/src/routes/companies.ts:531` |
| 9 | GET | `/api/companies/:companyId/export/fidelity` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:540` |
| 10 | POST | `/api/companies/import/preview` | ABSENT-FEASIBLE | slice import-apply-core | `server/src/routes/companies.ts:581` |
| 11 | GET | `/api/companies/import/jobs/:jobId` | ABSENT-FEASIBLE | slice import-apply-core | `server/src/routes/companies.ts:589` |
| 12 | POST | `/api/companies/import` | ABSENT-FEASIBLE | slice import-apply-core | `server/src/routes/companies.ts:704` |
| 13 | POST | `/api/companies/import/transfers` | ABSENT-FEASIBLE | slice import-transfers | `server/src/routes/companies.ts:771` |
| 14 | PUT | `/api/companies/import/transfers/:transferId/parts/:partIndex` | ABSENT-FEASIBLE | slice import-transfers | `server/src/routes/companies.ts:849` |
| 15 | GET | `/api/companies/import/transfers/:transferId` | ABSENT-FEASIBLE | slice import-transfers | `server/src/routes/companies.ts:914` |
| 16 | POST | `/api/companies/import/transfers/:transferId/preview` | ABSENT-FEASIBLE | slice import-transfers | `server/src/routes/companies.ts:1033` |
| 17 | POST | `/api/companies/import/transfers/:transferId/apply` | ABSENT-FEASIBLE | slice import-transfers | `server/src/routes/companies.ts:1047` |
| 18 | POST | `/api/companies/:companyId/exports/preview` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:1127` |
| 19 | POST | `/api/companies/:companyId/exports` | DIVERGENT-BOUNDED | bounded export scope (company+agents) + stricter scrub; contract S4.2 (2026-12-09-phase10-contract.md:901) | `server/src/routes/companies.ts:1136` |
| 20 | POST | `/api/companies/:companyId/imports/preview` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:1145` |
| 21 | POST | `/api/companies/:companyId/imports/apply` | ABSENT-FEASIBLE | slice import-apply-core | `server/src/routes/companies.ts:1162` |
| 22 | POST | `/api/companies` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:1214` |
| 23 | PATCH | `/api/companies/:companyId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:1263` |
| 24 | PATCH | `/api/companies/:companyId/branding` | ABSENT-FEASIBLE | slice companies-widening | `server/src/routes/companies.ts:1357` |
| 25 | POST | `/api/companies/:companyId/archive` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:1382` |
| 26 | DELETE | `/api/companies/:companyId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/companies.ts:1394` |

### `company-skill-policy.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/skill-policy` | ABSENT-FEASIBLE | slice company-skill-policy | `server/src/routes/company-skill-policy.ts:71` |
| 2 | PUT | `/api/companies/:companyId/skill-policy` | ABSENT-FEASIBLE | slice company-skill-policy | `server/src/routes/company-skill-policy.ts:77` |
| 3 | DELETE | `/api/companies/:companyId/skill-policy` | ABSENT-FEASIBLE | slice company-skill-policy | `server/src/routes/company-skill-policy.ts:99` |
| 4 | POST | `/api/companies/:companyId/skill-policy/evaluate` | ABSENT-FEASIBLE | slice company-skill-policy | `server/src/routes/company-skill-policy.ts:114` |

### `company-skills.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/skill-sources/project-repositories` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:375` |
| 2 | POST | `/api/companies/:companyId/skill-sources/adopt-project` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:380` |
| 3 | PATCH | `/api/companies/:companyId/skill-sources/:sourceId/settings` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:386` |
| 4 | GET | `/api/companies/:companyId/skill-sources/:sourceId/branches` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:390` |
| 5 | GET | `/api/companies/:companyId/skill-sources/repositories` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:399` |
| 6 | GET | `/api/companies/:companyId/skill-sources` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:407` |
| 7 | POST | `/api/companies/:companyId/skill-sources/discover` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:412` |
| 8 | POST | `/api/companies/:companyId/skill-sources/preview` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:455` |
| 9 | POST | `/api/companies/:companyId/skill-sources` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:459` |
| 10 | GET | `/api/companies/:companyId/skill-sources/:sourceId` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:463` |
| 11 | PATCH | `/api/companies/:companyId/skill-sources/:sourceId` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:468` |
| 12 | POST | `/api/companies/:companyId/skill-sources/:sourceId/refresh` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:472` |
| 13 | DELETE | `/api/companies/:companyId/skill-sources/:sourceId` | ABSENT-FEASIBLE | slice skills-sources | `server/src/routes/company-skills.ts:476` |
| 14 | GET | `/api/skills/catalog` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:484` |
| 15 | GET | `/api/skills/catalog/:catalogId/files` | ABSENT-DEFERRED | D5-TEAMS: catalog file bodies gated on vendoring decision D5 (2026-12-09-phase10-contract.md:1646-1649) | `server/src/routes/company-skills.ts:494` |
| 16 | GET | `/api/skills/catalog/:catalogId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:501` |
| 17 | GET | `/api/companies/:companyId/skills` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:507` |
| 18 | GET | `/api/companies/:companyId/skills/categories` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:532` |
| 19 | GET | `/api/companies/:companyId/skills/:skillId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:538` |
| 20 | GET | `/api/companies/:companyId/skills/:skillId/fork-precheck` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:550` |
| 21 | GET | `/api/companies/:companyId/skills/:skillId/versions` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:562` |
| 22 | GET | `/api/companies/:companyId/skills/:skillId/versions/:versionId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:569` |
| 23 | GET | `/api/companies/:companyId/skills/:skillId/test-inputs` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:582` |
| 24 | POST | `/api/companies/:companyId/skills/:skillId/test-inputs` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:589` |
| 25 | PATCH | `/api/companies/:companyId/skills/:skillId/test-inputs/:inputId` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:614` |
| 26 | DELETE | `/api/companies/:companyId/skills/:skillId/test-inputs/:inputId` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:644` |
| 27 | GET | `/api/companies/:companyId/skill-test-run-templates` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:670` |
| 28 | POST | `/api/companies/:companyId/skill-test-run-templates` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:676` |
| 29 | PATCH | `/api/companies/:companyId/skill-test-run-templates/:templateId` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:700` |
| 30 | DELETE | `/api/companies/:companyId/skill-test-run-templates/:templateId` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:729` |
| 31 | GET | `/api/companies/:companyId/skills/:skillId/test-runs` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:754` |
| 32 | GET | `/api/companies/:companyId/skills/:skillId/test-runs/:runId` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:764` |
| 33 | POST | `/api/companies/:companyId/skills/:skillId/test-runs` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:777` |
| 34 | POST | `/api/companies/:companyId/skills/:skillId/test-runs/:runId/cancel` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:884` |
| 35 | DELETE | `/api/companies/:companyId/skills/:skillId/test-runs/:runId` | ABSENT-FEASIBLE | slice skills-test-runs | `server/src/routes/company-skills.ts:927` |
| 36 | POST | `/api/companies/:companyId/skills/:skillId/versions` | DIVERGENT-BOUNDED | board-only policy substitution pending D4 review; contract section 12 D4 (2026-12-09-phase10-contract.md:1643-1645) | `server/src/routes/company-skills.ts:965` |
| 37 | POST | `/api/companies/:companyId/skills/:skillId/star` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:998` |
| 38 | DELETE | `/api/companies/:companyId/skills/:skillId/star` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:1019` |
| 39 | POST | `/api/companies/:companyId/skills/:skillId/fork` | DIVERGENT-BOUNDED | DB-only fork, reassignments rejected loud; review:46-47, contract section 10 S7 (:1549-1551) | `server/src/routes/company-skills.ts:1040` |
| 40 | POST | `/api/companies/:companyId/skills/:skillId/rename` | ABSENT-FEASIBLE | slice skills-crud-widening | `server/src/routes/company-skills.ts:1079` |
| 41 | GET | `/api/companies/:companyId/skills/:skillId/comments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:1128` |
| 42 | POST | `/api/companies/:companyId/skills/:skillId/comments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:1135` |
| 43 | PATCH | `/api/companies/:companyId/skills/:skillId/comments/:commentId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:1160` |
| 44 | DELETE | `/api/companies/:companyId/skills/:skillId/comments/:commentId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/company-skills.ts:1186` |
| 45 | GET | `/api/companies/:companyId/skills/:skillId/update-status` | ABSENT-FEASIBLE | slice skills-crud-widening | `server/src/routes/company-skills.ts:1208` |
| 46 | GET | `/api/companies/:companyId/skills/:skillId/update-diff` | ABSENT-FEASIBLE | slice skills-crud-widening | `server/src/routes/company-skills.ts:1231` |
| 47 | GET | `/api/companies/:companyId/skills/:skillId/files` | ABSENT-FEASIBLE | slice skills-files | `server/src/routes/company-skills.ts:1267` |
| 48 | POST | `/api/companies/:companyId/skills` | DIVERGENT-BOUNDED | path present in Rust catalog, method absent (Rust GET only); upstream company-skills.ts:1280 | `server/src/routes/company-skills.ts:1280` |
| 49 | PATCH | `/api/companies/:companyId/skills/:skillId` | DIVERGENT-BOUNDED | path present in Rust catalog, method absent (Rust GET only); upstream company-skills.ts:1366 | `server/src/routes/company-skills.ts:1366` |
| 50 | PATCH | `/api/companies/:companyId/skills/:skillId/files` | ABSENT-FEASIBLE | slice skills-files | `server/src/routes/company-skills.ts:1397` |
| 51 | DELETE | `/api/companies/:companyId/skills/:skillId/files` | ABSENT-FEASIBLE | slice skills-files | `server/src/routes/company-skills.ts:1553` |
| 52 | POST | `/api/companies/:companyId/skills/import` | ABSENT-FEASIBLE | slice skills-import-install | `server/src/routes/company-skills.ts:1590` |
| 53 | POST | `/api/companies/:companyId/skills/install-catalog` | ABSENT-FEASIBLE | slice skills-import-install | `server/src/routes/company-skills.ts:1635` |
| 54 | POST | `/api/companies/:companyId/skills/browse-project` | ABSENT-FEASIBLE | slice skills-import-install | `server/src/routes/company-skills.ts:1686` |
| 55 | POST | `/api/companies/:companyId/skills/scan-projects` | ABSENT-FEASIBLE | slice skills-import-install | `server/src/routes/company-skills.ts:1697` |
| 56 | DELETE | `/api/companies/:companyId/skills/:skillId` | DIVERGENT-BOUNDED | path present in Rust catalog, method absent (Rust GET only); upstream company-skills.ts:1733 | `server/src/routes/company-skills.ts:1733` |
| 57 | POST | `/api/companies/:companyId/skills/:skillId/audit` | ABSENT-FEASIBLE | slice skills-crud-widening | `server/src/routes/company-skills.ts:1774` |
| 58 | POST | `/api/companies/:companyId/skills/:skillId/install-update` | ABSENT-FEASIBLE | slice skills-import-install | `server/src/routes/company-skills.ts:1810` |
| 59 | POST | `/api/companies/:companyId/skills/:skillId/reset` | ABSENT-FEASIBLE | slice skills-crud-widening | `server/src/routes/company-skills.ts:1870` |

### `connection-event-wake.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/api/instance/connector-events/wake` | ABSENT-FEASIBLE | slice connection-event-wake | `server/src/routes/connection-event-wake.ts:6` |

### `connection-intents.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/runtime-tools/github/credentials` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/connection-intents.ts:48` |
| 2 | GET | `/mcp/runtime-tools` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/connection-intents.ts:61` |
| 3 | POST | `/mcp/runtime-tools` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/connection-intents.ts:66` |
| 4 | POST | `/runtime-tools/connections/search` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/connection-intents.ts:131` |
| 5 | POST | `/runtime-tools/connections/request` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/connection-intents.ts:135` |
| 6 | GET | `/api/connection-intents/:interactionId/setup-options` | ABSENT-FEASIBLE | slice connection-intents-board | `server/src/routes/connection-intents.ts:183` |
| 7 | POST | `/api/connection-intents/:interactionId/phase` | ABSENT-FEASIBLE | slice connection-intents-board | `server/src/routes/connection-intents.ts:190` |
| 8 | POST | `/api/connection-intents/:interactionId/complete` | ABSENT-FEASIBLE | slice connection-intents-board | `server/src/routes/connection-intents.ts:204` |
| 9 | POST | `/api/connection-intents/:interactionId/decline` | ABSENT-FEASIBLE | slice connection-intents-board | `server/src/routes/connection-intents.ts:228` |

### `costs.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/costs/data-quality` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:100` |
| 2 | POST | `/api/companies/:companyId/costs/retry-accounting` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:106` |
| 3 | GET | `/api/companies/:companyId/costs/subscriptions` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:114` |
| 4 | POST | `/api/companies/:companyId/costs/subscriptions/refresh` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:120` |
| 5 | PATCH | `/api/companies/:companyId/costs/subscriptions/:subscriptionId` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:128` |
| 6 | POST | `/api/companies/:companyId/costs/subscriptions/:subscriptionId/link` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:136` |
| 7 | POST | `/api/companies/:companyId/cost-events` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:192` |
| 8 | POST | `/api/companies/:companyId/finance-events` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:210` |
| 9 | GET | `/api/companies/:companyId/costs/summary` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:224` |
| 10 | GET | `/api/issues/:id/cost-summary` | DIVERGENT-BOUNDED | Rust nests under company: GET /api/companies/{cid}/issues/{issueId}/cost-summary (lib.rs catalog); upstream costs.ts (see per-route table) | `server/src/routes/costs.ts:233` |
| 11 | GET | `/api/companies/:companyId/costs/by-user` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:243` |
| 12 | GET | `/api/companies/:companyId/costs/by-agent` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:251` |
| 13 | GET | `/api/companies/:companyId/costs/by-agent-model` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:260` |
| 14 | GET | `/api/companies/:companyId/costs/by-provider` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:269` |
| 15 | GET | `/api/companies/:companyId/costs/by-biller` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:278` |
| 16 | GET | `/api/companies/:companyId/costs/finance-summary` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:287` |
| 17 | GET | `/api/companies/:companyId/costs/finance-by-biller` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:296` |
| 18 | GET | `/api/companies/:companyId/costs/finance-by-kind` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:305` |
| 19 | GET | `/api/companies/:companyId/costs/finance-events` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:314` |
| 20 | GET | `/api/companies/:companyId/costs/window-spend` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:324` |
| 21 | GET | `/api/companies/:companyId/costs/quota-windows` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:332` |
| 22 | GET | `/api/companies/:companyId/budgets/overview` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:347` |
| 23 | POST | `/api/companies/:companyId/budgets/policies` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:355` |
| 24 | POST | `/api/companies/:companyId/budget-incidents/:incidentId/resolve` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:367` |
| 25 | GET | `/api/companies/:companyId/costs/by-project` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:390` |
| 26 | PATCH | `/api/companies/:companyId/budgets` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:399` |
| 27 | PATCH | `/api/agents/:agentId/budgets` | PRESENT | ROUTE_CATALOG match | `server/src/routes/costs.ts:418` |
| 28 | POST | `/api/companies/:companyId/accounting/provider-costs/import` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:447` |
| 29 | GET | `/api/companies/:companyId/accounting/health` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:467` |
| 30 | GET | `/api/companies/:companyId/accounting/inspect` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:468` |
| 31 | POST | `/api/companies/:companyId/accounting/repair` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:469` |
| 32 | POST | `/api/companies/:companyId/accounting/retry` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:471` |
| 33 | GET | `/api/companies/:companyId/accounting/invoices` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:473` |
| 34 | POST | `/api/companies/:companyId/accounting/invoices` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:474` |
| 35 | GET | `/api/companies/:companyId/accounting/invoices/:invoiceId` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:476` |
| 36 | GET | `/api/companies/:companyId/accounting/events/:eventId/adjustments` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:478` |
| 37 | POST | `/api/companies/:companyId/accounting/events/:eventId/adjustments` | ABSENT-FEASIBLE | slice costs | `server/src/routes/costs.ts:480` |

### `customer-success.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/customer-success/v1/run-authority` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/customer-success.ts:179` |
| 2 | POST | `/api/customer-success/v1/read` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/customer-success.ts:239` |
| 3 | POST | `/api/customer-success/v1/read-v2` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/customer-success.ts:240` |
| 4 | POST | `/api/customer-success/v1/read-v3` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/customer-success.ts:241` |
| 5 | POST | `/api/customer-success/v1/run-liveness` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/customer-success.ts:245` |

### `dashboard.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/dashboard` | PRESENT | ROUTE_CATALOG match | `server/src/routes/dashboard.ts:27` |
| 2 | GET | `/api/companies/:companyId/recovery-observability` | ABSENT-FEASIBLE | slice dashboard | `server/src/routes/dashboard.ts:34` |

### `decision-models.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/decision-model` | ABSENT-FEASIBLE | slice decision-models | `server/src/routes/decision-models.ts:15` |
| 2 | PUT | `/api/companies/:companyId/decision-model` | ABSENT-FEASIBLE | slice decision-models | `server/src/routes/decision-models.ts:22` |
| 3 | GET | `/api/companies/:companyId/decision-model/availability` | ABSENT-FEASIBLE | slice decision-models | `server/src/routes/decision-models.ts:28` |
| 4 | POST | `/api/companies/:companyId/decision-model/test` | ABSENT-FEASIBLE | slice decision-models | `server/src/routes/decision-models.ts:33` |
| 5 | GET | `/api/companies/:companyId/decision-model/history` | ABSENT-FEASIBLE | slice decision-models | `server/src/routes/decision-models.ts:40` |

### `decision-queues.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/decision-queue-seed-rules` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:71` |
| 2 | GET | `/api/companies/:companyId/decision-queues` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:77` |
| 3 | POST | `/api/companies/:companyId/decision-queues` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:83` |
| 4 | PATCH | `/api/companies/:companyId/decision-queues/:key` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:95` |
| 5 | GET | `/api/companies/:companyId/decision-queues/:key/items` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:107` |
| 6 | POST | `/api/companies/:companyId/decision-queues/:key/items` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:113` |
| 7 | DELETE | `/api/companies/:companyId/decision-queues/:key/items/:sourceKind/:sourceId` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:131` |
| 8 | GET | `/api/companies/:companyId/decision-triage/:sourceKind/:sourceId` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:153` |
| 9 | PUT | `/api/companies/:companyId/decision-triage/:sourceKind/:sourceId` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:164` |
| 10 | PATCH | `/api/companies/:companyId/decision-retention/:sourceKind/:sourceId` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:185` |
| 11 | POST | `/api/companies/:companyId/decision-retention/:sourceKind/:sourceId/archive` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:206` |
| 12 | POST | `/api/companies/:companyId/decision-retention/:sourceKind/:sourceId/revive` | ABSENT-FEASIBLE | slice decision-queues | `server/src/routes/decision-queues.ts:217` |

### `decision-training.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/decision-training` | ABSENT-FEASIBLE | slice decision-training | `server/src/routes/decision-training.ts:66` |
| 2 | POST | `/api/companies/:companyId/decision-training/preview` | ABSENT-FEASIBLE | slice decision-training | `server/src/routes/decision-training.ts:103` |
| 3 | GET | `/api/companies/:companyId/decision-training` | ABSENT-FEASIBLE | slice decision-training | `server/src/routes/decision-training.ts:126` |
| 4 | GET | `/api/companies/:companyId/decision-training/export.jsonl` | ABSENT-FEASIBLE | slice decision-training | `server/src/routes/decision-training.ts:149` |
| 5 | GET | `/api/decision-training/:id` | ABSENT-FEASIBLE | slice decision-training | `server/src/routes/decision-training.ts:177` |
| 6 | PATCH | `/api/decision-training/:id` | ABSENT-FEASIBLE | slice decision-training | `server/src/routes/decision-training.ts:201` |
| 7 | DELETE | `/api/decision-training/:id` | ABSENT-FEASIBLE | slice decision-training | `server/src/routes/decision-training.ts:235` |

### `decisions.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/decision-archive-proposals` | ABSENT-FEASIBLE | slice decisions | `server/src/routes/decisions.ts:56` |
| 2 | POST | `/api/companies/:companyId/decisions` | PRESENT | ROUTE_CATALOG match | `server/src/routes/decisions.ts:139` |
| 3 | POST | `/api/companies/:companyId/decision-bundles` | PRESENT | ROUTE_CATALOG match | `server/src/routes/decisions.ts:144` |
| 4 | GET | `/api/companies/:companyId/decisions` | PRESENT | ROUTE_CATALOG match | `server/src/routes/decisions.ts:149` |
| 5 | GET | `/api/companies/:companyId/decisions/stats` | PRESENT | ROUTE_CATALOG match | `server/src/routes/decisions.ts:165` |
| 6 | GET | `/api/decisions/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/decisions.ts:175` |
| 7 | POST | `/api/decisions/:id/decide` | DIVERGENT-BOUNDED | effects execution deferred loud (execution_status NULL + effectsDeferred); contract S2 + section 10 (2026-12-09-phase10-contract.md:1532-1534), review:24-26 | `server/src/routes/decisions.ts:182` |
| 8 | POST | `/api/decisions/:id/dismiss` | DIVERGENT-BOUNDED | effects execution deferred loud; contract section 10 (2026-12-09-phase10-contract.md:1532-1534) | `server/src/routes/decisions.ts:191` |
| 9 | POST | `/api/decisions/:id/cancel` | DIVERGENT-BOUNDED | effects execution deferred loud; contract section 10 (2026-12-09-phase10-contract.md:1532-1534) | `server/src/routes/decisions.ts:197` |

### `dot-runner.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/dot-invitations` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/dot-runner.ts:38` |
| 2 | POST | `/api/companies/:companyId/dot-invitations` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/dot-runner.ts:42` |
| 3 | GET | `/api/companies/:companyId/agents/:agentId/dot-binding` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/dot-runner.ts:47` |
| 4 | POST | `/api/companies/:companyId/agents/:agentId/dot-binding` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/dot-runner.ts:61` |
| 5 | POST | `/api/companies/:companyId/agents/:agentId/dot-binding/event-test` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/dot-runner.ts:66` |
| 6 | DELETE | `/api/companies/:companyId/agents/:agentId/dot-binding` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/dot-runner.ts:71` |

### `email.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/email/connections` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:111` |
| 2 | POST | `/api/companies/:companyId/email/connections` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:118` |
| 3 | POST | `/api/companies/:companyId/email/connections/:connectionId/inspect` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:135` |
| 4 | POST | `/api/companies/:companyId/email/connections/:connectionId/check-address` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:150` |
| 5 | GET | `/api/companies/:companyId/email/inboxes` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:163` |
| 6 | POST | `/api/companies/:companyId/email/inspect` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:173` |
| 7 | POST | `/api/companies/:companyId/email/inboxes` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:182` |
| 8 | POST | `/api/email/inboxes/:endpointId/control` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:198` |
| 9 | POST | `/api/email/inboxes/:endpointId/reconnect` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:211` |
| 10 | POST | `/api/companies/:companyId/email/deliveries/:publicationId/resolve` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:236` |
| 11 | POST | `/api/companies/:companyId/email/send` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:259` |
| 12 | GET | `/api/companies/:companyId/email/tasks/:issueId` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:270` |
| 13 | GET | `/api/companies/:companyId/email/deliveries/:publicationId` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:294` |
| 14 | POST | `/api/chat-webhooks/agentmail/:publicId` | ABSENT-FEASIBLE | slice email | `server/src/routes/email.ts:318` |

### `environments.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/environments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/environments.ts:754` |
| 2 | GET | `/api/environments/:id/delete-blast-radius` | DIVERGENT-BOUNDED | Rust renames to GET /api/environments/{id}/blast-radius (lib.rs catalog); upstream environments.ts:766 | `server/src/routes/environments.ts:766` |
| 3 | GET | `/api/companies/:companyId/environments/capabilities` | ABSENT-FEASIBLE | slice environments-widening | `server/src/routes/environments.ts:776` |
| 4 | GET | `/api/environments/:environmentId/custom-image-template` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:839` |
| 5 | POST | `/api/environments/:environmentId/custom-image-setup-sessions` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:848` |
| 6 | GET | `/api/environment-custom-image-setup-sessions/:sessionId` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:876` |
| 7 | POST | `/api/environment-custom-image-setup-sessions/:sessionId/terminal-session-token` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:891` |
| 8 | POST | `/api/environment-custom-image-setup-sessions/:sessionId/finish` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:956` |
| 9 | POST | `/api/environment-custom-image-setup-sessions/:sessionId/cancel` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:988` |
| 10 | POST | `/api/environments/:environmentId/custom-image-template/rollback` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:1017` |
| 11 | POST | `/api/environments/:environmentId/custom-image-template/relink` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:1037` |
| 12 | DELETE | `/api/environments/:environmentId/custom-image-template` | ABSENT-DEFERRED | ENV-IMAGE-SUBSTRATE: environment custom-image build/setup-session substrate absent (sandbox PTY build flow) | `server/src/routes/environments.ts:1062` |
| 13 | POST | `/api/companies/:companyId/environments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/environments.ts:1080` |
| 14 | GET | `/api/environments/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/environments.ts:1144` |
| 15 | GET | `/api/environments/:id/secret-refs` | ABSENT-FEASIBLE | slice environments-widening | `server/src/routes/environments.ts:1154` |
| 16 | GET | `/api/environments/:id/leases` | ABSENT-FEASIBLE | slice environments-widening | `server/src/routes/environments.ts:1170` |
| 17 | GET | `/api/environment-leases/:leaseId` | ABSENT-FEASIBLE | slice environments-widening | `server/src/routes/environments.ts:1183` |
| 18 | PATCH | `/api/environments/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/environments.ts:1193` |
| 19 | DELETE | `/api/environments/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/environments.ts:1338` |
| 20 | POST | `/api/environments/:id/probe` | ABSENT-FEASIBLE | slice environments-widening | `server/src/routes/environments.ts:1493` |
| 21 | POST | `/api/companies/:companyId/environments/probe-config` | ABSENT-FEASIBLE | slice environments-widening | `server/src/routes/environments.ts:1531` |

### `ephemeral-enrollment.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/instance/ephemeral-enrollment/prepare` | ABSENT-FEASIBLE | slice ephemeral-enrollment | `server/src/routes/ephemeral-enrollment.ts:13` |
| 2 | GET | `/api/instance/ephemeral-enrollment/eligibility` | ABSENT-FEASIBLE | slice ephemeral-enrollment | `server/src/routes/ephemeral-enrollment.ts:22` |
| 3 | POST | `/api/instance/ephemeral-enrollment/migrate` | ABSENT-FEASIBLE | slice ephemeral-enrollment | `server/src/routes/ephemeral-enrollment.ts:28` |

### `execution-workspaces.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/execution-workspaces` | ABSENT-FEASIBLE | slice execution-workspaces | `server/src/routes/execution-workspaces.ts:134` |
| 2 | GET | `/api/companies/:companyId/workspace-overview` | ABSENT-FEASIBLE | slice execution-workspaces | `server/src/routes/execution-workspaces.ts:172` |
| 3 | GET | `/api/execution-workspaces/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/execution-workspaces.ts:190` |
| 4 | GET | `/api/execution-workspaces/:id/close-readiness` | ABSENT-FEASIBLE | slice execution-workspaces | `server/src/routes/execution-workspaces.ts:199` |
| 5 | POST | `/api/execution-workspaces/:id/login-handoff` | ABSENT-FEASIBLE | slice execution-workspaces | `server/src/routes/execution-workspaces.ts:221` |
| 6 | GET | `/api/execution-workspaces/:id/workspace-operations` | ABSENT-FEASIBLE | slice execution-workspaces | `server/src/routes/execution-workspaces.ts:295` |
| 7 | POST | `/api/execution-workspaces/:id/runtime-services/:action` | ABSENT-FEASIBLE | slice execution-workspaces | `server/src/routes/execution-workspaces.ts:1102` |
| 8 | POST | `/api/execution-workspaces/:id/runtime-commands/:action` | ABSENT-FEASIBLE | slice execution-workspaces | `server/src/routes/execution-workspaces.ts:1103` |
| 9 | POST | `/api/execution-workspaces/:id/reconcile-branch` | ABSENT-FEASIBLE | slice execution-workspaces | `server/src/routes/execution-workspaces.ts:1105` |
| 10 | PATCH | `/api/execution-workspaces/:id` | DIVERGENT-BOUNDED | path present in Rust catalog, method absent (Rust GET only); upstream execution-workspaces.ts:1195 | `server/src/routes/execution-workspaces.ts:1195` |

### `fast-responses.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/fast-response` | ABSENT-FEASIBLE | slice fast-responses | `server/src/routes/fast-responses.ts:49` |
| 2 | PUT | `/api/companies/:companyId/fast-response` | ABSENT-FEASIBLE | slice fast-responses | `server/src/routes/fast-responses.ts:76` |
| 3 | GET | `/api/companies/:companyId/fast-response/models` | ABSENT-FEASIBLE | slice fast-responses | `server/src/routes/fast-responses.ts:88` |
| 4 | GET | `/api/companies/:companyId/fast-response/availability` | ABSENT-FEASIBLE | slice fast-responses | `server/src/routes/fast-responses.ts:108` |
| 5 | POST | `/api/companies/:companyId/fast-response/test` | ABSENT-FEASIBLE | slice fast-responses | `server/src/routes/fast-responses.ts:114` |
| 6 | GET | `/api/companies/:companyId/fast-response/history` | ABSENT-FEASIBLE | slice fast-responses | `server/src/routes/fast-responses.ts:123` |

### `file-resources.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/issues/:issueId/file-resources/availability` | ABSENT-FEASIBLE | slice file-resources | `server/src/routes/file-resources.ts:473` |
| 2 | GET | `/api/issues/:issueId/file-resources/list` | ABSENT-FEASIBLE | slice file-resources | `server/src/routes/file-resources.ts:549` |
| 3 | GET | `/api/issues/:issueId/file-resources/resolve` | ABSENT-FEASIBLE | slice file-resources | `server/src/routes/file-resources.ts:681` |
| 4 | GET | `/api/issues/:issueId/file-resources/content` | ABSENT-FEASIBLE | slice file-resources | `server/src/routes/file-resources.ts:794` |

### `folders.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/folders` | ABSENT-FEASIBLE | slice folders | `server/src/routes/folders.ts:26` |
| 2 | POST | `/api/companies/:companyId/folders` | ABSENT-FEASIBLE | slice folders | `server/src/routes/folders.ts:32` |
| 3 | POST | `/api/companies/:companyId/folders/ensure-my` | ABSENT-FEASIBLE | slice folders | `server/src/routes/folders.ts:52` |
| 4 | PATCH | `/api/companies/:companyId/folders/:folderId` | ABSENT-FEASIBLE | slice folders | `server/src/routes/folders.ts:79` |
| 5 | POST | `/api/companies/:companyId/folders/items/move` | ABSENT-FEASIBLE | slice folders | `server/src/routes/folders.ts:104` |
| 6 | POST | `/api/companies/:companyId/folders/:folderId/move` | ABSENT-FEASIBLE | slice folders | `server/src/routes/folders.ts:124` |
| 7 | DELETE | `/api/companies/:companyId/folders/:folderId` | ABSENT-FEASIBLE | slice folders | `server/src/routes/folders.ts:149` |

### `goals.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/goals` | PRESENT | ROUTE_CATALOG match | `server/src/routes/goals.ts:14` |
| 2 | GET | `/api/goals/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/goals.ts:21` |
| 3 | POST | `/api/companies/:companyId/goals` | PRESENT | ROUTE_CATALOG match | `server/src/routes/goals.ts:28` |
| 4 | PATCH | `/api/goals/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/goals.ts:50` |
| 5 | DELETE | `/api/goals/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/goals.ts:75` |

### `grok-bot.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/grok-invitations` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:35` |
| 2 | POST | `/api/companies/:companyId/grok-invitations` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:39` |
| 3 | GET | `/api/companies/:companyId/agents/:agentId/grok-binding` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:45` |
| 4 | POST | `/api/companies/:companyId/agents/:agentId/grok-binding` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:57` |
| 5 | PUT | `/api/companies/:companyId/agents/:agentId/grok-binding/routine` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:63` |
| 6 | POST | `/api/companies/:companyId/agents/:agentId/grok-binding/verify` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:68` |
| 7 | POST | `/api/companies/:companyId/agents/:agentId/grok-binding/retry` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:74` |
| 8 | POST | `/api/companies/:companyId/agents/:agentId/grok-binding/stop` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:79` |
| 9 | POST | `/api/companies/:companyId/agents/:agentId/grok-binding/recover` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:84` |
| 10 | DELETE | `/api/companies/:companyId/agents/:agentId/grok-binding` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/grok-bot.ts:89` |

### `headless-channels-schemas.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/channels` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:223` |
| 2 | POST | `/api/companies/:companyId/channels` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:238` |
| 3 | PATCH | `/api/companies/:companyId/channels` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:279` |
| 4 | GET | `/api/companies/:companyId/channels/members` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:305` |
| 5 | POST | `/api/companies/:companyId/channels/members` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:324` |
| 6 | DELETE | `/api/companies/:companyId/channels/members` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:341` |
| 7 | POST | `/api/companies/:companyId/channels/posts` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:369` |
| 8 | GET | `/api/companies/:companyId/channels/threads` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:398` |
| 9 | PATCH | `/api/issues/:id/kv-labels` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:436` |
| 10 | GET | `/api/companies/:companyId/schemas` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:453` |
| 11 | GET | `/api/companies/:companyId/schemas/:ref` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:466` |
| 12 | POST | `/api/companies/:companyId/schemas` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:484` |
| 13 | POST | `/api/companies/:companyId/issues/batch` | ABSENT-FEASIBLE | slice headless-channels-schemas | `server/src/routes/headless-channels-schemas.ts:502` |
| 14 | POST | `/api/issues/:id/comments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/headless-channels-schemas.ts:536` |
| 15 | PATCH | `/api/issues/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/headless-channels-schemas.ts:895` |
| 16 | GET | `/api/companies/:companyId/issues` | PRESENT | ROUTE_CATALOG match | `server/src/routes/headless-channels-schemas.ts:1300` |
| 17 | GET | `/api/issues/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/headless-channels-schemas.ts:1579` |

### `headless-identity.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/resolve-default` | ABSENT-FEASIBLE | slice headless-identity | `server/src/routes/headless-identity.ts:25` |
| 2 | GET | `/api/whoami` | ABSENT-FEASIBLE | slice headless-identity | `server/src/routes/headless-identity.ts:32` |
| 3 | POST | `/api/companies/:companyId/agents/connect` | ABSENT-FEASIBLE | slice headless-identity | `server/src/routes/headless-identity.ts:43` |
| 4 | PATCH | `/api/companies/:companyId/agent-identity-policy` | ABSENT-FEASIBLE | slice headless-identity | `server/src/routes/headless-identity.ts:53` |

### `headless-queues-events.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/tasks/claim` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:267` |
| 2 | POST | `/api/issues/:id/claim/renew` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:298` |
| 3 | POST | `/api/issues/:id/claim/release` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:316` |
| 4 | POST | `/api/issues/:id/claim/complete` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:340` |
| 5 | POST | `/api/issues/:id/claim/fail` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:365` |
| 6 | POST | `/api/issues/:id/assign` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:383` |
| 7 | POST | `/api/issues/:id/handoff` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:399` |
| 8 | POST | `/api/issues/:id/cancel` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:422` |
| 9 | POST | `/api/issues/:id/reopen` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:446` |
| 10 | GET | `/api/issues/:id/dependencies` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:463` |
| 11 | POST | `/api/issues/:id/dependencies` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:476` |
| 12 | POST | `/api/issues/:id/ask` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:494` |
| 13 | POST | `/api/issues/:id/confirm` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:512` |
| 14 | POST | `/api/issues/:id/approve` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:530` |
| 15 | POST | `/api/issues/:id/reject` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:544` |
| 16 | POST | `/api/companies/:companyId/schedules` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:558` |
| 17 | GET | `/api/companies/:companyId/schedules` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:570` |
| 18 | DELETE | `/api/companies/:companyId/schedules/:id` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:584` |
| 19 | GET | `/api/companies/:companyId/events/wait` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:600` |
| 20 | GET | `/api/companies/:companyId/events/stream` | ABSENT-FEASIBLE | slice headless-queues-events | `server/src/routes/headless-queues-events.ts:641` |

### `health.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/health/dev-server/restart` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/health.ts:148` |
| 2 | GET | `/api/health` | PRESENT | ROUTE_CATALOG match | `server/src/routes/health.ts:241` |

### `inbox-agent-policy.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/users/me/inbox-agent-policy` | ABSENT-FEASIBLE | slice inbox-agent-policy | `server/src/routes/inbox-agent-policy.ts:68` |
| 2 | PUT | `/api/companies/:companyId/users/me/inbox-agent-policy` | ABSENT-FEASIBLE | slice inbox-agent-policy | `server/src/routes/inbox-agent-policy.ts:74` |
| 3 | GET | `/api/companies/:companyId/users/:userId/inbox-agent-policy` | ABSENT-FEASIBLE | slice inbox-agent-policy | `server/src/routes/inbox-agent-policy.ts:84` |
| 4 | PUT | `/api/companies/:companyId/users/:userId/inbox-agent-policy` | ABSENT-FEASIBLE | slice inbox-agent-policy | `server/src/routes/inbox-agent-policy.ts:92` |

### `inbox-dismissals.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/inbox-dismissals` | ABSENT-FEASIBLE | slice inbox-dismissals | `server/src/routes/inbox-dismissals.ts:58` |
| 2 | POST | `/api/companies/:companyId/inbox-dismissals` | ABSENT-FEASIBLE | slice inbox-dismissals | `server/src/routes/inbox-dismissals.ts:68` |
| 3 | DELETE | `/api/companies/:companyId/inbox-dismissals/:itemKey` | ABSENT-FEASIBLE | slice inbox-dismissals | `server/src/routes/inbox-dismissals.ts:106` |

### `instance-database-backups.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/instance/database-backups` | ABSENT-DEFERRED | CONDITIONAL-SUBSTRATE: mounted upstream only when operator service configured (app.ts:983-986); no backup/metrics service substrate on Rust side | `server/src/routes/instance-database-backups.ts:25` |

### `instance-server-metrics.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/instance/server-metrics` | ABSENT-DEFERRED | CONDITIONAL-SUBSTRATE: mounted upstream only when operator service configured (app.ts:983-986); no backup/metrics service substrate on Rust side | `server/src/routes/instance-server-metrics.ts:8` |

### `instance-settings.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/instance/settings` | PRESENT | ROUTE_CATALOG match | `server/src/routes/instance-settings.ts:148` |
| 2 | PATCH | `/api/instance/settings` | PRESENT | ROUTE_CATALOG match | `server/src/routes/instance-settings.ts:153` |
| 3 | GET | `/api/instance/settings/general` | ABSENT-FEASIBLE | slice instance-settings | `server/src/routes/instance-settings.ts:198` |
| 4 | PATCH | `/api/instance/settings/general` | ABSENT-FEASIBLE | slice instance-settings | `server/src/routes/instance-settings.ts:205` |
| 5 | GET | `/api/instance/settings/experimental` | PRESENT | ROUTE_CATALOG match | `server/src/routes/instance-settings.ts:260` |
| 6 | PATCH | `/api/instance/settings/experimental` | PRESENT | ROUTE_CATALOG match | `server/src/routes/instance-settings.ts:265` |
| 7 | GET | `/api/instance/task-drain` | ABSENT-FEASIBLE | slice instance-settings | `server/src/routes/instance-settings.ts:352` |
| 8 | POST | `/api/instance/task-drain/status` | ABSENT-FEASIBLE | slice instance-settings | `server/src/routes/instance-settings.ts:353` |
| 9 | POST | `/api/instance/task-drain` | ABSENT-FEASIBLE | slice instance-settings | `server/src/routes/instance-settings.ts:360` |
| 10 | DELETE | `/api/instance/task-drain` | ABSENT-FEASIBLE | slice instance-settings | `server/src/routes/instance-settings.ts:423` |
| 11 | GET | `/api/instance/lifecycle` | ABSENT-FEASIBLE | slice instance-settings | `server/src/routes/instance-settings.ts:492` |
| 12 | POST | `/api/instance/lifecycle/unarchive-primary` | ABSENT-FEASIBLE | slice instance-settings | `server/src/routes/instance-settings.ts:520` |

### `issue-document-batch.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/issue-documents` | ABSENT-FEASIBLE | slice issue-document-batch | `server/src/routes/issue-document-batch.ts:49` |

### `issue-tree-control.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/issues/:id/tree-control/preview` | ABSENT-FEASIBLE | slice issue-tree-control | `server/src/routes/issue-tree-control.ts:123` |
| 2 | POST | `/api/issues/:id/tree-holds` | ABSENT-FEASIBLE | slice issue-tree-control | `server/src/routes/issue-tree-control.ts:151` |
| 3 | GET | `/api/issues/:id/tree-control/state` | ABSENT-FEASIBLE | slice issue-tree-control | `server/src/routes/issue-tree-control.ts:400` |
| 4 | GET | `/api/issues/:id/tree-holds` | ABSENT-FEASIBLE | slice issue-tree-control | `server/src/routes/issue-tree-control.ts:410` |
| 5 | GET | `/api/issues/:id/tree-holds/:holdId` | ABSENT-FEASIBLE | slice issue-tree-control | `server/src/routes/issue-tree-control.ts:429` |
| 6 | POST | `/api/issues/:id/tree-holds/:holdId/release` | ABSENT-FEASIBLE | slice issue-tree-control | `server/src/routes/issue-tree-control.ts:449` |

### `issues.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/issues` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:8464` |
| 2 | GET | `/api/companies/:companyId/search/extract` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:8471` |
| 3 | GET | `/api/companies/:companyId/search` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:8513` |
| 4 | GET | `/api/companies/:companyId/issues/summaries` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:8564` |
| 5 | GET | `/api/companies/:companyId/issues/chat-bootstrap` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:8759` |
| 6 | GET | `/api/issues/:ref/chat-bootstrap` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:8790` |
| 7 | GET | `/api/companies/by-prefix/:companyPrefix/inbox/mine` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:9154` |
| 8 | GET | `/api/companies/:companyId/inbox/mine` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:9179` |
| 9 | GET | `/api/companies/:companyId/issues` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:9183` |
| 10 | GET | `/api/companies/:companyId/issues/count` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:9627` |
| 11 | GET | `/api/companies/:companyId/labels` | ABSENT-FEASIBLE | slice issues-labels | `server/src/routes/issues.ts:9749` |
| 12 | POST | `/api/companies/:companyId/labels` | ABSENT-FEASIBLE | slice issues-labels | `server/src/routes/issues.ts:9756` |
| 13 | DELETE | `/api/labels/:labelId` | ABSENT-FEASIBLE | slice issues-labels | `server/src/routes/issues.ts:9780` |
| 14 | GET | `/api/issues/:id/runner-goal` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/issues.ts:9810` |
| 15 | POST | `/api/issues/:id/runner-goal/actions` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/issues.ts:9836` |
| 16 | POST | `/api/issues/:id/context/compact` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:9893` |
| 17 | GET | `/api/issues/:id/heartbeat-context` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:9946` |
| 18 | GET | `/api/issues/:id/diagnostics/blockers` | ABSENT-FEASIBLE | slice issues-diagnostics | `server/src/routes/issues.ts:10138` |
| 19 | GET | `/api/issues/:id/diagnostics/wakes` | ABSENT-FEASIBLE | slice issues-diagnostics | `server/src/routes/issues.ts:10178` |
| 20 | GET | `/api/issues/:id/diagnostics/subtree` | ABSENT-FEASIBLE | slice issues-diagnostics | `server/src/routes/issues.ts:10232` |
| 21 | GET | `/api/issues/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:10287` |
| 22 | GET | `/api/issues/:id/watchdog` | ABSENT-FEASIBLE | slice issues-watchdog | `server/src/routes/issues.ts:10424` |
| 23 | PUT | `/api/issues/:id/watchdog` | ABSENT-FEASIBLE | slice issues-watchdog | `server/src/routes/issues.ts:10439` |
| 24 | DELETE | `/api/issues/:id/watchdog` | ABSENT-FEASIBLE | slice issues-watchdog | `server/src/routes/issues.ts:10501` |
| 25 | GET | `/api/issues/:id/recovery-actions` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10550` |
| 26 | POST | `/api/issues/:id/retry` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:10599` |
| 27 | POST | `/api/issues/:id/recovery-actions/recover-workspace` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10703` |
| 28 | POST | `/api/issues/:id/recovery-actions/resume-workspace-finalization` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10715` |
| 29 | POST | `/api/issues/:id/recovery-actions/confirm-run-stopped` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10726` |
| 30 | POST | `/api/issues/:id/recovery-actions/confirm-controller-stopped` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10757` |
| 31 | POST | `/api/issues/:id/recovery-actions/confirm-owner-gone` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10768` |
| 32 | POST | `/api/issues/:id/recovery-actions/retry-workspace-export` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10779` |
| 33 | POST | `/api/issues/:id/recovery-actions/reconstruct-workspace` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10791` |
| 34 | POST | `/api/issues/:id/recovery-actions/resolve` | ABSENT-FEASIBLE | slice issues-recovery-actions | `server/src/routes/issues.ts:10802` |
| 35 | GET | `/api/issues/:id/work-products` | ABSENT-FEASIBLE | slice issues-work-products | `server/src/routes/issues.ts:11529` |
| 36 | GET | `/api/companies/:companyId/issues/pull-request-work-products` | ABSENT-FEASIBLE | slice issues-work-products | `server/src/routes/issues.ts:11545` |
| 37 | GET | `/api/issues/:id/external-objects` | ABSENT-FEASIBLE | slice issues-external-object | `server/src/routes/issues.ts:11564` |
| 38 | GET | `/api/issues/:id/external-object-summary` | ABSENT-FEASIBLE | slice issues-external-object | `server/src/routes/issues.ts:11578` |
| 39 | POST | `/api/companies/:companyId/issues/external-object-summaries` | ABSENT-FEASIBLE | slice issues-external-object | `server/src/routes/issues.ts:11592` |
| 40 | POST | `/api/issues/:id/external-objects/refresh` | ABSENT-FEASIBLE | slice issues-external-object | `server/src/routes/issues.ts:11607` |
| 41 | GET | `/api/issues/:id/documents` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:11657` |
| 42 | GET | `/api/issues/:id/documents/:key` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:11674` |
| 43 | GET | `/api/issues/:id/documents/:key/annotations` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:11722` |
| 44 | POST | `/api/issues/:id/documents/:key/annotations` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:11760` |
| 45 | GET | `/api/issues/:id/documents/:key/annotations/:threadId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:11846` |
| 46 | POST | `/api/issues/:id/documents/:key/annotations/:threadId/comments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:11884` |
| 47 | PATCH | `/api/issues/:id/documents/:key/annotations/:threadId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:11962` |
| 48 | PUT | `/api/issues/:id/documents/:key/annotations/:threadId/comments/:commentId/reactions/:reaction` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12139` |
| 49 | DELETE | `/api/issues/:id/documents/:key/annotations/:threadId/comments/:commentId/reactions/:reaction` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12144` |
| 50 | PUT | `/api/issues/:id/documents/:key` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12149` |
| 51 | POST | `/api/issues/:id/documents/:key/lock` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12319` |
| 52 | POST | `/api/issues/:id/documents/:key/unlock` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12376` |
| 53 | GET | `/api/issues/:id/documents/:key/revisions/:revisionId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12430` |
| 54 | GET | `/api/issues/:id/documents/:key/revisions` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12442` |
| 55 | POST | `/api/issues/:id/documents/:key/revisions/:revisionId/restore` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12471` |
| 56 | DELETE | `/api/issues/:id/documents/:key` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:12624` |
| 57 | POST | `/api/issues/:id/work-products` | ABSENT-FEASIBLE | slice issues-work-products | `server/src/routes/issues.ts:12731` |
| 58 | POST | `/api/issues/:id/work-products/:workProductId/review-document` | ABSENT-FEASIBLE | slice issues-work-products | `server/src/routes/issues.ts:12949` |
| 59 | POST | `/api/issues/:id/low-trust/promotions` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:12985` |
| 60 | PATCH | `/api/work-products/:id` | ABSENT-FEASIBLE | slice issues-work-products | `server/src/routes/issues.ts:13161` |
| 61 | DELETE | `/api/work-products/:id` | ABSENT-FEASIBLE | slice issues-work-products | `server/src/routes/issues.ts:13259` |
| 62 | POST | `/api/issues/:id/read` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:13303` |
| 63 | DELETE | `/api/issues/:id/read` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:13353` |
| 64 | POST | `/api/issues/:id/inbox-archive` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:13455` |
| 65 | DELETE | `/api/issues/:id/inbox-archive` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:13501` |
| 66 | GET | `/api/issues/:id/approvals` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:13540` |
| 67 | POST | `/api/issues/:id/approvals` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:13558` |
| 68 | DELETE | `/api/issues/:id/approvals/:approvalId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:13600` |
| 69 | POST | `/api/companies/:companyId/issues` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:13635` |
| 70 | POST | `/api/issues/:id/children` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:14251` |
| 71 | GET | `/api/issues/:id/accepted-plan-decompositions` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:14547` |
| 72 | POST | `/api/issues/:id/accepted-plan-decompositions` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:14562` |
| 73 | POST | `/api/issues/:id/monitor/check-now` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:14817` |
| 74 | POST | `/api/issues/:id/scheduled-retry/retry-now` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:14889` |
| 75 | GET | `/api/issues/:id/privacy-constraints` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:14930` |
| 76 | GET | `/api/issues/:id/access-grants` | ABSENT-FEASIBLE | slice issues-access-grants | `server/src/routes/issues.ts:14949` |
| 77 | POST | `/api/issues/:id/access-grants` | ABSENT-FEASIBLE | slice issues-access-grants | `server/src/routes/issues.ts:14984` |
| 78 | POST | `/api/issues/:id/access-grants/:grantId/revoke` | ABSENT-FEASIBLE | slice issues-access-grants | `server/src/routes/issues.ts:15036` |
| 79 | POST | `/api/issues/:id/stalled-review-decision` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:15074` |
| 80 | PUT | `/api/issues/:id/title` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:15208` |
| 81 | PATCH | `/api/issues/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:15379` |
| 82 | DELETE | `/api/issues/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:18093` |
| 83 | POST | `/api/issues/:id/checkout` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:18156` |
| 84 | POST | `/api/issues/:id/release` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:18311` |
| 85 | POST | `/api/issues/:id/admin/force-release` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:18351` |
| 86 | GET | `/api/issues/:id/recent-comments` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:18430` |
| 87 | GET | `/api/issues/:id/comments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:18436` |
| 88 | GET | `/api/issues/:id/queued-comments` | ABSENT-FEASIBLE | slice issues-queued-comments | `server/src/routes/issues.ts:18517` |
| 89 | PATCH | `/api/issues/:id/queued-comments/:commentId` | ABSENT-FEASIBLE | slice issues-queued-comments | `server/src/routes/issues.ts:18564` |
| 90 | PUT | `/api/issues/:id/queued-comments/order` | ABSENT-FEASIBLE | slice issues-queued-comments | `server/src/routes/issues.ts:18596` |
| 91 | POST | `/api/issues/:id/queued-comments/interrupt` | ABSENT-FEASIBLE | slice issues-queued-comments | `server/src/routes/issues.ts:18626` |
| 92 | POST | `/api/issues/:id/queued-comments/:commentId/steer` | ABSENT-FEASIBLE | slice issues-queued-comments | `server/src/routes/issues.ts:18713` |
| 93 | DELETE | `/api/issues/:id/queued-comments/:commentId` | ABSENT-FEASIBLE | slice issues-queued-comments | `server/src/routes/issues.ts:18760` |
| 94 | GET | `/api/issues/:id/chat-handoffs` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:18817` |
| 95 | GET | `/api/issues/:id/pending-questions` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:18834` |
| 96 | GET | `/api/issues/:id/decision-receipts` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:18849` |
| 97 | GET | `/api/issues/:id/interactions` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:18868` |
| 98 | POST | `/api/issues/:id/interactions` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:18888` |
| 99 | POST | `/api/issues/:id/interactions/:interactionId/resolve-from-comment` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:19054` |
| 100 | POST | `/api/issues/:id/interactions/:interactionId/accept` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:19083` |
| 101 | POST | `/api/issues/:id/interactions/:interactionId/reject` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:19428` |
| 102 | POST | `/api/issues/:id/interactions/:interactionId/respond` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:19547` |
| 103 | POST | `/api/issues/:id/interactions/:interactionId/verdicts` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:19640` |
| 104 | POST | `/api/issues/:id/interactions/:interactionId/withdraw` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:19743` |
| 105 | POST | `/api/issues/:id/interactions/:interactionId/dismiss` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:19782` |
| 106 | POST | `/api/issues/:id/interactions/:interactionId/skip` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:19808` |
| 107 | POST | `/api/issues/:id/interactions/:interactionId/cancel` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:19888` |
| 108 | GET | `/api/issues/:id/comments/:commentId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:20002` |
| 109 | DELETE | `/api/issues/:id/comments/:commentId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:20024` |
| 110 | GET | `/api/issues/:id/feedback-votes` | ABSENT-FEASIBLE | slice issues-feedback | `server/src/routes/issues.ts:20248` |
| 111 | GET | `/api/issues/:id/feedback-traces` | ABSENT-FEASIBLE | slice issues-feedback | `server/src/routes/issues.ts:20271` |
| 112 | GET | `/api/feedback-traces/:traceId` | ABSENT-FEASIBLE | slice issues-feedback | `server/src/routes/issues.ts:20317` |
| 113 | GET | `/api/feedback-traces/:traceId/bundle` | ABSENT-FEASIBLE | slice issues-feedback | `server/src/routes/issues.ts:20336` |
| 114 | GET | `/api/companies/:companyId/chats` | ABSENT-FEASIBLE | slice issues-long-tail | `server/src/routes/issues.ts:20352` |
| 115 | POST | `/api/issues/:id/comments` | PRESENT | ROUTE_CATALOG match | `server/src/routes/issues.ts:20388` |
| 116 | POST | `/api/issues/:id/feedback-votes` | ABSENT-FEASIBLE | slice issues-feedback | `server/src/routes/issues.ts:21539` |
| 117 | GET | `/api/issues/:id/attachments` | ABSENT-FEASIBLE | slice issues-attachments | `server/src/routes/issues.ts:21638` |
| 118 | POST | `/api/companies/:companyId/issues/:issueId/attachments` | ABSENT-FEASIBLE | slice issues-attachments | `server/src/routes/issues.ts:21652` |
| 119 | GET | `/api/attachments/:attachmentId/content` | ABSENT-FEASIBLE | slice issues-attachments | `server/src/routes/issues.ts:21811` |
| 120 | DELETE | `/api/attachments/:attachmentId` | ABSENT-FEASIBLE | slice issues-attachments | `server/src/routes/issues.ts:21905` |

### `link-previews.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/link-preview` | ABSENT-FEASIBLE | slice link-previews | `server/src/routes/link-previews.ts:14` |
| 2 | GET | `/api/companies/:companyId/link-previews/cached` | ABSENT-FEASIBLE | slice link-previews | `server/src/routes/link-previews.ts:32` |

### `liveness.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | HEAD | `/api/liveness` | PRESENT | ROUTE_CATALOG match | `server/src/routes/liveness.ts:17` |
| 2 | GET | `/api/liveness` | PRESENT | ROUTE_CATALOG match | `server/src/routes/liveness.ts:18` |

### `llms.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/llms/agent-configuration.txt` | ABSENT-FEASIBLE | slice llms | `server/src/routes/llms.ts:33` |
| 2 | GET | `/api/llms/agent-icons.txt` | ABSENT-FEASIBLE | slice llms | `server/src/routes/llms.ts:69` |
| 3 | GET | `/api/llms/agent-configuration/:adapterType.txt` | ABSENT-FEASIBLE | slice llms | `server/src/routes/llms.ts:84` |

### `managed-agent-profiles.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/managed-agent-profiles` | ABSENT-FEASIBLE | slice managed-agent-profiles | `server/src/routes/managed-agent-profiles.ts:41` |
| 2 | POST | `/api/companies/:companyId/managed-agent-profiles` | ABSENT-FEASIBLE | slice managed-agent-profiles | `server/src/routes/managed-agent-profiles.ts:48` |

### `mcp-apps.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | PUT | `/api/issues/:issueId/mcp-app-views/:viewId/model-context` | ABSENT-FEASIBLE | slice mcp-apps | `server/src/routes/mcp-apps.ts:110` |
| 2 | POST | `/api/issues/:issueId/mcp-app-views/:viewId/messages` | ABSENT-FEASIBLE | slice mcp-apps | `server/src/routes/mcp-apps.ts:141` |
| 3 | GET | `/api/issues/:issueId/tool-call-progress` | ABSENT-FEASIBLE | slice mcp-apps | `server/src/routes/mcp-apps.ts:169` |
| 4 | GET | `/api/issues/:issueId/mcp-app-views` | ABSENT-FEASIBLE | slice mcp-apps | `server/src/routes/mcp-apps.ts:174` |
| 5 | GET | `/api/issues/:issueId/mcp-app-views/:viewId` | ABSENT-FEASIBLE | slice mcp-apps | `server/src/routes/mcp-apps.ts:179` |

### `mcp-skills.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/mcp-skills` | ABSENT-FEASIBLE | slice mcp-skills | `server/src/routes/mcp-skills.ts:62` |
| 2 | GET | `/api/companies/:companyId/mcp-skills/:skillId/content` | ABSENT-FEASIBLE | slice mcp-skills | `server/src/routes/mcp-skills.ts:70` |
| 3 | POST | `/api/companies/:companyId/mcp-skills/:skillId/approve` | ABSENT-FEASIBLE | slice mcp-skills | `server/src/routes/mcp-skills.ts:87` |
| 4 | POST | `/api/companies/:companyId/mcp-skills/:skillId/decline` | ABSENT-FEASIBLE | slice mcp-skills | `server/src/routes/mcp-skills.ts:99` |
| 5 | GET | `/api/agents/me/mcp-skills/:skillId/files` | ABSENT-FEASIBLE | slice mcp-skills | `server/src/routes/mcp-skills.ts:112` |

### `muse-qualification.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/agents/:agentId/muse-binding/qualification` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse-qualification.ts:31` |
| 2 | GET | `/api/companies/:companyId/agents/:agentId/muse-binding/qualification` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse-qualification.ts:40` |
| 3 | DELETE | `/api/companies/:companyId/agents/:agentId/muse-binding/qualification` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse-qualification.ts:45` |

### `muse.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/muse/v1/assets/1/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 2 | GET | `/api/muse/v1/assets/1/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 3 | GET | `/api/muse/v1/assets/1/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 4 | GET | `/api/muse/v1/assets/1/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 5 | GET | `/api/muse/v1/assets/2/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 6 | GET | `/api/muse/v1/assets/2/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 7 | GET | `/api/muse/v1/assets/2/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 8 | GET | `/api/muse/v1/assets/2/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 9 | GET | `/api/muse/v1/assets/3/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 10 | GET | `/api/muse/v1/assets/3/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 11 | GET | `/api/muse/v1/assets/3/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 12 | GET | `/api/muse/v1/assets/3/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 13 | GET | `/api/muse/v1/assets/4/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 14 | GET | `/api/muse/v1/assets/4/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 15 | GET | `/api/muse/v1/assets/4/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 16 | GET | `/api/muse/v1/assets/4/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 17 | GET | `/api/muse/v1/assets/5/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 18 | GET | `/api/muse/v1/assets/5/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 19 | GET | `/api/muse/v1/assets/5/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 20 | GET | `/api/muse/v1/assets/5/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 21 | GET | `/api/muse/v1/assets/6/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 22 | GET | `/api/muse/v1/assets/6/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 23 | GET | `/api/muse/v1/assets/6/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 24 | GET | `/api/muse/v1/assets/6/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 25 | GET | `/api/muse/v1/assets/7/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 26 | GET | `/api/muse/v1/assets/7/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 27 | GET | `/api/muse/v1/assets/7/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 28 | GET | `/api/muse/v1/assets/7/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 29 | GET | `/api/muse/v1/assets/8/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 30 | GET | `/api/muse/v1/assets/8/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 31 | GET | `/api/muse/v1/assets/8/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 32 | GET | `/api/muse/v1/assets/8/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 33 | GET | `/api/muse/v1/assets/9/client.py` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 34 | GET | `/api/muse/v1/assets/9/detector.sh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 35 | GET | `/api/muse/v1/assets/9/instructions.md` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 36 | GET | `/api/muse/v1/assets/9/manifest.json` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 37 | GET | `/api/muse/v1/oauth/authorize` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 38 | GET | `/api/muse/v1/oauth/metadata` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 39 | GET | `/api/muse/v1/signal` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 40 | POST | `/api/muse/v1/cleanup` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 41 | POST | `/api/muse/v1/commands` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 42 | POST | `/api/muse/v1/detector-cleanup` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 43 | POST | `/api/muse/v1/oauth/register` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 44 | POST | `/api/muse/v1/oauth/revoke` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 45 | POST | `/api/muse/v1/oauth/token` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 46 | POST | `/api/muse/v1/pair` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 47 | POST | `/api/muse/v1/queries` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 48 | POST | `/api/muse/v1/refresh` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:80` |
| 49 | GET | `/api/companies/:companyId/muse-invitations` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:97` |
| 50 | POST | `/api/companies/:companyId/muse-invitations` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:98` |
| 51 | GET | `/api/companies/:companyId/agents/:agentId/muse-binding` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:99` |
| 52 | POST | `/api/companies/:companyId/agents/:agentId/muse-binding` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:100` |
| 53 | POST | `/api/companies/:companyId/agents/:agentId/muse-binding/verify` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:101` |
| 54 | POST | `/api/companies/:companyId/agents/:agentId/muse-binding/revoke` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:102` |
| 55 | POST | `/api/companies/:companyId/agents/:agentId/muse-binding/attest-detector-cleanup` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:103` |
| 56 | POST | `/api/companies/:companyId/agents/:agentId/muse-binding/attest-stop` | ABSENT-DEFERRED | MUSE-PROTOCOL: external Muse machine protocol (48-route MUSE_PUBLIC_ROUTES loop + board binding); exact manifest consumed by Cloud (muse.ts:18); no contract, broker substrate absent | `server/src/routes/muse.ts:104` |

### `native-run-mcp.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | ALL | `/mcp/native-runs/:runId` | ABSENT-DEFERRED | D6-RUNNER: runner production NO-GO pending owner binary-distribution decision D6 (2026-12-09-phase10-contract.md:1650-1652; review S9 :55-61); fake spike only | `server/src/routes/native-run-mcp.ts:7` |

### `onboarding-chat.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/chats/:agentRef/onboarding` | ABSENT-FEASIBLE | slice onboarding-chat | `server/src/routes/onboarding-chat.ts:29` |
| 2 | POST | `/api/companies/:companyId/chats/:agentRef/onboarding/greeting` | ABSENT-FEASIBLE | slice onboarding-chat | `server/src/routes/onboarding-chat.ts:30` |

### `onboarding-seed.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/companies/:companyId/onboarding-seed` | ABSENT-FEASIBLE | slice onboarding-seed | `server/src/routes/onboarding-seed.ts:37` |

### `onboarding-telemetry.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/onboarding/telemetry` | ABSENT-DEFERRED-CLOUD | CLOUD: cloud-only control-plane surface (stacks / trial inference / customer-success plugin API / telemetry); no cloud account substrate in single-instance Rust server | `server/src/routes/onboarding-telemetry.ts:75` |

### `openapi.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/openapi.json` | PRESENT | ROUTE_CATALOG match | `server/src/routes/openapi.ts:14527` |

### `plugin-ui-static.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/_plugins/:pluginId/ui/*filePath` | PRESENT | ROUTE_CATALOG match | `server/src/routes/plugin-ui-static.ts:233` |

### `plugins.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/plugins` | PRESENT | ROUTE_CATALOG match | `server/src/routes/plugins.ts:902` |
| 2 | GET | `/api/plugins/examples` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:926` |
| 3 | GET | `/api/plugins/ui-contributions` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:971` |
| 4 | GET | `/api/plugins/tools` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:1014` |
| 5 | POST | `/api/plugins/tools/execute` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:1061` |
| 6 | POST | `/api/plugins/install` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:1199` |
| 7 | POST | `/api/plugins/:pluginId/bridge/data` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:1460` |
| 8 | POST | `/api/plugins/:pluginId/bridge/action` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:1553` |
| 9 | POST | `/api/plugins/:pluginId/data/:key` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:1647` |
| 10 | POST | `/api/plugins/:pluginId/actions/:key` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:1737` |
| 11 | GET | `/api/plugins/:pluginId/bridge/stream/:channel` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:1829` |
| 12 | GET | `/api/plugins/:pluginId` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2039` |
| 13 | DELETE | `/api/plugins/:pluginId` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2069` |
| 14 | POST | `/api/plugins/:pluginId/enable` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2106` |
| 15 | POST | `/api/plugins/:pluginId/disable` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2145` |
| 16 | GET | `/api/plugins/:pluginId/health` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2187` |
| 17 | GET | `/api/plugins/:pluginId/logs` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2255` |
| 18 | POST | `/api/plugins/:pluginId/upgrade` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2317` |
| 19 | GET | `/api/plugins/:pluginId/config` | DIVERGENT-BOUNDED | path present in Rust catalog as PUT only (plugin spawn-prep config seam); upstream plugins.ts:2367 | `server/src/routes/plugins.ts:2367` |
| 20 | POST | `/api/plugins/:pluginId/config` | DIVERGENT-BOUNDED | path present in Rust catalog as PUT only (plugin spawn-prep config seam); upstream plugins.ts:2399 | `server/src/routes/plugins.ts:2399` |
| 21 | POST | `/api/plugins/:pluginId/config/test` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2532` |
| 22 | GET | `/api/plugins/:pluginId/jobs` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2634` |
| 23 | GET | `/api/plugins/:pluginId/jobs/:jobId/runs` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2680` |
| 24 | POST | `/api/plugins/:pluginId/jobs/:jobId/trigger` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2732` |
| 25 | POST | `/api/plugins/:pluginId/webhooks/:endpointKey` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2789` |
| 26 | GET | `/api/plugins/:pluginId/companies/:companyId/local-folders` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2926` |
| 27 | GET | `/api/plugins/:pluginId/companies/:companyId/local-folders/:folderKey/status` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2957` |
| 28 | POST | `/api/plugins/:pluginId/companies/:companyId/local-folders/:folderKey/validate` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:2980` |
| 29 | PUT | `/api/plugins/:pluginId/companies/:companyId/local-folders/:folderKey` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:3013` |
| 30 | GET | `/api/plugins/:pluginId/dashboard` | ABSENT-DEFERRED | PLUGIN-REGISTRY: plugin registry prerequisite unmet (registry table/lifecycle/tool dispatch/jobs/db.*); contract section 10 S5 (2026-12-09-phase10-contract.md:1543-1546) | `server/src/routes/plugins.ts:3085` |

### `primary-agent.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/primary-agent/me` | ABSENT-FEASIBLE | slice primary-agent | `server/src/routes/primary-agent.ts:31` |
| 2 | PUT | `/api/companies/:companyId/primary-agent/me` | ABSENT-FEASIBLE | slice primary-agent | `server/src/routes/primary-agent.ts:40` |

### `project-tools.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/mcp/project-tools` | ABSENT-FEASIBLE | slice project-tools | `server/src/routes/project-tools.ts:12` |

### `projects.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/project-repositories` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:307` |
| 2 | GET | `/api/projects/:id/git-authorization` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:314` |
| 3 | PUT | `/api/projects/:id/git-authorization` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:322` |
| 4 | PUT | `/api/projects/:id/repositories` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:330` |
| 5 | GET | `/api/companies/:companyId/projects` | PRESENT | ROUTE_CATALOG match | `server/src/routes/projects.ts:347` |
| 6 | GET | `/api/projects/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/projects.ts:375` |
| 7 | GET | `/api/projects/:id/external-object-summary` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:383` |
| 8 | GET | `/api/companies/:companyId/project-environments` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:392` |
| 9 | POST | `/api/companies/:companyId/projects` | PRESENT | ROUTE_CATALOG match | `server/src/routes/projects.ts:401` |
| 10 | PATCH | `/api/projects/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/projects.ts:533` |
| 11 | GET | `/api/projects/:id/access-members` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:594` |
| 12 | POST | `/api/projects/:id/access-members` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:605` |
| 13 | DELETE | `/api/projects/:id/access-members/:memberId` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:650` |
| 14 | GET | `/api/projects/:id/workspaces` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:684` |
| 15 | POST | `/api/projects/:id/workspaces` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:693` |
| 16 | PATCH | `/api/projects/:id/workspaces/:workspaceId` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:730` |
| 17 | POST | `/api/projects/:id/workspaces/:workspaceId/runtime-services/:action` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:1053` |
| 18 | POST | `/api/projects/:id/workspaces/:workspaceId/runtime-commands/:action` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:1054` |
| 19 | DELETE | `/api/projects/:id/workspaces/:workspaceId` | ABSENT-FEASIBLE | slice projects | `server/src/routes/projects.ts:1056` |
| 20 | DELETE | `/api/projects/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/projects.ts:1087` |

### `prompt-injection-prevention.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/prompt-injection-prevention` | ABSENT-FEASIBLE | slice prompt-injection-prevention | `server/src/routes/prompt-injection-prevention.ts:17` |
| 2 | PUT | `/api/companies/:companyId/prompt-injection-prevention` | ABSENT-FEASIBLE | slice prompt-injection-prevention | `server/src/routes/prompt-injection-prevention.ts:24` |
| 3 | GET | `/api/companies/:companyId/prompt-injection-prevention/models` | ABSENT-FEASIBLE | slice prompt-injection-prevention | `server/src/routes/prompt-injection-prevention.ts:30` |
| 4 | POST | `/api/companies/:companyId/prompt-injection-prevention/test` | ABSENT-FEASIBLE | slice prompt-injection-prevention | `server/src/routes/prompt-injection-prevention.ts:39` |

### `public-mcp.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/mcp/setup` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:51` |
| 2 | GET | `/mcp/setup.md` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:51` |
| 3 | GET | `/.well-known/oauth-authorization-server` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:74` |
| 4 | GET | `/.well-known/oauth-authorization-server/mcp/runner/oauth` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:74` |
| 5 | GET | `/.well-known/oauth-protected-resource` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:74` |
| 6 | GET | `/.well-known/oauth-protected-resource/mcp/paperclip` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:74` |
| 7 | GET | `/.well-known/oauth-protected-resource/mcp/runner` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:74` |
| 8 | ALL | `/mcp/paperclip` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 9 | ALL | `/mcp/runner` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 10 | GET | `/mcp/oauth/authorize` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 11 | GET | `/mcp/runner/oauth/authorize` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 12 | POST | `/mcp/oauth/device_authorization` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 13 | POST | `/mcp/oauth/register` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 14 | POST | `/mcp/oauth/revoke` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 15 | POST | `/mcp/oauth/token` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 16 | POST | `/mcp/runner/oauth/device_authorization` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 17 | POST | `/mcp/runner/oauth/register` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 18 | POST | `/mcp/runner/oauth/revoke` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 19 | POST | `/mcp/runner/oauth/token` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:76` |
| 20 | GET | `/api/mcp/device` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:207` |
| 21 | POST | `/api/mcp/device/consent` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:212` |
| 22 | GET | `/api/dot-mcp/requests/:id` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:217` |
| 23 | GET | `/api/mcp/requests/:id` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:217` |
| 24 | POST | `/api/dot-mcp/requests/:id/dot-pairing/preview` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:225` |
| 25 | POST | `/api/mcp/requests/:id/dot-pairing/preview` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:225` |
| 26 | POST | `/api/dot-mcp/requests/:id/dot-pairing` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:230` |
| 27 | POST | `/api/mcp/requests/:id/dot-pairing` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:230` |
| 28 | POST | `/api/mcp/requests/:id/consent` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:235` |
| 29 | GET | `/api/mcp/setup` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:240` |
| 30 | GET | `/api/mcp/connections` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:244` |
| 31 | DELETE | `/api/mcp/connections/:id` | ABSENT-DEFERRED | PUBLIC-MCP: public OAuth MCP ingress/management substrate absent (OAuth issuer + device flow + discovery documents); no phase contract; D6-adjacent distribution | `server/src/routes/public-mcp.ts:245` |

### `ready.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | HEAD | `/api/ready` | PRESENT | ROUTE_CATALOG match | `server/src/routes/ready.ts:15` |
| 2 | GET | `/api/ready` | PRESENT | ROUTE_CATALOG match | `server/src/routes/ready.ts:16` |

### `recent-tasks.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/recent-tasks/me` | ABSENT-FEASIBLE | slice recent-tasks | `server/src/routes/recent-tasks.ts:144` |
| 2 | POST | `/api/companies/:companyId/recent-tasks/me` | ABSENT-FEASIBLE | slice recent-tasks | `server/src/routes/recent-tasks.ts:160` |
| 3 | POST | `/api/companies/:companyId/recent-tasks/me/import` | ABSENT-FEASIBLE | slice recent-tasks | `server/src/routes/recent-tasks.ts:176` |
| 4 | DELETE | `/api/companies/:companyId/recent-tasks/me/:issueId` | ABSENT-FEASIBLE | slice recent-tasks | `server/src/routes/recent-tasks.ts:189` |

### `remote-agent-profiles.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/remote-agent-profiles` | ABSENT-FEASIBLE | slice remote-agent-profiles | `server/src/routes/remote-agent-profiles.ts:53` |
| 2 | POST | `/api/companies/:companyId/remote-agent-profiles` | ABSENT-FEASIBLE | slice remote-agent-profiles | `server/src/routes/remote-agent-profiles.ts:63` |

### `resource-memberships.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/resource-memberships/me` | ABSENT-FEASIBLE | slice resource-memberships | `server/src/routes/resource-memberships.ts:60` |
| 2 | PUT | `/api/companies/:companyId/resource-memberships/me/projects/:projectId` | ABSENT-FEASIBLE | slice resource-memberships | `server/src/routes/resource-memberships.ts:67` |
| 3 | PUT | `/api/companies/:companyId/resource-memberships/me/agents/:agentId` | ABSENT-FEASIBLE | slice resource-memberships | `server/src/routes/resource-memberships.ts:100` |
| 4 | PUT | `/api/companies/:companyId/resource-memberships/me/documents/:documentId` | ABSENT-FEASIBLE | slice resource-memberships | `server/src/routes/resource-memberships.ts:133` |

### `responsibilities.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/responsibilities` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibilities.ts:275` |
| 2 | POST | `/api/companies/:companyId/responsibilities` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibilities.ts:287` |
| 3 | GET | `/api/responsibilities/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibilities.ts:331` |
| 4 | PATCH | `/api/responsibilities/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibilities.ts:338` |
| 5 | DELETE | `/api/responsibilities/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibilities.ts:386` |
| 6 | POST | `/api/responsibilities/:id/links` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibilities.ts:417` |
| 7 | DELETE | `/api/responsibilities/:id/links/:linkId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibilities.ts:442` |
| 8 | POST | `/api/responsibilities/:id/file` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibilities.ts:471` |
| 9 | POST | `/api/responsibilities/:id/unfile` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibilities.ts:515` |
| 10 | POST | `/api/responsibilities/:id/delegate` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibilities.ts:533` |
| 11 | GET | `/api/companies/:companyId/responsibility-links/lookup` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibilities.ts:596` |

### `responsibility-areas.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/responsibility-areas` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibility-areas.ts:87` |
| 2 | POST | `/api/companies/:companyId/responsibility-areas` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibility-areas.ts:95` |
| 3 | PATCH | `/api/responsibility-areas/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibility-areas.ts:128` |
| 4 | DELETE | `/api/responsibility-areas/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/responsibility-areas.ts:149` |

### `responsibility-automation.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/responsibilities/automation` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-automation.ts:145` |
| 2 | GET | `/api/issues/:id/automation-conversation` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-automation.ts:154` |
| 3 | POST | `/api/issues/:id/automation-conversation` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-automation.ts:162` |
| 4 | POST | `/api/issues/:id/automation-proposals` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-automation.ts:230` |
| 5 | POST | `/api/issues/:id/automation-proposals/:interactionId/accept` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-automation.ts:251` |
| 6 | POST | `/api/issues/:id/automation-proposals/:interactionId/decline` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-automation.ts:325` |
| 7 | POST | `/api/routines/:id/standing-check-results` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-automation.ts:345` |

### `responsibility-bars.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/responsibilities/:id/bar-conversation` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-bars.ts:94` |
| 2 | POST | `/api/responsibilities/:id/bar-conversation` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-bars.ts:103` |
| 3 | POST | `/api/issues/:id/bar-proposals` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-bars.ts:172` |
| 4 | POST | `/api/issues/:id/bar-proposals/:interactionId/accept` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-bars.ts:193` |
| 5 | POST | `/api/issues/:id/bar-proposals/:interactionId/decline` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-bars.ts:266` |

### `responsibility-dashboard.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/responsibility-dashboard` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-dashboard.ts:107` |
| 2 | GET | `/api/companies/:companyId/responsibility-dashboard/versions` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-dashboard.ts:115` |
| 3 | POST | `/api/companies/:companyId/responsibility-dashboard/conversation` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-dashboard.ts:136` |
| 4 | POST | `/api/issues/:id/dashboard-changes` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-dashboard.ts:205` |
| 5 | POST | `/api/issues/:id/dashboard-changes/:interactionId/accept` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-dashboard.ts:226` |
| 6 | POST | `/api/issues/:id/dashboard-changes/:interactionId/decline` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-dashboard.ts:267` |
| 7 | POST | `/api/responsibility-dashboard-versions/:id/restore` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-dashboard.ts:289` |

### `responsibility-metrics.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/responsibilities/:id/metrics` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-metrics.ts:78` |
| 2 | PUT | `/api/responsibilities/:id/metrics` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-metrics.ts:85` |
| 3 | PATCH | `/api/responsibilities/:id/metrics/:metricId` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-metrics.ts:101` |
| 4 | DELETE | `/api/responsibilities/:id/metrics/:metricId` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-metrics.ts:118` |
| 5 | POST | `/api/responsibilities/:id/metrics/:metricId/readings` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-metrics.ts:129` |

### `responsibility-runs.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/responsibilities/:id/runs` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-runs.ts:47` |

### `responsibility-status-reports.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/responsibilities/status-reports` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-status-reports.ts:79` |
| 2 | GET | `/api/responsibilities/:id/status-report` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-status-reports.ts:88` |
| 3 | POST | `/api/responsibilities/:id/status-report` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-status-reports.ts:95` |
| 4 | POST | `/api/responsibilities/:id/status-report/request` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-status-reports.ts:121` |

### `responsibility-summaries.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/responsibilities/summary` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-summaries.ts:65` |
| 2 | GET | `/api/responsibilities/:id/summary` | ABSENT-FEASIBLE | slice responsibilities-widening | `server/src/routes/responsibility-summaries.ts:78` |

### `routine-suggestions.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/issues/:id/routine-suggestions` | ABSENT-FEASIBLE | slice routine-suggestions | `server/src/routes/routine-suggestions.ts:87` |
| 2 | POST | `/api/issues/:id/routine-suggestions/:interactionId/accept` | ABSENT-FEASIBLE | slice routine-suggestions | `server/src/routes/routine-suggestions.ts:107` |
| 3 | POST | `/api/issues/:id/repeat-as-routine` | ABSENT-FEASIBLE | slice routine-suggestions | `server/src/routes/routine-suggestions.ts:163` |
| 4 | POST | `/api/issues/:id/routine-suggestions/:interactionId/decline` | ABSENT-FEASIBLE | slice routine-suggestions | `server/src/routes/routine-suggestions.ts:230` |

### `routines.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/routines` | PRESENT | ROUTE_CATALOG match | `server/src/routes/routines.ts:208` |
| 2 | POST | `/api/companies/:companyId/routines` | PRESENT | ROUTE_CATALOG match | `server/src/routes/routines.ts:222` |
| 3 | GET | `/api/routines/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/routines.ts:262` |
| 4 | GET | `/api/routines/:id/revisions` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:268` |
| 5 | GET | `/api/routines/:id/description/annotations` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:278` |
| 6 | GET | `/api/routines/:id/description/annotations/:threadId` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:293` |
| 7 | POST | `/api/routines/:id/description/annotations` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:312` |
| 8 | POST | `/api/routines/:id/description/annotations/:threadId/comments` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:353` |
| 9 | PATCH | `/api/routines/:id/description/annotations/:threadId` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:392` |
| 10 | PUT | `/api/routines/:id/description/annotations/:threadId/comments/:commentId/reactions/:reaction` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:479` |
| 11 | DELETE | `/api/routines/:id/description/annotations/:threadId/comments/:commentId/reactions/:reaction` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:484` |
| 12 | PATCH | `/api/routines/:id` | PRESENT | ROUTE_CATALOG match | `server/src/routes/routines.ts:489` |
| 13 | POST | `/api/routines/:id/revisions/:revisionId/restore` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:564` |
| 14 | GET | `/api/routines/:id/runs` | PRESENT | ROUTE_CATALOG match | `server/src/routes/routines.ts:603` |
| 15 | POST | `/api/routines/:id/triggers` | PRESENT | ROUTE_CATALOG match | `server/src/routes/routines.ts:611` |
| 16 | PATCH | `/api/routine-triggers/:id` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:653` |
| 17 | DELETE | `/api/routine-triggers/:id` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:697` |
| 18 | POST | `/api/routine-triggers/:id/rotate-secret` | ABSENT-FEASIBLE | slice routines-triggers-revisions-annotations | `server/src/routes/routines.ts:741` |
| 19 | POST | `/api/routines/:id/run` | PRESENT | ROUTE_CATALOG match | `server/src/routes/routines.ts:785` |
| 20 | POST | `/api/routine-triggers/public/:publicId/fire` | DIVERGENT-BOUNDED | webhook none mode stays 422 pending D1 (fail-closed fire); review:51-54, contract section 12 D1 (2026-12-09-phase10-contract.md:1633-1635) | `server/src/routes/routines.ts:816` |

### `secrets.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/agents/me/secret-proposals` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:196` |
| 2 | GET | `/api/agents/me/secret-proposals` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:221` |
| 3 | DELETE | `/api/agents/me/secret-proposals/:id` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:236` |
| 4 | GET | `/api/companies/:companyId/secret-proposals` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:242` |
| 5 | POST | `/api/companies/:companyId/secret-proposals/:id/approve` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:261` |
| 6 | POST | `/api/companies/:companyId/secret-proposals/:id/reject` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:290` |
| 7 | GET | `/api/agents/me/secrets` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:320` |
| 8 | POST | `/api/agents/me/secrets/:key/value` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:342` |
| 9 | GET | `/api/companies/:companyId/secret-providers` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:367` |
| 10 | GET | `/api/companies/:companyId/secret-providers/health` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:374` |
| 11 | GET | `/api/companies/:companyId/secret-provider-configs` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:382` |
| 12 | POST | `/api/companies/:companyId/secret-provider-configs/discovery/preview` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:389` |
| 13 | POST | `/api/companies/:companyId/secret-provider-configs` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:424` |
| 14 | GET | `/api/secret-provider-configs/:id` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:459` |
| 15 | PATCH | `/api/secret-provider-configs/:id` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:466` |
| 16 | DELETE | `/api/secret-provider-configs/:id` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:501` |
| 17 | POST | `/api/secret-provider-configs/:id/default` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:530` |
| 18 | POST | `/api/secret-provider-configs/:id/health` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:559` |
| 19 | GET | `/api/companies/:companyId/secrets/catalog` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:591` |
| 20 | GET | `/api/companies/:companyId/secrets` | PRESENT | ROUTE_CATALOG match | `server/src/routes/secrets.ts:600` |
| 21 | GET | `/api/companies/:companyId/user-secret-definitions` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:608` |
| 22 | POST | `/api/companies/:companyId/user-secret-definitions` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:614` |
| 23 | PATCH | `/api/companies/:companyId/user-secret-definitions/:definitionId` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:652` |
| 24 | DELETE | `/api/companies/:companyId/user-secret-definitions/:definitionId` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:697` |
| 25 | GET | `/api/companies/:companyId/user-secret-definitions/:definitionId/coverage` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:726` |
| 26 | GET | `/api/companies/:companyId/me/user-secrets` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:733` |
| 27 | POST | `/api/companies/:companyId/me/user-secrets` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:740` |
| 28 | PATCH | `/api/companies/:companyId/me/user-secrets/:secretId` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:780` |
| 29 | POST | `/api/companies/:companyId/me/user-secrets/:secretId/rotate` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:825` |
| 30 | DELETE | `/api/companies/:companyId/me/user-secrets/:secretId` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:865` |
| 31 | POST | `/api/companies/:companyId/secrets` | PRESENT | ROUTE_CATALOG match | `server/src/routes/secrets.ts:893` |
| 32 | POST | `/api/companies/:companyId/secrets/remote-import/preview` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:934` |
| 33 | POST | `/api/companies/:companyId/secrets/remote-import` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:969` |
| 34 | POST | `/api/secrets/:id/rotate` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:1005` |
| 35 | PATCH | `/api/secrets/:id` | DIVERGENT-BOUNDED | Rust nests under company: PATCH /api/companies/{cid}/secrets/{id} (lib.rs catalog); upstream secrets.ts:1045 | `server/src/routes/secrets.ts:1045` |
| 36 | GET | `/api/secrets/:id/usage` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:1089` |
| 37 | GET | `/api/secrets/:id/access-events` | ABSENT-FEASIBLE | slice secrets-widening | `server/src/routes/secrets.ts:1104` |
| 38 | DELETE | `/api/secrets/:id` | DIVERGENT-BOUNDED | Rust nests under company: DELETE /api/companies/{cid}/secrets/{id} (lib.rs catalog); upstream secrets.ts:1119 | `server/src/routes/secrets.ts:1119` |

### `sidebar-badges.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/sidebar-badges` | ABSENT-FEASIBLE | slice sidebar-badges | `server/src/routes/sidebar-badges.ts:34` |

### `sidebar-preferences.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/sidebar-preferences/me` | ABSENT-FEASIBLE | slice sidebar-preferences | `server/src/routes/sidebar-preferences.ts:21` |
| 2 | PUT | `/api/sidebar-preferences/me` | ABSENT-FEASIBLE | slice sidebar-preferences | `server/src/routes/sidebar-preferences.ts:27` |
| 3 | GET | `/api/companies/:companyId/sidebar-preferences/me` | ABSENT-FEASIBLE | slice sidebar-preferences | `server/src/routes/sidebar-preferences.ts:33` |
| 4 | PUT | `/api/companies/:companyId/sidebar-preferences/me` | ABSENT-FEASIBLE | slice sidebar-preferences | `server/src/routes/sidebar-preferences.ts:41` |

### `slack-tools.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/slack/search/callback` | ABSENT-FEASIBLE | slice slack-tools | `server/src/routes/slack-tools.ts:43` |
| 2 | GET | `/api/companies/:companyId/slack/endpoints/:endpointId/capabilities` | ABSENT-FEASIBLE | slice slack-tools | `server/src/routes/slack-tools.ts:63` |
| 3 | GET | `/api/companies/:companyId/slack/endpoints/:endpointId/search` | ABSENT-FEASIBLE | slice slack-tools | `server/src/routes/slack-tools.ts:88` |
| 4 | PUT | `/api/companies/:companyId/slack/endpoints/:endpointId/search` | ABSENT-FEASIBLE | slice slack-tools | `server/src/routes/slack-tools.ts:97` |
| 5 | POST | `/api/companies/:companyId/slack/endpoints/:endpointId/search/connect` | ABSENT-FEASIBLE | slice slack-tools | `server/src/routes/slack-tools.ts:121` |
| 6 | DELETE | `/api/companies/:companyId/slack/endpoints/:endpointId/search` | ABSENT-FEASIBLE | slice slack-tools | `server/src/routes/slack-tools.ts:131` |
| 7 | POST | `/api/companies/:companyId/slack/tasks/:issueId/tools` | ABSENT-FEASIBLE | slice slack-tools | `server/src/routes/slack-tools.ts:139` |

### `smoke-lab.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/smoke-lab/oauth/authorize` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:58` |
| 2 | POST | `/api/companies/:companyId/smoke-lab/oauth/authorize` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:72` |
| 3 | POST | `/api/companies/:companyId/smoke-lab/oauth/token` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:87` |
| 4 | GET | `/api/companies/:companyId/smoke-lab/oauth/userinfo` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:99` |
| 5 | POST | `/api/companies/:companyId/smoke-lab/oauth/revoke` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:107` |
| 6 | GET | `/api/companies/:companyId/smoke-lab/services` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:115` |
| 7 | POST | `/api/companies/:companyId/smoke-lab/services/start` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:122` |
| 8 | POST | `/api/companies/:companyId/smoke-lab/services/stop` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:143` |
| 9 | POST | `/api/companies/:companyId/smoke-lab/install-fixtures` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:164` |
| 10 | GET | `/api/companies/:companyId/smoke-lab/runs` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:191` |
| 11 | POST | `/api/companies/:companyId/smoke-lab/runs` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:198` |
| 12 | GET | `/api/companies/:companyId/smoke-lab/runs/:runId` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:219` |
| 13 | PATCH | `/api/companies/:companyId/smoke-lab/runs/:runId` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:226` |
| 14 | POST | `/api/companies/:companyId/smoke-lab/runs/:runId/steps` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:247` |
| 15 | POST | `/api/companies/:companyId/smoke-lab/reset` | ABSENT-DEFERRED | DEV-ONLY: dev-only surface (upstream smoke-lab / dev-server supervisor control); recorded deviation, not production parity | `server/src/routes/smoke-lab.ts:268` |

### `status-cards.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/status-cards` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:159` |
| 2 | POST | `/api/companies/:companyId/status-cards` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:170` |
| 3 | GET | `/api/status-cards/:id` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:195` |
| 4 | PATCH | `/api/status-cards/:id` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:204` |
| 5 | DELETE | `/api/status-cards/:id` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:226` |
| 6 | GET | `/api/status-cards/:id/updates` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:236` |
| 7 | GET | `/api/status-cards/:id/summary-revisions` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:243` |
| 8 | POST | `/api/status-cards/:id/recompile` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:250` |
| 9 | POST | `/api/status-cards/:id/refresh` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:263` |
| 10 | GET | `/api/status-cards/:id/dry-run` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:281` |
| 11 | PUT | `/api/status-cards/:id/query` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:302` |
| 12 | PUT | `/api/status-cards/:id/summary` | ABSENT-FEASIBLE | slice status-cards | `server/src/routes/status-cards.ts:321` |

### `summary-slots.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/summary-slots/:scopeKind/:slotKey` | ABSENT-FEASIBLE | slice summary-slots | `server/src/routes/summary-slots.ts:76` |
| 2 | GET | `/api/companies/:companyId/summary-slots/:scopeKind/:slotKey/revisions` | ABSENT-FEASIBLE | slice summary-slots | `server/src/routes/summary-slots.ts:89` |
| 3 | POST | `/api/companies/:companyId/summary-slots/:scopeKind/:slotKey/generate` | ABSENT-FEASIBLE | slice summary-slots | `server/src/routes/summary-slots.ts:102` |
| 4 | PUT | `/api/companies/:companyId/summary-slots/:scopeKind/:slotKey` | ABSENT-FEASIBLE | slice summary-slots | `server/src/routes/summary-slots.ts:161` |

### `tailscale-connections.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/tailscale-connections` | ABSENT-FEASIBLE | slice tailscale-connections | `server/src/routes/tailscale-connections.ts:22` |
| 2 | POST | `/api/companies/:companyId/tailscale-connections` | ABSENT-FEASIBLE | slice tailscale-connections | `server/src/routes/tailscale-connections.ts:27` |
| 3 | POST | `/api/companies/:companyId/tailscale-connections/:connectionId/device-login` | ABSENT-FEASIBLE | slice tailscale-connections | `server/src/routes/tailscale-connections.ts:37` |
| 4 | GET | `/api/companies/:companyId/tailscale-connections/:connectionId/devices` | ABSENT-FEASIBLE | slice tailscale-connections | `server/src/routes/tailscale-connections.ts:46` |
| 5 | DELETE | `/api/companies/:companyId/tailscale-connections/:connectionId` | ABSENT-FEASIBLE | slice tailscale-connections | `server/src/routes/tailscale-connections.ts:52` |
| 6 | POST | `/api/companies/:companyId/tailscale-connections/:connectionId/pairing` | ABSENT-FEASIBLE | slice tailscale-connections | `server/src/routes/tailscale-connections.ts:60` |
| 7 | GET | `/api/tools/oauth/tailscale/callback` | ABSENT-FEASIBLE | slice tailscale-connections | `server/src/routes/tailscale-connections.ts:69` |

### `task-workspaces.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/issues/:id/workspace` | ABSENT-FEASIBLE | slice task-workspaces | `server/src/routes/task-workspaces.ts:37` |
| 2 | PUT | `/api/issues/:id/workspace` | ABSENT-FEASIBLE | slice task-workspaces | `server/src/routes/task-workspaces.ts:42` |
| 3 | POST | `/api/issues/:id/workspace/repositories` | ABSENT-FEASIBLE | slice task-workspaces | `server/src/routes/task-workspaces.ts:49` |

### `teams-catalog.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/teams/catalog` | PRESENT | ROUTE_CATALOG match | `server/src/routes/teams-catalog.ts:65` |
| 2 | GET | `/api/teams/catalog/:catalogId/files` | ABSENT-DEFERRED | D5-TEAMS: catalog file bodies gated on vendoring decision D5 (2026-12-09-phase10-contract.md:1646-1649) | `server/src/routes/teams-catalog.ts:75` |
| 3 | GET | `/api/teams/catalog/:catalogId` | PRESENT | ROUTE_CATALOG match | `server/src/routes/teams-catalog.ts:82` |
| 4 | GET | `/api/companies/:companyId/teams/catalog/installed` | DIVERGENT-BOUNDED | wired in routes_catalog.rs:54-56 but MISSING ROUTE_CATALOG row (OpenAPI under-reports); upstream teams-catalog.ts:88 | `server/src/routes/teams-catalog.ts:88` |
| 5 | POST | `/api/companies/:companyId/teams/catalog/:catalogId/preview` | DIVERGENT-BOUNDED | wired in routes_catalog.rs:58-59 but MISSING ROUTE_CATALOG row; upstream teams-catalog.ts:94 | `server/src/routes/teams-catalog.ts:94` |
| 6 | POST | `/api/companies/:companyId/teams/catalog/:catalogId/install` | ABSENT-FEASIBLE | slice teams-catalog | `server/src/routes/teams-catalog.ts:109` |

### `tool-access.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | POST | `/api/agents/me/connections/:connectionId/start-authorization` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:908` |
| 2 | POST | `/api/agents/me/connections/:connectionId/token` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:927` |
| 3 | GET | `/api/companies/:companyId/tools/gallery` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:956` |
| 4 | GET | `/api/companies/:companyId/tools/apps/:galleryKey/preflight` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1012` |
| 5 | GET | `/api/tools/oauth/client-metadata` | ABSENT-FEASIBLE | slice tool-access-cimd | `server/src/routes/tool-access.ts:1030` |
| 6 | POST | `/api/companies/:companyId/tools/apps/connect` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1036` |
| 7 | POST | `/api/companies/:companyId/tools/apps/probe-mcp` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1140` |
| 8 | POST | `/api/companies/:companyId/tools/machine-sign-in` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1164` |
| 9 | GET | `/api/tool-connections/:connectionId/machine-sign-in` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1184` |
| 10 | GET | `/api/tool-connections/:connectionId/aws-setup` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1191` |
| 11 | POST | `/api/tool-connections/:connectionId/machine-sign-in/test` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1200` |
| 12 | POST | `/api/tool-connections/:connectionId/machine-sign-in/rotate` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1220` |
| 13 | POST | `/api/tool-connections/:connectionId/machine-sign-in/rotate/complete` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1236` |
| 14 | POST | `/api/companies/:companyId/tools/connections/:connectionId/start-authorization` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1252` |
| 15 | POST | `/api/tools/oauth/:connectionId/start` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1274` |
| 16 | GET | `/api/tools/oauth/cloud-connector/enrollment` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1303` |
| 17 | POST | `/api/tools/oauth/cloud-connector/enrollment` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1315` |
| 18 | GET | `/api/tools/oauth/cloud-connector/enrollment-callback` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1350` |
| 19 | GET | `/api/tools/oauth/cloud-connector/callback` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1561` |
| 20 | GET | `/api/tools/oauth/paperclip-id/callback` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1562` |
| 21 | GET | `/api/tools/vercel-connect/callback` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1564` |
| 22 | GET | `/api/tools/oauth/callback` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1667` |
| 23 | POST | `/api/companies/:companyId/tools/apps/:connectionId/finalize-oauth-access` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1829` |
| 24 | POST | `/api/companies/:companyId/tools/apps/:connectionId/finish` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1853` |
| 25 | GET | `/api/companies/:companyId/tools/examples` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1876` |
| 26 | GET | `/api/companies/:companyId/tools/apps/attention` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1883` |
| 27 | GET | `/api/companies/:companyId/tools/action-requests` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1898` |
| 28 | POST | `/api/companies/:companyId/tools/examples/:id/install` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1909` |
| 29 | POST | `/api/companies/:companyId/tools/examples/:id/smoke` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1930` |
| 30 | GET | `/api/companies/:companyId/tools/applications` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1959` |
| 31 | POST | `/api/companies/:companyId/tools/applications` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1966` |
| 32 | PATCH | `/api/tool-applications/:applicationId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:1985` |
| 33 | DELETE | `/api/tool-applications/:applicationId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2005` |
| 34 | GET | `/api/companies/:companyId/tools/connections` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2021` |
| 35 | POST | `/api/companies/:companyId/tools/connections` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2048` |
| 36 | GET | `/api/tool-connections/:connectionId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2073` |
| 37 | POST | `/api/tool-connections/:connectionId/railway/ssh` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2085` |
| 38 | GET | `/api/tool-connections/:connectionId/grants` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2098` |
| 39 | PUT | `/api/tool-connections/:connectionId/grants/:grantId/members` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2134` |
| 40 | POST | `/api/tool-connections/:connectionId/grants/installations` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2168` |
| 41 | DELETE | `/api/tool-connections/:connectionId/grants/:grantId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2194` |
| 42 | POST | `/api/tool-connections/:connectionId/grants/:grantId/delegations` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2218` |
| 43 | PUT | `/api/tool-connections/:connectionId/grants/:grantId/shared-agents` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2243` |
| 44 | DELETE | `/api/tool-connections/:connectionId/grants/:grantId/delegations/:delegationId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2273` |
| 45 | GET | `/api/tool-connections/:connectionId/review-counts` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2301` |
| 46 | GET | `/api/tool-connections/:connectionId/usage` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2309` |
| 47 | GET | `/api/tool-connections/:connectionId/installs` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2318` |
| 48 | PUT | `/api/tool-connections/:connectionId/installs` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2325` |
| 49 | GET | `/api/tool-connections/:connectionId/test-agents` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2373` |
| 50 | GET | `/api/tool-connections/:connectionId/test-agents/:agentId/access` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2414` |
| 51 | GET | `/api/tool-connections/:connectionId/aggregator/apps` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2441` |
| 52 | POST | `/api/tool-connections/:connectionId/aggregator/apps/sync` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2447` |
| 53 | POST | `/api/tool-connections/:connectionId/aggregator/apps/refresh` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2452` |
| 54 | PUT | `/api/tool-connections/:connectionId/aggregator/discovery` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2457` |
| 55 | GET | `/api/tool-connections/:connectionId/composio/apps` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2463` |
| 56 | POST | `/api/tool-connections/:connectionId/composio/apps/sync` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2469` |
| 57 | POST | `/api/tool-connections/:connectionId/composio/apps/refresh` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2475` |
| 58 | POST | `/api/tool-connections/:connectionId/composio/apps/:toolkit/accounts` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2481` |
| 59 | POST | `/api/tool-connections/:connectionId/composio/apps/:toolkit/setup` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2487` |
| 60 | POST | `/api/issues/:issueId/mcp-app-views/:viewId/tool-calls` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2499` |
| 61 | POST | `/api/tool-connections/:connectionId/test-calls` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2543` |
| 62 | GET | `/api/tool-connections/:connectionId/test-calls/:actionRequestId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2569` |
| 63 | PATCH | `/api/tool-connections/:connectionId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2591` |
| 64 | DELETE | `/api/tool-connections/:connectionId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2637` |
| 65 | POST | `/api/tool-connections/:connectionId/sign-in/cancel` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2682` |
| 66 | GET | `/api/tool-connections/:connectionId/stored-content` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2734` |
| 67 | POST | `/api/tool-connections/:connectionId/stored-content/deletion` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2742` |
| 68 | GET | `/api/tool-connections/:connectionId/stored-content/deletion` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2750` |
| 69 | POST | `/api/tool-connections/:connectionId/health-check` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2758` |
| 70 | POST | `/api/tool-connections/:connectionId/reconnect` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2766` |
| 71 | POST | `/api/tool-connections/:connectionId/catalog/refresh` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2791` |
| 72 | GET | `/api/tool-connections/:connectionId/catalog` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2810` |
| 73 | GET | `/api/companies/:companyId/tool-icons` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2820` |
| 74 | GET | `/api/tool-connections/:connectionId/activity` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2831` |
| 75 | GET | `/api/companies/:companyId/tools/profiles` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2840` |
| 76 | GET | `/api/companies/:companyId/tools/profiles/summary` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2847` |
| 77 | GET | `/api/tool-connections/:connectionId/profile-configuration` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2855` |
| 78 | GET | `/api/tool-profiles/:profileId/new-tools` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2864` |
| 79 | POST | `/api/companies/:companyId/tools/profiles` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2871` |
| 80 | GET | `/api/companies/:companyId/tools/profiles/effective/agents/:agentId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2890` |
| 81 | PATCH | `/api/tool-profiles/:profileId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2902` |
| 82 | POST | `/api/tool-profiles/:profileId/duplicate` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2922` |
| 83 | DELETE | `/api/tool-profiles/:profileId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2947` |
| 84 | POST | `/api/tool-profiles/:profileId/new-tools/review` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2968` |
| 85 | POST | `/api/tool-profiles/:profileId/entries` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:2988` |
| 86 | PATCH | `/api/tool-profile-entries/:entryId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3004` |
| 87 | DELETE | `/api/tool-profile-entries/:entryId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3020` |
| 88 | POST | `/api/companies/:companyId/tools/profiles/:profileId/bind` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3036` |
| 89 | POST | `/api/companies/:companyId/tools/profiles/:profileId/unbind` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3060` |
| 90 | GET | `/api/companies/:companyId/tools/runtime-slots` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3080` |
| 91 | POST | `/api/companies/:companyId/tools/runtime-slots/:id/stop` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3086` |
| 92 | POST | `/api/companies/:companyId/tools/runtime-slots/:id/restart` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3092` |
| 93 | GET | `/api/companies/:companyId/tools/runtime-health` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3098` |
| 94 | GET | `/api/companies/:companyId/tools/runs/:runId/decisions` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3105` |
| 95 | GET | `/api/companies/:companyId/tools/trust-rules` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3113` |
| 96 | GET | `/api/companies/:companyId/tools/policies` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3120` |
| 97 | POST | `/api/companies/:companyId/tools/policies/reorder` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3129` |
| 98 | POST | `/api/companies/:companyId/tools/policies` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3147` |
| 99 | POST | `/api/companies/:companyId/tools/policies/:policyId/duplicate` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3166` |
| 100 | PATCH | `/api/companies/:companyId/tools/policies/:policyId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3196` |
| 101 | DELETE | `/api/companies/:companyId/tools/policies/:policyId` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3220` |
| 102 | POST | `/api/companies/:companyId/tools/action-requests/:actionRequestId/trust-rule` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3239` |
| 103 | POST | `/api/companies/:companyId/tools/trust-rules/:policyId/revoke` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3268` |
| 104 | GET | `/api/companies/:companyId/tools/stdio-templates` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3288` |
| 105 | POST | `/api/companies/:companyId/tools/stdio-templates` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3294` |
| 106 | POST | `/api/companies/:companyId/tools/stdio-templates/:templateId/disable` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3316` |
| 107 | POST | `/api/companies/:companyId/tools/mcp/import-json` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3336` |
| 108 | POST | `/api/companies/:companyId/tools/policy/test` | ABSENT-DEFERRED | TOOLACCESS-OAUTH-AS: tool-access OAuth authorization-server substrate absent (client registration, grants, consent); CRUD subset gated on AS substrate decision | `server/src/routes/tool-access.ts:3353` |

### `tool-gateway.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/mcp/gateways/:gatewayPublicId` | ABSENT-DEFERRED | GATEWAY-PROTOCOL: MCP gateway protocol HTTP endpoint substrate absent (Rust gateway-lite is MCP-tool-side only) | `server/src/routes/tool-gateway.ts:272` |
| 2 | POST | `/mcp/gateways/:gatewayPublicId` | ABSENT-DEFERRED | GATEWAY-PROTOCOL: MCP gateway protocol HTTP endpoint substrate absent (Rust gateway-lite is MCP-tool-side only) | `server/src/routes/tool-gateway.ts:275` |
| 3 | GET | `/api/companies/:companyId/tools/gateways` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:409` |
| 4 | POST | `/api/companies/:companyId/tools/gateways` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:418` |
| 5 | PATCH | `/api/tool-gateway/gateways/:gatewayId` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:447` |
| 6 | POST | `/api/tool-gateway/gateways/:gatewayId/tokens` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:468` |
| 7 | POST | `/api/tool-gateway/gateway-tokens/:tokenId/reveal` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:516` |
| 8 | POST | `/api/tool-gateway/gateway-tokens/:tokenId/revoke` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:537` |
| 9 | GET | `/api/tool-gateway/gateways/:gatewayId/mcp` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:552` |
| 10 | POST | `/api/tool-gateway/gateways/:gatewayId/mcp` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:556` |
| 11 | POST | `/api/tool-gateway/sessions` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:560` |
| 12 | POST | `/api/tool-gateway/sessions/:sessionId/revoke` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:617` |
| 13 | GET | `/api/tool-gateway/tools` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:654` |
| 14 | POST | `/api/tool-gateway/tools/call` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:668` |
| 15 | POST | `/api/tool-gateway/action-requests/:id/approve` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:704` |
| 16 | POST | `/api/tool-gateway/action-requests/:id/decline` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:731` |
| 17 | GET | `/api/tool-gateway/runtime-slots` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:758` |
| 18 | POST | `/api/tool-gateway/runtime-slots/:slotId/stop` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:776` |
| 19 | POST | `/api/tool-gateway/runtime-slots/:slotId/restart` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:804` |
| 20 | GET | `/api/tool-gateway/audit` | ABSENT-FEASIBLE | slice tool-gateway | `server/src/routes/tool-gateway.ts:832` |

### `user-profiles.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/users/:userSlug/profile` | ABSENT-FEASIBLE | slice user-profiles | `server/src/routes/user-profiles.ts:328` |

### `voice-sessions.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/voice-callbacks/:endpointId` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:38` |
| 2 | PUT | `/api/companies/:companyId/voice-callbacks/:endpointId` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:43` |
| 3 | GET | `/api/companies/:companyId/voice-phone/:endpointId` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:50` |
| 4 | PUT | `/api/companies/:companyId/voice-phone/:endpointId` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:51` |
| 5 | GET | `/api/companies/:companyId/voice-phone/:endpointId/incoming` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:52` |
| 6 | GET | `/api/companies/:companyId/voice-phone/:endpointId/history` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:53` |
| 7 | POST | `/api/companies/:companyId/voice-phone/:endpointId/incoming/:callId` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:54` |
| 8 | GET | `/api/companies/:companyId/voice-history/:endpointId` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:60` |
| 9 | GET | `/api/companies/:companyId/voice-sessions/:sessionId/report` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:65` |
| 10 | POST | `/api/companies/:companyId/voice-sessions` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:68` |
| 11 | GET | `/api/companies/:companyId/voice-sessions/:sessionId` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:76` |
| 12 | POST | `/api/companies/:companyId/voice-sessions/:sessionId/end` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:79` |
| 13 | GET | `/api/companies/:companyId/voice-sessions/:sessionId/notification` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:82` |
| 14 | POST | `/api/voice-webhooks/:publicId/events` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:94` |
| 15 | POST | `/api/voice-webhooks/:publicId/tools` | ABSENT-FEASIBLE | slice voice-sessions | `server/src/routes/voice-sessions.ts:106` |

### `workflows.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/companies/:companyId/workflows` | ABSENT-FEASIBLE | slice workflows | `server/src/routes/workflows.ts:14` |
| 2 | POST | `/api/companies/:companyId/workflows` | ABSENT-FEASIBLE | slice workflows | `server/src/routes/workflows.ts:20` |
| 3 | ALL | `/api/workflows/:id` | ABSENT-FEASIBLE | slice workflows | `server/src/routes/workflows.ts:27` |
| 4 | GET | `/api/workflows/:id` | ABSENT-FEASIBLE | slice workflows | `server/src/routes/workflows.ts:36` |
| 5 | PATCH | `/api/workflows/:id` | ABSENT-FEASIBLE | slice workflows | `server/src/routes/workflows.ts:41` |

### `workload-identity.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/oidc/companies/:companyId/.well-known/openid-configuration` | ABSENT-DEFERRED | WORKLOAD-OIDC: public OIDC discovery/JWKS for workload identity; no OIDC issuer substrate on Rust side | `server/src/routes/workload-identity.ts:23` |
| 2 | GET | `/oidc/companies/:companyId/jwks.json` | ABSENT-DEFERRED | WORKLOAD-OIDC: public OIDC discovery/JWKS for workload identity; no OIDC issuer substrate on Rust side | `server/src/routes/workload-identity.ts:31` |
| 3 | GET | `/api/companies/:companyId/workload-identity` | ABSENT-FEASIBLE | slice workload-identity | `server/src/routes/workload-identity.ts:48` |
| 4 | POST | `/api/companies/:companyId/workload-identity/rotation` | ABSENT-FEASIBLE | slice workload-identity | `server/src/routes/workload-identity.ts:54` |

### `workspace-preferences.ts`

| # | Method | Full path | Class | Slice / reason | Evidence |
|---|---|---|---|---|---|
| 1 | GET | `/api/workspace-preferences/me` | PRESENT | ROUTE_CATALOG match | `server/src/routes/workspace-preferences.ts:20` |
| 2 | PUT | `/api/companies/:companyId/workspace-preferences/me` | PRESENT | ROUTE_CATALOG match | `server/src/routes/workspace-preferences.ts:23` |

## 9. Reproduction

```bash
grep -rEho 'router\.(get|post|put|patch|delete|all|head)[[:space:]]*\(' \
  /home/michel/projects/paperclip/server/src/routes/*.ts --exclude='*.test.ts' | wc -l   # 1222
grep -c '"/api/' crates/paperclip-server/src/lib.rs   # catalog cross-check (see section 1)
```

Extractor + classifier logic (loop expansions, const resolutions, mount map, class rules)
was executed for this audit against the bodies cited per row; rerunning the counting
command above plus the section 1 expansion rules reproduces 1282 / 169 / 225.

Coordinator notes for Phase 11 intake (not new decisions): (a) add the 2 missing
ROUTE_CATALOG rows for teams installed/preview (routes_catalog.rs:52-59) or program will
keep under-reporting OpenAPI; (b) feasible top slices by count are
chat-channels-management-core (58), access instance-admin (40), responsibilities-widening (35),
secrets-widening (34), issues-long-tail (29) — each still needs its own contract slice;
(c) no cloud route is counted as feasible anywhere in this inventory.

### 10. Phase 12 addendum (2026-12-09-phase12-contract)

| Slice id | Routes | Phase-12 classification |
|---|---|---|
| chat-channels-management-core | 10 of 58 | PRESENT (management subset + Slack/GitHub ingress); publications DIVERGENT-BOUNDED (422 loud); 48 ABSENT-FEASIBLE unchanged |
| access | 26 of 40 | PRESENT Tier A, DIVERGENT-BOUNDED gates (scoped authz); 14 ABSENT-FEASIBLE unchanged (Tier B/C) |
| secrets-widening | 5 surface changes | DIVERGENT-BOUNDED (PATCH split, company-gate catalog); remainder ABSENT-FEASIBLE unchanged |
| issues-long-tail | 0 of 29 | unchanged ABSENT-FEASIBLE (deferred loud this phase) |
| cases-documents-labels-handoffs (annotations) | 7 | PRESENT |
| import-apply-core (wave 2) | projects in preview/apply | DIVERGENT-BOUNDED (import-only; export deferred) |
| skills-crud-widening / skills-files | 4 writes | PRESENT subset; remainder ABSENT-FEASIBLE unchanged |
| decisions effects | assign_issue | DIVERGENT-BOUNDED (board-only authority, D12-4); 3 types deferred loud |

### 10. Phase 13 addendum (2026-12-09-phase13-contract)

| Slice id | Routes | Phase-13 classification |
|---|---|---|
| secrets-widening (providers, T1) | 12 | PRESENT descriptors/configs CRUD+health DIVERGENT-BOUNDED (company-prefixed ids, aws configured=false honest-for-Rust ADJ-5); discovery-preview + remote-import×2 REGISTERED 422 loud deferred |
| secrets-widening (definitions+me, T2) | 10 | PRESENT definitions+coverage+me/user-secrets DIVERGENT-BOUNDED (store membership-role gate, board_user_id owner with nil-key 401); declarations mediation ABSENT-FEASIBLE unchanged |
| secrets-widening (remainder) | 12 of 34 | ABSENT-FEASIBLE unchanged (proposals 6, agent-me 2, access-events 1, +3) |
| issues-long-tail (T3 waves A+B+C) | 13 of 29 | PRESENT diagnostics/activity/runs/context-usage/recent (DIVERGENT-BOUNDED: identity filter, no finalize barrier, no conversation branch), presence (0040), verdicts; resolve-from-comment + heartbeat audit pair ABSENT-FEASIBLE deferred loud (ADJ-2); remainder 16 ABSENT-FEASIBLE unchanged |
| access (Tier B cheap, T4) | 7 added (33 of 40 incl. Tier A) | PRESENT onboarding×2 (path-only) + cli-auth×4 + /cli-auth/me (0041) DIVERGENT-BOUNDED (agent_key 422, lockedProfile/scopes narrowing deferred); logo/test-resolution/invite-skills ABSENT-FEASIBLE unchanged; OAuth-AS ABSENT-FEASIBLE unchanged |
| chat-channels-management-core (T5) | 0 new (10 of 58) | PRESENT unchanged; mention gate fail-closed + limiter eviction DIVERGENT-BOUNDED hardening (ADJ-3/ADJ-4); publications/other×4/48 mgmt ABSENT-FEASIBLE unchanged |
| decisions effects (T5) | resolve_blocker | PRESENT DIVERGENT-BOUNDED (board-only authority carry D12-4); create_issue/cancel_issue_tree deferred loud unchanged |

### 11. Phase 14 addendum (2026-12-09-phase14-contract)

| Slice id | Routes | Phase-14 classification |
|---|---|---|
| issues-long-tail — verdict-create reachability (U1) | 0 new (existing `POST /api/issues/{id}/interactions`) | PRESENT verdicts create DIVERGENT-BOUNDED (shape-only target, `qualityReview` loud 422, payload-level stale flip only, no current-revision check); seeded Phase-13 submit suite unchanged |
| decisions effects — create_issue (U2) | 0 new (existing decide/execute path) | PRESENT DIVERGENT-BOUNDED (board-only authority carry D12-4/D13-8, multi-ref strict, claim-once idempotency, priority Medium inference); cancel_issue_tree deferred loud unchanged |
| company skills — DELETE (U3) | 0 new (existing catalogued DELETE, was deferred-404) | PRESENT DIVERGENT-BOUNDED (board-only gate, bounded fail-closed protected guard, 422 message-embedded names, no FS quarantine/advisory lock); rename/import-install/policy gate ABSENT-FEASIBLE deferred loud unchanged |

### 12. Phase 15 addendum (2026-12-09-phase15-contract)

| Slice id | Routes | Phase-15 classification |
|---|---|---|
| company skills — DELETE wiring (W1) | 0 new (existing catalogued DELETE, was deferred-404) | PRESENT DIVERGENT-BOUNDED (board-only gate, bounded fail-closed protected guard with in-tx protected+usage recheck under U14-2, 422 message-embedded names, no advisory lock/BEGIN IMMEDIATE, warn-only activity log); rename/import-install/policy gate ABSENT-FEASIBLE deferred loud unchanged |
| decisions effects — cancel_issue_tree (W2) | 0 new (existing decide/execute path) | PRESENT DIVERGENT-BOUNDED (signed BFS descendant scope at create, strict tree-change skip, CORE-lite origin deny over all referenced, claim-once replay, single target comment; interaction asserts and create-time descendant authz deferred loud); D13-8 remainder deferred loud unchanged |

### 13. Phase 16 addendum (2026-12-09-phase16-contract)

| Slice id | Routes | Phase-16 classification |
|---|---|---|
| decisions effects — origin halves completion (X1) | 0 new (existing create/decide/execute path) | PRESENT DIVERGENT-BOUNDED (W15-2 positive-assignment predicate at create 403 + in-tx deny over comment/status/resolve_blocker/assign-origin, resolve remove-ids included with foreign no-op leniency, no board-origin exemption; assign both-fail reports userReason only; create_issue origin half remains not-other predicate); scoped-grant evaluation + interaction asserts deferred loud unchanged |
| secrets-widening (remainder) — access-events + agent-me (X2) | 3 new (GET /api/secrets/{id}/access-events; GET /api/agents/me/secrets; POST /api/agents/me/secrets/{key}/value) | PRESENT DIVERGENT-BOUNDED (0042 secret_access_events, best-effort record funnel at resolve/reveal/plugin/routine/agent-me decrypt sites, chat-ingress excluded, touch column kept; agent-me reduced core: run-token + running-run recheck + direct/manifest bindings, no secrets:read decide, no redaction registry, env-resolve/manifest writer deferred loud); proposals + declarations mediation ABSENT-FEASIBLE deferred loud unchanged |

### 14. Phase 17 addendum (2026-12-09-phase17-contract)

| Slice id | Routes | Phase-17 classification |
|---|---|---|
| decisions effects — create_issue origin alignment (Y1) | 0 new (existing create/decide/execute path) | PRESENT DIVERGENT-BOUNDED (X16-8 closed: create_issue joins the W15-2 positive-assignment predicate at create 403 + in-tx deny over target/effective-parent/blockers, existence before origin before strict; all six effect types now positive; assign both-fail reports userReason only (X16-9 carried)); scoped-grant evaluation + interaction asserts deferred loud unchanged |
| secrets-widening (remainder) — proposals (Y2) | 6 new (POST+GET /api/agents/me/secret-proposals; DELETE /api/agents/me/secret-proposals/{id}; GET /api/companies/{cid}/secret-proposals; POST .../{id}/approve; POST .../{id}/reject) | PRESENT DIVERGENT-BOUNDED (0043 company_secret_proposals, run-bound agent create/list/withdraw + quota, board list/approve/reject with definition-admin for secret-kind, lazy expiry sweep, adapterConfig secret_ref + binding row on binding approval; no secrets:propose/agent_config:update decide, no redaction registry, interaction card/notifications/delivery-work/user-scope/providerConfigId deferred loud 422); declarations mediation ABSENT-FEASIBLE deferred loud unchanged |

### 15. Phase 18 addendum (2026-12-09-phase18-contract)

| Slice id | Routes | Phase-18 classification |
|---|---|---|
| issues-long-tail — substrate columns (Z1) | 0 new (existing create/child/comment/recent-comments paths widened) | PRESENT DIVERGENT-BOUNDED (0044 issues.source_trust + conversation identity/session columns + unique identity index, HTTP-create issue stamp via prealloc id + resolver (denied 403, board null, client stamp ignored, PATCH no-restamp), comment author_type stamp + backfill, on_behalf_of_user_id FK-less deviation, governance '{}' substrate, widened Issue/comment projections + upstream human_only predicate, recent-comments conversation branch live-but-untaken (no creator); resolve-from-comment ABSENT-FEASIBLE deferred loud 404 (blockers: conversation writers, review-policy/restriction producer, run-write revocation, atomic claim tx); identity/channel CHECKs + derived-author/fast-response columns deferred loud) |
| company portability — import goals wave (Z2) | 0 new (existing imports/preview + imports/apply widened) | PRESENT DIVERGENT-BOUNDED (Rust-invented goals[] manifest extension — upstream has no goals portability: optional slug derived slugify(title), goal->projectSlugs (+singular alias, deduped), level/status defaults task/planned; include.goals legalized import / deferred loud 422 export (manifest unchanged, no goals key); agent-safe preview goalPlans (create/skip/rename Title 2, nameOverrides) + single-tx apply (goals create incl description/status, project_goals links ON CONFLICT DO NOTHING + legacy projects.goal_id first-link set-if-NULL, parent second pass, manifest-slug-first resolution so renamed projects link correctly, warn-and-continue unknown refs); replace/update absent) |

### 16. Phase 19 addendum (2026-12-09-phase19-contract)

| Slice id | Routes | Phase-19 classification |
|---|---|---|
| db-store hardening — SELECT* explicit lists (A1) | 0 new (db-internal; no route change) | PRESENT (164 SELECT* sites in paperclip-db replaced with pinned full final-schema lists — 37 MUST-FIX on ALTERed/rebuilt tables incl. companies/issues/secrets/skills/annotations + 127-site sweep; by-name readers unchanged, rest of each query byte-identical; deterministic 0043→0044 upgrade harness + 50× flaky-repeat protocol green; server routes_cases.rs:350 SELECT* ABSENT-FEASIBLE deferred loud (db-only pin)) |
| company portability — import issues wave (A2) | 0 new (existing imports/preview + imports/apply widened) | PRESENT DIVERGENT-BOUNDED (bounded direct-read manifest.issues[]; include.issues legalized import / deferred loud 422 export unchanged; preview issuePlans unconditional create (slug/plannedTitle/reason, nameOverrides after loop) + agent_safe policy errors; single-tx apply agents→projects→goals→issues→reportsTo (project/workspace/assignee resolution imported-first, goal derivation project-goal??earliest, create_issue_in_tx + post-create status/billing/timestamp UPDATE, in-tx comments with author derivation + presentation/metadata verbatim, parent + blockedBy batch second passes, manifest identifier ignored); recurring ABORT loud 422; labels/documents/workProducts/attachments/monitor deferred loud warnings; TASK.md package parser deferred) |

### 17. Phase 20 addendum (2026-12-09-phase20-contract)

| Slice id | Routes | Phase-20 classification |
|---|---|---|
| db-store hardening — server SELECT* closure (B1) | 0 new (route-internal query; no route change) | PRESENT (routes_cases.rs:350 SELECT * replaced with pinned 8-col explicit list from 0025 DDL — id,company_id,case_id,issue_id,role,created_by_run_id,created_at,updated_at; WHERE/ORDER/binds and by-name reader byte-identical; workspace SELECT * grep ZERO discharging A19-2; coordinator ruling B20-D extends closure to the 8 dotted-star SELECT x.* sites in paperclip-db (approvals/issues/budget_incidents×2/execution_workspaces/decisions/cases/labels) expanded to qualified explicit lists — workspace star grep (both forms) = 0) |
| company skills — rename (B2) | 1 new (POST /api/companies/{cid}/skills/{skillId}/rename) | PRESENT DIVERGENT-BOUNDED (board-only gate vs upstream skills.edit policy evaluate not wired; DB-managed analogue of upstream managed branch: single-tx name/slug/key update with in-tx slug/key collision 409, frontmatter name rewrite in markdown column + version disposition per coordinator amendment B20-A (identical content reuses current version; changed content appends revision max+1 and flips current_version_id; NULL/dangling-current mints rev1 — upstream managed 422 not carried), expectedVersionId OCC (null skips — recorded divergence), agent desiredSkills rewrites preserving versionId with reassignments result + company.skill_renamed activity (touch-only matcher rewrites; upstream normalize-all writer shape divergence loud per B20-B); upstream file branch N/A loud — no sourceType/sourceLocator substrate, refusal pinned verbatim; structured collision detail divergence loud; import-install/policy gate ABSENT-FEASIBLE unchanged) |

### 18. Phase 21 addendum (2026-12-09-phase21-contract)

| Slice id | Routes | Phase-21 classification |
|---|---|---|
| secrets-widening (remainder) — declarations mediation (C1) | 0 new (existing binding-proposal create/approve widened) | PRESENT DIVERGENT-BOUNDED (0045 user_secret_declarations TEXT mirror + store sync/get/find ops + widened apply_secret_binding_approval user branch per §12 B21-1 — definition-active Conflict 409 verbatim, verbatim user_secret_ref adapter value, in-tx declaration upsert, NO company binding row; serialized begins (BEGIN IMMEDIATE/advisory); mediation at the two former DEFER sites — proposer-keyed declaration fallback at create (B21-2; undeclared/wrong-owner/NULL-link → uniform 404 "Source secret binding not found", DEFER const retired per B21-3), approve via store gates; direct-secretId arm unchanged 404 (B21-5); heartbeat runtime guard + route declaration-sync writers ABSENT-FEASIBLE deferred loud (sync op store-seeded only, B21-7)) |
| chat publications (V2) / skills import-install (V3) — C2 none | 0 new | ABSENT-FEASIBLE deferred loud unchanged (C2=NONE ratified B21-6: V2 staging-ledger publications pinned feasible with migration 0046 + 4 routes next phase; V3 skills legacy import feasible with source-columns migration queued; neither invented into Phase 21) |

### 19. Phase 22 addendum (2026-12-09-phase22-contract)

| Slice id | Routes | Phase-22 classification |
|---|---|---|
| chat-channels-management-core — publications staging ledger (D1) | 3 new (POST /api/chat-endpoints/{id}/publications/{publicationId}/replay; POST /api/chat-endpoints/{id}/publications/{publicationId}/resolve; GET /api/chat-endpoints/{id}/conversations/{conversationId}/publications/{publicationId}/status) + create widened (existing catalogued POST .../conversations/{conversationId}/publications) | PRESENT DIVERGENT-BOUNDED (0046 chat_publications TEXT mirror + create/get/batch store ops + atomic board-arm staging op (gap-fix); create stages pending rows — comment arm key explicit:{commentId}:{endpointId} + board arm key explicit-board:{endpointId}:{conversationId}:{clientKey} with comment creation, idempotent head return, upstream batch-head/counter rules verbatim, staged payload projected (gap-fix, upstream parity); LIVE DISPATCH ABSENT-FEASIBLE deferred loud — rows never worker-claimed, redacted_error carries `outbound dispatch is deferred loud in the bounded core; publication is staged pending and no message was sent`, replay-on-pending/resolve-on-pending upstream 409 guards verbatim, no published state producible; attachments/fileTransfer refused loud pre-write, transport splitting + composite FKs divergent loud) |
| secrets-widening (remainder) — heartbeat runtime guard (D2 none) | 0 new | ABSENT-FEASIBLE deferred loud unchanged (D2=NONE by sequencing per §13 V-diff correction: V2 pinned a bounded no-migration agent-env guard slice on landed 0045 primitives; deferred to pair with route sync writers — own contract; agents company-scope-only + board own-user-scope postures byte-unchanged, route declaration-sync writers still deferred per B21-7) |

### 20. Phase 23 addendum (2026-12-09-phase23-contract)

| Slice id | Routes | Phase-23 classification |
|---|---|---|
| chat-channels-management-core — foundation (E1) | 8 new ops on 7 paths (GET+PUT /api/chat-endpoints/{id}/resources; GET /api/chat-endpoints/{id}/principals; POST /api/chat-endpoints/{id}/principals/{principalId}/link-intent; DELETE /api/chat-endpoints/{id}/principals/{principalId}/link; POST /api/chat-identity-links/confirm; POST /api/chat-identity-links/request-access; GET /api/chat-identity-links/preview) | PRESENT DIVERGENT-BOUNDED (0047 chat_endpoint_resources/chat_external_principals/chat_identity_links TEXT mirrors + deliveries.principal_id; resource list excludes direct_message, PUT netting with foreign-id 422 + unavailable-enable 409 verbatim; principals upserted at ingress on (company,provider,account??unknown,external_id) + delivery stamped; link-intent sha256-hex token TTL 300..86400 default 1800, confirm/preview membership-gated with upstream error strings, confirm different-user cross-endpoint conflict enforced at route+CAS (gap-fix); LINKS NOT CONSULTED AT INGRESS deferred loud — comments stay low-trust guest-authored, no link read on ingress path; Slack chat_actions effects ABSENT (lastConnectAt null, selfService false, request-access registered 403 loud), resource reconciliation + defaults normalization + provider-enabled gate ABSENT-FEASIBLE deferred loud) |
| secrets-widening (remainder) — heartbeat guard (E2) | 0 new | PRESENT DIVERGENT-BOUNDED (agent.env user_secret_ref resolution in run_once on 0045 declarations: definition-active + responsible + declaration tuple + owner value + latest-only decrypt, upstream failure strings/codes verbatim, optional-omits vs required-fails-run, one access event per attempt with widened error_code set incl. definition_inactive/binding_invalid; route declaration-sync writers ABSENT-FEASIBLE deferred loud — sync op still test-seeded only (B21-7 stands), company secret_ref/plain env objects + resolve-by-name/agent-me postures unchanged) |
| skills legacy import — slot deferred | 0 new | ABSENT-FEASIBLE deferred loud unchanged (migration slot 0047 follows E1; skills legacy stays Phase 24 candidate 0048 behind owner SSRF decision for the URL arm) |

### 21. Phase 24 addendum (2026-12-09-phase24-contract)

| Slice id | Routes | Phase-24 classification |
|---|---|---|
| secrets-widening (remainder) — declaration sync writers (W1) | 0 new (rides agent create/update) | PRESENT DIVERGENT-BOUNDED (collectUserSecretRefs parity: env-record + top-level sites, definitionKey resolved company-scoped pre-commit with composed upstream 404 verbatim, inactive definitions sync ungated; replace-all sync post-commit — create sync-fail terminates agent, update sync-fail fails request leaving declarations unchanged (E24-2 amended, no shared-tx atomicity); connection-credential arm ABSENT-FEASIBLE deferred loud (no tool_connections substrate, E24-8); plain secret_ref twin sync ABSENT-FEASIBLE deferred loud, no store op (E24-1); B21-7 discharged for agent arm) |
| skills-import-install — legacy substrate (S1) | 1 new op on 1 path (POST /api/companies/{companyId}/skills/import, local_path arm via {source} body) | PRESENT DIVERGENT-BOUNDED (0048 source_type/source_locator/source_metadata_json columns + import_legacy_company_skill upsert on (company,key) + projection widen; local arm derives slug/key from SKILL.md frontmatter with upstream derivation + missing-path/no-SKILL.md/reserved-key 422s verbatim, dot-segment path.resolve parity; board-only gate stands in for skills.import policy (E24-4); URL/GitHub/skills.sh arms loud 422 deferred pending owner SSRF decision, never fetch; local boundary gate omitted bounded (E24-9) named hardening item; install-catalog/browse-project/scan-projects/install-update ABSENT-FEASIBLE deferred loud unchanged) |

### 22. Phase 25 addendum (2026-12-09-phase25-contract)

| Slice id | Routes | Phase-25 classification |
|---|---|---|
| skills-import-install — boundary gate (G1) | 0 new (inside import local arm) | PRESENT DIVERGENT-BOUNDED (assertLocalImportSourceAllowed shipped halves: realpath availability 422 + __packages__ cache exclusion 422 incl. ancestor denial + approved roots = managed skills root + project workspace cwds + per-project managed folders, bespoke bodies with upstream strings/codes/remediation verbatim, component-wise containment; new read op list_project_workspace_roots; provenance half (accessSourceId restricted-skill scan) ABSENT-FEASIBLE deferred loud — no substrate, recorded in-code with upstream refs company-skills.ts:3068-3086 + skill-access.ts:43-53 (E25-2)) |
| secrets-widening (remainder) — plain twin (G2) | 0 new (rides agent create/update) | PRESENT DIVERGENT-BOUNDED (collectSecretRefs parity + sync_secret_refs_for_target replace-all/prefix tx on 0026 company_secret_bindings, in-tx secret asserts + upstream defaults verbatim, route pre-write validation: access-alias shape + credential-shaped alias + exact 6-entry class-3 allowlist + existence/scope 404/422s; sync order plain→user under E24-2 amended atomicity (partial-write mixed-generation on second-sync failure carried loud, E25-11); G2 wire drops details.code divergent-bounded (E25-9); systemPurpose 403 omitted-vacuous (E25-8); S7 exemption GUID-gated (E25-10); E24-1 discharged) |

### 23. Phase 26 addendum (2026-12-09-phase26-contract)

| Slice id | Routes | Phase-26 classification |
|---|---|---|
| cross-cutting — log redaction sweep (L1) | 0 new | PRESENT DIVERGENT-BOUNDED (request_log_uri drops {token, code} query pairs — percent-decoded-key match — on all paths, non-secret pairs byte-verbatim; identity-preview + live-events keep stricter path-only form; path-segment secrets deferred loud query-only scope; Phase-23 token-log carry discharged) |
| chat-channels-management-core — lifecycle (C1) | 2 new ops on 2 paths (POST /api/chat-endpoints/{id}/finish; GET /api/chat-endpoints/{id}/test-status) | PRESENT DIVERGENT-BOUNDED (0049 test_started_at + earliest_qualifying_chat_delivery_at read op; finish gates/write verbatim within E26-6 dropped divergences — lease/CAS/GitHub checks/re-lock/tool_connections/notifications/setup log absent recorded; test-status deliveries-only, chatActions term dropped recorded; POST test ABSENT-FEASIBLE deferred loud (published-join unreachable), GET activity ABSENT-FEASIBLE deferred loud (6/8 sources absent), actions/resolve + deliveries replay + provider-work retry + photon/inspect + slack test-message + oauth callbacks + agentmail/public webhooks ABSENT-FEASIBLE deferred loud unchanged) |

### 24. Phase 27 addendum (2026-12-09-phase27-contract)

| Slice id | Routes | Phase-27 classification |
|---|---|---|
| cross-cutting — path-segment log redaction (L2) | 0 new | PRESENT DIVERGENT-BOUNDED (request_log_uri drops secret segments on exactly 6 templates: board-claim{,/claim}, invites{,/accept,/onboarding,/onboarding.txt}; method-blind exact-template match, query redaction composes; non-canonical/deeper/advertised-unregistered shapes verbatim deferred loud (E27-1)) |
| skills-import-install — provenance (P1) | 0 new (inside import gate) | PRESENT DIVERGENT-BOUNDED (0050 access_source_id + company_skill_sources/project_skill_sources + 2 read ops + accessSourceId projection; gate provenance scan: 3 protected roots (__versions__, __runtime__, locator for local_path/catalog), both-direction overlap, assert-first surfaces 404 Skill not found (invisible) / 422 provenance verbatim (visible, board bound = company-scope); decideReads project visibility + access_source_id producers ABSENT-FEASIBLE deferred loud (E27-2/E27-3); E25-2 discharged for gate+substrate) |

### 25. Phase 28 addendum (2026-12-09-phase28-contract)

| Slice id | Routes | Phase-28 classification |
|---|---|---|
| skills-import-install — provenance consumers (P2) | 0 new | PRESENT DIVERGENT-BOUNDED (fork inherits access_source_id verbatim copy-through; public_link 403 guards shipped on PATCH + fork only — create-side guard no Rust correspondence recorded loud; import metadata.accessSourceId carry via COALESCE upsert; retain re-scope/clone + 409 CAS + producers + decideReads ABSENT-FEASIBLE deferred loud (E28-5/E28-6/E28-7)) |
| secrets-widening (remainder) — compensation (T1) | 0 new | PRESENT DIVERGENT-BOUNDED (create sync-fail: terminate then purge BOTH plain+user sets, every step attempted, chain-fail ⇒ loud 500; patch: pre-write dual snapshot (new list_agent_user_secret_declarations read), restore-both only on second-sync failure, agent keeps new config; convergence not atomicity — upstream atomic via caller tx (E28-10), shared-tx ABSENT-FEASIBLE deferred loud; hire-approval path untouched recorded) |

### 26. Phase 29 addendum (2026-12-09-phase29-contract)

| Slice id | Routes | Phase-29 classification |
|---|---|---|
| secrets-widening (remainder) — hire parity (H1) | 0 new | PRESENT DIVERGENT-BOUNDED (create-pending approval branch + portability import/teams sibling run the E28-8 compensation chain: counted terminate, purge both binding sets, original error preserved, chain failure loud 500 "agent hire compensation failed"; swallowed-terminate holes closed at both sites; decide/approve Flow B runs zero syncs, untouched recorded) |
| secrets-widening (remainder) — shared-tx create (X1) | 0 new | PRESENT DIVERGENT-BOUNDED (create_agent_with_bindings composes agent insert + plain sync + user sync in ONE tx via 3 private _on extractions, both PG lock keys fixed order; any step failure rolls back row+bindings entirely; create-path compensation invocation removed post-switch (helper kept for H1); patch path remains Phase-28 compensation ABSENT-FEASIBLE deferred loud pending executor extension; E24-2/E28-10 create-side discharged) |

### 27. Phase 30 addendum (2026-12-09-phase30-contract)

| Slice id | Routes | Phase-30 classification |
|---|---|---|
| secrets-widening (remainder) — shared-tx patch (U1) | 0 new | PRESENT DIVERGENT-BOUNDED (update_agent_with_bindings: in-tx cur-read + row update + plain sync + user sync, one tx, both PG keys fixed order; absent-adapterConfig PATCH takes plain update_agent (no empty-slice wipe); second-sync failure rolls back to old config+bindings; snapshot/restore deleted; E24-2 discharged for patch) |
| secrets-widening (remainder) — approval-in-tx (H2) | 0 new | PRESENT DIVERGENT-BOUNDED (hire approval insert + org-field update folded into composed create tx, order create→plain→user→approval→org→commit; approval/org failure rolls back all; negative-budget create now pre-tx 409 zero-residue (E30-7 pinned surface change); portability sibling EXCLUDED (import batch tx shape) — H1b compensation retained there, asymmetry recorded loud) |

### 28. Phase 31 addendum (2026-12-09-phase31-contract)

| Slice id | Routes | Phase-31 classification |
|---|---|---|
| skills-import-install — skill-sources DB subset (S2) | 4 new ops on 4 paths (GET /api/companies/{companyId}/skill-sources; GET .../skill-sources/project-repositories; POST .../skill-sources/adopt-project 202; PATCH .../skill-sources/{sourceId}/settings) | PRESENT DIVERGENT-BOUNDED (0051 widens both source tables (company 27 cols, project 15 cols + indexes; entries table + partial uniques excluded loud); adopt BINDING-ONLY per E31-5 — enqueue upsert + in-tx activity, NO source creation, NO access_source_id stamp (stamp deferred with sync worker, superseding §7 stamp wording); settings DB-arm only (connectionId/trackingRef ⇒ loud 422 pre-CAS); detail bounded port (entries/projects [], fail-closed projects-scope); branches/repositories/discover ABSENT-FEASIBLE deferred loud (network substrates); decideReads ABSENT-FEASIBLE deferred loud fail-closed) |
| secrets-widening (remainder) — portability approval-in-batch (H3) | 0 new | PRESENT DIVERGENT-BOUNDED (HireAgent approvals insert in-tx inside import_apply_atomic after reportsTo pass, before commit, via create_approval_on; approval failure rolls back whole batch, generic 500 — behavior change vs H1b recorded loud; compensate helper + wrappers + both call sites deleted; E30-8 asymmetry discharged) |

### 29. Phase 32 addendum (2026-12-09-phase32-contract)

| Slice id | Routes | Phase-32 classification |
|---|---|---|
| access Tier C — connections substrate core (K1) | 0 new | PRESENT DIVERGENT-BOUNDED (0052 minimal tool_connections (no application_id) + apply_connection_credential_bindings: in-tx company-scoped row read, credential-ref normalization + dedup last-wins, user-scope declarations (missing-definition dropped, deleted ⇒ rollback), manual company delete+insert, one tx both PG keys fixed order; store-only — connections CRUD/routes/runtime + grants arm ABSENT-FEASIBLE deferred loud, no Rust caller) |
| skills-import-install — sync worker core (S3) | 0 new | PRESENT DIVERGENT-BOUNDED (process_pending_project_skill_source_bindings: admit caps 100/20 → pinned selection (limit 10, lease-free) → verbatim reuse-or-create projects-scope source → guarded link → exact-match access_source_id stamp (E32-4c Rust divergence, no upstream sweep exists), one tx idempotent; non-GitHub rows skipped stays-pending loud; worker loop/trigger + actor authorization + decideReads ABSENT-FEASIBLE deferred loud) |

### 30. Phase 33 addendum (2026-12-09-phase33-contract)

| Slice id | Routes | Phase-33 classification |
|---|---|---|
| skills-import-install — worker trigger (W) | 0 new | PRESENT DIVERGENT-BOUNDED (process_pending hardened: projects-only stamp guard + per-binding tx isolation + skills.import actor callback over stored setup; 5s ticker, global-10 company-order budget; platform project:read/skill_config re-decide ABSENT-BLOCKED on authorization substrate; scan/publish/lease/backoff ABSENT-FEASIBLE deferred loud) |
| access Tier C — connection reads (C) | 2 new (GET list, GET one) | PRESENT DIVERGENT-BOUNDED (bounded 6-key projection over 0052, board-only gates; CRUD/grants/writes/platform-capability ABSENT-FEASIBLE deferred loud — parent substrates absent) |

### 31. Phase 34 addendum (2026-12-09-phase34-contract)

| Slice id | Routes | Phase-34 classification |
|---|---|---|
| access Tier C — authorization substrate (A) | 0 new | PRESENT DIVERGENT-BOUNDED (pure sync decide() for project:read + skill_config:update over DB-preloaded inputs; board arms + protected tri-state + responsible intersection + privacy overlay; migration 0053 project_access_members; authorizing-user intersection + keyScope/low-trust arms ABSENT-BLOCKED on Actor extensions; decideReads consumers ABSENT-FEASIBLE deferred) |
| skills-import-install — worker platform arm (W) | 0 new | PRESENT DIVERGENT-BOUNDED (stored-setup re-decide project:read fatal + skill_config:update fatal-except-tolerated, verbatim messages, E33-6 discharged for ordinary revocation; instance-admin non-member residual D-W2 accepted loud; 403-deactivation ABSENT-FEASIBLE) |
| skills-import-install — adopt gate (AD) | 0 new | PRESENT DIVERGENT-BOUNDED (pre-tx project:read decide with masked 404 + in-tx callback arm; skills.import policy evaluate at adopt ABSENT-FEASIBLE deferred loud per E34-19) |

### 32. Phase 35 addendum (2026-12-09-phase35-contract)

| Slice id | Routes | Phase-35 classification |
|---|---|---|
| skills-import-install — decideReads visibility consumers (V) | 0 new | PRESENT DIVERGENT-BOUNDED (decide_reads batch wrapper + skill_access service wired into skills list/resolve/detail/categories/provenance, sources list/settings, project-repositories, activity skill/source arms; company-scope unconditional, projects-scope iff any bound project passes project:read; enforce-only, no shadow/off, no projectDiscoveryCandidateIds) |
| skills-import-install — fork retain producer (P) | 0 new | PRESENT DIVERGENT-BOUNDED (fork of live projects-scope skill mints removed/disabled clone + inactive ready snapshot bindings, binds clone id; manual create + importFromUrl ABSENT-BLOCKED on scan/publish/entries substrate) |
| access Tier C — loader existence (L) | 0 new | PRESENT DIVERGENT-BOUNDED (principal_user_exists gate after LocalImplicit — stricter-than-upstream pinned divergence; responsible zeroing mirrors upstream snapshot) |

### 33. Phase 36 addendum (2026-12-09-phase36-contract)

| Slice id | Routes | Phase-36 classification |
|---|---|---|
| access Tier C — connection writes (CW) | 3 new ops (POST list, PATCH one, DELETE one) | PRESENT DIVERGENT-BOUNDED (0054 minimal tool_applications parent + widened connections; board-only gates; grants/bindings/runtime side-effects, removal teardown, Sheets/remote/stdio guards ABSENT-DEFERRED loud; 22-key projection vs upstream 31) |
| skills-import-install — scan/publish substrate (DL) | 0 new | DISCOVERY ONLY (inventory + sizing §10; Phase-37 chunking DL-A..DL-D recommended; no code) |

### 34. Phase 37 addendum (2026-12-09-phase37-contract)

| Slice id | Routes | Phase-37 classification |
|---|---|---|
| skills-import-install — scan core (DL-A/SCAN) | 0 new | PRESENT DIVERGENT-BOUNDED (GitHubRead/GitSkillSnapshot traits + pure scan core + inspect + classify + limiter pure port in services/skill_scan.rs, fake-tested zero-network; byte-order roots vs localeCompare recorded, frontmatter scalar-subset recorded, no provider/limiter wiring — DL-D) |
| skills-import-install — entries schema (DL-A/SCHEMA) | 0 new | PRESENT DIVERGENT-BOUNDED (0055 entries table + 5 versions cols plain-TEXT no-FK + source partial uniques; entries ops + package stamp; publish tx ABSENT-FEASIBLE DL-B) |

### 35. Phase 38 addendum (2026-12-09-phase38-contract)

| Slice id | Routes | Phase-38 classification |
|---|---|---|
| skills-import-install — publish tx (DL-B/PUB) | 0 new | PRESENT DIVERGENT-BOUNDED (one-tx publish_skill_source_scan exact upstream step order; storage-disabled inline versions; pre-write caps; server selection/hash/key service; no package store/snapshots/wiring — DL-C/DL-D) |
| skills-import-install — snapshotHash (HASH) | 0 new | PRESENT DIVERGENT-BOUNDED (byte-order sha256 pinned E38-9, ICU rejected, V0-V11 golden vectors; divergence recorded, never share DB with TS) |

### 36. Phase 39 addendum (2026-12-09-phase39-contract)

| Slice id | Routes | Phase-39 classification |
|---|---|---|
| skills-import-install — manual create (DL-C/MC) | 1 new op (POST existing path) | PRESENT DIVERGENT-BOUNDED (strict allowlist + wire-hash ban 422 vs upstream strip; caps InvalidData -> 422; publish actor from auth; plain scan, no package fallback; reader slot deferred loud until DL-D) |
| skills-import-install — importFromUrl managed arm (DL-C/IU) | 0 new (arm on existing import route) | PRESENT DIVERGENT-BOUNDED (managed github.com URLs + bare 2-seg key-forms only; legacy skills.sh/3-seg/non-github/.md forms stay REMOTE_IMPORT_DEFERRED loud; longest-ref probe, visible-dedup+HEAD-match, union-prev; 201 {imported,warnings} rebuilt incl unchanged) |
| skills-import-install — detail entries (DL-C/ER) | 1 new path (GET /{sourceId}) | PRESENT DIVERGENT-BOUNDED (async detail_json widened at all callers, entries verbatim path-ordered source-level only; projects[] stays [] per E35-6.3; pinned 404 pair no-period/period) |

### 37. Phase 40 addendum (2026-12-09-phase40-contract)

| Slice id | Routes | Phase-40 classification |
|---|---|---|
| skills-import-install — GitHub HTTP reader (DL-D/HC) | 0 new | PRESENT DIVERGENT-BOUNDED (reqwest reader: decode-then-encode per segment + charset/dot guards zero-request, upstream status/retry mapping, deployment token-or-anonymous; connection_id/grant_id None — per-connection grant resolution deferred) |
| skills-import-install — git snapshot (DL-D/GS) | 0 new | PRESENT DIVERGENT-BOUNDED (bare init + shallow fetch + rev-parse + ls-tree + cat-file, hardened argv/env, RAII 0700 temp, caps/kill discipline; uncached v1 — upstream 10min/4 cache deferred whole) |
| skills-import-install — limiter + audit (DL-D) | 0 new | PRESENT DIVERGENT-BOUNDED (limiter wired reader-internal, sentinel keys interim — per-(company,caller) keys BLOCKED on trait channel E40-13; in-memory audit port, no upstream HTTP delegate exists; hexe subscription lanes added probe/commit-integrity/diagnostic/probe-bound fixes + entrypoint re-inspection) |

### 38. Phase 41 addendum (2026-12-09-phase41-contract)

| Slice id | Routes | Phase-41 classification |
|---|---|---|
| skills-import-install — grant resolution (DL-D follow-up) | 0 new | PRESENT DIVERGENT-BOUNDED (construction-bound company/caller channel, lazy per-candidate credential resolution + upstream probe fallthrough via gap-fix superseding interim pins; wire connectionId company-fenced 422 pre-scan; true limiter keys; B1 grants substrate + B2 per-user/per-agent policies + B3 agent run credentials BLOCKED fail-closed; E41-8 faithful status fallthrough BLOCKED on ScanError carrier) |
| skills-import-install — hexe DL-D audit harvest | 0 new | PRESENT DIVERGENT-BOUNDED (validated base URL HTTPS-except-loopback + Debug redaction, task-local permit scoping, git runner pipe/group ownership, one-pass audit scanners w/ JS parity, retry overflow hardening; lane HTTP suites sandbox-blocked, green in main tree) |

### 39. Phase 42 addendum (2026-12-09-phase42-contract)

| Slice id | Routes | Phase-42 classification |
|---|---|---|
| skills-import-install — import budgets (DL-E/B) | 0 new | PRESENT DIVERGENT-BOUNDED (0056 company_import_budgets + per-source automatic columns; charge-before-provider incl. failures, settle-on-success capped at capacity; retryAt 5m·2^min(fc,4) capped 1h + provider clamp; automatic retryAfterSeconds ignored per upstream quirk) |
| skills-import-install — source-sync worker (DL-E/W) | 0 new | PRESENT DIVERGENT-BOUNDED (lease claim -> authorize -> reserve -> scan -> publish -> guarded link/stamp for bindings and due sources; checkCommit fast path with identity/sha arms, oversized degrade guard, per-skill authorize loops, HEAD tracking preserved; global 10/sweep budget; B1 grant-pinned rows fail closed with zero provider hits; checkCommit activity logged after stamp commits) |
| skills-import-install — hexe auth audit harvest | 0 new | PRESENT DIVERGENT-BOUNDED (limiter permit before decrypt per candidate attempt incl. probes, fresh credential per attempt, permit match = limiter+company+caller, managed-import provenance stamps chosen credentials only, secret Debug redaction; connection stamp preserves an existing grant pin pairing — recorded divergence from upstream :339 unconditional stamp) |
