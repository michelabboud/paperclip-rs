# Phase 5 Contract

Status: normative for implementation lanes. Date: 2026-12-09.
Base: Rust migration HEAD `checkpoint/0.1.5` (`036b348`, Phase 4
merged). Upstream reference: `/home/michel/projects/paperclip`.
Contracts inherited: `docs/plans/2026-12-09-phase4-contract.md`
(section 9 = ACP re-entry criteria; section 12 = plugin and MCP
deferrals), `docs/plans/2026-12-09-phase3-contract.md`,
`docs/plans/2026-12-09-phase2-vendor-adapter-contract.md`.

Global constraints (every lane): `CARGO_HOME=/tmp/pl-cargo-home`
for cargo; in-memory/temp SQLite only, never an existing DB (no
Postgres/Redis); loopback stubs bind `127.0.0.1:0` only, never
3100/10000; fake executables in temp dirs; no real vendor CLIs,
gateways, or model APIs in tests. Bypass/permission gates default
OFF and DENY; upstream approve-all defaults are never copied. No
fake/stub success paths: deferred items stay unregistered.

## 0. Decisions (normative tokens — exactly one per slice)

- MCP tranche 2 (section 4): `MCP2_IMPLEMENT=YES`
- ACP core, bounded and spike-gated (section 5):
  `ACP_IMPLEMENT=YES`
- Plugin completion, bounded sub-slices (section 6):
  `PLUGIN2_IMPLEMENT=YES`
- Cursor cloud HTTP adapter (section 7): `CURSOR_IMPLEMENT=YES`
- Paperclip runner / PRP (section 8): `RUNNER_IMPLEMENT=NO`

Spike clause (ACP only): the ACP slice is YES gated on the
section 5.6 fake-harness spike. On spike failure the slice ships
nothing at all — no client module, no vendor wiring, no catalog
change — and every vendor keeps a loud parse-time `Config` error
for `engine: "acp"` (section 5.7). Never a stub.

## 1. Authority and evidence base

Phase 4 contract (inherited wholesale; numbers cite it): section 4
(MCP tranche 1 shape, sections 4.2/4.5/4.6), section 7 (plugin
host slice, sections 7.2–7.5), section 9 (ACP re-entry (1)–(3) at
`:981-997`), section 12 (deferred table at `:1068-1082`), section
11 (cross-lane constraints, still in force).

Rust substrate (inspected at `036b348`):

- Trait/types unchanged: `ExecCtx`
  (`crates/paperclip-adapters/src/lib.rs:79`), `AdapterEvent`
  (`:156`, variants `Log/Spawn/Dispatched/Meta/Usage`),
  `ExecResult` (`:166`, `exit_code` is `Option<i32>`, no code
  field). `usage_value` helper
  (`crates/paperclip-adapters/src/vendor/cli_common.rs:666`);
  `terminate_group` is `pub(crate)` (`lib.rs:719`);
  `validate_session_id` (`cli_common.rs:532`).
- MCP: `PaperclipMcpServer` carries `agent_id` for tranche 2
  (`crates/paperclip-cli/src/mcp.rs:53-61`); `#[tool_router]` impl
  `:235`, `forward_get` `:92`, `tool_error` `:139`, free-form
  `CreateIssueParam` flatten pattern `:454-503`; `Client` has only
  `get`/`post_json` over generic `request`
  (`crates/paperclip-cli/src/client.rs:97-166`, 401 env-key retry,
  run-id header `:120`, redirect-none `:79`, no-proxy `:83`).
- MCP target routes exist: inbox-lite
  (`crates/paperclip-server/src/routes_core.rs:49`), approvals
  create `:83-84`, approve/reject/request-revision/resubmit
  `:87-94`; issue PATCH (`routes_issues.rs:35`), checkout `:39`,
  release `:40`, comments `:41-44`. No skills, heartbeat-context,
  documents, interactions, approval-subresource, or
  execution-workspace routes exist (`ROUTE_CATALOG`,
  `crates/paperclip-server/src/lib.rs:361`).
- ACP today: `kimi_local` loudly rejects `engine: "acp"`
  (`crates/paperclip-adapters/src/vendor/kimi.rs:81`, test `:569`);
  claude/codex/gemini/cursor/grok parses never read `engine`
  (silent-ignore defect this contract fixes either way).
  `run_child` closes stdin one-shot
  (`crates/paperclip-adapters/src/vendor/cli_common.rs:218`)
  and cannot drive a duplex ACP agent.
- Catalog: `CONCRETE_TYPES` 13 sorted types
  (`crates/paperclip-server/src/routes_adapters.rs:30`),
  `supportsAcp: false` uniform (`:101`), header rule: no `engine`
  field ever (`:7-11`). `cursor_cloud` already in
  `BUILT_IN_ADAPTER_TYPES` (`crates/paperclip-domain/src/lib.rs:356`)
  but has no concrete arm or catalog entry.
- Plugins: `PluginHost{config, manifests}` only
  (`crates/paperclip-server/src/plugin_host.rs:55-58`);
  `state.get` gated-but-unimplemented `:117-136`, catch-all
  `:137-140`, `required_capability` `:147`. `PluginManager::new`
  (`crates/paperclip-server/src/plugin_worker.rs:837`) builds
  `PluginHost::new(json!({}))`; `Supervisor::discover_full` scans
  immediate subdirs only (`:308`); `Discovered{manifest, root,
  worker_path}` (`:290`); `parse_package` `:921`. `AppState::new`
  builds the manager before the store move
  (`crates/paperclip-server/src/lib.rs:47-50`). Migrations
  `0001`-`0005` only (`crates/paperclip-db/src/lib.rs:33-48`);
  secret ops pattern `create_secret` (`lib.rs:3013`).
- Test harnesses: fake-exe `write_fake`
  (`crates/paperclip-adapters/tests/vendor.rs:64`); HTTP stubs on
  `127.0.0.1:0` (`crates/paperclip-adapters/tests/adapters.rs:176`,
  `crates/paperclip-cli/tests/mcp_stdio.rs:50`); fake python NDJSON
  plugin worker (`crates/paperclip-server/tests/plugins.rs:25`,
  `:82`), axum `oneshot` E2E (`:119`).

Upstream bodies (inspected; unprefixed paths are upstream):

- MCP tools/schemas: handlers
  (`packages/mcp-server/src/tools.ts:297` inbox-lite, `:488`
  createApproval, `:522` updateIssue, `:529` checkout, `:541`
  release, `:547` addComment, `:647` approvalDecision, `:678`
  apiRequest+guard `:682`); client headers/resolution
  (`packages/mcp-server/src/client.ts:78-93`); shared schemas
  `createApprovalSchema`
  (`packages/shared/src/validators/approval.ts:5-10`),
  `checkoutIssueSchema` (`validators/issue.ts:1143-1146`),
  `addIssueCommentSchema` (`:1295-1313`), `updateIssueSchema`
  (`:1078-1109`).
- ACP: spawn table gemini/kimi/claude/codex
  (`packages/adapter-utils/src/acpx-engine/execute.ts:905-912`),
  gemini `<0.33.0` flag rewrite (`:935` region, 2s probe),
  observed-only `onPermissionRequest` (`:4707`), `mcpServers: []`
  for the five builtins (`:2347`), runtime event mapping
  text_delta/tool_call/status/done (`:3324-3400` region),
  `usage_update` (`:5437`), cooperative `turn.cancel` (`:5385`);
  `ACPX_HANDSHAKE_TIMEOUT_MS=60000` (`constants.ts:13`),
  approve-all default that must NOT be copied (`constants.ts:3`),
  agent-id map (`constants.ts:71-77`). Raw wire lives in external
  acpx (`execute.ts:4731`); section 5 defines the wire normatively.
- Plugins: capability map state caps + ungated entities +
  http.fetch (`packages/plugins/sdk/src/host-client-factory.ts:405-424`);
  state params/results (`packages/plugins/sdk/src/protocol.ts:1718-1731`),
  entities params (`:1746-1768`), entity query
  (`packages/shared/src/types/plugin.ts:945-956`); state store
  5-part key/default namespace/asserts
  (`server/src/services/plugin-state-store.ts:16-190` region);
  scope kinds (`packages/shared/src/constants.ts:1846-1855`);
  UI containment/ready/no-ui (`server/src/routes/plugin-ui-static.ts:268-275`,
  `:437-451`); discovery + name filter + npm-install exec
  (`server/src/services/plugin-loader.ts:720`, `:1347`, `:1720`).
