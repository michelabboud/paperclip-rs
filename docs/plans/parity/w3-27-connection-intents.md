# W3-27 — Connection intents and runtime tools

Parity slice from `wave-3-split.md:337-348` (builder: strong).
Prerequisites landed: W3-01/W3-02 (auth substrate), W3-10, W3-18, W3-19,
W3-20a/b, W3-25, W3-26. Run identity plan
(`docs/plans/2026-12-13-run-identity-plan.md`) partially landed (run tokens);
`run_identity_contexts` storage does NOT exist in Rust (D7 below).

## Scope (exactly the 9 split routes)

Runtime surface (TS `server/src/routes/connection-intents.ts:44-140`, mounted
UNPREFIXED before actor middleware, `app.ts:642-645`):

- R1 `POST /runtime-tools/github/credentials` — github_credentials-scoped
  run-capability bearer (or `x-paperclip-github-capability`); browser headers
  (Origin/Cookie/Sec-Fetch-Site) → 403; `Cache-Control: no-store`; NO
  credential material accepted (body ignored).
- R2 `GET /mcp/runtime-tools` — validate token+run, then 405 `Allow: POST`.
- R3 `POST /mcp/runtime-tools` — JSON-RPC: initialize / notifications /
  tools/list / tools/call (`connections_search`, `connection_request`);
  unknown → 404 JSON-RPC -32601.
- R4 `POST /runtime-tools/connections/search` — schema parse BEFORE auth
  (TS quirk, replicated D4).
- R5 `POST /runtime-tools/connections/request` — same quirk.

Board surface (TS `:145-248`, under `/api`, `app.ts:1054`):

- R6 `GET /api/connection-intents/{interactionId}/setup-options`
- R7 `POST /api/connection-intents/{interactionId}/phase`
- R8 `POST /api/connection-intents/{interactionId}/complete`
- R9 `POST /api/connection-intents/{interactionId}/decline`

Substrate: runtime-tools JWT mint/verify, `loadRunContext` revalidation,
search/request service (ready shortcut + pending card creation), complete
(tool-purpose grant/install writes), delivery outbox + synchronous
tryDeliver wake, kind registration guards in routes_mcp4, heartbeat mint
wiring (D8).

### Explicitly deferred (named follow-ups, not silent)

- OAuth-callback complete (`oauthCompletion` audience path,
  tool-access.ts:349) → W3-10b territory; Slack/chat decline path; adopt
  route (`POST /agents/:id/connection-intents/:id/adopt`); chat-handoff and
  queued-agent-setup card creators (agentSetup/ai-purpose cards); satisfied
  sweep auto-retire, supersede-on-new-request sweep beyond create-time
  pending reuse, terminal-issue expiry sweep; background delivery sweep
  worker (no periodic worker; route-authored tryDeliver only);
  `run_identity_contexts` persistence (D7); lazy OAuth refresh inside
  GitHub resolution (D15 precedent); provider-question card creation inside
  search if S1 inspection shows it needs its own state (D5).

## Decisions

- D1 Table decision — WIDEN (matches upstream): intents are
  `issue_thread_interactions` rows with `kind='connection_intent'`, all
  intent data in payload/result TEXT (validated per-kind at service
  boundary). NO `connection_intent_interactions` table. Migration 0098
  creates ONLY `connection_intent_deliveries` (1:1 outbox,
  PK=interaction_id FK cascade, company_id FK cascade, next_attempt_at,
  delivered_at, created_at; index (delivered_at, next_attempt_at)) mirroring
  TS 0246. Rust `issue_thread_interactions` already exists (0011).
- D2 Kind registration: do NOT add `connection_intent` to routes_mcp4
  CORE_KINDS create gate (server-authored only, like tool-gateway
  request_confirmation rows). Generic mcp4 resolve arms
  (accept/reject/respond/...) on connection_intent rows must not bypass
  W3-27 grant writes: at S1, inspect mcp4 resolve dispatch + TS generic
  route behavior and pin the guard error from inspected bodies
  (never invent text). Board routes in this slice are the only resolvers.
