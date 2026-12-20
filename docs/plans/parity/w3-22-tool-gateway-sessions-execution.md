# W3-22 — Tool gateway sessions, execution, approvals, audit

## Scope

Backlog (wave-3-split.md:285-296): `POST /tool-gateway/sessions`,
`POST /tool-gateway/sessions/:sessionId/revoke`,
`GET /tool-gateway/tools`, `POST /tool-gateway/tools/call`,
`POST /tool-gateway/action-requests/:id/approve`,
`POST /tool-gateway/action-requests/:id/decline`,
`GET /companies/:companyId/tools/action-requests`,
`GET /tool-gateway/audit`.
Strong: session token issuance/revocation, live execution, policy/
approval enforcement, `tools:view_audit` cursor audit feed.

Corrections to the backlog text:
- `tool_action_deliveries` (TS schema file exists; approval flow
  inserts dedupe rows) ships too — 5 tables in 0088.
- `tool_call_events.runtime_slot_id` FK points at
  `tool_runtime_slots` (W3-26, not built). Column ships without
  the FK; W3-26 adds the constraint (pick).
- The recorded approval throw is 409 `approval_required`
  (`throwApprovalRequired`, services/tool-gateway.ts:3068), not
  the generic 403 policy error. W3-21's protocol stub returns the
  generic envelope; W3-22 rewires protocol tools/call onto the
  recorded core and supersedes that stub.
- Invocation recording lives in the policy service
  (`recordInvocation`, tool-access-policy.ts:1922): status mapping
  allow→authorized, require_approval→awaiting_approval,
  rate_limited→rate_limited, else denied; action request created
  in the same step for require_approval.

OUT of scope (named follow-ups, deferred loudly): live upstream
transport for every provider type (MCP-over-HTTP/stdio client,
REST connectors, plugin workers = W3-38, provider chats) ships
as W3-22b; `runApprovedTestInvocation` test-call execution and
trust-rule promotion from `rememberAction` (W3-23); runtime
slots (W3-26); prompt-injection content validation (W3-42);
MCP Apps views (W3-30); assigned-connection context dispatch
(transport-bound, W3-22b).

## Frozen decisions

- Q1 Migration fixed `0088_tool_gateway_execution.sql`: tables
  `tool_gateway_sessions`, `tool_invocations`,
  `tool_action_requests`, `tool_action_deliveries`,
  `tool_call_events` (TEXT/INTEGER house style per W3-19 Q1;
  verbatim head Drizzle columns/defaults/indexes incl. partial
  indexes; FKs ON DELETE as TS; `runtime_slot_id` without FK).
  Latest migration before this slice is `0087`. phase13 bump
  87 → 88 (allowed file only).
- Q2 Guards (bounded board guard house pattern):
  - Sessions create/revoke: board-or-agent actors. Agent actor
    takes company/agent/run from the actor (body fields ignored
    for those, TS parity). Board actor takes body fields (400
    `companyId, agentId, and runId are required` when missing),
    `require_company` masked. The TS board `agent:wake` decide
    is NOT ported (no evaluator yet; divergence recorded).
  - Tools list/call: `x-paperclip-tool-gateway-token` header
    (401 `Tool gateway session token is required`), no Actor.
    Auth-exempt shape-exact in middleware.
  - Approve/decline: board only (403 generic for agents in the
    house gate; TS `human_review_required` is the service-level
    agent fence — kept at service layer too), company from body
    or query (400 `companyId is required`), board mutation
    access = require_company + not read-only (divergence: TS
    membership-role check not mapped).
  - Action-requests list: board + require_company (agents 403;
    divergence recorded — TS admits agents with mgmt filter).
  - Audit: board + `tools:view_audit` permission (admin bypass),
    company from query (400). `connections:audit` management
    filter not ported (divergence, house pattern).
  - All writes via the W3-21 gateway mutation-gate pattern
    (masked 404 company fence) adapted per route.
