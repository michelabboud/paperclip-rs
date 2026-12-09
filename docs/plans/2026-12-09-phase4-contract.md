# Phase 4 Contract

Status: normative for implementation lanes. Date: 2026-12-09.
Base: Rust migration HEAD `checkpoint/0.1.4` (`2091e5e`, Phase 3 merged).
Upstream reference: `/home/michel/projects/paperclip`.

## 0. Decisions (normative tokens — exactly one per slice)

- MCP stdio server (CLI subcommand): `MCP_IMPLEMENT=YES` (section 4).
  Gate: the rmcp compile spike in section 4.3 must pass before any
  tool is registered; on spike failure this slice is NO-GO and ships
  nothing (never a stub).
- Plugin host (bounded real-spawn slice): `PLUGIN_IMPLEMENT=YES`
  (section 7).
- ACP core (`engine=acp` lanes): `ACP_IMPLEMENT=NO` (section 9).
  No ACP execution surface ships; existing loud/ignored `engine`
  behavior from Phase 3 is unchanged.
- OpenClaw gateway: `OPENCLAW_IMPLEMENT=YES` (section 6), gated on
  the signature spike in section 6.5. On spike failure: no arm, no
  catalog entry (the pre-existing `ProcessAdapter` fallback stays;
  never a stub).
- Hermes local CLI: `HERMES_LOCAL=YES` (section 5).
- acpx tombstone parity: `ACPX_TOMBSTONE=YES` (section 8). Parity
  means always-error with the upstream shape; never a working
  adapter, never `ProcessAdapter` fallback.
- Still deferred, NOT registered aggregates: `cursor_cloud`,
  `paperclip_runner` (section 13). No trait/`ExecCtx`/`ExecResult`
  change in any lane (Phase 3 invariant continues).

## 1. Authority and evidence base

Phase 3 contract (inherited wholesale; section numbers below cite
it): `docs/plans/2026-12-09-phase3-contract.md`, especially its
section 13 (MCP re-entry criteria) and section 14 (deferrals this
contract supersedes only where stated).

Rust substrate (inspected at `2091e5e`):

- Trait/types: `ExecCtx`
  (`crates/paperclip-adapters/src/lib.rs:79`, fields `run_id,
  agent_id, company_id, config, cwd, env, timeout, prompt,
  cancellation`); `AdapterEvent`
  (`crates/paperclip-adapters/src/lib.rs:155`, variants `Log,
  Spawn, Dispatched, Meta, Usage`); `ExecResult`
  (`crates/paperclip-adapters/src/lib.rs:165`, fields `exit_code,
  signal, timed_out, error, stdout_tail, stderr_tail` — there is
  no error-code field); `Adapter` trait
  (`crates/paperclip-adapters/src/lib.rs:178`).
- Registry: `adapter_from_config`
  (`crates/paperclip-adapters/src/lib.rs:1359`), concrete arms
  `:1361` (process) through `:1371` (hermes_gateway), built-in
  `ProcessAdapter` fallback arm `:1372`. New concrete arms go
  before the fallback; registration order in the match is
  otherwise free.
- Shared runner: `run_child` and `LineParser`
  (`crates/paperclip-adapters/src/vendor/cli_common.rs:218`,
  `:62`); `check_bypass_denylist`
  (`crates/paperclip-adapters/src/vendor/cli_common.rs:586`) with
  `DENIED_BYPASS_FLAGS` (`:562`, includes `--yolo` at `:566`);
  `terminate_group` is `pub(crate)` in the adapters crate
  (`crates/paperclip-adapters/src/lib.rs:713`) and is not usable
  from the server crate.
- Vendor pattern to mirror: `crates/paperclip-adapters/src/vendor/gemini.rs`
  (`TYPE_ID`, `Config::parse` `:64`, `build_argv` `:129`,
  `<X>Adapter::new`/`from_config` `:209`/`:214`, `probe` `:233`,
  `execute` `:251`); module/re-export pattern
  `crates/paperclip-adapters/src/vendor/mod.rs:12` (pub mod) and
  `:24` (pub use).
- Built-in type list: `BUILT_IN_ADAPTER_TYPES`
  (`crates/paperclip-domain/src/lib.rs:350`) already contains
  `hermes_local` (`:360`) and `openclaw_gateway` (`:365`) and does
  NOT contain `acpx_local`. Section 8 adds `acpx_local`; sections
  5-6 need no domain edit.
- Catalog: `CONCRETE_TYPES`
  (`crates/paperclip-server/src/routes_adapters.rs:31`, 11 types,
  sorted), `common_cli_fields`
  (`crates/paperclip-server/src/routes_adapters.rs:189`),
  `config_fields` (`crates/paperclip-server/src/routes_adapters.rs:234`,
  `None` for non-concrete types). Descriptors never emit
  array/object-shaped keys, `engine`, `meta`, or secret values
  (file header `:7`).
- Server: `AppState { store, config, ready }`
  (`crates/paperclip-server/src/lib.rs:37`), `app()` merges routes
  (`crates/paperclip-server/src/lib.rs:68`, merges `:81`),
  `is_auth_exempt` (`crates/paperclip-server/src/lib.rs:171`),
  `ROUTE_CATALOG` (`crates/paperclip-server/src/lib.rs:353`),
  `Config::from_getter`
  (`crates/paperclip-server/src/config.rs:117`), strict bool
  parsing `parse_bool_env` (`crates/paperclip-server/src/config.rs:312`),
  test pattern `from_getter` over a `HashMap`
  (`crates/paperclip-server/src/config.rs:373`).
- CLI: `Command` enum (`crates/paperclip-cli/src/main.rs:53`),
  `build_client` (`crates/paperclip-cli/src/main.rs:246`),
  `resolve_company` (`crates/paperclip-cli/src/main.rs:269`),
  `print_value` (`crates/paperclip-cli/src/main.rs:286`),
  dispatch into `cmd_client` (`crates/paperclip-cli/src/main.rs:670`);
  `Client::new` (`crates/paperclip-cli/src/client.rs:70`,
  redirect-none `:78`, no-proxy `:82`), `get` (`:96`),
  `post_json` (`:100`), `request` with one 401 env-key retry
  (`:128`), run-id header `x-paperclip-run-id` (`:120`).
  `#[tokio::main]` is already in place, so the MCP arm is async
  with no runtime change.

Upstream bodies (inspected; line numbers are upstream unless
prefixed `crates/`):

- MCP: stdio-only bin `paperclip-mcp-server` = `./dist/stdio.js`
  (`packages/mcp-server/package.json:15`); env
  `PAPERCLIP_API_URL`/`PAPERCLIP_API_KEY` required,
  `PAPERCLIP_COMPANY_ID`/`AGENT_ID`/`RUN_ID` optional
  (`packages/mcp-server/src/config.ts:22`); 44 tools
  (`packages/mcp-server/src/tools.ts:270`); all tools forward via
  `requestJson` with Bearer auth and `X-Paperclip-Run-Id` on
  non-GET (`packages/mcp-server/src/client.ts:78`); the two
  `connections_*` tools POST to runtime URLs from
  `PAPERCLIP_RUNTIME_TOOLS_*` env instead of `/api`
  (`packages/mcp-server/src/tools.ts:58`).
- Hermes local: argv `chat -q <prompt>` then optional
  `-Q`/`-m`/`--provider`/`-t`/`--max-turns`/`-w`/`--checkpoints`/
  `-v`, always `--source tool`, unconditional `--yolo`, optional
  `--resume` and extra args
  (`packages/adapters/hermes/src/server/execute.ts:470`, `--yolo`
  at `:504`); session regex `^session_id:\s*(\S+)` (`:229`), token
  regex (`:235`), cost regex (`:239`), stderr error scan (`:332`).
