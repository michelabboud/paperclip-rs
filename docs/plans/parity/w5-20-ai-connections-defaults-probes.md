# W5-20 AI connections, defaults and provider probes

Governing: `docs/plans/parity/wave-5-split.md` W5-20 row (6 routes);
strong tier (credentials + outbound probes). Prereq run-identity
step 1 complete. TS sources: `server/src/routes/ai-connections.ts`
(6 in-scope route bodies :232-416; file has 17 routes, the rest are
W5-21/W5-22/deferred), `server/src/services/ai-connections.ts`
(list/setDefault/readableAccount/probeUsage/accountIdentity/
credential/save), `ai-api-key-test.ts` + `ai-api-key-failures.ts`,
`ai-connection-usage.ts`, `connection-management.ts` capability
leaves, `authorization.ts:2231-2260` decide leaf.

Scope: the 6 routes below. NOT W5-20: pools (W5-22), local login
routes (W5-21), Copilot subprocess probe execution, delivery-queue
notify, provider-limit release (frozen-absent below).

## Routes

- GET /companies/:companyId/ai-connections (list; agentId query
  validated uuid then ignored upstream)
- POST /companies/:companyId/ai-connections (api_key only)
- PUT /companies/:companyId/ai-connections/default (body grantId)
- GET .../:connectionId/usage?grantId=
- GET .../:connectionId/identity?grantId=
- GET .../:connectionId/active-runs

## Frozen decisions

- D51 Migration 0108 creates ONLY `ai_provider_defaults`
  (id, company_id FK cascade, user_id TEXT NOT NULL, provider
  CHECK in anthropic/openai/openrouter/xai/google/github,
  grant_id NULL, updated_at; UNIQUE(company,user,provider);
  composite FK (company,grant)->connection_grants — mirror TS
  names). `ai_connection_defaults` NOT created: TS service never
  reads/writes it (legacy); split-doc divergence recorded. phase13
  pin 107->108.
- D52 Defaults are per-user-per-provider (TS oracle governs over
  split doc per-company framing). No company/agent default
  fallback anywhere in W5-20.
- D53 Guard subset `ai_connection_guard` (TS managementGuard +
  decide leaf, frozen order):
  1. Actor::None -> 401 (existing extractor).
  2. Company access via existing require_company semantics
     (scoped board key / agent company mismatch -> hidden).
  3. Person = board user_id (routes_core board_user_id helper;
     local-implicit nil bypasses membership/viewer below) or
     agent responsible_user_id D1-filtered (blank/unknown/
     local-board = none).
  4. Read actions: active membership required, else 403
     "Connection management requires an active, eligible company
     membership."
  5. Configure: viewer active membership -> same 403 (guard-first;
     handler viewer strings are unreachable in TS order — builder
     verifies against connection-management-authz.ts guard and
     records any deviation). Manager = instance_admin OR
     local-implicit OR principal grant tools:manage_connections
     (builder verifies the configure permissionKey name in
     authorization.ts and the Rust grant op; no grant substrate
     match -> record + fail closed personal-only).
  6. Self-service exceptions (manager not required): POST with
     ownership personal, no allAgents, no agentIds; PUT default
     when grant subject == person (setDefault re-enforces).
  Agent actor: person rules apply via responsible (onBehalfOf);
  agentIds targeting other agents requires manager (TS decide
  agent_config:update subset — recorded divergence candidate).
- D54 GET list: service.list port (purpose='ai' rows join grants,
  metadata parse-fail rows skipped, canUseCredential filter:
  user grant subject==person, organization grant audience empty
  or person-member). Status derivation verbatim (revoked /
  expired / needs_attention incl. health+enabled+
  needsReconnect / connected), sort (id, grantId), isDefault from
  ai_provider_defaults, ownerName via members+users ("You"/
  "Account owner" fallbacks), accountLabel =
  provider_tenant.name. Per-row capability filter beyond
  canUseCredential FROZEN-ABSENT (recorded). `pools` in response =
  [] until W5-22 (recorded). canSetDefault only for board actors
  (personal+own+!routing+capability probe outcome; agent actors
  omit the field). Cache-Control: no-store. currentUserId null
  when agent person is D1-empty (connections then empty).
