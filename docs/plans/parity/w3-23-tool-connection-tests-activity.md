# W3-23 — Tool connection test calls, trust-rule promotion, audit views

Frozen plan from the 2026-12-20 research workflow (8 primaries + critic +
synthesis; all result bodies read). Baseline: W3-22 at `83903cf`
(migration 0088 latest). **No migration** (wave-3-split.md:307): all new
store ops are code over existing tables.

## Routes (8)

| # | Route (house path) | TS source |
|---|---|---|
| R1 | `GET /api/tool-connections/{connectionId}/test-agents` | tool-access.ts:2373 |
| R2 | `GET /api/tool-connections/{connectionId}/test-agents/{agentId}/access` | tool-access.ts:2414 |
| R3 | `POST /api/tool-connections/{connectionId}/test-calls` | tool-access.ts:2543 |
| R4 | `GET /api/tool-connections/{connectionId}/test-calls/{actionRequestId}` | tool-access.ts:2569 |
| R5 | `POST /api/companies/{companyId}/tools/action-requests/{actionRequestId}/trust-rule` | tool-access.ts:3239 |
| R6 | `GET /api/companies/{companyId}/tools/runs/{runId}/decisions` | tool-access.ts:3105 |
| R7 | `GET /api/tool-connections/{connectionId}/activity` | tool-access.ts:2831 |
| R8 | `GET /api/companies/{companyId}/tools/apps/attention` | tool-access.ts:1883 |

New module `crates/paperclip-server/src/routes_tool_connection_views.rs`
(all 8 routes + helpers), registered in `lib.rs`. Widen existing helpers
to `pub(crate)` where needed (minimal edits in
`routes_tool_gateway_execution.rs`, `routes_tool_profiles.rs`,
`routes_access.rs`). Store ops go in a new `impl Store` block in
`crates/paperclip-db/src/lib.rs`.

## Frozen decisions (U-list)

- **U1 Guards (house substitution, recorded divergence).** TS
  `managementGuard` (connections:read/test/audit capability evaluator,
  personal scoping, responsible-user rules) is NOT ported. House
  equivalents: `Actor::None` → 401; company fence via
  `require_company` / masked 404 for cross-company connection/run ids
  (identical body to missing-resource 404, per TS getAccessibleResource
  oracle); board permission checks via `permission_held` where TS
  requires them (`tools:use|tools:manage_connections` for R1–R4;
  `tools:view_audit` for R6/R7 agent filtering is replaced by U5).
  Agent actors: admitted on company fence (no per-connection capability
  check) except R5 (agent → 403, see U4). Viewer (read-only) board
  users: R5 → 403 "Viewer access is read-only" via `require_company`
  write semantics; read routes allow viewers as TS does.
  The 501 `!toolGateway` gate (R1–R4) is dropped: the house gateway
  service always exists.
- **U2 Finding 4 fix shape (R4).** GET test-call status enforces
  **tasks:assign only** (scoped decide, step 0) against
  `invocation.agent_id` (the tested agent), NOT the assignable-status
  half of `assertCanTestAsAgent` — polling a completed call after the
  target agent terminates must not 403. Existing TS checks retained:
  test-origin + connection match else 404 `action_request_not_found`;
  agent actor == `invocation.actor_id` else 403
  `test_principal_access_denied`. (Owner may override to full
  assertCanTestAsAgent; recorded as open choice, default tasks:assign-only.)
- **U3 Scoped tasks:assign decide (step 0, prerequisite).** New
  `can_assign_agent(state, actor, company_id, target_agent_id) -> bool`
  in `routes_access.rs` (pub(crate)): true when actor is board with
  instance-admin/local-implicit bypass, or holds `tasks:assign` grant
  (unscoped, or scoped to the target agent or an ancestor of it in the
  `reports_to` chain), per house grant rows (`principal_permission_grants`
  / role grants — builder reads the actual schema/ops first). Agent
  actors: responsible user evaluated the same way; agent may also
  assign agents in its own subtree only if the responsible user passes.
  If scoped grants cannot be expressed over house tables → ESCALATE.
- **U4 R5 guard.** Agent actor → 403 "An authorized connection
  management operation is required" (TS assertToolAppMutationAccess
  without management context; meaningless in house, replicated
  literally). Board: `require_company` (+viewer read-only 403).
  No `connections:profiles` permission (TS has none on this route).