- OpenClaw: ws/wss URL gate and connect timeout
  (`packages/adapters/openclaw-gateway/src/server/execute.ts:1076`,
  `:1086`); `connect.challenge` nonce (`:794`); protocol-4
  `connect` req (`:1279`), `agent` req (`:1334`), `agent.wait`
  (`:1363`); device auth: `devicePrivateKeyPem` PKCS8 (`:617`),
  `deviceId = sha256(raw public key)` hex (`:624`), v3 payload
  joined with `|` (`:601`), Ed25519 signature base64url (`:579`),
  `disableDeviceAuth` (`:1109`); agent events filtered by tracked
  run ids (`:1227`), usage from `agentMeta`/`meta` (`:930`).
- acpx tombstone: `execute` logs stderr, emits meta
  `{adapterType: acpx_local, command: acpx_local-retired}`, returns
  `exitCode 1`, `errorCode acpx_local_retired`, `provider acpx`
  (`server/src/adapters/registry.ts:326`); `testEnvironment`
  returns status `fail`, same code, plus a hint
  (`server/src/adapters/registry.ts:343`).
- Plugin host: local scan dir `~/.paperclip/plugins`
  (`server/src/services/plugin-loader.ts:87`), manifest shape
  (`packages/shared/src/types/plugin.ts:698`), worker fork with
  minimal env + `PAPERCLIP_PLUGIN_ID`
  (`server/src/services/plugin-worker-manager.ts:3112`), NDJSON
  framing (`packages/plugins/sdk/src/protocol.ts:2719`),
  `initialize` handshake with 15s timeout (`:3403`, `:102`),
  required methods `initialize,health,shutdown`
  (`packages/plugins/sdk/src/protocol.ts:1591`), shutdown drain
  10s → SIGTERM 5s → SIGKILL (`:105`, `:108`), crash backoff
  `1s * 2^n` cap 5m, max 10 per 10min (`:111`, `:120`), worker→host
  capability map (`packages/plugins/sdk/src/host-client-factory.ts:391`;
  `config.get`/`log` ungated `:393`/`:442`, `state.get` requires
  `plugin.state.read` `:405`), scoped API route dispatch
  (`server/src/routes/plugins.ts:1986`).

## 2. Dependencies (new pins; live verification recorded)

Every new crate below was live-checked against the crates.io API
(max_stable/newest/default + `updated_at`) by the Phase 4 lenses
and re-verified by the architect on 2026-12-09. Cache sightings
were not used as verification. Pins are exact (`=`) and
crate-local (precedent: adapters `nix` pin, CLI `libc` pin); no
workspace-table edit.

| Crate | Pin | Crate | Live evidence (2026-12-09) |
|---|---|---|---|
| `rmcp` | `=3.12.1` | `crates/paperclip-cli` | max_stable/newest/default 3.12.1, updated 2026-12-02; docs.rs page HTTP 200 (Lens 1) |
| `tokio-tungstenite` | `=0.30.0` | `crates/paperclip-adapters` | max_stable/newest/default 0.30.0, updated 2026-07-11 |
| `ed25519-dalek` | `=3.0.0` | `crates/paperclip-adapters` | max_stable/newest/default 3.0.0, updated 2026-07-06; `pem`/`pkcs8` features per docs.rs (Lens 3) |
| `nix` | `=0.32.0` | `crates/paperclip-server` | max_stable/newest/default 0.32.0, updated 2026-11-17; features `signal`, `process` mirror the adapters crate pin (which stays at 0.31; two minor versions in one workspace is accepted) |

Already in the workspace table (no new pin): `sha2`, `base64`
(`Cargo.toml:37`) for the OpenClaw lane, added as workspace
references in the adapters crate. Hermes, tombstone, and plugin
lanes add no dependency beyond `nix` above.

Feature selection is lane work verified against docs.rs for the
pinned version before first compile and recorded in the lane's
commit message: `rmcp` needs server + macros + stdio transport
features (Lens 1 inspected the 3.12.0 API:
`#[tool_router]`/`#[tool]`, `ServerHandler`/`serve`, stdio pairs;
the 3.12.1 compile spike in section 4.3 confirms);
`tokio-tungstenite` needs the client connect feature, and `wss`
only if a rustls feature exists under 0.30.0 (otherwise `wss`
URLs are a `Config` error this phase, section 6). If a named
feature does not exist under the pinned version, the lane records
the docs.rs evidence and applies the section's fallback — it
never silently bumps the pin.

## 3. Lane ownership and shared-file serialization

- Lane A (Hermes, section 5): new
  `crates/paperclip-adapters/src/vendor/hermes_local.rs`; edits
  `crates/paperclip-adapters/tests/vendor.rs` (drop `hermes_local`
  from the deferred-fallback assertions, add fake-exe tests).
- Lane B (OpenClaw, section 6): new
  `crates/paperclip-adapters/src/vendor/openclaw_gateway.rs`;
  edits `crates/paperclip-adapters/Cargo.toml`; new test file
  `crates/paperclip-adapters/tests/openclaw_gateway.rs`.
- Lane C (tombstone, section 8): new
  `crates/paperclip-adapters/src/vendor/acpx_local.rs`; edits
  `crates/paperclip-domain/src/lib.rs` (built-in list only).
- Shared adapters files (`vendor/mod.rs`, adapters `lib.rs`
  registry + re-exports, server `routes_adapters.rs` catalog):
  lanes A/B/C serialize on these files in merge order C → A → B.
  Each lane's edit is additive (one `pub mod`/`pub use` pair, one
  match arm, at most one `CONCRETE_TYPES` entry + one
  `config_fields` arm); no lane reformats another's lines.
- Lane D (MCP, section 4): `crates/paperclip-cli` only — new
  `src/mcp.rs`, edits to `src/main.rs`, `src/client.rs` (helpers
  only if needed), `Cargo.toml`; new test file
  `crates/paperclip-cli/tests/mcp_stdio.rs`. Fully parallel with
  A/B/C/E.
- Lane E (plugins, section 7): `crates/paperclip-server` only —
  new `src/plugin_worker.rs`, `src/plugin_host.rs`,
  `src/routes_plugins.rs`; edits to `src/lib.rs`, `src/config.rs`,
  `Cargo.toml`; new test file `crates/paperclip-server/tests/plugins.rs`
  (module unit tests in the new files). Fully parallel except it
  must not touch `routes_adapters.rs`.

Global test constraints (all lanes): `CARGO_HOME=/tmp/pl-cargo-home`
for every cargo invocation; in-memory or temp-file SQLite only,
never an existing database (no Postgres/Redis); loopback stubs
bind `127.0.0.1:0` only — never ports 3100/10000; fake executables
live in temp dirs; no real vendor CLIs or model APIs; permission
bypass gates default OFF.

## 4. MCP stdio server — GO (`MCP_IMPLEMENT=YES`)

This section discharges Phase 3 section 13 re-entry: (a) rmcp
latest stable is live-verified and pinned (`=3.12.1`, section 2);
(b) the transport spike is section 4.3; (c) the placement decision
is section 4.1.

### 4.1 Placement (product decision, normative)

The server ships as a CLI subcommand, `paperclipai mcp`, speaking
MCP over stdio from the existing `paperclipai` binary — not as a
standalone `paperclip-mcp-server` binary and not as an HTTP
route. Rationale: the transport is byte-identical to upstream
(stdio JSON-RPC), while packaging reuses the existing binary,
`Client`, base-URL/key resolution, and company scoping instead of
duplicating them in a second binary. Documented divergence from
upstream: invocation name and packaging only; no HTTP MCP
endpoint exists upstream or here, and none is inferred. A
standalone-bin alias reusing the same module is deferred
(section 12).

### 4.2 Module shape and signatures

New file `crates/paperclip-cli/src/mcp.rs`:

```rust
/// MCP stdio server state: the shared REST client plus the
/// resolved default company (CLI global / env), overridable per
/// tool call by an explicit `companyId` argument.
#[derive(Clone)]
pub struct PaperclipMcpServer {
    pub client: crate::client::Client,
    pub default_company: Option<String>,
}

/// Run the stdio MCP server until stdin closes. All diagnostics
/// go to stderr; stdout is protocol-only.
pub async fn run_mcp(server: PaperclipMcpServer) -> anyhow::Result<i32>
```