- Cursor cloud: HTTP client endpoints/payloads/limits
  (`packages/paperclip-runner/src/drivers/cursor-cloud/cloud-client.ts:30-130`,
  `:295-488`), driver `protocolVersion http+sse/v1`, usage:false
  (`cursor-cloud-driver.ts:103-106`, `:189`, `:604`); legacy SDK
  adapter stays out (`packages/adapters/cursor-cloud/src/server/execute.ts:535-537`).
- Runner/PRP: `execute()` is a coordinator-required error
  (`server/src/adapters/registry.ts:399-409`); PRP schemas are
  coordinator↔runnerd (`packages/paperclip-runner/protocol/README.md:3-16`,
  connect path `server/src/realtime/runner-prp-ws.ts:17`).

## 2. Dependencies (none new)

No new crate is added by any lane. MCP reuses pinned `rmcp`
(Phase 4 section 2) already in `crates/paperclip-cli`. ACP is
hand-rolled over `serde_json`/`tokio` already in the adapters
crate (this records the section 9(1) decision: hand-rolled wire,
no pin to live-verify). Cursor uses workspace `reqwest`
(`Cargo.toml:31`, features json/rustls/stream) already depended on
by `paperclip-adapters` (`crates/paperclip-adapters/Cargo.toml:13`),
with client builder shape mirroring `hermes_gateway.rs:912-914`
(redirect-none, no-proxy). Plugin lanes add no dependency
(`sqlx`, `serde_json` already present server-side).

## 3. Lane ownership and shared-file serialization

- Lane A (MCP tranche 2, section 4): `crates/paperclip-cli` only —
  edits `src/client.rs`, `src/mcp.rs`; extends
  `tests/mcp_stdio.rs`. Parallel with all other lanes.
- Lane B (ACP, section 5): `crates/paperclip-adapters` only, plus
  the `supportsAcp` flip in
  `crates/paperclip-server/src/routes_adapters.rs`. New
  `src/vendor/acp_client.rs`, `tests/acp_client.rs`; edits
  `src/vendor/mod.rs`, `src/lib.rs` (none expected), vendor
  `claude/codex/gemini/kimi/grok/cursor.rs`.
- Lane C (Cursor cloud, section 7): `crates/paperclip-adapters`
  plus catalog in `routes_adapters.rs`. New
  `src/vendor/cursor_cloud.rs`, `tests/cursor_cloud.rs`; edits
  `src/vendor/mod.rs`, `src/lib.rs` registry, `routes_adapters.rs`.
- Lane D (plugin state+entities DB/host, section 6A/6B):
  `crates/paperclip-db` + `crates/paperclip-server` `plugin_host.rs`
  and the `AppState::new` wiring line in `src/lib.rs`.
- Lane E (plugin UI+discovery, section 6C/6D):
  `crates/paperclip-server` `plugin_worker.rs`, `routes_plugins.rs`,
  `ROUTE_CATALOG` entry in `src/lib.rs`.

Serialization: B and C both edit `vendor/mod.rs`, adapters
`lib.rs` registry, and `routes_adapters.rs` — merge order C then
B, additive edits only (one `pub mod`/`pub use`, one registry arm,
catalog lines as specified). D and E both edit server `lib.rs` —
disjoint lines (D: `AppState::new` manager construction; E:
`ROUTE_CATALOG` entry), merge D then E. A is fully parallel.
Lanes B/C must not touch server files beyond the named catalog
edits; lanes D/E must not touch `routes_adapters.rs`.

Global test constraints as in the header. Regression: full
workspace suite green; Phase 4 tests change only where a section
below names the exact test flip (kimi engine test, plugin
state.get tests, catalog expectations, MCP tools/list count).

## 4. MCP tranche 2 — YES (exactly 7 new tools, 21 total)

Discharges Phase 4 section 12 rows `:1068` (POST writes whose
routes exist) and `:1070` for `paperclipUpdateIssue` only. Every
tool below forwards to a route verified present in section 1.
`tools/list` after this slice returns exactly the 14 tranche-1
names plus these 7. No other tool is registered.

| Tool | Params (camelCase) | REST | Rust client verb | Route anchor |
|---|---|---|---|---|
| `paperclipInboxLite` | `{}` (`tools.ts:297-301`) | `GET /api/agents/me/inbox-lite` | `get` (existing) | `routes_core.rs:49` |
| `paperclipCreateApproval` | `{companyId?, type, requestedByAgentId?, payload, issueIds?}` (`approval.ts:5-10`) | `POST /api/companies/{cid}/approvals` | `post_json` | `routes_core.rs:83-84` |
| `paperclipApprovalDecision` | `{approvalId, action, decisionNote?, payloadJson?}` (`tools.ts:193-198`, `:647-666`) | `POST /api/approvals/{id}/approve\|reject\|request-revision\|resubmit` | `post_json` | `routes_core.rs:87-94` |
| `paperclipCheckoutIssue` | `{issueId, agentId?, expectedStatuses?}` (`tools.ts:139-143`, `:529-538`) | `POST /api/issues/{id}/checkout` | `post_json` | `routes_issues.rs:39` |
| `paperclipReleaseIssue` | `{issueId}` (`tools.ts:541-544`) | `POST /api/issues/{id}/release` body `{}` | `post_json` | `routes_issues.rs:40` |
| `paperclipAddComment` | `{issueId, ...addIssueCommentSchema}` (`issue.ts:1295-1313`) | `POST /api/issues/{id}/comments` | `post_json` | `routes_issues.rs:41-44` |
| `paperclipUpdateIssue` | `{issueId, ...updateIssueSchema}` (`issue.ts:1078-1109`) | `PATCH /api/issues/{id}` | `patch_json` (new) | `routes_issues.rs:35` |

Normative forwarding rules (mirror upstream handlers read above):

- `paperclipApprovalDecision`: `approve|reject` →
  `{decisionNote}` (omit key when `decisionNote` is `None`,
  matching upstream `{decisionNote}` serialization via serde skip);
  `requestRevision` → `/request-revision` with `{decisionNote}`;
  `resubmit` → `/resubmit` with `{payload}` where payload is
  `payloadJson` parsed as JSON, or `{}` when absent/blank
  (`tools.ts:53-56`, `:660-663`). Unparseable `payloadJson` is a
  tool error before any request (`company_required`-style error
  result), never a silent `{}`.
- `paperclipCheckoutIssue`: body
  `{agentId, expectedStatuses}`; `expectedStatuses` defaults to
  `["todo","backlog","blocked"]` (`tools.ts:536`). Agent id
  resolution order: explicit `agentId` param, else server-state
  `agent_id` (`PAPERCLIP_AGENT_ID`, `mcp.rs:56-60`), else tool
  error with no request sent (upstream `resolveAgentId` throws,
  `tools.ts:535`). Empty/whitespace strings count as absent.
- `paperclipCreateApproval`, `paperclipAddComment`,
  `paperclipUpdateIssue`: free-form remainder pattern exactly as
  `paperclipCreateIssue` (`mcp.rs:454-473`): typed flatten struct
  (`#[serde(flatten)] fields: Map<String,Value>`), extract
  `companyId` (create) or `issueId` (comment/update), resolve the
  company via existing `resolve_company` (`mcp.rs:73`) where the
  path needs it, POST/PATCH the remainder verbatim. The Rust
  server validates; its 4xx surfaces via `tool_error` (`:139`).
  Upstream zod is not ported (Phase 4 section 4.5 deviation
  continues); missing `companyId` with no default is a tool error,
  no request.
- ID path segments go through existing `esc` (`mcp.rs:101`).
  All other tools take typed params (`Deserialize, JsonSchema`,
  `rename_all="camelCase"`) following tranche-1 structs (`:167ff`).

Client change (`crates/paperclip-cli/src/client.rs`, additive):

```rust
pub async fn patch_json(&self, path: &str, body: Value) -> ClientResult<Value> {
    self.request(reqwest::Method::PATCH, path, Some(body)).await
}
```

Same `request()` semantics (redirect-none, no-proxy, one 401
env-key retry, run-id header) — no new code path. `put_json` /
`delete_json` are NOT added this phase (their only consumers have
no Rust routes; section 10).