- D3 JWT (`services/runtime_tools_token.rs`, new pure module mirroring
  run_token.rs style): hand-rolled HS256, no iss/aud/jti, header
  `{alg:HS256,typ:JWT}` (typ unchecked on verify, future iat unchecked —
  TS behavior). Claims: sub(agentId), company_id, run_id,
  responsible_user_id, scope, iat, exp, instance_id. Key =
  HMAC(master, `runtime-tools:{instanceId}:{companyId}`); sig =
  HMAC(key, signingInput) base64url, constant-time compare. TTL 3600s
  (connection_intents), 30d (github_credentials). Verify failures all
  collapse to None (route layer maps to the pinned 401 texts).
  Secret resolution (AppState field, decision_signing precedent):
  env `PAPERCLIP_AGENT_JWT_SECRET` trimmed → `BETTER_AUTH_SECRET` trimmed →
  `config.signing_secret`; empty counts as unset; None disables mint/verify
  (all runtime routes then 401 — TS parity). Instance =
  `config.instance_id` (PAPERCLIP_INSTANCE_ID ?? 'default').
  Rust-native `verify_run_token` is NOT reused (iss/aud/derive bound);
  only the hs256_sign seam/pattern is shared.
- D4 Mounting/auth: runtime routes (R1-R5) must NOT sit behind the house
  `require_auth` Actor layer (TS mounts before actorMiddleware; a
  runtime-tools JWT is also 3-segment and would misroute into
  run_token_actor). Inspect `app()` layering at S1 and mount the runtime
  router outside/below the auth layer if structure allows; handlers take
  `HeaderMap` directly (no Actor extractor). If layering forces it, fall
  back to an auth.rs peek-scope branch (unverified payload scope selects
  the runtime verifier only; signature still fully verified before any
  identity is trusted). R4/R5 replicate the TS parse-before-auth quirk
  (invalid body → 400 Validation error even with bad token);
  R1 order: browser-header ban (403) BEFORE token check (401).