`run_mcp` constructs the rmcp service with the stdio transport
(pinned-version API confirmed by the section 4.3 spike) and
serves until the transport closes. Tool handlers are
`#[tool]` methods on `PaperclipMcpServer` (tool-router macro per
the pinned rmcp API), each a thin forward to `Client` — no
business logic in this crate.

`main.rs` wiring: add a `Mcp` variant to `Command`
(`crates/paperclip-cli/src/main.rs:53`) with no required
arguments (connection config comes from the existing globals/env,
section 4.4); dispatch calls `cmd_mcp` before the `cmd_client`
fallback (`crates/paperclip-cli/src/main.rs:670`), building the
client via `build_client` (`:246`) and the default company via
`resolve_company` (`:269`) when resolvable. The `Mcp` arm must
never pass through `print_value` (`:286`): stdout is reserved for
the protocol stream.

`client.rs`: tranche 1 needs only the existing `get`
(`crates/paperclip-cli/src/client.rs:96`) and `post_json`
(`:100`). No new verb is added this phase; if a handler needs
query encoding, add a small helper next to `get`/`post_json`
without changing `request` semantics (redirect-none, no-proxy,
one 401 env-key retry, run-id header on every request when set —
HTTP headers are case-insensitive, so lowercase
`x-paperclip-run-id` at `:120` is equivalent to upstream
`X-Paperclip-Run-Id`).

### 4.3 Spike gate (runs before any tool is written)

With `CARGO_HOME=/tmp/pl-cargo-home`: add the pinned `rmcp`
dependency, fetch, and compile a minimal server exposing one
tool; drive it over an in-memory duplex (or subprocess stdio)
with `initialize` + `tools/list` + one `tools/call` against a
`127.0.0.1:0` stub REST server; assert the stub saw the Bearer
header and the envelope round-trips. Lens 1 inspected the 3.12.0
API (`#[tool_router]`/`#[tool]`, `ServerHandler`/`serve`, stdio
pairs, duplex test pattern); 3.12.1 is a patch release and the
spike confirms or adapts to the 3.12.1 docs.rs API. If the
pinned version cannot provide a stdio server transport, this
slice is NO-GO: ship no `Mcp` variant, no dependency, no stub —
and record the evidence for a follow-up contract. Version bumps
to chase an API are out of scope without fresh live verification.

### 4.4 Configuration

Resolution order reuses the CLI's existing resolvers (globals
first, then env). The MCP lane additionally accepts the upstream
env names when the CLI globals are unset:

- Base URL: existing base resolution; fallback env
  `PAPERCLIP_API_URL` (upstream `config.ts:22`; upstream appends
  `/api` — the Rust `Client` base already denotes the API root,
  so the lane documents the exact join it uses and tests pin it).
- API key: existing key resolution; fallback env
  `PAPERCLIP_API_KEY`.
- Company: `resolve_company` result (global `--company-id` or
  `PAPERCLIP_COMPANY_ID`); per-call `companyId` argument wins.
- Run id: env `PAPERCLIP_RUN_ID` into `Client` run-id when the
  CLI has none; agent id env `PAPERCLIP_AGENT_ID` is accepted and
  carried in server state for tranche-2 tools (no tranche-1 tool
  requires it).

Missing base URL or API key is a hard error: nonzero exit, message
on stderr, nothing on stdout (protocol purity is tested).

### 4.5 Tool tranche 1 (exactly these 14)

Thirteen reads + one write; every path below exists in the Rust
`ROUTE_CATALOG` (`crates/paperclip-server/src/lib.rs:353`):

- `paperclipMe`
- `paperclipListAgents`
- `paperclipGetAgent`
- `paperclipListIssues`
- `paperclipGetIssue`
- `paperclipListComments`
- `paperclipGetComment`
- `paperclipListProjects`
- `paperclipGetProject`
- `paperclipListGoals`
- `paperclipGetGoal`
- `paperclipListApprovals`
- `paperclipGetApproval`
- `paperclipCreateIssue` (the only write; POST via `post_json`)

Parameter names, optionality, and REST paths mirror the upstream
handlers in `packages/mcp-server/src/tools.ts:270` and the
forwarding rules in `packages/mcp-server/src/client.ts:78`. The
lane reads those bodies before coding each tool (upstream
shared zod payload schemas were not opened by the lenses; for
tranche 1 the lane mirrors handler-level params and records any
deviation in `mcp.rs` docs). Non-2xx REST responses surface as MCP
tool errors carrying the status and body (upstream
`PaperclipApiError`, `client.ts:102`); the server never fabricates
a success payload.

Explicitly not in tranche 1 (section 12 re-entry): the remaining
30 upstream tools — heartbeat-context-dependent tools (Rust
catalog has no route), documents/skills/interactions/
workspace-runtime/approval-subresource tools (no Rust route),
write tools needing PATCH/PUT/DELETE verbs the `Client` lacks
(`paperclipUpdateIssue`, `paperclipUpsertIssueDocument`,
`paperclipUnlinkIssueApproval`, generic `paperclipApiRequest`),
server-present POST writes deferred to tranche 2
(`paperclipCheckoutIssue`, `paperclipReleaseIssue`,
`paperclipAddComment`, `paperclipCreateApproval`,
`paperclipApprovalDecision`, `paperclipAddApprovalComment`,
`paperclipLinkIssueApproval`, interaction confirmations), and
`connections_search`/`connection_request` (runtime-token service
URLs, `tools.ts:58` — a different subsystem, never proxied
through the control-plane key).

### 4.6 Tests (`crates/paperclip-cli/tests/mcp_stdio.rs`)

Subprocess harness (existing `CARGO_BIN_EXE_paperclipai` pattern
in `crates/paperclip-cli/tests/cli.rs`): spawn `paperclipai mcp`
with temp `HOME`, env pointing at a `127.0.0.1:0` stub REST
server; write JSON-RPC lines on stdin; assert on stdout lines.
Cases: `initialize` handshake fields; `tools/list` returns
exactly the 14 tranche-1 names; each read tool forwards the
expected method/path with Bearer auth (stub captures headers,
including run-id when env set); `paperclipCreateIssue` POSTs the
caller body verbatim; stub 4xx surfaces as a tool error (not
success JSON); missing `PAPERCLIP_API_URL`/key exits nonzero
with empty stdout; a diagnostic triggered mid-session writes to
stderr only. No test binds 3100/10000 or follows env proxies
(the `Client` is already no-proxy).

## 5. Hermes local CLI — GO (`HERMES_LOCAL=YES`)

Phase-2-style `run_child` adapter; no new dependencies. New file
`crates/paperclip-adapters/src/vendor/hermes_local.rs`, mirroring
`vendor/gemini.rs`:

```rust
pub const TYPE_ID: &str = "hermes_local";

pub struct HermesLocalAdapter { /* parsed config, a la GeminiAdapter */ }

impl HermesLocalAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError>;
    pub fn from_config(config: Value) -> Result<Self, AdapterError>;
}
// Adapter::type_id / probe / execute per the gemini shapes
// (`crates/paperclip-adapters/src/vendor/gemini.rs:209`, `:233`, `:251`).
```

Wiring (Lane A, then shared-file edits per section 3):
`pub mod hermes_local;` + `pub use hermes_local::HermesLocalAdapter;`
in `crates/paperclip-adapters/src/vendor/mod.rs:12`/`:24`;
re-export from adapters `lib.rs`; match arm
`"hermes_local" => Ok(Arc::new(HermesLocalAdapter::new(config)?))`
in `adapter_from_config` before the fallback at
`crates/paperclip-adapters/src/lib.rs:1372`. No domain edit
(`hermes_local` already in `BUILT_IN_ADAPTER_TYPES`,
`crates/paperclip-domain/src/lib.rs:360`); after this arm,
`hermes_local` must never reach the `ProcessAdapter` fallback —
update the deferred-type assertions in
`crates/paperclip-adapters/tests/vendor.rs` accordingly. Catalog:
section 10.

### 5.1 Config contract (normative picks)

Upstream-conflict resolutions are pinned here so tests are
deterministic:

- Command: `hermesCommand` | `command` | `hermes` (first non-empty
  trimmed wins), default `hermes`.
- `model`: default `"auto"`. `-m <model>` is passed whenever the
  model string is non-empty (upstream `execute.ts:470` region
  pushes `-m` for any truthy model, including `"auto"`); an empty
  model omits `-m`. `validate_model` rules apply
  (`crates/paperclip-adapters/src/vendor/cli_common.rs:550`).
- `provider`: when non-empty and not `"auto"`, pass
  `--provider <provider>`; `"auto"`/empty omits it (upstream
  `:479`). No provider auto-detection from
  `~/.hermes/config.yaml` (upstream `:406` region) this phase;
  no `VALID_PROVIDERS` enum validation this phase (free-form
  trimmed string, section 12 re-entry).
- `quiet`: default `false`; `-Q` only when `quiet == true`.
  (Upstream code checks `=== true` at `execute.ts:469` while its
  config schema defaults `true` at `config-schema.ts:80`; the
  code behavior wins and is pinned here.)
- `timeoutSec`: when set, it wins via the existing
  `effective_timeout` path (`crates/paperclip-adapters/src/lib.rs:137`);
  when unset, only `ctx.timeout` applies. The upstream 1800s
  default is NOT adopted (documented divergence). `graceSec`:
  config override, default 10 (upstream `shared/constants.ts:15`).
- `maxTurnsPerRun` → `--max-turns <n>` when > 0.
- `toolsets` | `enabledToolsets` → `-t <value>` (single argv
  element) when non-empty.
- `persistSession`: default `true`. When false, `--resume` is
  never passed and no session id is emitted (upstream `:362`,
  `:654`). When true, a validated merged-config `sessionId`
  (`validate_session_id`,
  `crates/paperclip-adapters/src/vendor/cli_common.rs:532`) →
  `--resume <id>`.
- `worktreeMode` → `-w`; `checkpoints` → `--checkpoints`;
  `verbose == true` → `-v` (each only when truthy).
- `dangerouslySkipPermissions` (Rust gate, default OFF): the
  only condition under which `--yolo` is emitted (exactly once,
  deduped against `extraArgs` per the `cli_common` contract).
  Upstream emits `--yolo` unconditionally (`execute.ts:504`);
  with the gate closed the token is omitted, and operator
  `args`/`extraArgs` containing `--yolo` are rejected by
  `check_bypass_denylist`
  (`crates/paperclip-adapters/src/vendor/cli_common.rs:586`,
  flag at `:566`).
- `args`/`extraArgs`: denylist-checked like every vendor lane,
  appended after all built flags.

### 5.2 Argv and prompt handling (normative)

Argv order: `chat -q <prompt>`, then `-Q` (quiet), `-m <model>`,
`--provider <p>`, `-t <toolsets>`, `--max-turns <n>`, `-w`,
`--checkpoints`, `-v`, `--source tool` (always), `--yolo` (gate
only), `--resume <id>`, then operator `args`/`extraArgs`. This is
the fifth documented prompt-in-argv exception (Phase 3 had
four): `ctx.prompt` is passed verbatim as the single `-q`
argument; upstream `buildPrompt` templating (`execute.ts:149`)
is NOT ported, and stdin is closed-empty via `run_child` (the
fake-exe tests prove stdin carries nothing).

### 5.3 Parsing (normative)

Stdout `LineParser` (`HermesParser`, gemini-shaped):

- Session: `^session_id:\s*(\S+)` (upstream `execute.ts:229`;
  legacy form `:232` also accepted), validated, first valid wins,
  emitted via the standard meta/output-session path; suppressed
  entirely when `persistSession == false`.
- Token usage: upstream token regex (`execute.ts:235`) →
  `Usage` event via `usage_value`/`UsageFields` (cli_common).
- Cost: upstream cost regex (`execute.ts:239`) → `costUsd` in the
  usage payload when present.

Post-run stderr scan (the stdout `LineParser` never sees stderr):
if `stderr_tail` contains a line matching
`error|exception|traceback|failed` (case-insensitive, upstream
`execute.ts:332`), the first five matching lines surface in
`ExecResult.error` when the exit is non-zero; otherwise (exit
non-zero, no stderr match) the error text is the trailing output
per the common vendor settle (upstream `execute.ts:628` shape).
Auth/secret scrubbing stays with `ExecCtx::secret_values`
(`crates/paperclip-adapters/src/lib.rs:121`).

Probe: version-spawn shape mirroring `gemini.rs:233` probe
(binary resolvable/on-PATH semantics identical to the gemini
lane; no `hermes` binary is invoked by tests — fake exe only).

### 5.4 Deferred within Hermes (never stubbed)

Prompt templating (`buildPrompt`), provider detection from
`~/.hermes/config.yaml`, skills reconcile,
`instructionsFilePath`, `HERMES_EPHEMERAL_SYSTEM_PROMPT` env
injection, upstream Paperclip env builders — none ported; the
child env is exactly the `run_child`/ctx-env contract every
vendor lane already uses. Re-entry: section 12.

### 5.5 Tests

Unit (in-file): argv tables (each flag on/off, quiet default,
provider auto-omission, `-m auto` presence, `--yolo` gate on/off
+ denylist rejection + exactly-once dedupe, `persistSession`
false suppressing resume/emission); parser feeds (session
primary/legacy/garbage, token/cost extraction, invalid session
rejected). Integration (`tests/vendor.rs` fake-exe harness):
argv capture proves `chat -q <prompt>` with prompt as one argv
element and empty stdin; session resume flag on second run;
stderr error line → `ExecResult.error`; timeout/cancel settle
via fake sleeper. Regression: hermes_local no longer takes the
fallback arm (assert `type_id` + Meta command shape).

## 6. OpenClaw gateway — GO (`OPENCLAW_IMPLEMENT=YES`, spike-gated)

Bounded WebSocket slice only. New file
`crates/paperclip-adapters/src/vendor/openclaw_gateway.rs`:

```rust
pub const TYPE_ID: &str = "openclaw_gateway";

pub struct OpenClawGatewayAdapter { /* parsed config */ }

impl OpenClawGatewayAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError>;
    pub fn from_config(config: Value) -> Result<Self, AdapterError>;
}

/// `deviceId`: lowercase hex of sha256 over the raw Ed25519
/// public key (upstream `execute.ts:624`).
pub(crate) fn device_id_from_public_key(raw_public_key: &[u8]) -> String;

/// Protocol-v3 device-auth payload: the upstream `|`-joined
/// field string (`execute.ts:601`). Field order/content mirror
/// upstream exactly; the section 6.5 stub reconstructs it
/// independently.
pub(crate) fn v3_auth_payload(fields: &DeviceAuthFields) -> String;
```

Dependencies (section 2): `tokio-tungstenite = "=0.30.0"` and
`ed25519-dalek = "=3.0.0"` (features `pem`, `pkcs8`) in
`crates/paperclip-adapters/Cargo.toml`, plus workspace `sha2`/
`base64` references. Feature names for the tungstenite client
(and any rustls feature for `wss`) are docs.rs-verified by the
lane before first compile (section 2). Wiring mirrors Hermes:
`vendor/mod.rs` pair, adapters re-export, match arm in
`adapter_from_config` before the fallback at
`crates/paperclip-adapters/src/lib.rs:1372`; no domain edit
(`openclaw_gateway` already built-in,
`crates/paperclip-domain/src/lib.rs:365`). Catalog: section 10.

### 6.1 Config contract (normative)

- `url` (required): `ws://` or `wss://` only (upstream
  `execute.ts:1076`). Plain `ws://` to a non-loopback host is a
  `Config` error (stricter than upstream's warn-only at `:1187`;
  loopback `ws://` is allowed for local gateways/tests, mirroring
  the `allowInsecureHttp` precedent). `wss://` requires the
  section-2 rustls feature decision; without it, `wss://` is a
  `Config` error naming the missing support — never a silent
  downgrade to `ws://`.