`mcp.rs` helpers (additive, mirroring `forward_get:92`):

```rust
async fn forward_post(&self, method: &str, path: String, body: Value)
    -> Result<CallToolResult, McpError>;
async fn forward_patch(&self, method: &str, path: String, body: Value)
    -> Result<CallToolResult, McpError>;
```

Each calls `post_json`/`patch_json` and maps `Err` through
`tool_error` with the real HTTP method string. New `#[tool]`
methods live in the existing `#[tool_router]` impl (`:235`); no
registry/list edit exists or is needed. Update the module doc
tranche count (`mcp.rs:26`) to 21 tools.

Explicitly NOT in tranche 2 (section 10 re-entry): the other 23
upstream tools missing Rust routes (skills, heartbeat-context,
documents ×5, interactions ×4, approval issues/comments/links ×4,
workspace runtime ×3), `paperclipApiRequest` (`tools.ts:678-688`;
needs PUT/DELETE verbs plus its guard — path starts with `/`, no
`..` — ported, never raw passthrough), and
`connections_search`/`connection_request` (runtime-tools token
URLs, `tools.ts:58-85`; control-plane key never substituted).

Tests (`crates/paperclip-cli/tests/mcp_stdio.rs`, extend): the
tranche-1 `tools/list` exact-set assertion flips to the 21-name
set. Per new tool against the `127.0.0.1:0` stub REST server:
assert method, path, Bearer header, run-id header when env set,
and body (decision mapping four ways incl. resubmit
payload-parse + blank→`{}` + malformed→error-no-request; checkout
default statuses, explicit agentId, env agentId fallback,
missing agentId→tool-error-and-stub-saw-nothing; create-approval
companyId extraction with remainder verbatim; update-issue sends
PATCH verbatim). Stub 404 surfaces as tool error, not success.
No port binds, no real server.

## 5. ACP core — YES, spike-gated (bounded core, deny-all)

Section 9 discharge: (1) this contract is the accepted
hand-rolled-wire design (section 2: no new dependency);
(2) the fake ACP harness is built and proven as the section 5.6
spike gate before any vendor wiring registers; (3) cuts are
reaffirmed in section 5.8. Minimum core (Phase 4 section 9):
spawn + initialize + session new/load + session/prompt +
notifications→Log + usage→Usage + cancel/kill. Vendors in scope
are exactly the spawn-table four (`execute.ts:905-912`):
`claude_local`, `codex_local`, `gemini_local`, `kimi_local`.
`acpx_local` tombstone (Phase 4 section 8) is unchanged.

### 5.1 New module and spawn (normative)

New file `crates/paperclip-adapters/src/vendor/acp_client.rs`
(`pub mod acp_client;` in `vendor/mod.rs`, pattern `:12/:24`):

```rust
pub(crate) struct SpawnSpec {
    pub program: std::path::PathBuf,
    pub args: Vec<String>,
    pub vendor: &'static str, // type_id, for Usage provider + errors
}
pub(crate) async fn resolve_builtin(
    vendor: &str, cwd: &std::path::Path, custom: Option<&str>,
) -> Result<SpawnSpec, AdapterError>;
pub(crate) async fn execute(
    ctx: &ExecCtx, spec: &SpawnSpec,
    events: mpsc::Sender<AdapterEvent>,
) -> Result<ExecResult, AdapterError>;
```

`execute` owns its child (NOT `run_child`, which closes stdin
one-shot): tokio `Command`, stdin/stdout/stderr piped and kept
open, `process_group(0)`, `env_clear` + `ctx.env` (existing
vendor pattern), `Spawn{pid}` event after spawn. A reader task
owns stdout lines; a locked writer owns stdin; stderr is drained
into a bounded tail scrubbed via `ctx.secret_values()` (existing
`ExecCtx` helper, `lib.rs:122`). Malformed lines are
dropped and logged to the stderr tail, never fatal.

Spawn resolution (`resolve_builtin`, mirroring
`resolveBuiltInAgentCommand` `execute.ts:898-919`):

- `claude`: `claude-agent-acp`; `codex`: `codex-acp` — ancestor
  `node_modules/.bin/<bin>` walk from `cwd` upward, else bare
  name on PATH (tokio does PATH lookup when no `/` present).
- `gemini`: `gemini --acp`, with version rewrite: run
  `gemini --version` (2s timeout, upstream
  `GEMINI_VERSION_PROBE_TIMEOUT_MS`), parse first `x.y.z`; if
  `< 0.33.0` use `--experimental-acp`; unparseable/timeout keeps
  `--acp` (upstream `geminiVersionSupportsNativeAcpFlag(null)`
  returns true, `execute.ts:943` region).
- `kimi`: `kimi acp`.
- Custom override: config `acpCommand` (string) wins for any of
  the four. Split on whitespace; a token containing any of
  `' " \` $ | & ; < >` or a newline/control char is a `Config`
  error (no shell, ever). Empty after trim is a `Config` error.
  No ancestor walk for custom commands.

### 5.2 Wire (normative shapes; NDJSON JSON-RPC 2.0, one per line)

Requests `{jsonrpc:"2.0", id, method, params}`; responses
`{jsonrpc:"2.0", id, result|error}`; notifications omit `id`;
server→client requests carry `id` and expect a response.
Pending map `id → oneshot` demuxes responses, notifications,
and server requests. State machine: `Spawned → InitSent →
SessionNew|SessionLoad → PromptSent → Streaming → TurnDone →
Settled`.

1. `initialize` params
   `{"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},"clientInfo":{"name":"paperclip-rs","version":<CARGO_PKG_VERSION>}}`.
   Await result with 60s timeout (`ACPX_HANDSHAKE_TIMEOUT_MS`,
   `constants.ts:13`); expiry kills the group and settles
   `exit_code 1, error "acp handshake timeout"`. Result
   `protocolVersion` must equal `1`, else settle error
   `"unsupported ACP protocolVersion"`. `agentCapabilities` /
   `authMethods` are read defensively; if `session/new` is
   rejected mentioning auth, settle with that error text — no
   auth flow exists in this slice.
2. Session: config `sessionId` present and
   `validate_session_id` (`cli_common.rs:532`) passes →
   `session/load {"sessionId":…,"cwd":…,"mcpServers":[]}`; on
   JSON-RPC error retry exactly once with `session/new`.
   Otherwise `session/new {"cwd":…,"mcpServers":[]}`. `cwd` is
   `ctx.cwd` as string. `mcpServers` is ALWAYS `[]` (upstream
   empties it for builtins, `execute.ts:2347`); config can never
   inject MCP servers into an ACP session this phase. Session
   result must carry `sessionId` (string) else settle error.
   Emit `Meta({"adapterType":<type_id>,"acpSessionId":…})`, then
   `Dispatched`, before prompting.
3. `session/prompt {"sessionId":…,"prompt":[{"type":"text","text":<ctx.prompt verbatim>}]}`.
   No `buildPrompt` templating, no instruction prefixing.
4. Notifications `session/update` params `{sessionId, update}`:
   - `agent_message_chunk` → `Log{stream:"stdout", chunk:<text>}`
     (upstream `text_delta` output channel, `execute.ts:3324`).
   - `agent_thought_chunk` → `Log{stream:"thought", chunk:<text>}`.
   - `tool_call` / `tool_call_update` → `Log{stream:"stdout",
     chunk:<JSON line {"type":"acp.tool_call","toolCallId":…,"title":…,"status":…,"text":…}>}`
     (upstream `acpx.tool_call` shape, `execute.ts:3333` region).
     Placeholder-title in-progress updates (`title` absent or
     `"tool call"`) are coalesced away only when a later update
     for the same `toolCallId` supplies a real title (upstream
     `execute.ts:3309-3343` region); simplest compliant form:
     buffer the latest placeholder per id and flush on resolve
     or turn end. Unknown update kinds are dropped (logged to
     stderr tail), never fatal.
   - `usage_update` params `{used, size, cost?, breakdown?}` →
     `Log` stdout JSON line `{"type":"acp.usage_update",…}`
     (upstream `acpx.status`, `execute.ts:3378` region) AND
     `Usage({"provider":<type_id>,"used":…,"size":…,"cost":…,"breakdown":…,"complete":false})`
     with absent fields as `null` (provisional checkpoint,
     `execute.ts:5437`).