- D55 POST create: order = guard -> assertAiConnectionCreateAccess
  (person required 403 "A responsible user is required";
  reconnect owner 403 "Only the account owner can reconnect this
  AI connection" via grant.subject ?? connection.created_by) ->
  method!=api_key 422 "Use the existing provider sign-in flow to
  connect a subscription" -> provider validation (github:
  missing github_pat_ prefix 422 code COPILOT_AUTH_REQUIRED, then
  probe FROZEN-ABSENT 422 code copilot_environment_required with
  TS validateAiApiKey github message; routing gateway/local/
  bedrock kinds skip validation; else validateAiApiKey) -> save.
  Manager required for shared/allAgents (403 "A connection
  manager must authorize company-shared access"); agentIds each
  manager-or-self-agent (D53). save subset: membership check
  (403 "An active company member must own this connection"),
  reconnect rules verbatim messages (provider/routing/method+
  ownership immutability 422s; owner "Only the account owner can
  reconnect it"), ONE tx: tool_connection (purpose ai, config.ai
  metadata JSON, enabled, status/health active+ok) + grant
  (kind user subject=person / organization) + credential secret
  via existing user/company secret substrate with
  credentialSecretRefs [{configPath:"ai.credential",secretId}]
  (builder maps exact TS secret creation at build; membership
  lock + delivery notify + reauthorize FROZEN-ABSENT recorded).
  201 with save() return summary shape (builder reads save tail).
- D56 PUT default: viewer denied by guard (D53). grantId must
  parse uuid else 422 "Choose a personal connection". setDefault
  port verbatim: personal active grant owned by person else 403
  "Only the owner can choose their personal default"; purpose/
  active/enabled/health else 422 "Reconnect this account before
  making it your default"; metadata.routing -> 422 "Custom
  providers use an explicit connection selection on the agent.";
  upsert (company,user,provider); returns previousGrantId.
  Activity log ai_connection.default_changed ported.
  releaseProviderLimitWaits + delivery notify FROZEN-ABSENT
  (best-effort in TS; recorded). Response {ok:true}.
- D57 Usage/identity probes: readableAccount port (membership
  403 "An active company member is required"; 0 visible -> 404
  "AI connection not found"; >1 -> 422 "Choose a credential
  grant for this account check"; metadata fail -> 404).
  Unavailable short-circuit bodies verbatim per fn. credential()
  port: routing auth none -> ""; missing ref/secret 422 code
  ai_connection_credential_missing "Reconnect this AI account";
  scope mismatch 403 "Credential ownership mismatch"; user-scope
  resolve via existing user-secret resolve (responsible =
  grant subject, required) / company-scope resolve; latest-
  version re-read with <=2 retries else 422 code
  ai_connection_busy. Probe results mapped INTO body status/
  errorCode (never HTTP errors) per ai-connection-usage.ts;
  identity credential opened only for anthropic/openai
  subscription non-routing (audit ctx actor/run from route).
  Param validation 422 "Invalid connection or grant ID".
- D58 validateAiApiKey port: fixed endpoints (anthropic
  /v1/models?limit=1 + x-api-key + anthropic-version 2023-06-01;
  openai /v1/models Bearer; openrouter /api/v1/key Bearer; xai
  /v1/models Bearer; google generativelanguage /v1beta/models?
  pageSize=1 + x-goog-api-key), redirect never, 15s timeout,
  bounded 8KiB error body, classify (401/403 rejected, 402/
  billing types billing, 429 rateLimited, 5xx unavailable, else
  failed; transport timeout vs unreachable) -> 422 with
  ai-api-key-failures codes/messages verbatim. github provider
  -> copilot_environment_required (D55).
- D59 active-runs: visibility = connection row exists (purpose
  ai, company) AND id in service.list(person) else 404 "AI
  connection not found"; rows = queued/running runs whose
  context_snapshot aiConnection.connectionId == connection id,
  projected {id, agentId, agentName, status}. 422 "Invalid
  connection ID" on bad uuid.
- D60 Transport: reqwest (server crate already depends on it);
  tests inject loopback fake (TS request-param seam mirrored as
  a probe-client trait/param; builder picks the house pattern —
  SSRF-pinned client if one exists fits redirect/SSRF rules).
  NO real network in tests; prod probes hit fixed endpoints only
  (never caller-supplied URLs).
- D61 Headers: Cache-Control no-store on all GETs. Errors use
  existing ApiError shapes (403/404/422 + optional code field as
  TS unprocessable(message,{code}) renders — builder mirrors
  existing Rust code-carrying errors).
- D62 tool-catalog purpose='ai' blocks UNTOUCHED (catalog/health
  no-ops stay; W5-20 routes are a separate module).

## Steps

- S1 Migration 0108 + db store ops (ai_provider_defaults
  upsert/read/list; ai connection+grant rows join read) in db
  lib.rs + phase13 tests. Save composition (secret encryption
  is server-side in this port) lands with POST in S3 using
  existing secret/application/connection/install ops.
  Check: `--test phase13_store`.
- S2 Guard + GET list + active-runs in new
  `routes_ai_connections.rs` + router registration. Tests:
  --lib routes_ai_connections (guard matrix, list shapes,
  canSetDefault, active-runs linkage, D52/D53 pins). Check:
  lane + `--lib routes_tool_catalog` regression spot-check.
- S3 POST create + validateAiApiKey (D55/D58/D60 loopback fake:
  ok/401/429/5xx/timeout-via-fake-delay codes, redirect refusal,
  oversize body bound). Check: lane.
- S4 PUT default + usage/identity probes (D56/D57 fake-provider
  mapping incl. unavailable short-circuits + credential legs).
  Check: lane + phase13.

Close-out per landing: scoped rustfmt, clippy db+server
`--all-targets -D warnings`, commit/push, dispatch CI. Builder
reads at build time (record any surprise in Build record):
shared schemas (createAiConnectionSchema,
aiConnectionMetadataSchema), save() tail + secret creation,
ai-connection-usage.ts bodies, connection-management-authz.ts
guard/filter, supportsAiConnectionUsage table,
aiSubscriptionNeedsIsolatedLogin, Rust permission-grant +
secret-resolve + HTTP-client equivalents.

## Build record

- S1: migration 0108_ai_provider_defaults (D51: provider CHECK,
  composite grant FK, no legacy ai_connection_defaults) +
  registry + phase13 pin 108. Db ops: set_ai_provider_default
  (upsert returning previous), insert-if-absent,
  list_ai_provider_defaults, list_ai_connection_rows (purpose
  join). Tests: 2 new phase13 (upsert/scope/composite-FK/
  provider-check; rows purpose filter). Check: phase13_store
  27 passed; clippy db clean.
- S2: `routes_ai_connections.rs` with the D53 guard, GET list and
  GET active-runs. Both routes read one `visible_accounts` loader
  (TS service.list), so a shared account limited to named people,
  or one whose metadata does not parse, is hidden from both.
  Guard runs before id validation (TS middleware order). Owner
  names come from company people only. `config.ai.routing` gets the
  full aiProviderRoutingSchema port (strict keys, cross-field
  rules, defaults, trims). `list_ai_provider_defaults` skips rows
  with a NULL grant. Divergence kept: a non-UUID company path is
  404 (house rule). Tests: 5 in `--lib routes_ai_connections`,
  added to the CI lane list.
- S2 review fixes (deep review of 7c22cf3): agents need their own
  unscoped `tools:manage_connections` grant for reads and writes,
  must be active and at standard trust, and manage only if the
  person may too. An explicit grant row overrides the role
  default; a scoped row never grants. Viewers are never managers,
  instance admins included. Ids must be hyphenated UUIDs.
  Recorded divergences: scoped grants covering AI connections are
  refused (TS matches the scope); a bad `agentId` is 422 (TS 400) and a foreign one is
  ignored (TS 403); TS run-ownership checks are not ported.
  `json_extract` joins the open PostgreSQL work in BACKLOG.
- S3: POST create/reconnect. `Store::save_ai_connection` (new db
  module `ai_connections`) writes credential, application,
  connection, grant, bindings, default, installs and activity in
  one transaction; three existing store ops were split into
  executor-bound bodies for it. `services::ai_api_key` checks keys
  against fixed endpoints (no redirects, 15 s, 8 KiB error body)
  through an `AppState` slot; route tests use a fake.
  Stricter than TS: agents connect personal accounts only, target
  no agents and cannot reconnect an account installed on any agent; a
  restricted board key reaches none of the AI routes, reads
  included; a run must be `running`; a key that cannot be sent as a
  header is "rejected" (TS: unreachable). Looser: `agents:configure`
  for `agentIds` follows this port's role defaults
  (`effective_grant_keys`), where TS wants a stored grant; the final
  authority check runs just before the transaction, not inside it.
  Also: body errors are 422 (house rule); the local board needs no
  membership row; GitHub Copilot keys are refused (D55); duplicate
  agentIds are merged; no model-connected telemetry;
  a personal secret's name ends in a unique id, because this
  schema keeps secret names unique per scope.
- S4: PUT default and GET usage/identity. The default check, change
  and activity row share one transaction. `services::
  ai_account_probe` maps provider answers; reads go through an
  `AppState` slot. No version re-read or `ai_connection_busy`: a
  secret's value and version are one row here. Claude's flat limits
  come in key order, not response order; provider times are RFC 3339
  or epoch seconds only. An unusable secret always carries the code
  `ai_connection_credential_missing`, except one that is not bound
  to this connection at `ai.credential`: `binding_missing`, as in TS.
  The binding (or the user-secret declaration) is required before
  anything is decrypted. `releaseProviderLimitWaits` stays absent
  (D56). Stricter than TS: an agent cannot choose an account that is
  installed on any agent. Looser: an agent may read usage and
  identity without TS's run checks (task still owned, not a skill
  test); the PUT has them. An audit write that fails is dropped, as
  in TS; a grant with no matching secret or the wrong owner is refused
  without an audit event. As in TS, the generic connection edit cannot
  change an AI account's provider, credentials or policy. Stricter
  than TS: the app connect, app reconnect and installation routes
  refuse AI accounts, and so do the generic store operations behind
  them.
