# W3-21 — Tool gateway: named gateways, tokens, MCP protocol

## Scope

Backlog (wave-3-split.md:271-283): `GET /companies/:companyId/tools/gateways`,
`POST` same, `PATCH /tool-gateway/gateways/:gatewayId`,
`POST /tool-gateway/gateways/:gatewayId/tokens`,
`POST /tool-gateway/gateway-tokens/:tokenId/reveal`,
`POST /tool-gateway/gateway-tokens/:tokenId/revoke`,
`GET|POST /mcp/gateways/:gatewayPublicId`,
`GET|POST /tool-gateway/gateways/:gatewayId/mcp`.
Strong: `tools:admin` management, one-time token reveal restricted to
board persons, external MCP gateway protocol handler.

W3-22 (sessions, execution, approvals, audit feed) is OUT of scope:
`tool_gateway_sessions`, `tool_invocations`, `tool_action_requests`,
`tool_call_events` tables, pcgt_ session path, live upstream dispatch,
admitted-invocation persistence, approval flow.

Corrections to the backlog text (critic-verified):
- C1: no `tool_mcp_gateway_bindings` table exists in TS. Gateway
  binding = generic `tool_profile_bindings` rows
  (`targetType=gateway`, priority 10, metadata
  `{source:"named_mcp_gateway"}`). Do not invent the table.
- C2: `tool_gateway_rate_limit_counters` (TS 0169) is in neither
  backlog list but the protocol limiter needs it. Ships in 0087.
- C3: `tool_access_audit_events` was W3-19 (0086). W3-21 only adds
  its gateway FKs and populates the columns.
- C4: token verification is a plain unsalted SHA-256 hex equality
  lookup by `token_hash`. No KDF, no timingSafeEqual.
- C5: fail-open quirks port verbatim (empty `allowedActions` →
  all six actions; synthetic session expiry `now+3650d` when the
  token never expires). Flagged loudly, not fixed.
- C6: one TS call site (`runApprovedTestInvocation` :10637) bypasses
  the decide wrapper. W3-22 territory; recorded here.

## Frozen decisions

- Q1 Migration fixed `0087_tool_mcp_gateways.sql`: tables
  `tool_mcp_gateways`, `tool_mcp_gateway_tokens`,
  `tool_gateway_rate_limit_counters` (TEXT/INTEGER house style per
  W3-19 Q1; verbatim TS columns/defaults/indexes; counters CHECK
  `window_ms>0 AND limit>0 AND count>=0`), plus FK rebuild of
  `tool_access_audit_events` (`gateway_id`, `gateway_token_id`
  REFERENCES ... ON DELETE SET NULL). No bindings table (C1).
  Latest migration before this slice is `0086`.
- Q2 Guards: bounded board guard (W3-19 Q2 pattern): writes via
  `mutation_gate` (masked-404 company fence), reads via
  `read_gate` + `require_company`, agent actors 403. TS
  `connections:gateway` + `tools:admin` evaluator is NOT ported;
  divergence recorded. Reveal additionally requires a board person
  (`gateway_token_requires_person` 403 verbatim) and, when the
  token has `responsibleUserId`, that exact person
  (`gateway_token_reveal_requires_responsible_person`).
- Q3 companyId asymmetry preserved verbatim: path param for
  list/create under `/companies/{cid}/...`; BODY field (400
  `{error:"companyId is required"}` when missing/non-string) for
  PATCH/token-create/reveal/revoke; stripped before service use.
  No uuid validation on path ids (DB miss → 404/empty list), except
  house `path_uuid` 404 on company-scoped GET/POST lists.
- Q4 Gateway create: slug+display_slug both =
  `displaySlug ?? slug ?? slugSegment(name,"gateway")`; profile/
  agent/project/issue company fences are 422s with TS reasonCodes
  (`gateway_profile_invalid`, `gateway_project_invalid`,
  `gateway_issue_invalid`, `gateway_issue_project_mismatch`,
  `agent_not_found` 404). Insert gateway binding row priority 10
  `onConflictDoNothing` semantics (skip-if-exists). PATCH re-inserts
  binding when profile changes; old binding kept. Duplicate
  slug/name: pre-check in tx → 409 (message U5 pick).
- Q5 Tokens: value `pcgw_<uuid>.<base64url(32 random bytes)>`,
  stored hash = sha256 hex of the whole token, prefix
  `pcgw_<uuid[0:8]>`. Person create returns the value once with
  `pendingReveal:false`; agent create stores hash of a never-issued
  value with `pendingReveal:true` and returns
  `requiredUserAction{kind:"reveal_credential",...}` + `tokensPath`
  + the verbatim nextStep guidance. Public mint is `gateway_client`
  only (validator superRefine messages verbatim); heartbeat_run
  subjects resolve at auth time but no new mint caller ships (U7).
  Reveal mints a fresh secret for the same id/prefix atomically
  (conditional update), 409s verbatim. Revoke is unconditional and
  re-stamps `revokedAt`.