5. Server→client requests:
   - `session/request_permission` → reply IMMEDIATELY
     `{"outcome":{"outcome":"cancelled"}}`. DENY-ALL, always:
     upstream observe-only `onPermissionRequest`
     (`execute.ts:4707`) becomes Rust deny; the approve-all
     default (`constants.ts:3`) is never copied, and no config
     key (including any dangerously-skip flag) auto-approves in
     this slice. Never wait on an operator; the turn continues
     with the denial recorded in the reply only.
   - Any other server→client request → JSON-RPC error
     `{"code":-32601,"message":"method not supported by paperclip-rs client"}`.
6. Prompt response `{stopReason, usage?}` is terminal. If any
   `usage_update` was seen, emit final `Usage` repeating the last
   values with `"complete":true`; if the response carries a
   `usage` object with `inputTokens`/`outputTokens` fields, map
   it through `usage_value` (`cli_common.rs:666`) instead and add
   `"complete":true`. Mapping: `end_turn` → `exit_code 0`;
   `cancelled` → `exit_code 1, error "cancelled"`
   (`timed_out:false` unless deadline fired); any other/absent
   stopReason (`refused`, `max_tokens`, …) → `exit_code 1,
   error <stopReason text or "acp turn ended without stopReason">`.
   JSON-RPC error on prompt → `exit_code 1, error <rpc message>`.
   `ExecResult` has no code field (`lib.rs:166`); strings collapse
   there (Phase 4 section 13 rule).

### 5.3 Cancel and timeout (honest settlement)

`select!` on `ctx.cancellation`, `effective_timeout`
(`lib.rs:138` region; config `timeoutSec` via existing vendor
helper), and the reader demux. Cancel: send notification
`session/cancel {"sessionId":…}`, grace `acpCancelGraceSec`
config (default 10s), then `terminate_group`
(`lib.rs:719`) SIGTERM→SIGKILL per that helper; settle
`exit_code 1, error "cancelled", timed_out:false`. Timeout:
same path, `timed_out:true, error "timed out"` (existing vendor
wording). Matches upstream cooperative-only `turn.cancel`
(`execute.ts:5385`) plus deadline/kill fallback
(`execute.ts:5290`, `:5373` regions): a hung agent can never
block settlement. Child EOF before prompt response →
`exit_code 1` with stderr tail excerpt as error.

### 5.4 Vendor integration (exact edits, post-spike only)

Each of `claude.rs` (`ClaudeConfig::parse:55`, execute `:253`),
`codex.rs` (`Config::parse`, execute `:413`), `gemini.rs`
(`GeminiConfig::parse:64`, execute `:251`), `kimi.rs`
(`KimiConfig::parse:68`, execute `:281`) gains:

```rust
pub(crate) enum Engine { Cli, Acp } // in acp_client.rs, shared
```

Parse rule (uniform, mirroring kimi `:81-92`): `engine` absent /
empty-after-trim / `"cli"` → `Engine::Cli`; `"acp"` →
`Engine::Acp`; any other value (incl. `"ACP"`, non-string) →
`Config` error `"<type> engine has invalid value; set engine \"cli\" or \"acp\" or remove it"`.
Store `engine: Engine` + `acp_command: Option<String>` +
`acp_cancel_grace_sec: Option<f64>` in each config struct.
`execute` branches at top: `if matches!(cfg.engine, Engine::Acp)
{ let spec = acp_client::resolve_builtin(TYPE_ID, &ctx.cwd,
cfg.acp_command.as_deref()).await?; return
acp_client::execute(ctx, &spec, events).await; }` before any
`build_argv`/`run_child`. `probe` stays shape-only for both
engines (config parses; for Acp additionally `resolve_builtin`
succeeds — custom command tokenizes, builtin name non-empty —
with NO spawn and NO version probe: the gemini version probe
runs only inside `execute`, never `probe`). Kimi's loud-error
branch (`kimi.rs:84-88`) is replaced by the Acp arm; its test
(`:569`) flips to accept + fake-agent run (section 5.6).
`adapter_from_config` (`lib.rs:1366` region) unchanged — same
type_ids, no new arm.

`grok.rs` (`:73`) and `cursor.rs` (`:50`) have no spawn spec in
the opened table (`resolveBuiltInAgentCommand` returns null for
them, `execute.ts:912`): uniform parse rule above EXCEPT `"acp"`
is a loud `Config` error `"<type> engine \"acp\" is not
supported; set engine \"cli\" or remove it"` (kimi Phase-4
wording). Silent-ignore ends for both types this phase
regardless of spike outcome (section 5.7).

Catalog (`routes_adapters.rs`, Lane B after Lane C): no `engine`
descriptor is ever emitted (header rule `:7-11` — `engine` stays
a free-form config JSON key). `catalog_entry` (`:87-105`):
`"supportsAcp": true` iff `type_id` is one of the four vendors,
else `false`. `CONCRETE_TYPES` unchanged by this lane.

### 5.5 Config keys (complete set for the ACP branch)

`engine` (`"cli"|"acp"`), `acpCommand` (string, section 5.1),
`acpCancelGraceSec` (number seconds, default 10, clamp 0..=120 —
out-of-range is `Config` error), plus each vendor's existing keys
for the CLI branch and `sessionId` (existing validated key where
the vendor already reads one; where a vendor does not read
`sessionId` today, the ACP branch reads it with
`validate_session_id` and invalid values are `Config` errors).
No other new keys. `dangerouslySkipPermissions` keeps its
existing CLI meaning only and MUST NOT approve ACP permission
requests (documented divergence in each vendor module doc).

### 5.6 Spike gate (runs before any vendor wiring)

Build `acp_client.rs` + a fake ACP agent harness first: temp-dir
python3 executable speaking the section 5.2 wire (records argv
and every inbound line to a capture file), driven through the
four vendors' custom `acpCommand`. The spike must prove, with
assertions on captured lines and `mpsc` events: (a) happy path
per vendor spawn argv (`claude-agent-acp`, `codex-acp`,
`gemini --acp`, `kimi acp` — fake records argv[0]/args);
(b) sequence `initialize → session/new|load → session/prompt`
with `mcpServers == []` and verbatim prompt text; (c)
`session/load` chosen when `sessionId` set, one retry to
`session/new` on load error; (d) permission request mid-turn
answered `cancelled` (never approved) and the turn still
completes `end_turn`; (e) handshake timeout (fake delays
initialize; test-only injected timeout via a crate-private
override field defaulting to 60s in production) settles error
and child pid is dead; (f) cancel mid-stream with fake ignoring
`session/cancel` settles cancelled after grace via kill, child
dead; (g) `usage_update` → provisional `Usage(complete:false)`,
terminal → `Usage(complete:true)`; (h) `stopReason:"refused"`
→ exit 1; (i) malformed stdout line dropped, turn completes;
(j) stdout purity (only JSON-RPC lines from client; diagnostics
stderr). Test-only timeout override is `#[cfg(test)]`-reachable
constructor parameter, never a config key. On any failure: STOP
— ship nothing from this lane (section 0 spike clause).

### 5.7 Spike-failure fallback (ships nothing)

If 5.6 fails: delete/never-land `acp_client.rs` wiring; kimi
keeps its Phase-4 loud `Config` error verbatim; claude/codex/
gemini gain the same loud error for `"acp"` (uniform parse rule
with Acp arm replaced by error); grok/cursor loud-reject as in
5.4; catalog flip does not land. Record spike evidence in the
lane commit for a follow-up contract.

### 5.8 Cuts reaffirmed (section 9(3); never stubbed)

No warm handles, no session-reuse store/fingerprint, no
skills/ephemeral-env prep, no remote/sandbox/bridge spawns, no
fs/terminal client capabilities, no MCP injection, no
buildPrompt templating, no stalled-tool watchdog (upstream 30min
class), no duplex-loss semantics, no auth flow, no
session/resume beyond load-or-new-once. Real vendor CLIs are
never invoked by tests; real-agent interoperability beyond the
fake harness is unproven residual risk, stated in the lane
commit.

### 5.9 Tests (`crates/paperclip-adapters/tests/acp_client.rs`, new)