- D5 loadRunContext port (services/connection-intents.ts:238-314, 'active'
  mode only): run row (company/agent/responsible match else 403
  'Runtime tool token does not match its heartbeat run'; status must be
  `running` else 403 'Runtime tool token is no longer active';
  responsible present else 403; issue from run context_snapshot
  issueId/taskId else native issue column else 422 'Connection requests
  require a task-bound heartbeat run'; issue/agent exist else 404;
  responsible active non-viewer membership else 403; assignee==agent
  else 409; issue not done/cancelled else 409 (exact texts copied from
  the inspected error catalog at build time). R1 uses the GitHub
  capture path instead (D7), never loadRunContext.
- D6 Search/request service depth: `search` is read-only over LOCAL
  inventory (tool_catalog_entries, tool_applications, connections, grants —
  no provider contact, no health/cache mutation). Port `resolveService` +
  result assembly (item shape types/connection-intent.ts:23-58, states
  ready/needs_user_action/available/unavailable, methods from application
  metadata). Aggregator/provider-question branches: port pure validation
  422/403s verbatim where evidenced; if the provider-question card flow
  needs its own interaction state, defer card creation loudly (return the
  question fields without persisting a selection card) — decide from the
  inspected search body at S1 and pin in the module header.
  `request`: port aggregator/targetUrl validation 422s, scoped
  connectionId+toolNames validation (422 listing available tool names),
  permitted-actions denial 403, declined-replay 409, resolved-replay 409,
  ready shortcut (`usableConnectionForAgent`: active+enabled+healthy
  connection with a usable agent grant and >0 permitted tools → state
  ready, no card), else create pending card (idempotency key
  `connection-intent:{runId}:{responsibleUserId}:{slug}...`, replay →
  existing card; pending-reuse same slug+purpose → existing card;
  supersede older pending same slug+purpose → expired/superseded —
  include supersession in the create op, it is contained).
- D7 GitHub credentials (R1): capture-from-run without
  `run_identity_contexts` table: load run row by claims (company/agent
  match, status running — `captureRunIdentity` semantics minus steering
  reconcile, which has no Rust substrate; ended/mismatched run → 403
  'This run predates managed GitHub credentials'). Grant selection:
  GitHub connection (sourceTemplateKey github) grants, priority
  dedicated-agent > personal-responsible > delegated (standing delegation
  DISABLED on this path, allowStandingDelegation:false); token bytes from
  vault via grant.credentialSecretRefs entry configPath
  `oauth.access_token` (companySecrets rows; user grants owner-checked).
  Response `{identityContextId, revision, ...summary, env}`:
  identityContextId = run_id (pinned divergence — no contexts table),
  revision = 1. env on available = raw token in
  PAPERCLIP_GIT_TOKEN/GH_TOKEN/GITHUB_TOKEN + GIT_TERMINAL_PROMPT=0 +
  author/committer (login + noreply email) + git config rewrites
  (copy buildGitAuthInvocation shape from inspected body at S1).
  Low-trust withholding: reuse any existing Rust trust predicate found at
  S1 (heartbeat prep trust); if none exists, pin all-runs-trusted loudly
  in the header. Absent/unavailable/provider-error → 200 with
  status+reason, env {} — never HTTP errors. Lazy OAuth refresh inside
  resolution: SKIP (D15 precedent; stale token returned as-is, named).
  Summary-only persistence: skipped (no contexts table; pinned).
- D8 Mint wiring: add runtime-tools mint next to the existing run-token
  mint in heartbeat prepare (connection_intents scope when responsible
  present + secret configured; github_credentials scope where the Rust
  GitHub launcher prep exists — inspect at S1). Injection target: mirror
  TS run-preparation shape as far as the Rust run context/env assembly
  allows (context_snapshot fields vs env vars — pin from inspected Rust
  prep code). If no clean injection point exists, verifier+routes still
  land with test-minted tokens and mint wiring becomes a named follow-up
  slice (loud in header), never a silent drop.
- D9 Board guards (R6-R9): order = board actor (require_board; house
  require_board 403 text) → loadIntent (kind=='connection_intent' else
  404 'Connection intent not found') → company visibility (masked house
  404 via require_company/board_membership) → addressee
  (addressee_user_id == actor user id, local_implicit 'local-board'
  fallback per TS routes:168) else 403 'Only the addressed user can act
  on this connection request' → service rechecks (addressee messages
  differ per op: complete 'Only the addressed user can connect this
  service', decline '...decline this request', phase '...update this
  request') + current-membership write access (403 'Addressed user is no
  longer authorized for company write access'; bypass local_implicit /
  instance-admin). canManageOrganizationGrant = bypass OR
  permission_held(tools:manage_connections).