- Auth (exactly one path must hold, else `Config` error):
  `devicePrivateKeyPem` (PKCS8 PEM Ed25519 private key, upstream
  `:617`) XOR `disableDeviceAuth == true` (upstream `:1109`).
  Ephemeral keypair generation (upstream `:631`) is deferred
  (section 12) — an absent key with auth enabled is an error,
  never an implicit ephemeral identity.
- `sessionKey`: config value when non-empty, else `"default"`.
  No derivation from run context (Rust `ExecCtx` has no
  context/issue fields, `crates/paperclip-adapters/src/lib.rs:79`;
  upstream wake-text/session derivation at `execute.ts:1111`/
  `:1136` deferred, section 12).
- `timeoutSec`: overall bound via `effective_timeout`
  (`crates/paperclip-adapters/src/lib.rs:137`); the connect phase
  is additionally capped at 15s (upstream `execute.ts:1086`).
  Per-request timeouts apply to the `connect`, `agent`, and
  `agent.wait` requests (upstream `:751` pattern).
- No `args`/`extraArgs`/`dangerouslySkipPermissions` semantics:
  this lane spawns nothing and has no bypass gate.

### 6.2 Wire flow (normative)

1. Connect (retry policy section 6.3). Await server
   `connect.challenge` carrying `nonce` (upstream `:794`).
2. Unless `disableDeviceAuth`: derive the public key from the
   configured private key, compute `deviceId` (sha256 hex,
   `:624`), build the v3 payload (`:601`), sign with Ed25519,
   base64url-encode without padding (`:579`); send the `connect`
   request with protocol 4 and the `device` object `{id,
   publicKey, signature, signedAt, nonce}` (upstream `:1279`
   region). With `disableDeviceAuth`, send `connect` without a
   device object.
3. Emit `AdapterEvent::Dispatched`
   (`crates/paperclip-adapters/src/lib.rs:158`) — strictly before
   the `agent` request (upstream `:1333`).
4. Send `agent` request: message = `ctx.prompt` verbatim,
   `sessionKey` per section 6.1 (upstream `:1334`/`:507` shapes).
5. Stream `agent` events filtered to this run's tracked id
   (upstream `:1227`): assistant `data.delta`/`data.text`
   (`:494`) → `Log` events; lifecycle/error events (`:1243`) →
   captured for the settle. Usage from terminal
   `agentMeta`/`meta` (`:930`, `costUsd` `:1434`) → one `Usage`
   event.
6. `agent.wait` (upstream `:1363`) bounded by the overall
   timeout; terminal status settles the run: ok → `ExecResult`
   success with tails from streamed text; error/timeout →
   `ExecResult.error` carrying the upstream error string text
   (there is no error-code field to fill,
   `crates/paperclip-adapters/src/lib.rs:165` — collapsing codes
   to text is the documented mapping).

Probe: shape-only (config parses, URL/auth rules hold), mirroring
the HTTP adapter's shape-only probe precedent — no network I/O in
`probe`.

### 6.3 Retry and cancellation (normative)

Retries apply ONLY pre-dispatch (connect/handshake phase,
upstream `:1088` region): at most 2 attempts with bounded
backoff; once `Dispatched` fires or the `agent` request is sent,
no retry (a retry could double-run remotely). Cancellation:
upstream has no remote cancel (timeouts only, `:1089`, `:1372`);
the Rust lane selects on `ctx.cancellation`, closes the socket,
and settles as cancelled (`timed_out == false`,
`error == Some("cancelled")`), documenting that the remote run
may continue. Timeout settle sets `timed_out == true`.

### 6.4 Deferred within OpenClaw (never stubbed)

Ephemeral keys and the auto-pair second-connection approval flow
(upstream `device.pair.list`/`approve` at `:841`/`:1459`),
wake-text/session-key derivation from run context,
`runtimeServices` extraction (`:952`), remote cancel RPC (does
not exist upstream). Re-entry: section 12.

### 6.5 Spike gate (runs before the arm registers)

Loopback stub test only (`127.0.0.1:0`, the stub binds port 0):
the stub accepts the WebSocket, sends `connect.challenge` with a
fixed nonce, captures the client's `connect.device`, and —
independently of the adapter code — reconstructs the v3 payload,
derives `deviceId` from the presented public key, and verifies
the Ed25519 signature (`VerifyingKey::verify`). It then plays a
minimal agent transcript (delta events + terminal usage +
wait-ok). Only when this spike passes does the lane add the
registry arm and catalog entries (section 10); on failure the
lane ships no arm and no catalog entry and records the evidence.
This mirrors upstream's mock-WS test precedent
(`execute-dispatch.test.ts:32`).

### 6.6 Tests (`crates/paperclip-adapters/tests/openclaw_gateway.rs`)

Stub scenarios: happy path with device auth (signature verified
stub-side, transcript → Log/Usage events, Dispatched ordering
asserted before `agent`); `disableDeviceAuth` path (no device
object sent); missing key + auth enabled → `Config` error;
non-loopback `ws://` → `Config` error; malformed URL → `Config`
error; connect-refused retried once then `ExecResult.error`;
cancellation mid-wait settles cancelled and closes the socket
(stub observes close); overall timeout settles `timed_out`;
upstream error event → error text settle. Unit tests: `device_id`
against a known vector, v3 payload field joining, PEM parsing
rejects garbage/non-PKCS8. No test touches a real gateway.

## 7. Plugin host, bounded slice — GO (`PLUGIN_IMPLEMENT=YES`)

A real spawn + NDJSON JSON-RPC slice: discovery from one local
directory, persistent worker child, `initialize` handshake,
worker→host `config.get`/`log` (plus the gated `state.get` deny
proof), host→worker scoped API proxy, upstream lifecycle
numbers. Everything beyond that list is deferred in section 12 —
never registered as a stub. No `run_child` reuse: that runner
closes stdin one-shot (`crates/paperclip-adapters/src/vendor/cli_common.rs:218`
region, stdin closed) and cannot drive a duplex worker; the
plugin runner owns its child pipes for the worker's lifetime.

### 7.1 Files and signatures

New files in `crates/paperclip-server/src/`:

- `plugin_worker.rs` — persistent child supervision:

```rust
pub struct PluginManager {
    host: std::sync::Arc<super::plugin_host::PluginHost>,
    dir: Option<std::path::PathBuf>,
    workers: std::sync::Arc<tokio::sync::Mutex<
        std::collections::HashMap<String, WorkerHandle>>>,
}

pub enum WorkerState { Starting, Running, BackingOff, Crashed, Stopped }

impl PluginManager {
    pub fn new(dir: Option<std::path::PathBuf>) -> Self;
    /// Scan the configured dir (section 7.2); empty when unset.
    pub async fn discover(&self)
        -> Result<Vec<super::plugin_host::PluginManifest>, PluginError>;
    pub async fn start(&self, plugin_id: &str) -> Result<(), PluginError>;
    pub async fn stop(&self, plugin_id: &str) -> Result<(), PluginError>;
    pub async fn restart(&self, plugin_id: &str) -> Result<(), PluginError>;
    pub async fn state(&self, plugin_id: &str) -> Option<WorkerState>;
    ///`handleApiRequest` RPC to a running worker (section 7.4).
    pub async fn call_api(&self, plugin_id: &str,
        req: PluginApiRequest) -> Result<PluginApiResponse, PluginError>;
}
```

- `plugin_host.rs` — manifest types, capability gate, host
  handlers:

```rust
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PluginManifest {
    pub id: String,
    #[serde(rename = "apiVersion")] pub api_version: u32,
    #[serde(default)] pub capabilities: Vec<String>,
    pub entrypoints: PluginEntrypoints,
    #[serde(default, rename = "apiRoutes")] pub api_routes: bool,
}
#[derive(Debug, Clone, serde::Deserialize)]
pub struct PluginEntrypoints {
    pub worker: String,
    #[serde(default)] pub ui: Option<String>,
}

pub struct PluginHost { /* seeded config value only, section 7.3 */ }
impl PluginHost {
    pub fn new(config: serde_json::Value) -> Self;
    /// Worker→host request dispatch returning the NDJSON reply
    /// envelope `{id, ok:true, result}` or `{id, ok:false,
    /// error:{code,message}}` (upstream `protocol.ts` shapes).
    pub async fn handle_request(&self, plugin_id: &str,
        method: &str, params: serde_json::Value) -> serde_json::Value;
    pub fn allows(&self, manifest: &PluginManifest, method: &str) -> bool;
}
```

- `routes_plugins.rs` — `pub fn routes() -> Router<AppState>`
  (pattern `crates/paperclip-server/src/routes_adapters.rs:45`):
  `GET /api/plugins` (discover + state list, board-gated),
  `POST /api/plugins/{id}/start`, `POST /api/plugins/{id}/stop`,
  `POST /api/plugins/{id}/restart`, and the scoped proxy
  `/api/plugins/{id}/api/{*path}` (GET/POST) → `call_api`.
  All handlers `require_board` via `Actor`
  (`crates/paperclip-server/src/auth.rs:124` pattern); NO
  `is_auth_exempt` carve-out (that list,
  `crates/paperclip-server/src/lib.rs:171`, is only for
  self-authenticating upgrades).

Wiring: `pub mod plugin_host; pub mod plugin_worker;
pub mod routes_plugins;` in
`crates/paperclip-server/src/lib.rs:7` block; `AppState` gains
`pub plugins: std::sync::Arc<plugin_worker::PluginManager>`
(`crates/paperclip-server/src/lib.rs:37`) built inside
`AppState::new` from the already-parsed config
(`PluginManager::new(config.plugin_dir.clone())` before the
config move) so existing `AppState::new(store, config)` call
sites do not change; `.merge(routes_plugins::routes())` in
`app()` (`crates/paperclip-server/src/lib.rs:81`); one
`ROUTE_CATALOG` entry per new route template
(`crates/paperclip-server/src/lib.rs:353`, which feeds OpenAPI
generation at `:642`). Dependency: `nix = "=0.32.0"` (features
`signal`, `process`) crate-local in
`crates/paperclip-server/Cargo.toml` (section 2) for process-group
termination, replicating the adapters `terminate_group` shape
(`crates/paperclip-adapters/src/lib.rs:713`) as a local helper —
that helper is `pub(crate)` to the adapters crate and cannot be
imported.

### 7.2 Discovery (slice)

Configured by `Config::plugin_dir: Option<PathBuf>` from env
`PAPERCLIP_PLUGIN_DIR`, parsed in `from_getter`
(`crates/paperclip-server/src/config.rs:117`) next to `ui_dir`
(`crates/paperclip-server/src/config.rs:269` pattern); unset →
discovery disabled, `GET /api/plugins` returns an empty list,
nothing ever spawns. When set, scan immediate subdirectories
(upstream default `~/.paperclip/plugins`,
`plugin-loader.ts:87` — the env var exists so tests point at a
temp dir): manifest source is `package.json` →
`paperclipPlugin.manifest` object when present, else
`manifest.json`; unparseable/missing manifest → that directory
is skipped (logged), never a fabricated entry. `entrypoints.worker`
resolves relative to the package root (upstream
`plugin-loader.ts:2384`); a manifest without a worker entrypoint
or with `apiVersion != 1` is skipped with a log line. Deferred
(section 12): npm installs, `manifest.js` JS imports, bundled
catalog, dev watcher, persistence/`plugin_*` tables.

### 7.3 Spawn, protocol, lifecycle (normative numbers)

Spawn (tokio `Command`): resolved worker path executed directly
(temp-dir fake = shebang script, per constraints; real
node/tsx hosting is deferred, section 12 — a worker needing an
interpreter the host does not launch is out of slice, never
emulated), `env_clear` + inherited `PATH` +
`PAPERCLIP_PLUGIN_ID=<id>` (upstream minimal env,
`plugin-worker-manager.ts:3112` region), `process_group(0)`,
stdin/stdout piped and kept open, stderr piped to `tracing` with
a bounded excerpt ring. NDJSON framing: one JSON value per line
(upstream `protocol.ts:2719`). A writer task owns stdin; a reader
task demultiplexes stdout lines into responses (pending-map
id → oneshot), worker→host requests (dispatched to
`PluginHost::handle_request`, reply written back), and
notifications (logged). Malformed lines are logged and dropped,
never fatal to the demux loop.

Handshake: send `initialize` with `{manifest, config: <seeded
host config, empty object by default — upstream loader default>,
instanceInfo:{instanceId, hostVersion}, apiVersion:1,
databaseNamespace:null}` (upstream `:3403` region); 15s timeout
(upstream `:102`); require reply `ok == true` — otherwise kill
and mark crashed (upstream `:3418`). Then probe `health`
(required methods set upstream `protocol.ts:1591`:
`initialize, health, shutdown`).

Lifecycle: `stop` = `shutdown` RPC raced 10s → SIGTERM to the
process group, 5s grace → SIGKILL (upstream `:105`/`:108`,
`:3437` region); crash (EOF/exit while `Running`) → restart
backoff `1s * 2^n`, cap 300s, max 10 restarts per 10 minutes,
then stay `Crashed` until an explicit `start`/`restart`
(upstream `:111`/`:120`, `:3243`/`:3332` regions);
`restart` = stop + start. State transitions are visible via
`state()` and the list route.

Worker→host methods (real, this slice): `config.get` (ungated,
upstream `host-client-factory.ts:393`) returns the seeded host
config value; `log` (ungated, `:442`) → `tracing`. Gated deny
proof: `state.get` without the `plugin.state.read` capability
(`:405`) replies with a capability-denied error envelope; with
the capability it replies method-not-implemented until the DB
slice (section 12) — a denied or unimplemented method is an
error reply, never a fake success payload. Every other
worker→host method: method-not-implemented error envelope.

### 7.4 Host→worker scoped API

`GET|POST /api/plugins/{id}/api/{*path}` forwards to
`call_api` → worker `handleApiRequest` RPC (upstream
`server/src/routes/plugins.ts:1986`), ONLY when the manifest
declared `apiRoutes` and the worker handshake advertised it;
otherwise 404/409 `ApiError`, never a synthesized response from
the host. Request body/headers pass through as JSON params per
the upstream `handleApiRequest` shape the lane reads from
`routes/plugins.ts:1986`; the worker's reply body/status map
back onto the HTTP response. Unknown/stopped plugin → 404.

### 7.5 Tests (temp-dir fake worker; port 0 / in-memory only)

Fake NDJSON worker = executable script in a temp plugin dir
responding to `initialize {ok:true, supportedMethods:[health,
shutdown, handleApiRequest]}`, issuing `config.get` + `log`
during setup, answering `handleApiRequest` with a canned body,
and able to crash on demand (env/param-triggered). Cases:
discovery skip/no-spawn when `PAPERCLIP_PLUGIN_DIR` unset
(config test via `from_getter` HashMap,
`crates/paperclip-server/src/config.rs:373`); initialize
handshake completes and `config.get` returns the seeded value;
`log` reaches tracing (assert via host handler return/test
sink); `state.get` denied without capability, unimplemented
with it; proxy route returns the fake body via axum `oneshot`
against `app()` with in-memory/temp SQLite store; undeclared
`apiRoutes` → error status, host fabricates nothing; crash →
backoff restart → `Running` again; crash-loop stops at the
restart cap in `Crashed`; `stop` drains via `shutdown` then
SIGTERM path with a fake that ignores shutdown; manifest
missing worker/`apiVersion != 1` skipped. No real node process,
no bound ports (oneshot only).

## 8. acpx tombstone parity — GO (`ACPX_TOMBSTONE=YES`)

Parity with upstream's retired adapter
(`server/src/adapters/registry.ts:326`): every execution fails
loudly with the upstream shape; nothing spawns. New file
`crates/paperclip-adapters/src/vendor/acpx_local.rs`:

```rust
pub const TYPE_ID: &str = "acpx_local";
pub const RETIRED_CODE: &str = "acpx_local_retired";
/// Upstream `retiredAcpxMessage` verbatim
/// (`server/src/adapters/registry.ts:221`).
pub const RETIRED_MESSAGE: &str = "The acpx_local adapter has been retired. Existing Claude and Codex ACPX agents should be migrated to claude_local or codex_local with adapterConfig.engine=\"acp\".";