The 5.6 harness becomes the committed suite (same cases a–j),
plus: gemini version-rewrite unit rows (0.32.x→experimental,
0.33.0→native, unparseable→native) against `resolve_builtin`
with a fake `gemini` script answering `--version`; custom
`acpCommand` metachar rejection; engine parse matrix per vendor
(cli/absent ok, acp branch, `"ACP"`/number/turbo `Config`
errors); grok/cursor `engine:"acp"` loud-error tests; catalog
test flip (`supportsAcp` true for the four, false elsewhere —
in `crates/paperclip-server/tests/adapters_catalog.rs`).
Existing CLI fake-exe tests (`tests/vendor.rs`) must pass
unmodified for `engine` absent/`"cli"`.

## 6. Plugin completion — YES (sub-slices A–D; rest NO-GO)

Discharges Phase 4 section 12 plugin rows `:1074-1076` for the
four named sub-slices only. Everything else in the plugin
surface stays deferred (section 6.5) with error envelopes, never
fabricated success. Worker→host auth is unchanged: capability
gate in `PluginHost::handle_request`
(`crates/paperclip-server/src/plugin_host.rs:97`), `plugin_id`
bound server-side from the worker session, never from params.

### 6A. DB state get/set/delete (Lane D)

Contract: params `{scopeKind, scopeId?, namespace?, stateKey,
value?}` (`protocol.ts:1718-1731`); `state.get`→
`plugin.state.read`, `state.set`/`state.delete`→
`plugin.state.write` (`host-client-factory.ts:405-407`); namespace
default `"default"`, 5-part key, get→null when absent, set asserts
plugin exists + rejects absent value (JSON null allowed), delete
idempotent (`plugin-state-store.ts:16-190` region); scope kinds
the 8-value list (`constants.ts:1846-1855`).

Migration `crates/paperclip-db/migrations/0006_plugin_state.sql`
(register in `MIGRATIONS`, `lib.rs:33`):

```sql
CREATE TABLE IF NOT EXISTS plugin_state (
  plugin_id TEXT NOT NULL,
  scope_kind TEXT NOT NULL,
  scope_id TEXT,
  namespace TEXT NOT NULL DEFAULT 'default',
  state_key TEXT NOT NULL,
  value_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS plugin_state_key_uq
  ON plugin_state (plugin_id, scope_kind, coalesce(scope_id, ''), namespace, state_key);
```

Deviation recorded: `plugin_id` is the manifest id TEXT (Rust has
no plugins table/FK; upstream UUID FK + `nullsNotDistinct`). The
expression unique index dedupes NULL `scope_id` rows on both
SQLite and PG.

Store ops in `crates/paperclip-db/src/lib.rs` (mirroring
`create_secret:3013` style, `?` binds, `fmt_time(now())` stamps):

```rust
pub async fn get_plugin_state(&self, plugin_id: &str, scope_kind: &str,
    scope_id: Option<&str>, namespace: &str, state_key: &str)
    -> StoreResult<Option<Value>>;
pub async fn set_plugin_state(&self, plugin_id: &str, scope_kind: &str,
    scope_id: Option<&str>, namespace: &str, state_key: &str, value: &Value)
    -> StoreResult<()>;
pub async fn delete_plugin_state(&self, plugin_id: &str, scope_kind: &str,
    scope_id: Option<&str>, namespace: &str, state_key: &str)
    -> StoreResult<()>;
```

All key matching uses `coalesce(scope_id,'') = coalesce(?,'')`
(portable NULL match, index-friendly). `set` is transactional
select-then-insert/update inside one `pool.begin()` transaction
(expression-index `ON CONFLICT` syntax differs per engine; do not
use it). Value stored as `serde_json::to_string(value)` (`"null"`
for JSON null); unparseable stored JSON on read is a
`StoreError::Database` (never a fabricated null).

Host wiring (`plugin_host.rs`): `PluginHost` gains
`store: Option<paperclip_db::Store>`; `new(config)` delegates to
new `with_store(config, store: Option<Store>)` (existing tests
compile unchanged). Add `STATE_WRITE_CAPABILITY =
"plugin.state.write"` (`:32` sibling); `required_capability`
(`:147`) maps `state.set`/`state.delete` to it. Dispatch:

- No capability → `CAPABILITY_DENIED` envelope (existing `:131`
  shape, message names the required capability).
- Capability held but `store` is `None` → `METHOD_NOT_IMPLEMENTED`
  (Phase-4 behavior; keeps no-store unit tests meaningful).
- Param validation before any store call: `scopeKind` must be one
  of the 8 kinds (stricter than upstream's text column — recorded
  divergence); `stateKey` required non-empty string; `namespace`
  absent/null → `"default"`, non-string → error; `scopeId`
  absent/null → `None`, non-string → error. Violations →
  `UNKNOWN_ERROR` (-32099) envelope.
- `state.set`: params must contain key `value` (any JSON incl.
  null) else `UNKNOWN_ERROR` "state.set requires value"; asserts
  manifest registered for `plugin_id` (upstream
  `assertPluginExists`, `plugin-state-store.ts:74`,`:133`) else
  `UNKNOWN_ERROR`. `state.get`/`state.delete` do not assert.
- Results: get → stored `Value` or `null`; set/delete → `null`.
  Store errors → `UNKNOWN_ERROR` envelope (message from
  `StoreError` Display, no SQL echo beyond existing mapping).

Manager wiring: `PluginManager::new_with_store(dir,
store: Option<Store>)` (`plugin_worker.rs:837` sibling) via
existing `with_config` (`:847`) with
`Arc::new(PluginHost::with_store(json!({}), store))`;
`PluginManager::new` delegates with `None`. `AppState::new`
(`crates/paperclip-server/src/lib.rs:47-50`) calls
`new_with_store(config.plugin_dir.clone(), Some(store.clone()))`
— signature unchanged.

Tests: flip `state_get_unimplemented_with_capability...`
(`plugin_host.rs:223`) into two tests (no-store still
unimplemented; with-store returns `null` for absent key). New
E2E in `crates/paperclip-server/tests/plugins.rs` (fake NDJSON
worker, in-memory SQLite, `oneshot`): set→get round-trip,
JSON-null value round-trip, delete→get null + delete again ok,
missing-value error code, deny without read/write caps (-32001),
allow with caps, two plugins same scope/key isolated, invalid
scopeKind error, value survives worker restart on same store,
unregistered-plugin set error. DB-level tests in
`crates/paperclip-db/tests/` (extend `store.rs` or new
`plugin_store.rs`): NULL scope_id dedupe (two sets, one row),
namespace default equivalence (`namespace` absent == `"default"`).

### 6B. Entities upsert/list (Lane D, with 6A)

Contract: ungated (`host-client-factory.ts:414-415`); upsert
params/result (`protocol.ts:1746-1768`, opened above); list query
`{scopeKind?, scopeId?, entityType?, externalId?, limit?,
offset?}` default limit 100 (`plugin.ts:945-956`;
`plugin-registry.ts:576-577`).

Migration `0007_plugin_entities.sql` (register after 0006):

```sql
CREATE TABLE IF NOT EXISTS plugin_entities (
  id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  entity_type TEXT NOT NULL,
  scope_kind TEXT NOT NULL,
  scope_id TEXT,
  external_id TEXT,
  title TEXT,
  status TEXT,
  data_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS plugin_entities_key_uq
  ON plugin_entities (coalesce(company_id, ''), plugin_id, entity_type, coalesce(external_id, ''));
```

Store ops:

```rust
pub async fn upsert_plugin_entity(&self, plugin_id: &str,
    company_id: Option<Uuid>, entity_type: &str, scope_kind: &str,
    scope_id: Option<&str>, external_id: Option<&str>,
    title: Option<&str>, status: Option<&str>, data: &Value)
    -> StoreResult<PluginEntityRow>;
pub async fn list_plugin_entities(&self, plugin_id: &str,
    scope_kind: Option<&str>, scope_id: Option<&str>,
    entity_type: Option<&str>, external_id: Option<&str>,
    limit: i64, offset: i64) -> StoreResult<Vec<PluginEntityRow>>;
```

Upsert is transactional select-by-`(coalesce(company_id,''),
plugin_id, entity_type, coalesce(external_id,''))` then
insert-or-update (new `new_id()` on insert, `updated_at` bump on
update). List filters are exact-match AND, ordered
`created_at, id`, `LIMIT ? OFFSET ?`.