- D10 Complete (tool purpose): one store tx mirroring TS lock order as
  far as SQLite allows: pending-only + idempotent replay (accepted +
  same connectionId + same addressee → return existing, no rewrite);
  connection must match intent service slug (404 'Connection does not
  match this intent'); active+enabled+not-attention-health (409 'Finish
  and test this connection before using it for the task'); sharing rules
  (setupAccess authorizing audience 409 'Select the requesting agent or
  all agents...'; accessRequest connection pin 409 'Use the connection
  named in this access request'; org-grant sharing without
  tools:manage_connections 403); writes: personal grant →
  createConnectionGrantDelegation (existing Rust op), additive agent
  installs (putConnectionInstalls analog — existing store op), accessRequest
  → grantConnectionAgentTools writer shape per W3-18 (profile key
  `connection-intent:{conn}:{agent}`, metadata.source=connection_intent);
  OAuth sign-in finalize sub-branch (finalizeOAuthAccess promotion):
  SKIP re-finalize when connection is already active+healthy (promotion
  happened at W3-10/20b finish); pin deviation in header. Resolve via
  terminal-claim tx (outcome connected → status accepted, result
  {version:1,outcome,connectionId[,instruction]}, delivery row insert
  same tx). Purpose guards ported verbatim: email-inbox/ai-connection
  mismatches (409 texts from catalog). ai/channel purpose branches:
  unreachable in v1 (creators deferred) — port only the mismatch 409s
  reachable from tool cards.
- D11 Decline: addressee + write-access checks, resolve declined
  {reason: trim||null} → rejected, NO connection/grant writes; activity
  `issue.connection_intent_declined`; wake (D12).
- D12 Wake/delivery: resolve tx inserts connection_intent_deliveries row
  (accepted|rejected only). Route then calls tryDeliver synchronously
  (errors swallowed, response unaffected): claim lease
  (next_attempt_at = now+60s where undelivered and due), settle-without-
  wake when interaction missing/not accepted|rejected, issue
  done/cancelled, assignee != requestingAgentId, or addressee membership
  inactive/viewer (local-board bypass); accepted+tool-purpose recheck
  usable connection — not usable → leave undelivered (no sweep in v1,
  named). Wake via store.enqueue_wakeup mapping TS payload:
  source 'automation', reason 'issue_commented', idempotency
  `connection-intent:{id}:{status}`, contextSnapshot
  {issueId, taskId: issueId, interactionId, interactionKind:
  'connection_intent', interactionStatus, mutation:'interaction',
  wakeReason:'issue_commented', source:'connection_intent.resolved',
  interactionResolvedAt, refreshTools:true} (forceFreshSession instead
  of refreshTools when payload.purpose=='ai' — unreachable v1, port the
  branch anyway), issueStateGuard statuses [in_progress, in_review] +
  assignee — map onto Rust enqueue_wakeup semantics at S2 inspection
  (Rust enqueue already fences assignee; status guard pinned from TS
  queue.ts behavior: mismatch → skipped receipt, no run — if Rust
  enqueue lacks the guard, check status before enqueue and settle).
  agentSetup payload → settle, never wake (guard ported).
- D13 Hydration: interaction JSON = TS IssueThreadInteractionBase field
  set (inspect types/issue.ts:1806-1840 + Rust interaction_value keys at
  S1; reuse interaction_value, add per-kind payload/result defaults).
  Payload/result validation at service boundary mirrors TS zod schemas
  (validators/issue.ts:1352-1433) — strict where TS is strict
  (unknown keys rejected on route inputs; payloads we write are exact).

## Migration 0098 (`crates/paperclip-db/migrations/0098_connection_intent_deliveries.sql`)

Header `-- W3-27` comment; plain CREATE TABLE (ledger-gated):
interaction_id TEXT PRIMARY KEY REFERENCES issue_thread_interactions(id)
ON DELETE CASCADE; company_id TEXT NOT NULL REFERENCES companies(id)
ON DELETE CASCADE; next_attempt_at TEXT NOT NULL; delivered_at TEXT;
created_at TEXT NOT NULL. Index
`connection_intent_deliveries_pending_idx`(delivered_at, next_attempt_at).
Registration in lib.rs MIGRATIONS after 0097; phase13 len 97→98 +
versions[97]. No other ledger file touched (coordinator ESCALATE rule).

## Store ops (`crates/paperclip-db/src/lib.rs`)

- `ConnectionIntentDeliveryRow` + columns/from (deliveries table).
- `insert_connection_intent_delivery(company_id, interaction_id, at)` —
  called inside resolve tx (wrapper/_tx pair if resolve tx composes).
- `claim_connection_intent_delivery(company_id, interaction_id, lease_until, now) -> Option<Row>`
  terminal-once style UPDATE ... WHERE delivered_at IS NULL AND
  next_attempt_at <= now.
- `settle_connection_intent_delivery(company_id, interaction_id, at)`.
- `get_connection_intent_delivery(company_id, interaction_id) -> Option<Row>`.
- Interaction ops for intents (company-fenced, mirror claim pattern):
  `get_interaction_by_id(company_id, interaction_id)` (by-id loadIntent leg:
  join issue for company/assignee/status — route loads issue separately via
  existing issue ops if simpler; pin at S0),
  `create_connection_intent_tx` insert with TS field set (kind, status
  pending, continuation wake_assignee, policies human_only/explicit/
  governed_action, idempotency_key, source_run_id, origin '[]',
  created_by_agent_id, addressee_user_id, title/summary, payload),
  `find_pending_connection_intent(company, issue, slug, purpose)` +
  idempotency replay lookup (unique index exists in 0011),
  `supersede_connection_intent(company, id, by_id, at)` pending-only,
  `update_connection_intent_phase_tx(company, id, payload_merge)` pending-only,
  resolve reuses `claim_interaction_resolution[_tx]` (existing) +
  delivery insert in same tx via _tx executor.
- Run row: plain `get_run(company_id, run_id)` if missing (get_run_token_row
  is hash-filtered; add unfiltered getter mirroring its row shape).

## Service module

New `crates/paperclip-server/src/services/runtime_tools_token.rs` (pure
mint/verify/claims; register in services/mod.rs). Route/service logic in
new `crates/paperclip-server/src/routes_connection_intents.rs` (handlers +
loadRunContext + search/request/complete/decline/phase/setupOptions +
delivery/wake). Owner checks stay in routes; crypto only in the token
module. Mount: runtime router outside auth layer (D4), board router inside
the normal `/api` merge cluster.

## Steps + checks

- S0 DB lane: migration 0098 + lib.rs + phase13 + store ops above.
  Tests `crates/paperclip-db/tests/connection_intent_deliveries_store.rs`
  (mirror stdio/slots shapes: insert/claim/settle lease semantics, cascade
  delete with interaction, fence).
  Check: `cargo test -p paperclip-db --test connection_intent_deliveries_store --test phase13_store`.
- S1 Token + runtime routes: runtime_tools_token.rs (+unit tests:
  binding, tamper→None, expiry, wrong scope/instance/alg, no-secret),
  loadRunContext, R1-R5 handlers, search/request service (D6), MCP
  dispatch. Mint wiring inspection (D8) reported in header.
  Check: `cargo test -p paperclip-server --lib routes_connection_intents`
  (401 matrix, browser-header 403, ended-run 403, MCP happy paths +
  unknown 404 + GET 405, search ready/available, request card creation +
  replay + ready shortcut, github available/absent/unavailable).
- S2 Board routes R6-R9 + delivery/wake (D9-D13). Generic-resolve guard
  in routes_mcp4 (D2).
  Check: same server lane (addressee 403 matrix, phase/setupAccess rules,
  complete grants + idempotent replay, decline no-writes, wake payload +
  settle-without-wake cases).
- S3 Mint wiring in heartbeat (D8) if clean injection point exists;
  otherwise header-documented deferral. Hydration parity spot-checks.
  Check: heartbeat + mcp4 regression lanes.
- S4 Close-out: ROUTE_CATALOG 9 entries (5 unprefixed runtime + 4 board),
  CI lanes (`--test connection_intent_deliveries_store`, server
  `routes_connection_intents`), clippy db+server `-D warnings`,
  `cargo fmt --check`, regressions (routes_mcp4, heartbeat/onboarding,
  catalog, gateway_execution, phase13), commit, push
  `lane/w2-42-recovery-actions`, dispatch CI, confirm terminal.

Inspection-at-build list (copy verbatim, never from this plan's summaries):
search/requestWithContext bodies, usableConnectionForAgent,
resolveService, loadRunContext checks order, setupOptions branches,
complete tool branch + access-finalization partition,
grantConnectionAgentTools (connection-agent-access.ts), buildGitAuthInvocation,
captureRunIdentity guards minus steering, tool definitions text,
interaction base hydration fields, mcp4 resolve dispatch, app() layering,
heartbeat prepare mint/env injection point, enqueue_wakeup payload mapping.