pub struct AcpxLocalAdapter;
impl AcpxLocalAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError>; // always Ok
    pub fn from_config(config: Value) -> Result<Self, AdapterError>;
}
```

Behavior (normative, mirrors `registry.ts:326`/`343`):

- `execute`: emit `AdapterEvent::Log { stream: "stderr", chunk:
  RETIRED_MESSAGE + "\n" }` and `AdapterEvent::Meta` with
  `{"adapterType": "acpx_local", "command":
  "acpx_local-retired", "commandNotes": [RETIRED_MESSAGE]}`;
  return `ExecResult { exit_code: Some(1), signal: None,
  timed_out: false, error: Some(RETIRED_MESSAGE), .. }`.
  (Upstream's `errorCode`/`provider`/`summary` fields have no
  Rust home — `ExecResult` at
  `crates/paperclip-adapters/src/lib.rs:165` has no code field —
  so the code survives in the Meta payload and is named in the
  section 13 mapping; the error text carries the message.)
- `probe`: `Err(AdapterError::Probe(...))` whose text contains
  `acpx_local_retired` and the upstream hint ("Set the agent
  adapter to claude_local or codex_local and set
  adapterConfig.engine to acp.", `registry.ts:343` region) —
  the Rust analogue of upstream `testEnvironment` status `fail`.
- `cancel`: default no-op (trait default,
  `crates/paperclip-adapters/src/lib.rs:189`).
- Config is accepted and ignored in full (any JSON object),
  exactly so resolution reaches the tombstone instead of a
  config error — but the arm must precede the built-in fallback
  (`crates/paperclip-adapters/src/lib.rs:1372`) so the type can
  never degrade into a silent `ProcessAdapter` spawn.

Wiring (Lane C, first in merge order): `pub mod acpx_local;` +
`pub use` in `crates/paperclip-adapters/src/vendor/mod.rs:12`/`:24`;
arm `"acpx_local" => Ok(Arc::new(AcpxLocalAdapter::new(config)?))`
in `adapter_from_config`
(`crates/paperclip-adapters/src/lib.rs:1359`); add `"acpx_local"`
to `BUILT_IN_ADAPTER_TYPES`
(`crates/paperclip-domain/src/lib.rs:350`, keep the list's
existing ordering style). Catalog: NOT listed (section 10) — the
Rust catalog advertises executable types only (Phase 3 section
10.1); re-entry with the ACP core, section 12.

Tests: unit — `new` accepts empty/garbage config; `execute`
emits the exact Log+Meta sequence and result fields above and
spawns nothing (config `command` points at a fake sentinel exe
in a temp dir; assert the sentinel's capture file does not
exist after execute); `probe` error contains code + hint.
Registry test — via `adapter_from_config("acpx_local", …)` the
returned adapter's `type_id()` is `acpx_local` and is not the
fallback `ProcessAdapter` (Meta shape proves it).

## 9. ACP core — NO-GO (`ACP_IMPLEMENT=NO`)

No ACP execution ships this phase. Evidence: the upstream ACP
engine is a ~5900-line host whose `initialize`/`session/new`/
`session/prompt`/`session/cancel` JSON-RPC lives inside the
external acpx runtime (`packages/adapter-utils/src/acpx-engine/execute.ts:4727`
region, runtime wired at `:904`); a Rust client would have to
reimplement that wire itself, and no Rust ACP client dependency
was live-verified in any lens (Phase 3 section 14:
`docs/plans/2026-12-09-phase3-contract.md:1062`). Hand-rolling
JSON-RPC over stdio avoids a new dependency but is a new-surface
decision that needs its own contract, not a Phase 4 ride-along.

Unchanged Phase 3 behavior (regression-pinned, not modified):
`kimi_local` with `engine: "acp"` is a loud `Config` error at
parse time; other lanes treat `engine` as an ignored unknown key
with no catalog field; no ACP field appears in any catalog
schema. Re-entry criteria (all required, follow-up contract):
(1) a verified dependency decision — live-verified latest-stable
pin with recorded evidence, OR an accepted hand-rolled-wire
design; (2) a fake ACP server harness (temp-dir script speaking
initialize/session/prompt) proving spawn table per vendor,
handshake timeout (upstream 60s, `constants.ts:14`), permission
deny-by-default (upstream observe-only `onPermissionRequest` at
`execute.ts:4705` becomes Rust deny-all; no MCP servers injected,
upstream empties them at `:2347`), prompt notifications → `Log`,
`usage_update` + terminal usage → `Usage`, cancel → kill-child
fallback as the honest cancel (upstream `turn.cancel` at `:5385` is
cooperative-only); (3) explicit cuts reaffirmed (warm handles,
session-reuse stores, skills/ephemeral-env prep, remote sandbox
— none ported). Minimum core when it lands: spawn + initialize +
session new/load + session/prompt + notifications→Log +
usage→Usage + cancel/kill. Until then `ACP_IMPLEMENT=NO` and the
only `acpx_local` surface is section 8's tombstone.

## 10. Catalog duties (server adapters endpoints)

Edits are in `crates/paperclip-server/src/routes_adapters.rs`
(Lane A then Lane B, section 3 order; Lane C makes none):

- `CONCRETE_TYPES` (`crates/paperclip-server/src/routes_adapters.rs:31`):
  insert `"hermes_local"` sorted (after `"hermes_gateway"`,
  before `"http"`) and `"openclaw_gateway"` sorted (after
  `"kimi_local"`, before `"opencode_local"`). Nothing else moves;
  the list stays sorted and duplicate-free.
- `config_fields` (`crates/paperclip-server/src/routes_adapters.rs:234`):
  - `hermes_local`: `common_cli_fields("hermes", Some("auto"))`
    (`:189` helper; its `dangerouslySkipPermissions` toggle is
    the section 5 gate) plus, in pinned order: `quiet` toggle
    (default `false`), `provider` text (no default), 
    `maxTurnsPerRun` number (default `0`), `toolsets` text (no
    default), `persistSession` toggle (default `true`),
    `worktreeMode` toggle (default `false`), `checkpoints`
    toggle (default `false`), `verbose` toggle (default
    `false`). No `args`/`env`/`engine`/`meta` ever (file header
    `:10` rules continue).
  - `openclaw_gateway` (only if the section 6.5 spike passes):
    `url` text required (no default), `devicePrivateKeyPem` text
    (required=false, default null — a secret-valued config key
    is described, never defaulted or echoed, per the header
    rules at `:7`), `disableDeviceAuth` toggle (default
    `false`), `sessionKey` text (no default), `timeoutSec`
    number (no default). The lane finalizes against upstream's
    openclaw config reads before coding; any upstream key not
    listed here is out of slice (section 12), not silently added.
  - `acpx_local`: `config_fields` keeps returning `None` and the
    type stays out of `CONCRETE_TYPES` (section 8 decision), so
    its schema route keeps 404ing exactly as Phase 3 pinned.
- Tests (`crates/paperclip-server/tests/adapters_catalog.rs`):
  extend the sorted-list assertion to the new expected array;
  schema 200 for `hermes_local` (and `openclaw_gateway` iff the
  openclaw slice landed) with field-default literals;
  `acpx_local` and `cursor_cloud` schema remain 404; board/agent
  gating assertions unchanged.

## 11. Cross-lane constraints (all lanes)

- No trait change: `Adapter`, `ExecCtx`, `ExecResult`,
  `AdapterEvent` keep their Phase 3 shapes
  (`crates/paperclip-adapters/src/lib.rs:79`, `:155`, `:165`,
  `:178`). Lanes that need upstream fields with no Rust home
  collapse them per sections 6.2/8/13 — they never extend the
  trait in this phase.
- Bypass gates default OFF everywhere (Hermes `--yolo` gate
  section 5.1; denylist unchanged at
  `crates/paperclip-adapters/src/vendor/cli_common.rs:562`).
- No fake success: every deferred item below is absent (no arm,
  no route, no catalog entry, no tool), never a stub returning
  success-shaped payloads. Spike-gated lanes (4.3, 6.5) ship
  nothing at all on spike failure.
- Test hygiene per section 3: `CARGO_HOME=/tmp/pl-cargo-home`;
  `127.0.0.1:0` stubs and temp-dir fake executables only;
  in-memory/temp SQLite only; nothing binds 3100/10000; no real
  vendor CLI, gateway, plugin worker (node), or model API is
  invoked by any test.
- Regression: full workspace test suite green; Phase 2/3 vendor
  tests and `tests/adapters.rs`/`process`/`http` suites
  unmodified except the single deferred-fallback assertion
  update in section 5 and the catalog expectations in section 10.

## 12. Deferred slices and re-entry criteria (never registered)

| Item | Status this phase | Re-entry criteria (all required) |
|---|---|---|
| MCP tranche 2 (remaining POST writes: checkout/release/addComment/createApproval/approvalDecision/addApprovalComment/linkApproval, interactions) | Deferred; not in `tools/list` | Per-tool: Rust `ROUTE_CATALOG` route exists (all listed do); upstream handler params read from `tools.ts` (incl. shared zod schemas); subprocess tests per tool against stub REST |
| MCP tools needing heartbeat-context/documents/skills/workspace-runtime/interactions routes | Deferred | Corresponding Rust server routes land first (own contract), then tools mirror them |
| MCP PATCH/PUT/DELETE tools (`paperclipUpdateIssue`, `paperclipUpsertIssueDocument`, `paperclipUnlinkIssueApproval`, `paperclipApiRequest`) | Deferred | `Client` gains those verbs with the same redirect/no-proxy/401-retry semantics (section 4.2 helper rule), plus per-tool tests; `paperclipApiRequest` additionally needs its upstream guard semantics (`tools.ts:678`) ported, never raw passthrough |
| `connections_search`/`connection_request` | Deferred | Runtime-tools token service exists in Rust (separate subsystem); the control-plane key is never substituted |
| Standalone `paperclip-mcp-server` bin; MCP over HTTP | Deferred (subcommand is the decision, section 4.1) | Bin: product decision + `[[bin]]` reusing `mcp.rs` verbatim. HTTP: explicit product decision that divergent surface is wanted + axum/rmcp streamable-HTTP spike against axum 0.8.9 (Phase 3 section 13(b)) |
| ACP core (`engine=acp` lanes) | `ACP_IMPLEMENT=NO` (section 9) | Section 9 criteria (1)-(3) in a follow-up contract |
| Plugin discovery beyond one local dir (npm install, bundled catalog, dev watcher), `manifest.js` import, install persistence, `plugin_*` DB tables | Deferred | Own slice with DB migration + install-path tests; discovery dir config already exists (section 7.2) |
| Plugin capabilities: tools/jobs/webhooks/events/entities/db/secrets/`http.fetch`, env drivers, loginPTY/duplex channels | Deferred; worker calls get error envelopes (section 7.3) | Each capability: upstream method set + capability names read from `host-client-factory.ts:391` map; real backing store/service exists; deny-without-capability and allow-with-capability tests against the fake worker |
| Plugin UI static serving (`entrypoints.ui`) | Deferred; `ui` field parsed, never served | Static-asset serving decision incl. auth/exemption analysis (section 7.1 rule) |
| Real JS workers (node fork + tsx `execArgv` semantics) | Deferred; slice workers are directly executed files | Interpreter decision (node discovery/version floor upstream `node>=24` precedent, `registry.ts:295` region) + a real-node smoke test outside the fake-exe harness, explicitly scoped |
| OpenClaw ephemeral keys + auto-pair approval flow | Deferred; missing key is a `Config` error (section 6.1) | `rand_core` (or equivalent) dep decision with live verification; second-connection pairing flow (`execute.ts:841`/`:1459`) against loopback stub incl. approve step |
| OpenClaw `wss://` (if the 0.30.0 rustls feature check fails) | Deferred as `Config` error (section 6.1) | Feature exists under a live-verified tungstenite pin; stub test with TLS on loopback (self-signed fixture in temp dir) |
| OpenClaw wake-text/session derivation, `runtimeServices` | Deferred | `ExecCtx` context fields — a trait change needing its own contract (section 11 rule) |
| Hermes `buildPrompt` templating, provider auto-detect, skills/instructions/env builders, `VALID_PROVIDERS` validation | Deferred (section 5.4) | Each layer read upstream (`execute.ts:149`, `:406`, `:372`/`:430`/`:522`, `shared/constants.ts:34`) with fake-exe argv/env capture tests; env builders must respect `secret_values` scrubbing |
| `cursor_cloud`, `paperclip_runner` | Still deferred, no arm beyond today's fallback, not in catalog | A Rust-callable wire contract exists upstream (base URL / duplex protocol spec a standalone binary can implement) — SDK/coordinator-only surfaces stay out (Phase 3 section 14) |