Host dispatch: `entities.upsert`/`entities.list` ungated
(`required_capability` → `None`; `is_known_ungated` `:155` gains
both). No store → `METHOD_NOT_IMPLEMENTED`. Upsert validation:
`entityType` required non-empty, `scopeKind` in the 8-kind
allowlist, `data` required JSON object (absent/non-object →
`UNKNOWN_ERROR`); optional `title`/`status`/`externalId`/
`scopeId` strings-or-null. Recorded extension: optional
`companyId` param (not in upstream protocol params) accepted
pass-through, default `None`; present value must parse as the
store's company id type else `UNKNOWN_ERROR` (FK violation also
surfaces as `UNKNOWN_ERROR`, never success). Result record is
exactly the protocol shape `{id, entityType, scopeKind, scopeId,
externalId, title, status, data, createdAt, updatedAt}` (no
`companyId`/`pluginId` keys). List params per query above;
`limit` absent→100, clamped `0..=1000` (recorded deviation —
storage protection; upstream is unbounded), `offset` absent→0,
negative→0. Result is the array of the same record shape.

Tests: fake-worker upsert→list echo; cross-plugin isolation
(same type/externalId, two plugins); same externalId with
`companyId` NULL vs set coexists (two rows); re-upsert updates
in place (same `id`, new title/data); limit/offset page;
missing-`data` and bad-scopeKind errors; bogus `companyId`
error; no-store host → method-not-implemented.

### 6C. UI static serving (Lane E)

Contract: only `entrypoints.ui` plugins serve; ready-status and
company-access rules upstream (`plugin-ui-static.ts:268-275`);
uiDir resolved inside package root (`:106-166` region);
per-request realpath containment incl. symlinks else 403
(`:437-451`).

Route: `GET /_plugins/{id}/ui/{*path}` in `routes_plugins.rs`
(`routes()` `:28` sibling), handler `serve_plugin_ui`, gated
`actor.require_board()` like every sibling (stricter than
upstream general auth — deliberate; NO `is_auth_exempt` entry).
`{id}` is the manifest id (Rust ids are manifest strings;
upstream UUID-or-key lookup collapses to id only — recorded).
Add the `ROUTE_CATALOG` entry in
`crates/paperclip-server/src/lib.rs` (`:361` block):
`("/_plugins/{id}/ui/{*path}", &["GET"], "Serve plugin UI asset")`.

Manager accessor (`plugin_worker.rs`):

```rust
pub async fn ui_dir(&self, plugin_id: &str)
    -> Result<Option<PathBuf>, PluginError>;
```

Implementation: `discover_full` find `manifest.id == plugin_id`
(none → `Ok(None)`); `manifest.entrypoints.ui` absent → `Ok(None)`;
`canonicalize(root)` + `canonicalize(root.join(ui))` must satisfy
`starts_with(root)` and `is_dir`, else `Ok(None)`. Worker
entrypoint joining is NOT touched by this slice.

Handler: `ui_dir` `None` → 404 `ApiError::not_found`. Candidate:
`canonicalize(ui_dir.join(file_path))` — err → 404; not
`starts_with(canonical ui_dir)` → 403; not file → 404. Serve
bytes via `tokio::fs::read` (regular files only by the `is_file`
check). Content-Type allowlist: `js|mjs→text/javascript`,
`css→text/css`, `json|map→application/json`,
`html→text/html`, `svg→image/svg+xml`, `png→image/png`,
`jpg|jpeg→image/jpeg`, `gif→image/gif`, `woff2→font/woff2`,
`txt→text/plain`, `wasm→application/wasm`, else
`application/octet-stream`. `ETag: "<size:x>-<mtime_unix:x>"`
from metadata; matching `If-None-Match` → 304 empty. Recorded
deviations (follow-ups, section 10): no hashed-name immutable
split, no CORS header, no `devUiUrl` proxy, no
ready-status/company-access upstream rules (board gate replaces
them).

Tests (`plugins.rs`, `oneshot` against `app()`): temp plugin
`ui/index.js`+`ui/style.css` → 200 bytes + content-type;
`../secret`, `%2e%2e%2fsecret`, absolute-looking `/etc/passwd`,
symlink inside ui → outside tree: all refused (403/404, outside
bytes never served); manifest without `ui` → 404; unknown id →
404; anonymous → 401; ETag round-trip → 304.

### 6D. node_modules discovery widening (Lane E, discovery only)