- Q3 Sessions: token `pcgt_<uuid>.<base64url(32 random bytes)>`,
  stored sha256 hex hash (unique index), TTL clamp
  [1000ms, 3600000ms] default 900000. `resolveRunContext` port:
  run must exist, same company (403 `run_company_mismatch`),
  same agent (403 `run_agent_mismatch`), status running (403
  `run_inactive`); bound issue = native_issue_id ?? issue_id ??
  snapshot.issueId ?? snapshot.taskId (house runs table has
  `context_snapshot` TEXT + `native_issue_id` — new store op
  `get_run_gateway_context` returns agent/company/status/issue/
  project snapshot); supplied issue/project must match snapshot
  (403 `run_context_mismatch`); issue must be same-company;
  project = snapshot ?? issue.project_id ?? supplied.
  `assertAgentInCompany` 404 first (TS order). Actor for the
  session object: actorType "agent", actorId agentId.
  `createdByUserId`: board non-local actor user id, else null.
  Create writes legacy audit `tool_gateway.session_created` /
  `session_created`. `getActiveSession` port: hash lookup;
  miss → parse session id from token, audit
  `tool_gateway.session_rejected` when a candidate exists, 401
  `session_invalid`; revoked → 401 `session_revoked` (+audit);
  expired → 401 `session_expired` (+audit); run inactive →
  401 `session_run_inactive` (+audit with runStatus). Message
  always `Tool gateway session is expired or invalid`. Touch
  last_used_at. Revoke: agent-scope fence (403
  `session_scope_mismatch`), 404 `session_not_found`,
  unconditional re-stamp, audit `tool_gateway.session_revoked`.
  Response create: 201 `{sessionId, token, expiresAt, toolsUrl,
  callUrl}`; revoke: `{sessionId, revokedAt}`.
- Q4 Recorded execution core (shared by HTTP tools/call and the
  W3-21 protocol tools/call): session (pcgt or named-gateway) →
  named-token action assert → descriptor lookup (404
  `tool_not_found`, details `{tool}`) → consuming decide →
  `recordInvocation` fields port (status mapping above;
  argumentsHash = request-identity hash when sideEffecting else
  ctx hash; summary from the W3-19 redaction summary; error
  fields for deny/rate) → events `policy_decision` +
  `invocation_created` → branch:
  - deny/rate_limited: `call_denied` event + legacy audit
    `tool_gateway.call_denied`; throw policy error (403, 429
    rate_limited) with details `{invocationId, tool, decision,
    matchedPolicyIds, rateLimitState}`.
  - require_approval: approval creation (Q5) then 409
    `approval_required` details `{invocationId, actionRequestId,
    interactionId, issueId, tool, argumentsHash}`.
  - allow + dispatch: every provider type is substrate-only in
    this slice (W3-22b owns live transport), modelled as a
    provider failure (TS connected-result `.error` semantics):
    invocation → `failed`/`tool_error` with house message,
    `call_failed` event; HTTP route answers the typed error
    502 `{error, reasonCode:"tool_error"}` (sendGatewayError
    shape); protocol route converts tool_error to the 200
    `isError:true` envelope (text = msg). The recorded success
    shape for live dispatch later is `{invocationId,
    status:"completed", tool, result}`; replay answers
    `{invocationId, status:"replayed", tool, result}`.
  Idempotency: explicit key + side-effect default key ported
  (company-scoped unique); replay returns recorded invocation
  (`status:"replayed"` shape, TS parity); legacy-key
  reconciliation variants deferred (divergence recorded).
  Delegated issuer double-decide: for named-gateway sessions
  with `originatingAgentId`, re-decide as the issuer before the
  stub dispatch (`assertCurrentGatewayIssuer` port, consuming);
  denial maps through policyErrorStatus. Test-origin caller
  decide stays W3-23.