- **U5 Finding 3 filtering (R6/R7/R8 agent rows).** Board: unfiltered.
  Agent (simplified, recorded divergence from the capability
  evaluator): R6 keep rows whose invocation.agent_id == actor agent OR
  run.agent_id == actor agent; R7 keep call events whose issue is
  null, assigned to the actor agent, or event.agent_id == actor agent
  (post-limit, no backfill, TS-shaped; lifecycleEvents unfiltered
  exactly as TS); R8 keep connections passing house
  `can_read_connection` (routes_tool_connection_read_views.rs:47)
  approximation. Null-overwrite merge edge (authz.ts:463) not
  replicated under the simplified filters.
- **U6 R3 test-call execution (substrate stub, W3-22b carries live
  transport).** POST always records an invocation (synthetic test
  session: run/issue/gateway null, connection set, agent=target,
  actor=caller). Single decide as target agent (caller identity in
  actor fields) — TS dual caller+target decide simplified when caller
  is board; when caller is an agent, decide twice (caller-as-actor
  and target-as-actor) and merge worst-wins (deny > require_approval
  > allow), recorded. Outcomes mirror TS envelopes with 200:
  allow → stub provider failure persisted, response
  `{decision:"allowed",invocationId,error:{message,reasonCode}}`;
  require_approval → signed pending action request (no interaction
  card, no issue), response `{decision:"ask_first",invocationId,
  actionRequestId}`; deny/rate_limited → `{decision:"off",
  invocationId,error:{message,reasonCode}}`. Server-minted
  idempotency `test-call:<uuid>` (retries create new invocations).
  Stamp `policy_explanation` with `{"testCall":true}` (+ source test
  in event metadata) — house is-test-origin predicate reads the stamp
  (plus TS field fallbacks). Approval of a test-origin request via
  the W3-22 approve route settles through the stub (failed/tool_error)
  — divergence from TS runApprovedTestInvocation live run, recorded.
  House signing always available → TS 500 `signing_secret_unconfigured`
  path dropped (divergence, cf. W3-22 U3).
- **U7 R2 connected-tools eligibility.** Builder opens TS
  `connectedMcpToolsForConnection` (tool-gateway.ts:1956/2191) at step
  1 and maps eligibility to house ops (catalog entries of the
  connection); if eligibility needs substrate that does not exist →
  ESCALATE with specifics. Decide per tool with agent-as-actor, empty
  arguments, consumeRateLimit=false; buckets allowed/ask_first/off.
  lastChanged per TS summarizeAccessLastChange (policies/profiles/
  entries/bindings updated_at + created_by_agent_id).
- **U8 R5 insert path.** New store op `create_policy_no_dedup`
  (same INSERT as `create_policy`, no name pre-check) so promotion is
  repeatable like TS. Writes sequential non-transactional (policy,
  audit event, call event, activity log) mirroring TS order.
  Service order: load AR (404 `Tool action request not found`) →
  status 422 → load invocation (404 `Tool invocation not found`) →
  policyDecision/catalog 422s → selector 422s → exact/action filter
  422s → threshold 422. Validate failures → 400 (see step 3 for exact
  body; minimal `{error:"Validation error"}` + issues if replicated).
  Response 201 raw policy row via house policy serializer.
- **U9 R7 ordering.** Call events: desc created_at, then id desc
  (deterministic pick; TS orders by createdAt only). Lifecycle via
  existing ops with new `connection_ids` param on the quarantine op.
- **U10 R8.** Code wins over plan text: guard is `connections:read`
  (tool-access.ts:1883), not audit. Apps order: connection
  created_at ASC, id ASC (deterministic pick; TS undefined). Totals
  recomputed route-side over filtered apps, distinct profileIds
  (route wins over service slice-sum).

## Store ops to add (step 0)

1. `list_invocations_by_run(company_id, run_id)` desc created_at.
2. `list_action_requests_by_invocations(company_id, &[Uuid])` unordered.
3. `list_call_events_by_run_invocations(company_id, run_id, &[Uuid])`
   desc created_at.
4. `list_call_events_by_connection(company_id, connection_id, limit)`
   all event types, desc created_at (+id desc tiebreak per U9).