Contract: npm dirs = `cwd/node_modules` (Rust: only the
configured dir's `node_modules` — no cwd scan, recorded) +
`<pluginDir>/node_modules`, name-filtered
(`plugin-loader.ts:720`, `:1720-1768` region); local scan
descends `@scope/*` (`:1659` region per Phase-4 lens).

Change (`plugin_worker.rs` `discover_full:308`): after local
roots, append roots from `<dir>/node_modules`: immediate
children that are dirs, plus `@<scope>` children (the scope dir's
immediate children). Each candidate goes through existing
`parse_package` (`:921`, unchanged manifest rules). Extend
`Discovered` (`:290`) with `package_name: Option<String>` read
from the same `package.json` parse in `parse_package` (no second
read; `None` for `manifest.json`-only packages). For
node_modules roots ONLY, require the upstream name convention:
`package_name` starts_with `"paperclip-plugin-"`, or matches
`@<scope>/plugin-*` (`isPluginPackageName`, `plugin-loader.ts:720`);
absent/non-matching name → skip (logged). Local roots stay
unfiltered (Phase-4 behavior preserved). Existing dedup
first-wins by manifest id (`:335` region) covers
local-vs-node_modules duplicates; roots sort order: local roots
first (sorted), then node_modules roots (sorted) — first-wins
therefore prefers the local copy.

NO execution: no `npm install` (`plugin-loader.ts:1347` execFile
stays unported), no network, no new route — `GET /api/plugins`
and start/stop work through the widened discovery as today.

Tests (`plugins.rs` discovery cases): layouts
`node_modules/paperclip-plugin-x` (found),
`node_modules/@acme/plugin-y` (found), `node_modules/random-lib`
with manifest but non-conforming name (skipped),
`node_modules/paperclip-plugin-x` without manifest (skipped),
duplicate id local + node_modules (local wins, one entry); start
the node_modules plugin via existing lifecycle fake.

### 6.5 Excluded plugin surface (NO-GO; error envelopes stay)

These keep today's `METHOD_NOT_IMPLEMENTED`/`UNKNOWN_ERROR`
envelopes (`plugin_host.rs:137-140`) — never `ok:true`:

| Excluded | Why now | Re-entry (all required) |
|---|---|---|
| `http.fetch` (`http.outbound`, `host-client-factory.ts:424`) | SSRF-complete upstream port is feasible but its success path cannot be E2E-tested under the loopback-only constraint (validator blocks private/loopback IPs by design) | Owner decision on a production-safe test seam (e.g. validator unit tests + fake resolver, no weakened SSRF) + allowlist/DNS-pin tests |
| `events.emit/subscribe/listLifecycle/acknowledgeLifecycle` | No plugin event bus; host→worker `onEvent` notifications absent — emit-to-nobody would be fake success | Real bus with delivery/fan-out tests against fake workers |
| `db.namespace/query/execute` (`protocol.ts:1734-1744`) | PG-schema-per-plugin model not portable to SQLite `AnyPool` | Engine-portability decision + isolation tests |
| `secrets.resolve` | Plugin grant/ref model absent (company secrets alone insufficient) | Grant model contract + deny/allow tests |
| `companies/projects/issues/agents/...` scoped APIs | Factory invocation-scope/company checks (`host-client-factory.ts:616` region) have no Rust analogue | Per-resource contract slices with scope checks |
| `localFolders.*` | Company-settings + filesystem trust boundary absent | Dedicated trust-boundary contract |
| tools/jobs/webhooks registration (host-side, loader) | Needs scheduler, tool registry/gateway, webhook routing+verification; `PluginManifest` lacks the fields (job sync upstream `plugin-loader.ts:2532` region) | Subsystem contracts first; manifest fields + activation tests |
| `config.get` per-company | Upstream resolves per-company `configJson`; Rust returns the seeded value (`plugin_host.rs:99`) | Per-company config store slice |
| npm install execution, `manifest.js` import, uninstall | Arbitrary lifecycle scripts + network fetch; JS import needs node hosting | Supply-chain/sandbox product decision; real-node worker slice (Phase 4 section 12) |
| UI hashed-immutable cache, CORS, `devUiUrl` | Follow-ups on 6C | Cache-policy decision; dev-proxy threat review |

## 7. Cursor cloud HTTP adapter — YES (new concrete type)

New concrete adapter `cursor_cloud` speaking the runner driver's
HTTP wire (NOT the legacy `@cursor/sdk` adapter, which has no
base URL and stays out). Satisfies Phase 4 section 12 re-entry
`cursor_cloud` row: a Rust-callable wire contract exists upstream
with a configurable base URL. `cursor_cloud` is already in
`BUILT_IN_ADAPTER_TYPES` (`crates/paperclip-domain/src/lib.rs:356`);
the local `cursor` CLI type (`vendor/cursor.rs`) is untouched.

### 7.1 Files and config (normative)

New file `crates/paperclip-adapters/src/vendor/cursor_cloud.rs`
mirroring `vendor/gemini.rs` shape (`TYPE_ID="cursor_cloud"`,
`Config::parse`, `<X>Adapter::{new,from_config}`, `probe`,
`execute`); `pub mod cursor_cloud;` + `pub use` in
`vendor/mod.rs`; one registry arm before the fallback in
`adapter_from_config` (`lib.rs:1366` region, Lane C first).

Config keys: `apiKey` (string; fallback `ctx.env["CURSOR_API_KEY"]`
per driver `environment?.CURSOR_API_KEY`,
`cursor-cloud-driver.ts:189`; missing/blank → `Config` error
`"cursor_cloud CURSOR_API_KEY is required"`), `baseUrl` (default
`https://api.cursor.com`; validate exactly like
`cloud-client.ts:295-298`: https, or http only for
localhost/127.0.0.1/[::1]; no userinfo/query/fragment; path must
be `/`; else `Config` error), `model` (string → `{"id":…}`),
`agentId` (resume target; non-empty trimmed string, else
`Config` error), `autoCreatePR` (bool, only sent when true),
`repos` (array passed through verbatim when present),
`mcpServers` (array passed through verbatim when present),
`envVars` (object of string→string only; non-string value →
`Config` error). `ctx.env` is NEVER auto-forwarded (cloud
egress must be explicit; recorded privacy cut). Secret values
(the api key above all) go through existing `secret_values`
scrubbing for every log/tail/error string.

### 7.2 Client (in-module, normative limits)

`CursorCloudClient{http, base: String, api_key: String}` built
per execute (no stored client): `reqwest::Client::builder()
.redirect(Policy::none()).no_proxy()` (mirror
`hermes_gateway.rs:912-914`). Helpers:

```rust
async fn json(&self, method: &str, path: &str, body: Option<Value>,
    idempotency_key: Option<&str>) -> Result<Value, CursorError>;
async fn stream_sse(&self, path: &str) -> Result<SseResponse, CursorError>;
```

Headers: `Authorization: Bearer <key>`, `Accept:
application/json` (SSE: `text/event-stream`), `Content-Type:
application/json` when body present, `Idempotency-Key` on
mutations (`cloud-client.ts:462-474`). Bounded reads: response
body cap 4 MiB, SSE frame cap 1 MiB, request body cap 2 MiB
(upstream defaults `cloud-client.ts:305-307`) — over-cap is an
execution error, never truncation-as-success. Non-2xx → error
carrying status only (body excerpt ≤512 chars, scrubbed);
redirects are errors (none policy). Timeouts: per-request 30s
via reqwest builder timeout mirroring upstream default; the
whole execute is bounded by `effective_timeout` + cancellation
(below). Typed serde response structs with required core fields
only (`id`, `status`, plus echoed ids checked against the
request where upstream checks them, `cloud-client.ts:457-460`);
unknown fields ignored; malformed → execution error
`"cursor_cloud invalid response"`.

### 7.3 Execute flow (normative)

1. Parse config; build client. Emit nothing yet.
2. Start: `agentId` configured →
   `POST /v1/agents/{agentId}/runs` body
   `{prompt:{text}, model?, mcpServers?, envVars?, mode:"agent"}`
   (`cloud-client.ts:321-327`, payload shape `:30-36`).
   Else `POST /v1/agents` body `{prompt:{text}, model?, env?,
   repos?, autoCreatePR?, mcpServers?, envVars?}` where `env` is
   sent only from config `env` object pass-through (bounded:
   config `env` must be an object; absent → omit field entirely,
   server default applies) (`:310-319`, `:38-52`).
   `Idempotency-Key: <ctx.run_id>` on this first mutation only.
   Response `{agent, run}` → emit
   `Meta({"adapterType":"cursor_cloud","agentId":…,"runId":…})`
   then `Dispatched`.
3. Stream `GET /v1/agents/{agentId}/runs/{runId}/stream`
   (`cloud-client.ts:410-455`): parse SSE frames (`event:`,
   `id:`, `data:` lines; multi-line data joined with `\n`;
   `:` comments ignored). Each event →
   `Log{stream:"stdout", chunk:<JSON {"type":"cursor_cloud.event","event":<name>,"data":<parsed-or-string>}>}`
   (legacy event-line spirit, `execute.ts:317-321`). Event
   `done` ends the stream. Stream error/EOF before `done` is
   NOT fatal: fall through to polling (step 4) — the run's own
   status is authoritative.
4. Poll `GET /v1/agents/{agentId}/runs/{runId}`
   (`cloud-client.ts:334-337`) every 2s until terminal status or
   deadline/cancel (stream `done` skips straight here for one
   final read). Statuses (`cloud-client.ts:1-3`):
   `CREATING|RUNNING|WAITING_FOR_BACKGROUND_WORK` non-terminal;
   `FINISHED` → if `result` non-empty emit it as final
   `Log{stdout}`; then best-effort `GET /v1/agents/{agentId}/usage?runId={runId}`
   (`:376-389`) → on success emit `Usage(usage_value(...))` with
   `provider:"cursor_cloud"`, `input_tokens=totalUsage.inputTokens`,
   `output_tokens=…outputTokens`,
   `cache_read_input_tokens=…cacheReadTokens`,
   `cache_creation_input_tokens=…cacheWriteTokens` (cost omitted —
   upstream `cost: null`, `cursor-cloud-driver.ts:604`; usage
   failure → no Usage event, one scrubbed stderr Log line, never
   fabricated numbers); settle `exit_code 0`.
   `ERROR|EXPIRED` → `exit_code 1, error "cursor_cloud run
   <STATUS>"` (+ result excerpt when present, scrubbed).
   `CANCELLED` → `exit_code 1, error "cancelled"`.
5. Cancel (`ctx.cancellation` fires): best-effort
   `POST /v1/agents/{agentId}/runs/{runId}/cancel`
   (`cloud-client.ts:339-342`, no idempotency key), abort
   stream/poll, settle `exit_code 1, error "cancelled",
   timed_out:false`. Effective timeout: same cancel attempt,
   settle `timed_out:true, error "timed out"`. Cancel before
   step 2 completes: no cancel call possible (no run id yet) —
   abort the in-flight request and settle cancelled.
6. Probe: shape-only — config parses (apiKey resolvable,
   baseUrl valid). NO network call (a probe must not hang on
   30s timeouts or spend API quota).

### 7.4 Catalog duties (Lane C)

`CONCRETE_TYPES` (`routes_adapters.rs:30`): insert
`"cursor_cloud"` sorted (after `"cursor"`, before
`"gemini_local"`); list becomes 14. `config_fields` arm:
`common_cli_fields` is NOT used (not a CLI adapter); fields in
pinned order: `apiKey` text (required=false, default null —
secret-valued key described, never defaulted/echoed, header rule
`:7`), `baseUrl` text (default `"https://api.cursor.com"`),
`model` text (no default), `agentId` text (no default),
`autoCreatePR` toggle (default `false`). No `env`/`envVars`/
`repos`/`mcpServers` descriptors (array/object-shaped keys are
never emitted, header rule). `supportsAcp` stays `false` for
this type.

### 7.5 Cuts (never stubbed)

No artifact listing/download (S3 host pin `cloud-client.ts:398`
unported), no `deleteAgent`, no `listModels` execution surface,
no `customSubagents`, no pool/machine env provisioning beyond
config pass-through, no SSE reconnect/`Last-Event-ID` replay
(single stream + poll fallback only), no dollar cost anywhere.

### 7.6 Tests (`crates/paperclip-adapters/tests/cursor_cloud.rs`, new)

Loopback stub HTTP server on `127.0.0.1:0` (std-thread pattern
from `tests/adapters.rs:176`) recording method/path/headers/body,
serving canned JSON + SSE frames. Cases: create→stream
(2 events + done)→poll FINISHED with `result` → exit 0, Meta
agent/run ids, Dispatched ordering, Usage tokens from stub
usage response, Authorization+Idempotency-Key asserted;
resume (`agentId` config) → POST `/runs` only, no `/v1/agents`
create; stream EOF without done → poll still settles FINISHED;
cancel mid-stream → stub saw POST cancel, settle cancelled;
timeout (`timeoutSec` small in config) → `timed_out:true`;
run `ERROR` → exit 1; malformed JSON body → invalid-response
error; `baseUrl` http non-loopback → `Config` error; probe with
unreachable loopback base + apiKey → ok (proves no network);
apiKey never appears in any captured log/event/error string.
No real network, no DNS, ports `127.0.0.1:0` only.

## 8. Paperclip runner / PRP — NO (no standalone-callable surface)

No `paperclip_runner` arm, catalog entry, or tool ships. Upstream
`execute()` is a deliberate coordinator-required error
(`server/src/adapters/registry.ts:399-409`, read above): the
adapter surface cannot run standalone by design. PRP is a
coordinator↔runnerd protocol (`packages/paperclip-runner/protocol/README.md:3-16`
language-neutral schemas; ticket + `connectUrl`
`server/src/services/native-runtime/runner-prp-coordinator.ts:347`;
WS path `/api/runner/v1/connect/` `runner-prp-ws.ts:17`) whose
upstream implementation pairs a durable control plane with a
standalone Rust `runnerd` binary — a mega-slice, not an adapter
registration. The name stays in `BUILT_IN_ADAPTER_TYPES`
(`crates/paperclip-domain/src/lib.rs:355`) and the
`ProcessAdapter` fallback behavior is unchanged; nothing is
stub-registered as a fake runner.

Re-entry criteria (all required, dedicated follow-up contract):
(a) coordinator decision — in-process Rust control plane vs
external `runnerd`, incl. ticket issuance and `connectUrl`
lifecycle read from the coordinator body; (b) PRP client spike
against a fake WS endpoint on `127.0.0.1:0` proving handshake,
version negotiation, and the `protocol/fixtures` accepted/
rejected cases; (c) provider mapping for the runnerd's agent
kinds (codex/opencode/claude-managed/agentcore/acpx/cursor-cloud
per `registry.ts:650` region) scoped to what the spike proves —
each provider lands only with its own fake-transport tests.

## 9. Cross-lane constraints (all lanes)

- No trait change: `Adapter`, `ExecCtx`, `ExecResult`,
  `AdapterEvent` keep Phase-3/4 shapes (`lib.rs:79`, `:156`,
  `:166`, `:178` region). Upstream-only fields collapse into
  `ExecResult.error` text or `Meta`/`Usage` JSON values; no lane
  invents a parallel channel.
- Permission/bypass gates default OFF and DENY. ACP permission
  requests are always denied (5.2); Cursor makes no bypass claim;
  plugin capabilities follow the manifest gate exactly (6A).
- No fake success: every deferred item (section 10) is absent —
  no arm, route, catalog entry, tool, or `ok:true` envelope.
  Spike failure in lane B ships nothing (5.7).
- Serialization per section 3 (C→B on adapters shared files;
  D→E on server `lib.rs`); additive edits only on shared files.
- Test hygiene per header: `CARGO_HOME=/tmp/pl-cargo-home`;
  `127.0.0.1:0` stubs, temp-dir fake executables, in-memory/temp
  SQLite only; nothing binds 3100/10000; no real vendor CLI,
  gateway, plugin worker (node), or model API invoked by tests.
- Secret hygiene: API keys and plugin state values never appear
  in logs, tails, envelopes, or catalog descriptors (existing
  `secret_values` scrubbing; cursor test asserts it).

## 10. Deferred slices and re-entry criteria (never registered)

| Item | Status this phase | Re-entry criteria (all required) |
|---|---|---|
| MCP tools needing absent routes: skills, heartbeat-context, documents ×5 (`list/get/revisions/upsert/restore`), interactions ×4, approval issues/comments/link/unlink, workspace runtime ×3 (`tools.ts:309-465`, `:554-645`) | Deferred; not in `tools/list` | Own server-route contract lands the route (store + handler + `ROUTE_CATALOG`), then the tool mirrors it with per-tool stub tests (Phase 4 rows `:1068-1070` continue) |
| `paperclipApiRequest` (`tools.ts:678-688`) | Deferred | `put_json`/`delete_json` verbs with identical `request()` semantics + upstream guard ported (leading `/`, no `..`, `/api`-relative) + guard tests incl. traversal rejection; never raw passthrough |
| `connections_search` / `connection_request` (`tools.ts:58-85`, `:272-289`) | Deferred | Runtime-tools token service exists in Rust (separate subsystem); heartbeat-only env URLs; control-plane key never substituted |
| ACP cuts (5.8): warm handles, reuse store, skills/env prep, remote/sandbox, fs/terminal caps, MCP injection, buildPrompt, stalled-tool watchdog, auth flow | Deferred; deny-all + empty `mcpServers` are the shipped behavior | Per-item contract reading the upstream body (`execute.ts` regions in section 1) + fake-harness cases; any permission-approval path needs its own gate contract (default stays DENY) |
| Plugin excluded surface (6.5 table) | Error envelopes only | Per-row criteria in 6.5 |
| Plugin UI follow-ups: hashed-immutable caching, CORS, `devUiUrl` proxy (`plugin-ui-static.ts:346`, `:462-468` regions) | Deferred; 6C ships ETag/304 only | Cache-policy + dev-proxy threat decisions |
| Cursor cuts (7.5): artifacts/download, deleteAgent, listModels, customSubagents, SSE reconnect | Deferred | Artifact slice incl. S3 host pin (`cloud-client.ts:398`) + bounded-download tests on loopback stub |
| Runner/PRP (section 8) | NO-GO this phase | Section 8 criteria (a)–(c) |
| Rust frontend / missing API groups (teams/skills catalogs, company import/export, decisions/responsibilities/cases, connections/environments/artifacts/chat/workspaces pages) | Out of Phase 5 scope; no `ui/` in this repo; server serves only external `PAPERCLIP_UI_DIR` when configured (`crates/paperclip-server/src/lib.rs:77-105`) | Own frontend contract; each API group lands server-first like the MCP B-list above |
| Real JS plugin workers (node fork) | Deferred (Phase 4 row `:1077` continues) | Interpreter decision + real-node smoke outside fake-exe harness, explicitly scoped |

## 11. Acceptance checklist

- [ ] Section 0 tokens honored exactly once each; spike clause
      honored (lane B ships all-or-nothing per 5.6/5.7).
- [ ] MCP: `tools/list` = exactly 21 names; 7 new tools forward
      per section 4 tables against the stub; `patch_json` is the
      only client-verb addition; no B/C-list tool registered.
- [ ] ACP (if spike passes): fake-harness cases a–j green in
      `tests/acp_client.rs`; permission always answered
      `cancelled`; `mcpServers` always `[]`; grok/cursor loud
      reject; `supportsAcp` true only for the four vendors; no
      `engine` in any catalog descriptor. (If spike fails:
      5.7 fallback shapes exact, kimi wording preserved.)
- [ ] Plugins: migrations 0006/0007 apply on fresh + 0005 DBs;
      state round-trip/isolation/restart + entities
      upsert/list/isolation proven against fake workers;
      UI serving traversal-safe (6C cases); node_modules
      discovery finds conforming packages only; every 6.5 row
      still answers an error envelope, never success.
- [ ] Cursor cloud: concrete arm + catalog entry (14 types);
      create/resume/stream/poll/cancel/timeout proven against
      the loopback stub; Usage only from real usage responses;
      apiKey absent from all captured output.
- [ ] Runner: no arm, no catalog entry, fallback unchanged;
      `paperclip_runner` still only a built-in name.
- [ ] No trait/`ExecCtx`/`ExecResult`/`AdapterEvent` change; no
      new dependency; gates default OFF/DENY; full workspace
      tests green under `CARGO_HOME=/tmp/pl-cargo-home`.
- [ ] Every section 10 item absent with re-entry criteria intact.