## 13. Upstream-to-Rust field mapping notes

- Error codes: upstream `errorCode` strings (tombstone
  `acpx_local_retired`, OpenClaw error strings) have no
  `ExecResult` field (`crates/paperclip-adapters/src/lib.rs:165`);
  they collapse to `ExecResult.error` text, and where a Meta
  payload exists (tombstone, section 8) the code is carried
  there too. No lane invents a parallel code channel.
- Headers: Rust `x-paperclip-run-id`
  (`crates/paperclip-cli/src/client.rs:120`) ≡ upstream
  `X-Paperclip-Run-Id` (case-insensitive HTTP); MCP tranche 1
  sends it whenever a run id is configured, GETs included
  (upstream sends on writes only — a harmless superset, pinned
  by the section 4.6 stub assertions).
- Plugin reply envelopes follow upstream `protocol.ts` shapes
  (`{id, ok, result|error:{code,message}}`); capability/method
  failures are error envelopes, never success payloads
  (section 7.3).

## 14. Acceptance checklist

- [ ] `MCP_IMPLEMENT=YES` honored via the section 4.3 spike:
      either the subcommand ships with exactly the 14 tranche-1
      tools passing section 4.6 tests, or (spike failure) no MCP
      surface and no `rmcp` dependency ship at all.
- [ ] `HERMES_LOCAL=YES`: section 5 argv/parse/gate behavior
      proven by unit + fake-exe tests; `hermes_local` takes the
      concrete arm (never the fallback) and appears in the
      catalog with section 10 descriptors.
- [ ] `OPENCLAW_IMPLEMENT=YES` honored via the section 6.5
      spike: either stub-verified signed flow + arm + catalog
      (section 10), or (spike failure) no arm/catalog entry and
      the pre-existing fallback behavior is untouched.
- [ ] `ACPX_TOMBSTONE=YES`: section 8 shape exact (Log + Meta +
      `exit_code 1` + probe code/hint), sentinel proves nothing
      spawned, type present in `BUILT_IN_ADAPTER_TYPES`, absent
      from catalog, schema still 404.
- [ ] `ACP_IMPLEMENT=NO` honored: no ACP execution surface, no
      ACP catalog field; kimi `engine=acp` still a loud `Config`
      error.
- [ ] `PLUGIN_IMPLEMENT=YES` (bounded): discovery off when
      `PAPERCLIP_PLUGIN_DIR` unset; temp-dir fake worker passes
      handshake, `config.get`/`log`, gated deny proof, scoped
      proxy, crash-backoff/cap, and drain stops (section 7.5);
      no deferred capability answers with fabricated success.
- [ ] No trait/`ExecCtx`/`ExecResult`/`AdapterEvent` change;
      gates default OFF; full workspace tests green under
      `CARGO_HOME=/tmp/pl-cargo-home`.
- [ ] Every deferred item in section 12 is absent — no arm, no
      route, no catalog entry, no tool — with its re-entry
      criteria intact for the follow-up contract.