5. `list_audit_lifecycle_quarantine`: add
   `connection_ids: Option<&[Uuid]>` param (update W3-22 caller to None).
6. `create_policy_no_dedup(company_id, &NewToolPolicy)`.
7. Scoped `can_assign_agent` helper (routes_access.rs) + tests.

Do NOT use `list_decisions` (wrong table) or `list_audit_feed_call_events`
for R6/R7 (wrong filters), per critic findings.

## Steps (each with its check)

0. Prereqs: ops 1–6 above + scoped decide (U3) + widen helpers.
   Check: `cargo test -p paperclip-db --test tool_gateway_execution_store`
   green; new routes_access unit tests for scoped assign
   (unscoped grant, ancestor-scoped grant, foreign agent deny,
   admin bypass); `cargo check -p paperclip-server` clean.
1. R1+R2 test-agents/access (U1, U3, U7): list = company agents passing
   assignable-status + scoped decide, orgDepth sort (builder reads TS
   :2401-2411 sort), emit `{agents:[{id,name,role,title,status,orgDepth}]}`;
   access = single-agent 403s + summarize buckets + lastChanged.
   Check: route tests pin shape/no-effectiveAccess, terminated/
   pending/foreign excluded even for admin, read-only (no invocation/
   audit rows written), lastChanged author attribution.
2. R3+R4 test-calls (U1, U2, U6): POST envelopes (allowed-stub/
   ask_first/off), GET status builder (always-keys per critic:
   parameters/durationMs/requestedAt/resolvedAt; phase mapping per TS
   buildTestCallStatus — builder reads tool-gateway.ts:11624).
   Check: route tests pin attribution (actor=caller, agent=target,
   run null), ask_first no-dispatch, off no-dispatch, GET waiting→
   done-after-approve (stub-failed), finding-4 negative (caller
   without tasks:assign on tested agent → 403), quarantined/
   unknown tool → 404 tool_not_found.
3. R5 trust-rule standalone (U4, U8): validate 400s, guard, full
   422 matrix (status/policyDecision/catalog/selectors/exact/action/
   threshold with exact TS messages), count loop with hash-set,
   201 raw row, audit+call-event+activity writes, repeatable.
   Check: route tests pin 201 shape, selector 422s, threshold 422,
   viewer 403, agent 403 message, second promotion succeeds (no dedup).
4. R6 run decisions (U1, U5): fence run (404 "Run not found"),
   derivations (latest event, decision/outcome/reasonCode fallbacks,
   denialReason, pending-only pendingAction), explicit serializer
   subsets (projection.ts:4/40/69).
   Check: route tests pin 200 shape, cross-company run 404, agent
   filter (U5), pendingAction present only when pending.
5. R7 connection activity (U5, U9): `{connectionId, events,
   lifecycleEvents, issues, actionRequests}`, limit clamp 1..100
   default 20, full toToolCallEvent serializer, lifecycle mapping
   reuse (W3-22 helper), issues map {identifier,title},
   actionRequests map {status,resolverDisplayName,resolvedByAgentId,
   resolvedByUserId}.
   Check: route tests pin separate-array shape, ordering, maps,
   cross-company identical-404, agent post-limit filter.
6. R8 apps attention (U5, U10): 4 reasons fixed order, per-connection
   aggregate, route totals distinct-profile, toConnection serializer.
   Check: route tests pin reason order/totals, signed-only pending
   count, profile_new_tools clears after review watermark, archived
   excluded.
7. Close-out: fmt, clippy `-D warnings` (db+server), regression
   lanes (new module lane + routes_tool_profiles +
   routes_tool_gateways + routes_tool_gateway_execution +
   tool_gateway_execution_store + tool_policies_store + phase13),
   ci.yml add new lanes, commit/push/CI on lane branch (standing
   exception; no tag, no VERSION — slice order). Clean target after.

## ESCALATE triggers

- Scoped tasks:assign grants inexpressible over house grant tables (U3).
- Connected-tools eligibility (U7) needs substrate that does not exist.
- Test-call live dispatch proves required by house-runnable TS tests
  (contradicts U6/W3-22b deferral).
- toConnection/policy serializers in house lack fields R5/R8 must emit
  and adding them breaks existing pinned tests outside this slice.
