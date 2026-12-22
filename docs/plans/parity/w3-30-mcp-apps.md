# W3-30 — MCP Apps views, context, messages, and tool calls

Frozen from the W3-30 research workflow (12 angles + critic + synthesis;
all parts read). TS bodies named below are the authority — read them
directly before coding each step; this plan pins scope and the critic
corrections.

TS sources: `server/src/routes/mcp-apps.ts` (200 lines, 5 routes),
`server/src/routes/tool-access.ts` POST tool-calls (:2499-2542, the 6th
route), `server/src/services/mcp-app-views.ts`,
`server/src/services/tool-call-progress.ts`,
`packages/shared/src/mcp-apps.ts` + `tool-call-progress.ts`,
`server/src/services/tool-gateway.ts` (`readMcpAppViewResource`
:12876-12925, `callMcpAppViewTool` :12933-12976), schema
`packages/db/src/schema/tool_access.ts` (:831-858 views, :390-393
catalog ui_meta/icons, :800-812 invocations), migrations
0473/0477/0484, tests `server/src/__tests__/mcp-apps.test.ts` (8 server
tests) + `tool-call-progress*.test.ts`.

Route count resolved: 5 routes physically in `mcp-apps.ts`, 6th
(`POST .../tool-calls`) in `tool-access.ts`. All six are board-only
(OpenAPI `BOARD_ONLY_OPERATIONS`); none is on the sandbox bridge
allowlist (keep them off Rust's too, if one exists).

## Decisions

- D1 Scope (smaller chunks, standing pattern): S0 schema/store +
  progress write/read ops; S1 views service + the 5 mcp-apps routes +
  detail live-read deferral; S2 tool-calls route reusing the W3-22
  recorded-execution governance shell. Live upstream MCP transport
  (resources/read, tools/call dispatch, progressToken notification tap,
  live WebSocket progress frames) is **deferred to W3-30b** on the shared
  W3-22b substrate, loudly in module headers. Run-context injection
  into the wake prompt is implemented as service functions in S1 but
  the heartbeat wiring is **W3-30c** unless a single obvious call site
  exists (then wire it in S2).
- D2 One table `tool_mcp_app_views` (migration 0101, house TEXT style),
  18 cols mirroring TS 0473+0477 exactly: id TEXT PK, company_id NOT NULL
  FK companies CASCADE, invocation_id NULL FK tool_invocations SET NULL,
  issue_id NULL FK issues CASCADE, run_id NULL FK heartbeat_runs
  SET NULL, agent_id NULL FK agents SET NULL, responsible_user_id TEXT
  NULL (plain), connection_id NOT NULL FK tool_connections CASCADE,
  catalog_entry_id NULL FK tool_catalog_entries SET NULL,
  application_name/tool_name/upstream_tool_name/resource_uri TEXT NOT
  NULL, tool_input TEXT NOT NULL DEFAULT '{}', tool_result TEXT NOT NULL,
  model_context TEXT NULL, model_context_updated_at TEXT NULL,
  created_at TEXT NOT NULL. NO status, NO updated_at, NO unique index.
  Indexes: (company_id, issue_id, created_at), (connection_id).
  Register in db lib.rs; bump `phase13_store.rs` only (100→101 + new
  assertion); other ledger files stay coordinator-owned (ESCALATE).
- D3 Store ops (db crate, W3-28/29 pattern): insert (id assigned),
  get(company,id), list_for_issue(company, issue) newest-200 by
  created_at DESC, set_model_context atomic distinct update (guarded
  `model_context IS ?` on canonical JSON text; service canonicalizes
  via parse+re-stringify so key order cannot split the dedupe — TS
  jsonb equality is key-order-insensitive), run_context candidates
  (model_context_updated_at NOT NULL, desc, limit 3), count for
  content-deletion (`app_views` was hardcoded 0 at lib.rs:26792 — wire
  the real count if the op is one query), comment attribution lookup
  (by client_request_id + company + issue + author; add a small op if
  none exists), progress: add `progress` to the invocation patch path
  (new `save_tool_invocation_progress(company, id, json)` with
  `completed_at IS NULL` guard), and `list_tool_call_progress`
  (running window + finished window, caps applied in service).
- D4 Views service (`services/mcp_app_views.rs`), mirroring
  `mcp-app-views.ts`:
  - `record_mcp_app_view(...)` best-effort: gate = catalog tool declares
    ui resourceUri (connection's catalog entry `ui_meta.resourceUri`
    non-empty) + connection_id present; skip when serialized result
    > 512KiB; application_name = catalog name ?? displayName ?? "App";
    swallow errors with a warn log (never fails the call). Wiring into
    the agent execution path: only if a single post-audit success call
    site is obvious in S2; otherwise the function lands tested but
    unwired (W3-30b), named in the header.
  - `list_for_issue`: newest 200 desc, reversed chronological; summary
    shape exactly {id, issueId, runId, connectionId, applicationName,
    toolName, upstreamToolName, resourceUri, toolInput, createdAt}.
  - `get`: summary + toolResult (detail shape adds `resource` in S1
    deferral — see D7).
  - `set_model_context`: normalize first (D5), atomic distinct update,
    returns changed bool; null clears both columns.
  - `run_context_for_issue` + `render_mcp_app_run_context`: newest 3 by
    model_context_updated_at; render = `## App context (untrusted)`
    heading + JSON-quoted blocks {app, tool, updatedAt, text?,
    structuredContent?} with the not-instructions line (read TS body
    for exact text).
  - `attribute_message`: comment lookup (clientRequestId + company +
    issue + author), age ≤ 10 min else Comment-not-found; logs
    `issue.mcp_app_message_sent` {commentId, viewId, applicationName,
    toolName}; no dispatch, no comment creation.
- D5 Model-context normalize (shared :289-308 — read body): schema
  {content?: blocks ≤64, structuredContent?: record} strict; text
  blocks only (type=="text") joined per TS rule; structuredContent
  carried; empty result ⇒ null (clear); serialized normalized JSON >
  16KiB ⇒ 413 `App context is larger than 16384 bytes`. PUT success
  200 `{updated}`; activity `issue.mcp_app_context_updated` only when
  changed, details {viewId, applicationName, toolName, cleared}.
  Messages schema {clientRequestId: uuid} strict ⇒ 400 on violation;
  success 201 `{commentId}` (handler wins over OpenAPI's 200).
- D6 Guard order (critic-corrected, load-bearing):
  - 5 mcp-apps routes: `readableTask` FIRST (assertBoard 403 → UUID /
    company-access / issue:read all collapse to 404
    `{error:"Task not found"}`) → only then Cache-Control: no-store
    (early error responses LACK it) → validate (400) → viewFor (404
    `{error:"View not found"}`) → viewerWhoMayComment (PUT/POST only).
    House note: Rust `require_board`/`require_company` texts differ
    from TS authz (pre-existing house divergence, accepted); the
    404-collapse SET and order must match. issue:read/issue:comment
    via `authorization::decide` if the variants exist (check at
    build); private-task gate must collapse to 404 exactly as TS.
  - viewerWhoMayComment: board actor with interactive source
    (Session | LocalImplicit in Rust BoardSource; TS also accepts
    cloud_tenant which has no Rust equivalent — divergence noted,
    do not invent a variant) + decide issue:comment; failures 403
    `Only a signed-in person viewing the task can do this` /
    `You can't comment on this task` (plain `{error}` bodies).
  - Tool-calls stack DIFFERS (no readableTask, no no-store):
    assertBoard → either UUID bad ⇒ 404 `View not found` → task
    readable else view=null ⇒ 404 `View not found` (unreadable task
    collapses into View-not-found, never Task-not-found) →
    boardMutationGuard equivalent for POST (house same-origin guard
    if one exists on this router; else named deferral) →
    managementGuard('connections:test', personal) equivalent (house
    connection-management guard if present; else deferral note) →
    validate {name 1..256, arguments?} strict → connection 404
    (`Tool connection not found` via accessible-resource collapse) →
    tools:use|tools:manage_connections (403 `Missing one of
    permissions: tools:use, tools:manage_connections`) → !agentId 403
    `This view's agent no longer exists` → assertCanTestAsAgent
    (agent in company + assignable status + decide tasks:assign;
    403 `This agent is not available for testing` / decision
    explanation). 501 `{error:"Tool gateway service is not
    configured"}` shape exists in TS when no gateway — Rust always
    has the shell, so no 501 arm (note).
- D7 Detail route deferral: after viewFor, connection missing/wrong
  company ⇒ 404 gateway `{error:"MCP connection not found",
  reasonCode:"connection_not_found"}` (mcp-apps sender drops details).
  Grant resolution + live resources/read are W3-30b: respond 501
  gateway `{error:"Live MCP app view fetch is not available yet.",
  reasonCode:"mcp_transport_unsupported"}`. Do NOT fake the
  mcp_app_view_not_accessible collapse without the grant substrate.
  (TS also maps invalid resource ⇒ 502 mcp_app_resource_invalid and
  >4MiB ⇒ 502 mcp_app_resource_too_large — W3-30b.)
- D8 Tool-calls execution: reuse the W3-22 recorded shell verbatim
  (`execute_recorded` test-call arms in
  routes_tool_gateway_execution.rs / routes_tool_connection_views.rs
  patterns): session issue_id = view.issue_id, stamps the
  mcpAppViewCall origin the shell already anticipates. Preconditions
  in service (callMcpAppViewTool): !agentId ⇒ 409
  `{error:"This view's agent no longer exists",
  reasonCode:"mcp_app_agent_missing"}` (defense-in-depth; route 403
  fires first); tool resolved by upstream name on the view's
  connection from the catalog, app-visible = ui visibility includes
  "app" (model-only ⇒ 404 `{error:"Tool \"X\" is not available to
  this app", reasonCode:"mcp_app_tool_not_found"}`). Ask-first held
  ⇒ HTTP 200 isError text `This action needs approval first. It was
  sent for review.`; execution error ⇒ 200 isError with the outcome
  message; stub dispatch (W3-22b absence) surfaces through the same
  isError conversion the shell already produces. Sender for this
  route spreads gateway details (tool-access sender), unlike the
  mcp-apps detail sender.
- D9 Progress read endpoint: GET listToolCallProgress semantics in
  service: running = completed_at NULL AND progress NOT NULL AND
  created_at ≥ now−24h, desc, cap 50; finished = completed_at ≥
  now−1h, desc, cap 50, done=true, missing progress ⇒ {progress:0}
  normalized. Snapshot fields: invocationId, runId, toolName,
  nativeToolName?, startedAt, done, progress{progress,total,message,
  updatedAt}. Normalize (shared tool-call-progress.ts): finite ≥0,
  total kept only if >0 and ≥ progress, message single-line ≤200
  chars. No reporter/token tap/live frame (W3-30b). Response array
  directly (read TS route for exact envelope).
- D10 Headers: no-store ONLY post-gate on the 5 mcp-apps routes
  (critic correction); tool-calls none. No ETag handling. Global
  10mb body limit is house-standard; 413 only from D5 rule.
- D11 Audit/activity names: `issue.mcp_app_context_updated`,
  `issue.mcp_app_message_sent` (entity/details per TS bodies at
  build). View recording itself writes no activity (TS records the
  tool-call audit in gateway; views are silent).
- D12 ROUTE_CATALOG: 6 rows, board. CI lanes: db
  `--test mcp_app_views_store`, server `--lib routes_mcp_app_views`.
  Content-deletion worker appViews phase + count: wire real count/
  delete if the phase body is a trivial query swap (read it at
  build); else leave stub and note.

## Steps

### S0 — migration 0101 + db store
Migration (D2) + ops (D3) + `crates/paperclip-db/tests/mcp_app_views_store.rs`
(insert/get/list order+200-bound at SQL level limit, set_context
distinct semantics incl. clear, run-context newest-3 selection,
progress save guard completed_at, progress list windows at SQL level,
FK cascades: issue delete cascades views, invocation delete sets null).
Bump phase13 to 101.
Check: `cargo test -p paperclip-db --test mcp_app_views_store` green +
phase13 migration test green.

### S1 — views service + 5 routes (detail deferral)
Service (D4/D5/D9-read half) + `routes_mcp_app_views.rs` with
readableTask/viewFor/viewerWhoMayComment (D6) for list, detail (D7
deferral), PUT model-context, POST messages, GET tool-call-progress.
Tests mirror TS server pins: recording gate (ui_meta-less tool records
nothing; >512KiB skipped), list chronological + summary fields,
cross-issue/company 404s, agent 403, private-task 404, context
dedupe (identical ⇒ updated:false + one log; key-reorder ⇒ false),
413 oversize exact text, clear via {}, board_key/agent 403 on writes,
messages own-recent 201 + log vs other/stale/unknown 404 + wrong-body
400, progress snapshot windows (seeded invocations), no-store
post-gate-only assertions.
Check: `cargo test -p paperclip-server --lib routes_mcp_app_views` green.

### S2 — tool-calls route
Guard stack (D6) + service call (D8) reusing the recorded shell.
Tests mirror TS: app-visible call 200 (stub isError after governance
until W3-22b — assert the isError conversion shape, not upstream
success), model-only 404, ask-first policy held ⇒ pinned approval
text, agent-actor 403, missing tools:use 403 exact text then granted
200-path, terminated agent 403, bad-uuid View-not-found collapse,
unreadable-task View-not-found (never Task-not-found), !agentId 403.
Wire record_mcp_app_view at the success call site if obvious (D4).
Check: same server lane green.

### S3 — close-out
ROUTE_CATALOG 6 rows, ci.yml lanes, worker count wiring if D12 allows,
`cargo fmt --check`, clippy db+server `-D warnings`, lanes green,
commit + push + `gh workflow run ci.yml --ref
lane/w2-42-recovery-actions`, watch CI.

## Explicitly deferred (loud, named follow-ups)

- W3-30b: live resources/read for detail (viewer grant resolution +
  collapse, 4MiB cap, session retry), live tools/call dispatch
  (shared W3-22b), progressToken injection + notifications/progress
  tap + reporter (250ms publish / 1s save) + heartbeat.run.tool_progress
  live frames over routes_live.rs.
- W3-30c: run-context injection into wake prompt (execution-configuration
  wiring), unless wired in S2 per D1.
- managementGuard/boardMutationGuard full-matrix parity if house
  equivalents are thinner (named at build), CloudTenant interactive
  source (no Rust BoardSource variant), OpenAPI spec 200-vs-201
  (wire stays 201). Standing residuals unchanged; coordinator
  ESCALATE for ledger bumps beyond phase13.