- Q5 Approvals: action request created at record time
  (status pending, canonical hash+summary, requestedBy agent/
  user from actor). Approval flow at call time: no session
  issue → invocation denied `approval_path_missing`, 409 throw
  with instructions detail. Sign arguments (HMAC envelope:
  base64url(JSON `{version:1, alg:"HS256", payload:
  stableSerialize(...), signature}`); payload fields
  invocationId/toolName/canonicalArguments + executionOnApprove
  + snapshot when present; secret env
  `PAPERCLIP_TOOL_ACTION_SIGNING_SECRET`, else house fallback =
  redaction-sha256 derivation (W3-19 U2 pattern; divergence
  recorded — never process-random). Sensitive-arguments
  encrypted envelope variant deferred: signing falls back to
  the plain envelope only when arguments contain no sensitive
  keys per the W3-19 redaction key rules; encrypted rows read
  back as invalid (queue cancels them, TS parity for garbage).
  Formal approval (risk destructive): `approvals` row
  (type request_board_approval) + `issue_approvals` link.
  Interaction card: kind `request_confirmation`, idempotency
  `tool-action:<id>`, title `Approve tool action`, resolver
  `human_only`, payload per TS (prompt/labels/target custom/
  toolAction block; preview = humanized builder port — minimal:
  reuse detailsMarkdown shape, previewMarkdown = stored preview
  or generated plain text). Sign-write guarded on pending;
  dead row → 409 `approval_request_superseded`. Delivery row
  insert (onConflictDoNothing). Events: `approval_requested`
  (pending, reasonCode `requires_approval_policy`) + legacy
  audit `tool_gateway.approval_requested`.
  Approve: agent actor → 403 `human_review_required`; load AR
  (404 `action_request_not_found`), invocation (404
  `invocation_not_found`); human-may-act fence (user required;
  interaction+issue must resolve when linked, else 404;
  `evaluateHumanToolReviewResolution` mapped to house board +
  company + read-only checks — divergence recorded); optional
  context match (409 `action_context_mismatch`); decided
  executing/executed/failed → return resolution unchanged;
  not pending/approved → 409 `action_not_pending`; verify
  signed payload (invalid → cancel row + lifecycle reflect +
  409 `action_request_invalidated`); formal approval gate (409
  `formal_approval_required`); expired → 409 `action_expired`;
  closed task (done/cancelled issue) → 409 `action_task_closed`
  when executionOnApprove. On approve: AR approved
  (decidedBy/decidedAt), invocation approvalState approved,
  interaction lifecycle reflect; executionOnApprove payloads
  run the stub dispatch now (AR executing→executed, invocation
  failed/tool_error); payloads without executionOnApprove stay
  approved for retry-with-approvedActionRequestId (stub
  dispatch on that path too). `rememberAction:true` on an
  approved commit creates the scoped trust rule at commit time
  (TS commitToolActionReview: approvalThreshold 1, priority 40,
  argumentMode "action", scoped agent/project/connection/tool;
  house W3-19 store ops exist) — ported, not deferred.
  Decline returns the unenriched row; approve enriches
  executed/failed rows with resultSummary/error.
  Decline: mirror — status rejected, invocation approvalState
  rejected + status denied (errorCode from decision),
  interaction reflect with reason, `approval_resolved` event +
  audit. Response: `actionRequestResolution`/`toToolActionRequest`
  projection shape (read at build step 5).
  List: status query (invalid → pending), pending rows hidden
  until signed (grace window) and invalid-signature pending
  rows cancelled by the read (TS review-queue semantics);
  serializer = projection enriched with invocation/connection
  context (port fields read at build).
- Q6 Audit feed: `GET /tool-gateway/audit` — merge call events
  (`TOOL_ACTIVITY_EVENT_TYPES` = call_completed, call_failed,
  call_denied, approval_requested, approval_resolved) LEFT JOIN
  invocations with lifecycle events (activity_log lifecycle
  actions → types via `connectionLifecycleType`; quarantine
  rows from audit events action `tool_connection.catalog_refresh`
  with quarantinedCount > 0, skipped when agent filter set).
  Lifecycle merge included ONLY when no gateway and no outcome
  filter are set (critic correction); app filter scopes the
  lifecycle connections.
  Filters: window (1h/24h/7d/30d/all; invalid → 400 verbatim),
  gateway/app/agent UUID validation (400 verbatim messages),
  outcome via `normalizedAuditOutcome` mapping ported as SQL
  conditions, search (ilike over event_type/tool_name/
  reason_code/metadata.upstreamToolName/invocation toolName +
  resolved agent/app/connection name matches; SQLite LIKE,
  escaped `%_\\`). Cursor base64url `{createdAt, id}`, order
  desc(created_at, id), limit clamp 1..100 default 100, fetch
  limit+1 per source, merge+slice, `nextCursor` from last
  visible. Serializer verbatim incl. `humanizeConnectionDisplayName`
  port, `tool_gateway.<eventType>` action prefix, entityType
  `tool_connection` quirk, invocation sub-object only when
  id+toolName+status+approvalState present. Store op does the
  call-events page query; lifecycle queries are store ops too;
  merge/serialize in the route layer.
- Q7 Wiring closures from W3-19/W3-21: protocol tools/call moves
  onto the recorded core (stub dispatch shared); policy/test
  writes a `policy_decision` call event and returns
  `toolCallEvent` serialized from it (shape read from the TS
  policy service at build; if the TS shape proves session-bound,
  keep null + written event, divergence recorded). Synthetic
  context tools and on-demand virtual tools stay empty/substrate
  (transport-bound, W3-22b).
- Q8 Serializers: `GET /tool-gateway/tools` returns raw
  descriptor JSON (AgentToolDescriptor + gateway fields:
  name/displayName/description/parametersSchema/pluginId/
  providerType/risk/applicationId/applicationKey/
  applicationDisplayName/connectionId/catalogEntryId/
  upstreamToolName/providerMetadata for connected tools).
  POST tools/call returns `{invocationId, status, tool, result}`
  (+ replay shape). Session/audit/approval shapes per Q3/Q5/Q6.

## Open questions (builder resolves, records the pick)

- U1 Live transport scope → substrate-only stub for all
  providers (Q4); W3-22b owns dispatch. Biggest divergence;
  owner confirm pending.
- U2 `runtime_slot_id` FK → column without FK (Q1).
- U3 Signing secret fallback → env else redaction-sha256
  derivation (Q5), mirroring W3-19 U2.
- U4 Encrypted signed-arguments envelope → deferred (Q5).
- U5 `evaluateHumanToolReviewResolution` semantics → house
  board/company/read-only mapping (Q5). Read the TS fn at
  build; if it encodes assignee/watcher rules house can mirror
  cheaply, mirror them.
- U6 `previewMarkdown` humanized builder → minimal port (Q5).
- U7 Audit lifecycle quarantine source rows exist in house?
  W3-09 catalog refresh writes `tool_connection.catalog_refresh`
  audit rows — verify shape at build; absent → lifecycle feed
  carries activity rows only.
- U8 `tool_action_deliveries` consumer (continuation wakeups)
  → insert-only in this slice; delivery worker is W3-39
  outbox territory.

## Steps (each with its check)

1. Migration 0088 + registration in db lib.rs + phase13 bump
   (87 → 88, allowed file only). Check: phase13_store green;
   fresh DB has 5 tables (store test spot-check).
2. Store ops (sessions, invocations, action requests +
   deliveries, call events incl. feed page query, run gateway
   context) + serializers for rows. Check:
   `tool_gateway_execution_store` tests (session hash lookup/
   revoke, invocation idempotency unique, AR transitions,
   call-event insert + feed ordering/cursor bounds).
3. Session routes (create/revoke) + getActiveSession core +
   GET tools list wiring. Check: route tests pin Q3 shapes,
   400/401/403 reasonCodes, TTL clamp.
4. Recorded execution core; wire POST tools/call + protocol
   tools/call onto it; deny/rate/approval_path_missing/409
   approval_required/replay pinned. Check: route tests.
5. Approvals: creation flow (sign, formal approval, interaction
   card, delivery), approve/decline/list routes. Check: route
   tests pin Q5 shapes and 409 reasonCodes.
6. Audit feed route. Check: route tests pin merged ordering,
   filters, cursor, serializer fields.
7. Close-out: fmt, clippy `-D warnings` (db+server), regression
   lanes, commit/push/CI on lane branch (standing exception;
   add `tool_gateway_execution_store` + new server lanes to
   ci.yml).

## ESCALATE triggers

- Live transport proves required for the approval resume loop
  to satisfy TS tests the house can run (contradicts U1 pick).
- Interaction creation substrate in house cannot express the
  request_confirmation payload (needs new interaction kinds).
- Audit feed lifecycle merge cannot be expressed over house
  activity/audit tables without new substrate.