- Q6 Protocol outlet: `POST /mcp/gateways/{gatewayPublicId}` and
  `POST /api/tool-gateway/gateways/{gatewayId}/mcp` share one
  handler; GET on either → 405 `Allow: POST` empty. Bearer required
  (401 `{error:"Bearer token is required"}`), then
  `namedGatewaySessionFromBearer` port (hash+locator lookup;
  failure order invalid → disabled → revoked → pending → expired →
  native-assignment → subject resolution heartbeat_run/delegated/
  plain; fail-open actions/expiry per C5). Protocol rate limits
  (token 120/min, gateway 300/min, initialize 30/min, auth failures
  20/5min) via `tool_gateway_rate_limit_counters`. JSON-RPC:
  initialize (caps by allowedActions), notifications/initialized
  202, tools/list (decide-filtered descriptors + 4 synthetic
  paperclip_* context tools), tools/call (consuming decide).
- Q7 Execution divergence (loud): live upstream dispatch is W3-22.
  tools/call allow → decide consuming (rate/trust side effects
  land) then 200 tool_error envelope
  `{content:[{type:"text",text:"Tool execution is not available..."}],isError:true}`.
  Deny → 403 jsonrpc -32000 with reasonCode data (faithful);
  rate_limited → 429 same envelope; require_approval → 409
  `approval_required` stub details (no invocation/actionRequest/
  interaction ids — W3-22 owns the real flow). tools/list and the
  synthetic context tools return empty resource/prompt lists.
- Q8 Decide wiring: `policyInputForTool` port builds DecideInput
  (actor/runContext/request sources verbatim, incl. omissions:
  gatewayPublicId/clientSubject/externalClient NOT passed).
  `load_context` gains a gateway load step (company-scoped;
  missing/other-company gateway leaves mode unset → additive on,
  matching TS `gateway?.defaultProfileMode !== "gateway_only"`).
  Step 5 gains the `gateway_only` branch (narrowest only).
  Delegated issuer/target double-decide NOT wired (single target
  decide; C6/W3-22). Audit gateway columns populated from ctx
  (gateway_id/token_id/public_id) on policy/test + trust-hit +
  protocol writes via extended `NewToolAccessAuditEvent`.
- Q9 Serializers: `to_gateway` (displaySlug fallback, endpointPath,
  5 clientSnippets verbatim shapes) and `to_gateway_token` (never
  hash/value). Activity logs verbatim actions/details per route.
  Create ALSO writes the legacy audit row
  `tool_gateway.session_created`/`named_gateway_created` (TS does;
  house keeps it — it exercises the new FK columns).

## Open questions (builder resolves, records the pick)

- U1 phantom bindings table → DROP (C1). Owner confirm pending.
- U2 rate counters ownership → ship in 0087 (C2).
- U3 tools/call without invocation persistence → Q7 divergence.
- U4 companyId asymmetry → preserve verbatim (Q3).
- U5 duplicate slug/name HTTP behavior UNVERIFIED (no explicit 409
  in TS read; inferred 500). Default: pre-check → 409
  "A gateway with that slug or name already exists" (W3-19 dup-name
  pattern). Probe TS behavior if cheap; record either way.
- U6 expired-Bearer reasonCode → `gateway_token_expired` by
  analogy with reveal (unpinned on bearer path).
- U7 heartbeat_run minting → no new caller (rows resolve if present).
- U8 `inherit_context_then_gateway` vs `gateway_then_context` →
  identical treatment (no TS ordering distinction found).
- U9 `$type<...>` enum unions → read `tool_access.ts:1-84` +
  constants before coding enums.
- U10 ALTER provenance → head Drizzle schema wins.
- U11 clientSnippets exact JSON → port `services:9418-9501`
  shapes verbatim.
- U12 delegated live re-authorize (`connections:gateway` +
  `connections:test`) → bounded-guard divergence (Q2): delegated
  tokens still resolve (originatingAgentId stamped), live
  re-authorize skipped loudly.

## Steps (each with its check)

1. Migration 0087 + registration in db lib.rs + phase13 bump
   (86 → 87, allowed file only). Check: phase13_store green;
   fresh DB has 3 tables + audit FKs (store test spot-check).
2. Store ops (gateways/tokens/counters, audit gateway fields) +
   serializers. Check: `tool_gateways_store` tests (create tx
   rollback leaves no binding row; reveal conditional update;
   counter window bounds; audit gateway round-trip non-NULL).
3. load_context gateway load + Step 5 `gateway_only` branch.
   Check: policy/test with `gateway_only` gateway hides an
   additive app profile that a non-gateway_only gateway shows.
4. CRUD/token routes (6) in new `routes_tool_gateways.rs` +
   ROUTE_CATALOG rows. Check: route tests pin §Q4/Q5 shapes,
   422/409/403 reasonCodes, agent pending-reveal branch.
5. Protocol outlet (auth, rate limits, initialize/list/call,
   synthetic tools, error envelopes). Check: tests for 401/403/
   429/active-list filtering/deny-no-dispatch/tool_error-allow.
6. Close-out: fmt, clippy `-D warnings` (db+server), regression
   lanes, commit/push/CI on lane branch (standing exception).

## ESCALATE triggers

- Duplicate slug/name probe contradicts U5 default AND TS shows a
  distinct contract worth mirroring.
- TS tools/call proves invocation-less dispatch breaks the client
  contract beyond the recorded Q7 divergence.
- load_context gateway company-mismatch semantics cannot be pinned
  from TS bodies read (404 vs 422 vs unset-mode pick).
