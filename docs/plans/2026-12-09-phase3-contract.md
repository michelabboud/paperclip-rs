# Phase 3 Contract

Status: normative for implementation lanes. Date: 2026-12-09.
Base: Rust migration HEAD `checkpoint/0.1.3` (`e84d23d`, Phase 2 merged).
Upstream reference: `/home/michel/projects/paperclip`.

## 0. Decisions (normative tokens)

- Local CLI adapters: GO for `cursor`, `grok_local`, `kimi_local`,
  `pi_local` (sections 6-9).
- Adapter catalog endpoints: GO (section 10).
- WebSocket live events (polling): GO (section 11).
- Cloud slice: `CLOUD_IMPLEMENT=YES` — scoped **only** to
  `hermes_gateway` (real REST+SSE contract with operator `apiBaseUrl`,
  section 12.1). `cursor_cloud` is NO-GO in the same slice (no REST
  contract, no operator base URL, section 12.2).
- MCP endpoint: `MCP_IMPLEMENT=NO` (section 13). No route, no stub.
- Deferred, NOT registered, never stubbed: `openclaw_gateway`,
  `hermes_local`, `acpx_local`, all ACP lanes (`engine=acp`),
  `paperclip_runner`, `cursor_cloud`, plugin host (section 14).

## 1. Authority and evidence base

Phase 2 contract (inherited wholesale; section numbers below cite it):
`docs/plans/2026-12-09-phase2-vendor-adapter-contract.md`.

Rust substrate (inspected at `e84d23d`):

- Trait/types: `crates/paperclip-adapters/src/lib.rs:167` (`Adapter`),
  `:68` (`ExecCtx`), `:144` (`AdapterEvent`), `:154` (`ExecResult`),
  `:28` (`AdapterError`). `ExecCtx` fields are exactly
  `run_id, agent_id, company_id, config, cwd, env, timeout, prompt,
  cancellation` (`lib.rs:74`); there is no issue-id field.
- Shared runner: `run_child` (`vendor/cli_common.rs:218`),
  `LineParser` (`cli_common.rs:62`), `ChildRunSpec` (`:25`),
  `ParseOutcome` (`:51`), config helpers `get_bool` (`:450`),
  `get_string_array` (`:464`), `get_trimmed_string` (`:491`),
  `validate_session_id` (`:532`), `output_session_id` (`:539`),
  `validate_model` (`:550`), denylist `check_bypass_denylist` (`:585`),
  `usage_value`/`UsageFields` (`:646`), `meta_value` (`:708`).
- Vendor pattern to mirror: `vendor/gemini.rs:29` (`TYPE_ID`),
  `:40` (`GeminiConfig`), `:63` (`parse`), `:129` (`build_argv`),
  `:167` (`vendor_env`), `:182` (`run_spec`), `:202` (`GeminiAdapter`),
  `:209` (`new`/`from_config`), `:233` (`probe`), `:251` (`execute`),
  `:381` (`GeminiParser`); grace default `grace_from_secs(x.or(Some(20.0)))`
  (`gemini.rs:122`).
- Registry: `adapter_from_config` (`lib.rs:1325`), concrete arms
  `:1327` (process/http/claude/codex/gemini/opencode), built-in
  fallback arm `:1333`, `Registry` (`:1352`, `register` `:1365`,
  `from_config` `:1380`).
- HTTP substrate: `HttpAdapter` (`lib.rs:1068`), shape-only `probe`
  (`:1116`), SSRF guard `guard_url` (`:1011`, metadata refusal `:1018`,
  pinning contract `:1005`), client hardening
  (redirect-none/no-proxy/resolve, `:1164`), secret-holdback streaming
  (`:1237`).
- Built-in type list: `BUILT_IN_ADAPTER_TYPES`
  (`crates/paperclip-domain/src/lib.rs:350`) already contains
  `cursor`, `grok_local`, `kimi_local`, `pi_local`, `hermes_gateway`.
  This phase does not change the list.
- Server: `AppState` (`crates/paperclip-server/src/lib.rs:35`, no
  broadcast), router merges (`:79`), auth middleware (`:121`),
  `is_auth_exempt` (`:146`), `ROUTE_CATALOG` (`:309`); actor gates
  `require_board`/`require_company`
  (`crates/paperclip-server/src/auth.rs:124`, `:138`); agent create
  (`routes_core.rs:414`, grammar-only, `adapterConfig` verbatim `:419`),
  run-events route (`routes_core.rs:101`, handler `:1330`).
- Store: `append_run_event` (`crates/paperclip-db/src/lib.rs:1548`,
  seq via `next_event_seq` `:1559`, cap `:1567`),
  `list_run_events` (`:1604`), `log_activity` (`:1737`),
  `list_activity` (`:1769`, projection has no `run_id`/`details`).
- Dependencies: workspace `axum 0.8.9` features `json,query,tokio`
  (`Cargo.toml:27`, no `ws`); `reqwest 0.13.5` with `stream`
  (`Cargo.toml:31`). No `tungstenite`/`rmcp` in `Cargo.lock`.
- Existing loopback stub-test pattern:
  `crates/paperclip-adapters/tests/adapters.rs:177`
  (`TcpListener::bind("127.0.0.1:0")`, `allowPrivate: true` `:229`).

Upstream bodies (CLI/gateway lanes only; remote execution-target,
skills injection, and prompt templating layers are out of scope):

- Cursor: `packages/adapters/cursor-local/src/server/execute.ts:604`
  (argv), `:608` (`--yolo`), `parse.ts:56` (session), `:130` (result
  usage/cost), `:175` (legacy `step_finish`); type id `"cursor"`
  (`server/src/adapters/registry.ts:836`).
- Grok: `execute.ts:572` (argv), `:578` (`--always-approve`), `:588`
  (`--single <prompt>`), `:275` (`permissionMode`), `:276`
  (`reasoningEffort`), `:277` (`maxTurns`), `:278` (`alwaysApprove`
  default true), `:279` (`disableWebSearch` default true);
  `parse.ts:66` (`end` event: session/stop/usage/cost `:68`);
  `DEFAULT_GROK_LOCAL_MODEL = "grok-build"`
  (`grok-local/src/index.ts:4`); type id `grok_local` (registry `:901`).
- Kimi (CLI lane): `execute.ts:525` (argv builder), `:54`-region
  engine default `acp` (`acp.ts:56`), effort env forwarding
  (`execute.ts:301`, config key `effort`), headless env
  `CI/NO_COLOR/KIMI_CODE_NO_AUTO_UPDATE/TERM`
  (`execute.ts:132`), `parse.ts:123` (`session.resume_hint`),
  unpriced moonshot result (`execute.ts:722`); type id `kimi_local`
  (registry `:925`).
- Pi: `execute.ts:682` (`--mode json`), `:686`
  (`--append-system-prompt`), `:692` (`--tools`), `:693` (`--session`),
  session file pre-create `wx` (`:602`), dir `~/.pi/paperclips` (`:69`),
  file name `<ts>-<agentId>.jsonl` (`:157`), session id = path (`:843`);
  `parse.ts:94` (`agent_end`), `:79` (error stopReason), `:107`
  (`auto_retry_end`), `:131` (turn_end usage + `cost.total`);
  type id `pi_local` (registry `:995`).
- Hermes gateway:
  `packages/adapters/hermes/src/gateway/server/execute.ts:920`
  (`apiBaseUrl` required), `:932` (normalize), `:197`
  (`normalizeBaseUrl`), dashboard port `"9119"` (`:165`), paths
  `{"", "/", "/chat"}` (`:166`), auth headers (`:334`, `:337`),
  create/poll/events/stop (`:1001`, `:631`, `:663`, `:828`),
  cost extraction (`:727`); type id `hermes_gateway` (registry `:952`).
- Cursor cloud (NO-GO evidence): `@cursor/sdk` `Agent.create/resume`
  (`cursor-cloud/src/server/execute.ts:535`), `run.stream()` (`:326`),
  `run.wait()` (`:553`), `CURSOR_API_KEY` (`:353`), `costUsd: null`
  (`:596`); type id `cursor_cloud` (registry `:856`).
- Catalog upstream: `server/src/routes/adapters.ts:278` (board
  gate), `:791` (config-schema), `:797` (`findActiveServerAdapter`);
  field shape `packages/adapter-utils/src/types.ts:465`.
- Live events upstream: `server/src/realtime/live-events-ws.ts:110`
  (path), `:271` (30s ping); envelope
  `packages/shared/src/types/live.ts:3`.
- MCP upstream (NO-GO evidence): stdio-only
  `packages/mcp-server/src/index.ts:28`, 44 tools (`tools.ts:270`).

## 2. Hard constraints (Phase 3 deltas on Phase 2 section 2)

All Phase 2 section 2 rules carry over. Phase 3 adds:

1. No `Adapter` trait, `ExecCtx`, or `ExecResult` change (Phase 2
   section 2 rules 1-2). Kimi `engine=acp` rejection and Pi session
   files are config/parser behavior inside existing types.
2. No new dependencies in `paperclip-adapters` (`Cargo.toml`
   unchanged). The only dependency exceptions in Phase 3 are
   server-side and explicit: (a) workspace `axum` gains the `ws`
   feature for `paperclip-server` only (section 11); (b)
   `tokio-tungstenite` as a **dev-dependency** of `paperclip-server`
   for WS integration tests only (section 11.6). If (b) is absent
   from the lockfile, the integration lane adds it; nothing else may.
3. Bypass gates default OFF (Phase 2 section 9). Upstream defaults
   that turn permissions on (`cursor --yolo`, grok `--always-approve`)
   are flipped to default-false here, exactly as Phase 2 flipped
   Claude/Gemini. The one upstream default retained is grok
   `disableWebSearch=true` (restriction direction, section 7).
4. Prompt-in-argv exceptions are exhaustive: grok `--single`
   (section 7), kimi `-p` (section 8), pi final argv element
   (section 9) join Gemini `--prompt`. Cursor is stdin-only.
   Each exception carries the Phase 2 section 6.3 process-table
   security note; lanes repeat it in their file docs.
5. Tests: fake executables in temp dirs only; stub HTTP servers on
   `127.0.0.1:0` only; server tests on port 0 with in-memory/temp
   SQLite only. Never bind ports 3100/10000, never touch an existing
   database, never invoke real vendor CLIs or non-loopback network.
6. No fake/stub adapter may be registered as working. A type with no
   concrete arm in section 4 is not advertised in the catalog
   (section 10), even where the pre-existing `ProcessAdapter`
   fallback still resolves it at runtime (unchanged in Phase 3).

## 3. Module layout, ownership, sequencing

Exact files. "Owns" = may edit; all other lanes must not touch.

| Path | Owner lane | Contents |
|---|---|---|
| `crates/paperclip-adapters/src/lib.rs` | adapters-core (integration of registry/catalog wiring) | re-exports, `adapter_from_config` arms (section 4), `guard_url` visibility lift (section 12.1), catalog assembly (section 10.4) |
| `crates/paperclip-adapters/src/vendor/mod.rs` | adapters-core | module declarations + re-exports only |
| `crates/paperclip-adapters/src/vendor/cli_common.rs` | adapters-core | denylist extension only (section 5.3); no other logic change |
| `crates/paperclip-adapters/src/vendor/cursor.rs` | cursor lane | `CursorAdapter`, config parse, argv builder, parser, catalog fields |
| `crates/paperclip-adapters/src/vendor/grok.rs` | grok lane | `GrokAdapter`, config parse, argv builder, parser, catalog fields |
| `crates/paperclip-adapters/src/vendor/kimi.rs` | kimi lane | `KimiAdapter` (CLI lane only), config parse, argv builder, parser, catalog fields |
| `crates/paperclip-adapters/src/vendor/pi.rs` | pi lane | `PiAdapter`, config parse, session-file prep, argv builder, parser, catalog fields |
| `crates/paperclip-adapters/src/vendor/hermes_gateway.rs` | hermes-gateway lane (conditional, section 12.1) | `HermesGatewayAdapter`, config parse, REST/SSE loop, catalog fields |
| `crates/paperclip-adapters/tests/vendor.rs` | integration lane | fake-executable tests for the four CLI adapters |
| `crates/paperclip-adapters/tests/hermes_gateway.rs` | integration lane | stub-HTTP tests (section 12.1); only if cloud slice lands |
| `crates/paperclip-server/src/routes_adapters.rs` | catalog lane | `GET /api/adapters`, `GET /api/adapters/{type}/config-schema` |
| `crates/paperclip-server/src/routes_live.rs` | live-events lane | `GET /api/companies/{cid}/events/ws` polling handler |
| `crates/paperclip-server/src/lib.rs` | integration lane | route merges, `ROUTE_CATALOG` entries, narrowed auth exemption (section 11.2), `pub mod` lines |
| `crates/paperclip-server/src/routes_core.rs` | catalog lane | optional `adapterConfig` validation on create/patch for concrete types (section 10.5) |
| `crates/paperclip-db/src/lib.rs` | live-events lane | `list_run_events_since`, `list_activity_since`, `list_active_runs` (section 11.4) |
| `crates/paperclip-server/tests/adapters_catalog.rs` | integration lane | catalog endpoint tests (port 0, in-memory SQLite) |
| `crates/paperclip-server/tests/live_events.rs` | integration lane | WS endpoint tests (port 0, in-memory SQLite) |
| `Cargo.toml` (workspace) | integration lane | axum `ws` feature only (section 2 rule 2) |
| `crates/paperclip-server/Cargo.toml` | integration lane | `tokio-tungstenite` dev-dependency only, if absent |

Sequencing: (1) adapters-core lands the `cli_common` denylist
extension and the `guard_url` lift; (2) vendor lanes land their files
in parallel (each file is self-contained; `#[cfg(test)]` unit tests
for pure argv/parser functions inside the owning file are allowed);
(3) adapters-core wires `vendor/mod.rs`, `lib.rs` arms/re-exports and
catalog assembly; (4) catalog and live-events server lanes land
their route/db files; (5) integration lane wires `server/src/lib.rs`,
runs the full test pass, and owns both new server test files.
`process`/`http` behavior and their existing tests must pass
unmodified; `tests/adapters.rs` is frozen.

## 4. Registry wiring (adapters-core lane)

In `adapter_from_config` (`lib.rs:1325`), add these arms **before**
the built-in fallback arm (`:1333`), in this order:

```rust
"cursor" => Ok(Arc::new(CursorAdapter::new(config)?)),
"grok_local" => Ok(Arc::new(GrokAdapter::new(config)?)),
"kimi_local" => Ok(Arc::new(KimiAdapter::new(config)?)),
"pi_local" => Ok(Arc::new(PiAdapter::new(config)?)),
// hermes_gateway arm only if section 12.1 lands:
"hermes_gateway" => Ok(Arc::new(HermesGatewayAdapter::new(config)?)),
```

Duties:

- `vendor/mod.rs` declares `pub mod cursor; pub mod grok;
  pub mod kimi; pub mod pi;` (+ `pub mod hermes_gateway;` if the
  cloud slice lands) and re-exports the five structs; `lib.rs:27`
  re-export line gains them. The `vendor` module doc comment is
  updated to name Phase 3.
- `Registry::register`/`from_config` semantics unchanged
  (`lib.rs:1365`, `:1380`): explicit registration still wins.
- No arm for `cursor_cloud`, `hermes_local`, `openclaw_gateway`,
  `acpx_local`, `paperclip_runner`, or `headless`. Those types keep
  today's behavior exactly (built-in fallback to `ProcessAdapter`
  with warning, or `Config` error for non-built-ins such as
  `acpx_local`/`headless`, which are absent from
  `BUILT_IN_ADAPTER_TYPES`). Phase 3 must not improve or worsen them.
- `BUILT_IN_ADAPTER_TYPES` unchanged.

Public constructors (each vendor file, mirroring `gemini.rs:209`):

```rust
pub struct CursorAdapter { /* private fields */ }
impl CursorAdapter {
    pub fn new(config: serde_json::Value) -> Result<Self, AdapterError>;
    pub fn from_config(config: serde_json::Value) -> Result<Self, AdapterError>; // delegates to new()
}
// GrokAdapter, KimiAdapter, PiAdapter, HermesGatewayAdapter: identical shape.
```

Constructor/execute contract is Phase 2 section 4 verbatim: `new`
eagerly validates known-key shapes (`Config` error on wrong types);
missing `command` allowed at build; `execute` re-parses
`merged_config(stored, ctx.config)`, requires non-empty resolved
`command`, else `Config`. `type_id()` values are exactly `cursor`,
`grok_local`, `kimi_local`, `pi_local`, `hermes_gateway`. `probe`
is Phase 2 section 4 verbatim (resolve binary, never spawn, never
network) for the four CLI adapters; hermes probe is section 12.1.
`cancel()` is not overridden.

## 5. Shared rules for the four CLI adapters

Everything in Phase 2 sections 5-10 applies unchanged: merged-config
reading, common keys (`command`, `args`, `extraArgs`, `cwd`,
`timeoutSec`, `graceSec` vendor default 20s, `env` never applied by
the adapter, `model`, `sessionId` charset
`[A-Za-z0-9][A-Za-z0-9._-]{0,127}`, `dangerouslySkipPermissions`
default `false`), no-shell spawn, env construction order, line
reader/redaction, timeout/cancel precedence, parser-error mapping
(`run_child`/`exec_result_from_outcome`), Meta-then-Usage emission
order (as `gemini.rs:277`), and the section 9 denylist. Phase 3
deltas only:

### 5.1 Per-adapter internal shape (mirrors gemini.rs)

Each file defines, in this order: `TYPE_ID`/`DEFAULT_COMMAND`
consts, a private `XConfig` struct with
`fn parse(config: &Value) -> Result<Self, AdapterError>`,
`check_denylist()`, `resolved_command()`, `resolved_cwd(ctx)`,
`grace()` (absent-default `Some(20.0)`), `build_argv(...)`,
`vendor_env(ctx)` (empty vec when the vendor adds no env), a free
`run_spec(...) -> ChildRunSpec` function, the pub adapter struct
with `new`/`from_config`/`resolved`, the `Adapter` impl, and the
parser struct implementing `LineParser`. Pure-logic unit tests
(argv building, parser feeds) live in the same file under
`#[cfg(test)]`; process-spawn scenarios live in `tests/vendor.rs`.

### 5.2 Usage/Meta conventions

- `UsageFields.provider` is exactly: `cursor`, `grok`, `moonshot`
  (kimi), `pi`. `model` is the configured model only (never parsed
  from output, except output-session validation already in
  `output_session_id`). Unknown/fractional/negative token values
  are absent (`token_count`, `cli_common.rs:642`).
- Meta is `meta_value(type_id, command, cwd, session_id, model,
  extras)`; extras contain only validated config scalars named in
  sections 6-9. No env values, prompt text, or argv beyond
  `command` may appear in Meta or Usage.
- Parser errors are truncated via `truncate_error` (500 chars) and
  mapped by `exec_result_from_outcome` precedence
  (timeout > cancel > parser error > exit code); parsers never
  alter `exit_code`/`signal`/`timed_out`.
- Retry-fresh on unknown/resume-failed session (upstream cursor
  `execute.ts:802`, grok `:738`) is **not ported** for any Phase 3
  adapter: one spawn per `execute`, parser error settles the run,
  the operator clears `sessionId` to recover. Documented divergence.

### 5.3 Denylist extension (adapters-core, cli_common.rs only)

Add `"--always-approve"` to `DENIED_BYPASS_FLAGS`
(`cli_common.rs:562`) with a `#[cfg(test)]` case proving grok's
token is rejected in `args`/`extraArgs` while the gate is closed
and accepted (deduped by the builder) when open. `--yolo` and
`--trust*` are already denied (`:569`), which covers cursor.
Error strings name only list+index, never the token value
(existing rule, `:602`).

## 6. Cursor (`cursor`, `src/vendor/cursor.rs`)

Config beyond Phase 2 section 5:

| Key | Type | Default | Rule |
|---|---|---|---|
| `command` default | string | `agent` | Upstream `execute.ts:210`. |
| `model` | string | unset | `validate_model`; unset omits `--model` (upstream always passes its default-model constant; Rust divergence documented, CLI default applies). |
| `mode` | string | unset | Trimmed empty = unset. Present non-empty must be exactly `plan` or `ask` (upstream `normalizeMode`, `execute.ts:100`), else `Config`. (Strict: upstream silently drops invalid values; Rust rejects.) |
| `dangerouslySkipPermissions` | bool | `false` (Rust) | Gates `--yolo`. Upstream auto-trust default ON (`execute.ts:348`); flipped off here. |

Argv (upstream `execute.ts:604`, Rust-gated), left to right:

```text
-p --output-format stream-json --workspace <effectiveCwd>
[--resume <sessionId>]        if sessionId set
[--model <model>]             if model set
[--mode <plan|ask>]           if mode set
[--yolo]                      if gate open and neither args nor extraArgs already contain --yolo
<args...> <extraArgs...>      (denylist-checked)
```

`<effectiveCwd>` is the resolved cwd string, passed both as process
cwd and as `--workspace`, mirroring upstream.

Prompt: stdin only (`stdin_bytes = Some(prompt)`), never in argv.
Vendor env additions: none.

Parser `CursorParser`: session id from any event object via keys
`session_id`/`sessionId`/`sessionID` through `output_session_id`
(upstream `parse.ts:56`; first valid wins). Event handling:
`result` — `saw_result = true`; usage object keys
`input_tokens`/`inputTokens`, `output_tokens`/`outputTokens`,
`cached_input_tokens`/`cachedInputTokens`/`cache_read_input_tokens`
accumulate via `token_count` sums (upstream `parse.ts:130`);
cost = first finite number among `total_cost_usd`, `cost_usd`,
`cost` on the result event (`:138`); `is_error == true` or
`subtype` case-insensitive `"error"` makes the event an error with
text from `error`/`message`/`result` (string verbatim, else JSON
form, truncated). Legacy `step_finish` events add their numeric
cost fields to the accumulated cost (upstream `parse.ts:175`; lane
pins exact key names from that body in unit tests). `error` event
type sets the parser error. `assistant`/`system` events are
log-only (substrate already emits them). `finish()`:
usage = `Some` iff any usage token or cost was seen, with
`complete = saw_result`; error = first error text seen.
Meta extras: `mode` when set.

## 7. Grok (`grok_local`, `src/vendor/grok.rs`)

Config beyond Phase 2 section 5:

| Key | Type | Default | Rule |
|---|---|---|---|
| `command` default | string | `grok` | Upstream `execute.ts:269`. |
| `model` | string | unset | `validate_model`. Sentinel `grok-build` (case-sensitive, `grok-local/src/index.ts:4`) means omit `--model`, exactly like Gemini `auto`. |
| `reasoningEffort` | string | unset | Trimmed; charset `[A-Za-z0-9][A-Za-z0-9._-]{0,63}` else `Config`. Alias `effort` ignored (unknown key). |
| `maxTurns` | number | `0` (omitted) | Upstream key (`execute.ts:277`). Alias `maxTurnsPerRun` accepted when `maxTurns` absent; `maxTurns` wins. Finite integer `>= 0` else `Config`; `> 0` adds `--max-turns <n>`. |
| `permissionMode` | string | unset | Trimmed; charset `[A-Za-z0-9][A-Za-z0-9._-]{0,127}` else `Config`. Passed through verbatim (upstream `execute.ts:275`); no enum invented. |
| `dangerouslySkipPermissions` | bool | `false` (Rust) | Gates `--always-approve`. Alias precedence: `dangerouslySkipPermissions` if present, else `alwaysApprove` if present, else `false`. Upstream `alwaysApprove` default true (`execute.ts:278`); flipped off here. Non-bool present is `Config`. |
| `disableWebSearch` | bool | `true` (upstream parity) | `true` adds `--disable-web-search` (`execute.ts:579`). Restriction-direction default retained deliberately. Non-bool present is `Config`. |

Argv (upstream `execute.ts:572`, Rust-gated), left to right:

```text
--cwd <effectiveCwd> --output-format streaming-json
[--resume <sessionId>]        if sessionId set
[--model <model>]             if model set and != "grok-build"
[--reasoning-effort <e>]      if reasoningEffort set
[--max-turns <n>]             if maxTurns > 0
[--permission-mode <pm>]      if permissionMode set
[--always-approve]            if gate open and not already in args/extraArgs
[--disable-web-search]        if disableWebSearch
<args...> <extraArgs...>      (denylist-checked; BOTH appended — upstream mutually-exclusive pick at execute.ts:581 is a documented Rust divergence, matching Phase 2 common rule)
[--single <prompt>]           last two elements when prompt non-empty; both omitted when empty
```

Prompt: argv only after `--single` (exception, section 2 rule 4);
stdin piped closed empty. Upstream `--rules @<file>` staging is
not ported (key ignored). Vendor env additions: none.

Parser `GrokParser`: `thought`/`text` events are log-only
(substrate emits them). Only the `end` event carries accounting
(upstream `parse.ts:66`): `sessionId` via `output_session_id`,
`usage.input_tokens`, `usage.output_tokens`,
`usage.cache_read_input_tokens` (cached), `total_cost_usd` at event
top level; these **replace** (not accumulate) prior accounting
values, last `end` wins. `error` event: text from
`error`/`message`/`detail`/`data` (string verbatim, else JSON form,
truncated) sets parser error. `finish()`: usage = `Some` iff an
`end` event was seen, `provider = "grok"`,
`complete = end_seen && error.is_none()`. Cost is always surfaced
in the Usage event when present (upstream surfaces `costUsd` only
in api-billing mode, `execute.ts:720`; Rust divergence documented:
heartbeat needs the value to meter, same as Claude/Codex/Gemini).
Meta extras: `requestId` when seen and `output_session_id`-valid,
`stopReason` when non-empty trimmed (≤64 chars, charset-validated
else omitted — Meta extras must be validated scalars).

## 8. Kimi (`kimi_local`, `src/vendor/kimi.rs`) — CLI lane only

Config beyond Phase 2 section 5:

| Key | Type | Default | Rule |
|---|---|---|---|
| `command` default | string | `kimi` | Upstream `execute.ts:222`. |
| `engine` | string | `cli` (Rust) | Absent/empty/`cli` = CLI lane. `acp` = `AdapterError::Config("kimi_local engine \"acp\" is not supported; set engine \"cli\" or remove it")` at parse time (both `new` and `execute` re-parse). Any other non-empty value = `Config`. Upstream defaults to ACP (`acp.ts:56`); Rust never defaults to ACP and never silently runs CLI when ACP was requested. |
| `model` | string | unset | `validate_model`. |
| `effort` | string | unset | Trimmed; charset `[A-Za-z0-9][A-Za-z0-9._-]{0,63}` else `Config`. Forwarded as env (below). Upstream config key is `effort` (`execute.ts:301`); `thinkingEffort` is not read. |
| `dangerouslySkipPermissions` | bool | `false` | Accepted common key, no argv effect (kimi CLI lane has no upstream bypass flag). Denylist still applies to `args`/`extraArgs`. |

Argv (upstream CLI-lane builder, `execute.ts:525`), left to right:

```text
--output-format stream-json
[-r <sessionId>]              if sessionId set
[-m <model>]                  if model set
<args...> <extraArgs...>      (denylist-checked, before the prompt pair — upstream order)
[-p <prompt>]                 last two elements when prompt non-empty; both omitted when empty
```

Upstream `--add-dir` (instructions dir) and `--skills-dir` (skills
injection) are **not ported**; no config key synthesizes them in
Phase 3 (keys ignored, mirrors Phase 2 Claude not-ported list).

Prompt: argv only after `-p` (exception, section 2 rule 4); stdin
piped closed empty.

Vendor env additions (`vendor_env(ctx)`, each set only when the
caller value in `ctx.env` is absent or blank-after-trim — caller
always wins, upstream `buildKimiHeadlessEnv`, `execute.ts:132`):
`CI=1`, `NO_COLOR=1`, `KIMI_CODE_NO_AUTO_UPDATE=1`, `TERM=dumb`.
Plus `KIMI_MODEL_THINKING_EFFORT=<effort>` when `effort` is set and
`ctx.env` has no non-blank value for that key (`execute.ts:306`).
Upstream model-support gating (`modelSupportsEffort`) is **not
ported** (needs a model-capability matrix Rust does not have);
documented divergence: an unsupported effort is forwarded and the
CLI's own handling settles the run.

Parser `KimiParser`: role-based JSONL (upstream `parse.ts:79`).
Recognized lines: `role == "assistant"` / `"tool_calls"` / `"tool"`
(log-only; set `saw_content = true`), `role == "meta"` with
`type == "session.resume_hint"` sets session id from `session_id`
via `output_session_id` (`parse.ts:123`; first valid wins, also
sets `saw_content`). Errors (defensive, upstream `parse.ts:132`):
`role == "error"` or `type == "error"` sets parser error from
`message`/`content`/`error` string-or-JSON text, truncated.
`finish()`: usage = `Some(UsageFields { provider: "moonshot",
model: configured, all token fields None, cost_usd: None,
complete: true })` **iff** `saw_content` (upstream always emits an
unpriced `usageComplete` result, `execute.ts:722`; garbage-only
output emits no Usage). `costUsd` serializes as `null` via
`usage_value` — heartbeat meters nothing, which is the honest
accounting for this CLI. Meta: validated session id from the hint
only; no Meta extras.

## 9. Pi (`pi_local`, `src/vendor/pi.rs`)

Config beyond Phase 2 section 5:

| Key | Type | Default | Rule |
|---|---|---|---|
| `command` default | string | `pi` | Upstream `execute.ts:245`. |
| `provider` | string | unset | Trimmed; `validate_model` charset else `Config`. |
| `model` | string | unset | `validate_model`. |
| `thinking` | string | unset | Trimmed; charset `[A-Za-z0-9][A-Za-z0-9._-]{0,63}` else `Config` (upstream passes through, `execute.ts:247`; no enum invented). |
| `sessionId` | string | unset | Phase 2 charset validation still applies. Semantics adapted (below): it names the session **file stem**. |
| `dangerouslySkipPermissions` | bool | `false` | Accepted common key, no argv effect (pi has no upstream bypass flag; `--tools` surface below is fixed). Denylist still applies. |

Session file (pre-spawn duty, unique to Pi):

- Sessions dir = `<effectiveCwd>/.paperclip-pi-sessions/`
  (created on demand). Upstream uses `~/.pi/paperclips`
  (`execute.ts:69`) with `<timestamp>-<agentId>.jsonl` names
  (`:157`); Rust uses workspace-local storage so tests are
  temp-dir isolated and parallel-safe. Documented divergence.
- File name: `<sessionId>.jsonl` when config `sessionId` is set
  (resume), else `<run_id>.jsonl` (`ctx.run_id` string form).
  The emitted Meta `sessionId` is the file stem (no extension),
  so feeding it back as config `sessionId` round-trips.
- Before spawn: `create_dir_all(dir)`, then create the file empty
  with create-new semantics (upstream `flag: "wx"`, `execute.ts:602`).
  `AlreadyExists` is tolerated (resume); any other IO error is
  `AdapterError::Config` **before** spawn — never fall back to a
  different path silently (mirrors Phase 2 OpenCode
  `prepare_runtime_config` failure rule).
- The `--session` argv value is the full file path string.

Argv (upstream `execute.ts:682`, minus not-ported layers), left to
right:

```text
--mode json -p
[--provider <provider>]       if provider set
[--model <model>]             if model set
[--thinking <thinking>]       if thinking set
--tools read,bash,edit,write,grep,find,ls
--session <sessionFilePath>
<args...> <extraArgs...>      (denylist-checked)
[<prompt>]                    single final element when prompt non-empty; omitted when empty
```

Not ported: `--append-system-prompt <tpl>` (prompt-templating
layer; heartbeat prompt already carries context), `--skill <dir>`
and `--extension <path>` (skills/attribution injection). Keys for
those features are ignored unknown keys. The fixed `--tools` list
mirrors upstream exactly (`execute.ts:692`): pi receives
read/bash/edit/write/grep/find/ls tools by design of the upstream
adapter in trusted operator config; the lane PR must call this out.

Prompt: argv only, single final element (exception, section 2
rule 4); stdin piped closed empty.

Parser `PiParser`: `agent_end` sets `saw_agent_end` (upstream
`parse.ts:94`). `turn_end` accumulates usage: token counts from
the assistant message usage (snake/camel fallbacks as in
`tok_first` pattern) and cost from `usage.cost.total`
(`parse.ts:131`; missing/non-finite/negative contributes 0;
`provider = "pi"`). Errors (first wins, truncated): assistant
message with `stopReason == "error"` in `message_end`/`turn_end`/
`agent_end` envelopes (`parse.ts:79`); `auto_retry_end` event
(`parse.ts:107`). `finish()`: usage = `Some` iff at least one
`turn_end` usage was accumulated, `complete = saw_agent_end`;
error = first parser error. Meta extras: `provider` when set
(validated scalar). Meta `sessionId` is the session file stem
(section above), never a path containing directories.

## 10. Adapter catalog endpoints (catalog lane + adapters-core)

New file `crates/paperclip-server/src/routes_adapters.rs` exposing
`pub fn routes() -> Router<AppState>` with exactly two routes.
Integration lane merges it in `server/src/lib.rs` and adds two
`ROUTE_CATALOG` entries (`:309`).

### 10.1 `GET /api/adapters`

- Auth: `Actor::require_board` (`auth.rs:124`). Agent → 403;
  anonymous never reaches the handler (middleware 401,
  `server/src/lib.rs:121`). No company scoping in Phase 3:
  `?companyId=` is accepted and ignored; `?environmentId=` without
  `companyId` → 400 validation (upstream parity,
  `adapters.ts:282`); both present → ignored.
- Response: **bare JSON array** (upstream `res.json(result)`,
  `adapters.ts:334`), sorted ascending by `type`, one element per
  **concrete** type only:
  `process, http, claude_local, codex_local, gemini_local,
  opencode_local, cursor, grok_local, kimi_local, pi_local`
  (+ `hermes_gateway` iff section 12.1 lands). Sorted order is
  lexicographic: `claude_local, codex_local, cursor, gemini_local,
  grok_local, hermes_gateway, http, kimi_local, opencode_local,
  pi_local, process`.
- Element shape (implemented subset only; external/runner/ACP
  fields are omitted, never faked):

```json
{
  "type": "cursor",
  "label": "cursor",
  "source": "builtin",
  "modelsCount": 0,
  "modelCatalogRefreshable": false,
  "loaded": true,
  "disabled": false,
  "capabilities": {
    "supportsInstructionsBundle": false,
    "supportsSkills": false,
    "supportsLocalAgentJwt": false,
    "requiresMaterializedRuntimeSkills": false,
    "supportsAcp": false
  }
}
```

  `label` always equals `type`. `modelsCount` is `0` and
  `modelCatalogRefreshable` is `false` for every type (no model
  catalog ported Phase 3). All capability booleans are `false` in
  Phase 3 — including `supportsLocalAgentJwt` (a lane may flip one
  type to `true` only with a test proving heartbeat JWT delivery
  to that type; default answer is conservative `false`). The
  optional upstream `login` object is omitted entirely.

### 10.2 `GET /api/adapters/{type}/config-schema`

- Auth: same board gate. `{type}` not in the concrete list
  (unknown, or built-in-but-unimplemented such as `cursor_cloud`)
  → 404 `{ "error": ... }` via `ApiError::not_found`. Concrete
  types always have a schema in Phase 3 (section 10.3) — there is
  no "no schema" 404 path for listed types.
- Response: `{ "fields": [ ... ] }` (upstream shape,
  `adapters.ts:791`). No server cache (descriptors are static;
  upstream 30s cache is a documented non-port).

### 10.3 Field descriptors

Field shape (upstream `types.ts:465`): `{ key, label, type,
options?, default?, hint?, required?, group?, meta? }` with
`type ∈ text | select | toggle | number | textarea | combobox`.
Phase 3 rules:

- **Scalars only.** No `args`, `extraArgs`, `env`, `headers`, or
  `payloadTemplate` fields for any type: the upstream field types
  cannot represent arrays/objects, and a text field would store
  the wrong JSON type and fail at adapter parse. Those keys remain
  settable through raw `adapterConfig` JSON (existing API/forms).
- **No `engine` field anywhere**, and no upstream ACP fields
  (`agentCommand`, `mode` ACP sense, `stateDir`,
  `warmHandleIdleMs`, permission-mode ACP fields): Rust executes no
  ACP lane. Kimi's config `engine` key exists (section 8) but is
  deliberately not offered in the UI; `cli` is the only behavior.
- **No `meta`** on any field (no `visibleWhen`, no
  `providerModels`): no conditional Rust behavior and no model
  catalog to key from.
- `label` is the humanized key (e.g. `command` → `"Command"`);
  lanes pin exact labels in tests. `group` is omitted (UI sections
  derive from key names upstream; Rust emits no grouping claims).
- `default` is emitted **only** where the parser absent-default is
  a concrete static value, copied from the parser constant in the
  same file (section 10.4). Absent-default-is-unset keys emit no
  `default` key at all.

Per-type fields (in emitted order):

| Type | Fields (`key`: type, default) |
|---|---|
| all CLI vendors incl. Phase 2 four + new four | `command`: text, default = vendor binary (`claude`/`codex`/`gemini`/`opencode`/`agent`/`grok`/`kimi`/`pi`); `model`: text, no default (gemini: default `"auto"`; opencode: default `"openai/gpt-5.2-codex"` — both parser-owned sentinels/defaults); `cwd`: text; `sessionId`: text, hint `"Resume session id; empty means a fresh session"`; `timeoutSec`: number, hint `"Run timeout in seconds; empty uses the server default"`; `graceSec`: number, default `20`; `dangerouslySkipPermissions`: toggle, default `false` |
| `claude_local` extra | `effort`: select `[low, medium, high, xhigh, max]`, no default; `chrome`: toggle `false`; `maxTurnsPerRun`: number `0`; `managedAiConnection`: toggle `false` |
| `codex_local` extra | `modelReasoningEffort`: text; `search`, `fastMode`, `skipGitRepoCheck`: toggle `false`; `networkAccess`: toggle `true` |
| `gemini_local` extra | `sandbox`: toggle `false` |
| `opencode_local` extra | `variant`: text; `printLogs`: toggle, **no default emitted** (unset = env probe, `gemini.rs` Phase 2 §6.4 rule) |
| `cursor` extra | `mode`: select `[plan, ask]`, no default |
| `grok_local` extra | `reasoningEffort`: text; `maxTurns`: number `0` (parser default; alias note in hint); `permissionMode`: text; `disableWebSearch`: toggle `true`; `alwaysApprove` is **not** a field (gate is `dangerouslySkipPermissions`) |
| `kimi_local` extra | `effort`: text, hint `"Forwarded to the CLI as thinking effort env"` |
| `pi_local` extra | `provider`: text; `thinking`: text |
| `process` | `command`: text (no default); `cwd`: text; `timeoutSec`: number; `graceSec`: number default `15` (Phase 2 §5 process default). No permission toggles. |
| `http` | `url`: text, `required: true`; `method`: text, hint `"HTTP method, e.g. POST"` (no invented default); `timeoutSec`: number; `allowPrivate`: toggle `false` |
| `hermes_gateway` (iff §12.1) | `apiBaseUrl`: text, `required: true`; `apiKey`: text, hint `"Bearer token for the gateway; stored in adapter config"`; `timeoutSec`: number (no default emitted; parser absent-default 600 lives in code, hint states it); `pollIntervalMs`: number default `1000`; `sessionKeyStrategy`: select `[issue, agent, run, none]` default `"issue"`; `allowPrivate`: toggle `false`; `allowInsecureHttp`: toggle `false` |

Divergence note (recorded, intentional): upstream serves **no**
schema for `process`/`http`/`opencode_local` and serves ACP-only
schemas for claude/codex/gemini. Rust Phase 3 authors CLI/config
descriptors for every concrete type from its own parsers
(better UX, truthful to executable behavior) and must not copy
upstream ACP fields. Reviewers must not flag the authored
`process`/`http`/`opencode_local` schemas as parity bugs.

### 10.4 Descriptor ownership and safety (adapters-core + vendor lanes)

- Each vendor file adds `pub(crate) fn config_fields() -> Vec<Value>`
  beside its `XConfig::parse`, constructing fields with `json!`
  from the same consts the parser uses (`DEFAULT_COMMAND`,
  defaults). `process`/`http` fields live in `lib.rs` beside
  `ProcessConfig`/`HttpConfig` parse (adapters-core).
- Assembly in `lib.rs` registry section:
  `pub fn adapter_catalog_types() -> Vec<&'static str>` (concrete
  list, sorted application-side) and
  `pub fn adapter_config_fields(type_id: &str) -> Option<Vec<Value>>`
  (`None` for non-concrete types → route 404). Server handlers
  only serialize these; no descriptor logic in the server crate.
- Safety: descriptors are static literals. Handlers must never
  read the store, process env, files, or secrets to build a
  response; `default` values are never env-derived; secret-shaped
  keys (`apiKey`) expose only the key name + hint, never a value.
  A test asserts no field `default` equals any env var consulted
  during the test (trivially true for literals; the test pins the
  literal table).

### 10.5 Optional create/patch validation (catalog lane)

When creating/patching an agent whose `adapterType` is concrete
(in `adapter_catalog_types()`), validate `adapterConfig` by
constructing the adapter (`adapter_from_config`, adapters crate)
and mapping `AdapterError::Config` → `ApiError::validation`
(400). Unknown extra keys pass (parsers ignore them). For
non-concrete types behavior is unchanged (grammar-only at create,
`routes_core.rs:414`; verbatim store). Applies at
`routes_core.rs:419` (create) and the patch site (`:552`) for
board actors; agent self-patch cannot set `adapterConfig` today
and stays that way. Tests: bad `model` charset → 400; unknown key
→ success stored verbatim; process-type config unaffected.

## 11. WebSocket live events, polling design (live-events lane)

New file `crates/paperclip-server/src/routes_live.rs` exposing
`pub fn routes() -> Router<AppState>`; integration lane merges it
and adds one `ROUTE_CATALOG` entry. Dependency exception: workspace
axum `ws` feature (section 2 rule 2). **No `AppState` change, no
broadcast bus, no `heartbeat.rs` change** — polling per connection
over the existing store (upstream pushes from an in-process bus;
Rust polls, documented equivalence at Phase 3 scale).

### 11.1 Path and upgrade

`GET /api/companies/{cid}/events/ws` (upstream
`live-events-ws.ts:110`). Handler signature shape:

```rust
pub async fn company_events_ws(
    State(state): State<AppState>,
    Path(cid): Path<String>,
    Query(query): Query<LiveWsQuery>,
    ws: WebSocketUpgrade,
    actor: Actor, // resolved per section 11.2 before upgrade
) -> Response;
#[derive(Deserialize)]
pub struct LiveWsQuery { pub token: Option<String> }
```

Exact extractor wiring is the lane's choice provided section 11.2
auth completes **before** upgrade and failures answer pre-upgrade
HTTP statuses (401/404), never a WS close code.

### 11.2 Auth (security-sensitive seam)

Browser WS clients cannot set `Authorization`; upstream accepts
`?token=` (`live-events-ws.ts:152`). Rust contract:

1. Credential resolution order: (a) `Authorization: Bearer …` or
   session cookie via the existing `Actor` extractor logic
   (`auth.rs`); (b) else `?token=` agent API key — look up the
   hashed key through the same store path the extractor uses,
   yielding an `Actor::Agent` bound to that key's company.
2. Authorization: `actor.require_company(cid)` (`auth.rs:138`).
   Wrong-company / non-member → 404 (no existence oracle, per
   `auth.rs:132` doc). Missing/invalid credentials → 401.
3. Middleware interaction (integration lane, `server/src/lib.rs`):
   `require_auth` (`:121`) would 401 a `?token=`-only request
   before the handler runs (extractor reads headers only). Add a
   **narrow** exemption in `is_auth_exempt` (`:146`): `GET` whose
   path is exactly `/api/companies/<one-segment>/events/ws`. The
   handler above then performs full authn/authz itself; the
   exemption opens no other route. Host/origin guard still applies
   to the upgrade request unchanged.
4. Tests must cover: header-auth board success; `?token=` agent
   success (own company); bad token → 401 pre-upgrade; token for
   another company → 404 pre-upgrade; no credentials → 401;
   non-WS plain `GET` to the path → 426 or router 405 (lane pins
   one, test asserts it).

### 11.3 Envelope and message types

All frames are text JSON in the upstream envelope
(`types/live.ts:3`): `{ "id": <server-local monotonic counter>,
"companyId": "<cid>", "type": "<...>", "createdAt": "<rfc3339>",
"payload": { ... } }`. `id` is per-connection monotonic starting
at 1 (upstream ids are process-global; per-connection is the
documented Rust divergence — clients must key dedupe on
`(type, payload.seq)` / activity id, not envelope id).

Server → client, Phase 3 subset only (other upstream types are
omitted, never faked):

- `live.hello` — first frame after upgrade. Payload:
  `{ "capabilities": ["run-interests"] }`.
- `live.subscribed` — after an interests frame. Payload:
  `{ "runIds": [accepted ids] }`.
- `heartbeat.run.event` — payload from the store row verbatim:
  `{ runId, agentId, issueId, seq, eventType, stream, level,
  message, payload }` (`agentId`/`issueId` from the run row when
  known, else `null`; upstream shape
  `run-lifecycle.ts:2317`).
- `heartbeat.run.status` — on status/finish change for a
  subscribed or auto-discovered run. Payload subset:
  `{ runId, agentId, issueId, status, startedAt, finishedAt,
  error, errorCode }`, `null` where the store has no value
  (upstream `heartbeat-run-status-payload.ts:7`).
- `activity.logged` — payload `{ id, actorType, actorId, action,
  entityType, entityId, agentId, runId, createdAt }` from
  `list_activity_since` (section 11.4); `details` is **excluded**
  Phase 3 (clients refetch REST; matches upstream stripping for
  unprivileged viewers). Comments surface here as
  `action = "issue.comment_added"` activities — there is no
  dedicated comment live type, upstream parity.
- `live.resync` — payload `{ "reason": "overflow" }` when a
  cursor skip occurs (section 11.5).

Client → server (only these; anything else ignored, oversize
frames dropped per section 11.5):

- `live.interests`: `{ "type": "live.interests", "payload":
  { "runIds": ["<uuid>", ...] } }` — replaces the subscription
  set (not additive). Non-UUID entries dropped; cap 100 ids
  (first 100 kept). Runs outside `cid` answer nothing (each poll
  is company-scoped by construction: run rows carry `company_id`,
  lane must verify store fetch joins company or filter by the
  run's company before emitting — never emit another company's
  run events on this socket).
- Ping frames: axum handles WS ping/pong at protocol layer;
  server-initiated ping cadence is section 11.5.

### 11.4 Polling sources (store additions, live-events lane)

New `Store` methods in `crates/paperclip-db/src/lib.rs` (no schema
migration):

```rust
pub async fn list_run_events_since(&self, run_id: Uuid, after_seq: i64, limit: i64) -> StoreResult<Vec<Value>>;
// WHERE run_id = ? AND seq > ? ORDER BY seq ASC LIMIT ? — same projection as list_run_events (:1604)
pub async fn list_activity_since(&self, company_id: Uuid, after_created_at: &str, after_id: &str, limit: i64) -> StoreResult<Vec<Value>>;
// WHERE company_id = ? AND (created_at, id) > (?, ?) ORDER BY created_at ASC, id ASC LIMIT ?
// SELECT includes run_id (unlike list_activity :1769); excludes details.
pub async fn list_active_runs(&self, company_id: Uuid, limit: i64) -> StoreResult<Vec<Value>>;
// status IN ('queued','running') newest first, limit <= 100. Lane reuses an existing company-runs query if one matches; fields must cover section 11.3 status payload + agentId/issueId.
```

Cursor initialization (verified: `next_event_seq BIGINT NOT NULL
DEFAULT 1`, `crates/paperclip-db/migrations/0001_phase1.sql:321`,
so the first appended row carries `seq = 1`): run-event cursors
start at `after_seq = -1` (emit from the first row, no replay
skip); activity cursor starts at `("", "")` (empty strings
sort before any `fmt_time` timestamp). Cursors advance only to
the last **emitted** row.

Per-connection task: `tokio::time::interval` tick every **500 ms**
(constant `POLL_INTERVAL`), `select!` over tick / socket receive /
ping timer. Each tick, in order: (1) discover active runs —
subscribed ids ∪ (auto-discovered active runs when the client has
sent no interests yet; once interests arrive, discovery stops and
only subscribed ids poll); (2) for each polled run, emit
`list_run_events_since(run, cursor, 500)` rows in order;
(3) diff run status via the run fetch, emit
`heartbeat.run.status` on change (first sighting emits once);
(4) emit `list_activity_since(cid, cursor, 200)` rows oldest-first.
Tick work is bounded by those limits; a slow store delays the next
tick, never blocks the socket reader.

State per connection: `HashMap<Uuid, i64>` seq cursors,
`HashMap<Uuid, String>` last-status, activity cursor tuple,
envelope counter, `Instant` of last pong. No shared mutable state.

### 11.5 Bounds (normative constants)

| Bound | Value | Behavior on breach |
|---|---|---|
| Poll interval | 500 ms | — |
| Server ping | every 30 s (`Message::Ping`) | — |
| Pong deadline | 60 s without `Pong` | close socket (upstream terminate-on-missed-pong, `live-events-ws.ts:271`) |
| Inbound max message | 64 KiB (upgrade config `max_message_size`) | axum closes oversize |
| Outbound queue | bounded `mpsc`, capacity 256/conn | poll loop never blocks: drop `activity.logged` frames first; if a run-event frame cannot queue, skip cursor to newest seq for that run and emit `live.resync` {reason:"overflow"} (drop-to-live, documented) |
| Subscribed runs | ≤ 100 | truncate interests list |
| Per-tick fetches | events 500/run, activity 200, discovery 100 | cursor resumes next tick |

### 11.6 Tests (integration lane, `tests/live_events.rs`)

Port-0 `app()` + in-memory SQLite `Store`; WS client via
`tokio-tungstenite` dev-dependency (section 2 rule 2; fallback if
the dep is rejected in review: hand-rolled client in the test
file — lane must not silently drop WS coverage). Scenarios: hello
frame shape; interests → subscribed; `append_run_event` then frame
with matching `seq` within ~2 ticks; second append resumes without
duplicate `seq`; `log_activity` → `activity.logged` frame;
run status flip (`queued`→`running` via store update) →
`heartbeat.run.status`; wrong-company token → 404; no token → 401;
oversize inbound frame closes/drops safely. Existing REST run
events/activity tests must pass unmodified.

## 12. Conditional cloud slice

### 12.1 `hermes_gateway` — GO (`CLOUD_IMPLEMENT=YES`, scoped)

Gate met: a real REST+SSE contract with an **operator-configured
base URL** exists upstream (create/poll/events/stop,
`hermes/src/gateway/server/execute.ts:1001`, `:631`, `:663`, `:828`;
required `apiBaseUrl` `:920`). Existing substrate suffices:
`reqwest` with `stream` (workspace `Cargo.toml:31`), SSRF guard +
pinning (`lib.rs:1011`), redaction holdback (`lib.rs:1237`-pattern).
No new adapters-crate dependency. File:
`crates/paperclip-adapters/src/vendor/hermes_gateway.rs`,
`HermesGatewayAdapter`, `type_id = "hermes_gateway"`, registry arm
per section 4 (lands only with this slice; until then the type
keeps the `ProcessAdapter` fallback and stays out of the catalog).

Config (`HermesGatewayConfig::parse`; wrong types → `Config`):

| Key | Type | Default | Rule |
|---|---|---|---|
| `apiBaseUrl` (alias `url`; `apiBaseUrl` wins) | string | — | Required non-empty at execute (mirror `:920` message `"hermes gateway adapter requires apiBaseUrl"`); empty/absent at `new` is allowed (build-time), rejected at `resolved()`. Trimmed. |
| `apiKey` (alias `token`; `apiKey` wins) | string | unset | Bearer credential when non-empty. Never logged; included in the secret set for redaction (mirror `lib.rs:1240`). |
| `timeoutSec` | number | `600` (upstream parity) | Via `get_secs` + absent-default `Some(600.0)` into `effective_timeout` (clamp 3600; `<=0` disables). Documented divergence from the 300s heartbeat ctx default when absent. |
| `pollIntervalMs` | number | `1000` | Clamp to `[100, 30000]`; non-number present → `Config`. |
| `sessionKeyStrategy` | string | `issue` | One of `issue, agent, run, none` else `Config` (upstream `normalizeSessionKeyStrategy`, `:347`). |
| `instructions` | string | unset | Trimmed non-empty → `instructions` field in create body. |
| `payloadTemplate` | object | unset | Non-object non-null present → `Config`. Merged under adapter-owned fields (below). |
| `allowPrivate` | bool | `false` | Passed to `guard_url` as `allow_private` (existing `http` semantics, `lib.rs:1014`). Loopback/LAN gateways require explicit `true`. |
| `allowInsecureHttp` | bool | `false` | Rust key (upstream denies remote plain-http unless insecure allowed). See URL rule. |
| `headers` | object | `{}` | Extra headers; critical names (`Authorization`, `Idempotency-Key`, `X-Hermes-Session-Key`, `Content-Type`) from config are dropped (adapter-owned), mirroring upstream critical-set filtering. Non-string values → `Config`. Values join the redaction secret set. |

URL construction (pin with unit-test table from upstream bodies):

- Parse `apiBaseUrl`; scheme must be `http`/`https` else `Config`.
  **Plain-http rule:** `http` allowed only when the host is
  loopback (`localhost`, `127.0.0.1`, `::1`) or
  `allowInsecureHttp == true`; otherwise `Config` before any
  connection. (SSRF `guard_url` is a second, independent gate.)
- Normalize exactly as upstream `normalizeBaseUrl` (`:197`): strip
  query/fragment; strip trailing `/` from path; **if** port is
  `"9119"` (`:165`) **and** normalized path ∈ `{"", "/", "/chat"}`
  (`:166`), replace path with `/api`. Then `apiUrl(base, p)` =
  trimmed base + `p` (`:218`). Unit tests pin: dashboard root,
  dashboard `/chat`, explicit `/api` base, bare API-server root,
  trailing-slash base.
- Every request: `Authorization: Bearer <key>` when configured,
  `Idempotency-Key: <ctx.run_id>` on create (`:337`),
  `X-Hermes-Session-Key: <derived>` unless strategy `none`.
- Client: built per execute exactly like `HttpAdapter`
  (`lib.rs:1164`): redirects never followed, `no_proxy()`, domain
  hosts pinned via `guard_url` vetted address (`.resolve()`),
  userinfo stripped from every log/error string
  (`strip_userinfo_str` helpers, `lib.rs:1121`). adapters-core
  lifts `guard_url` to `pub(crate)` for this file (no logic change).
  **Migration note:** existing stored `hermes_gateway` agents that
  relied on the `ProcessAdapter` fallback will now fail `Config`
  at execute without `apiBaseUrl` — correct upstream parity,
  called out here so it is not discovered in production.

Session key derivation (no `ExecCtx` change possible, section 1):
format `paperclip:company:{company_id}:agent:{agent_id}:` +
segment by strategy — `issue`/`run` → `run:{run_id}` (Rust has no
issue id in ctx; `issue` ≡ `run` in Phase 3, documented),
`agent` → `agent:{agent_id}`, `none` → header omitted. Sent as
create-body `session_id` (when not `none`) and
`X-Hermes-Session-Key` header.

Create body: start from `payloadTemplate` clone (or `{}`), then
adapter-owned fields **overwrite**: `input = ctx.prompt` always;
`session_id = derived key` when strategy ≠ `none`;
`instructions = config.instructions` when set. POST to
`apiUrl(base, "/v1/runs")` (`:1001`). Response must carry
`run_id` (lane pins accepted key set from `:1036` body; missing →
settle error `"hermes /v1/runs response did not include run_id"`).

Execution loop (single `execute`, mirroring `run_child` settle
precedence manually):

1. `resolved()` → config + URL + `guard_url` pinning. Guard
   refusal (`SsrfBlocked`) surfaces before `Dispatched`, no
   connection attempted (mirror `lib.rs:1160`).
2. POST create (one attempt). Non-2xx → `ExecResult`
   (`exit_code = status`, `error = "http status N"`, mirror
   `lib.rs:1299`). Transport error → `AdapterError::Http`.
   On 2xx: emit `Dispatched`, record gateway `run_id`
   (charset-validated via `output_session_id` before any
   persistence; invalid → settle error, do not persist raw).
3. Concurrently spawn the SSE reader task: GET
   `apiUrl(base, "/v1/runs/{id}/events")` (`:663`) with
   `Accept: text/event-stream`; stream lines through the shared
   redaction holdback (secrets = ctx secrets + header values +
   apiKey); `data:` payloads that parse as JSON with text-ish
   fields (`text`/`message`/`data` string) emit
   `Log { stream: "stdout", chunk }` redacted and append to the
   8 KiB tail. SSE failure → one `Meta` extra note
   (`sse = "disconnected"`) and poll-only continuation — **no
   reconnect loop in Phase 3** (documented simplification vs
   upstream `eventReconnectMs`).
4. Poll loop every `pollIntervalMs`: GET
   `apiUrl(base, "/v1/runs/{id}")` (`:631`) under biased `select!`
   with `ctx.cancellation` and the overall deadline
   (`effective_timeout`). Terminal statuses:
   `completed | failed | error | cancelled | canceled | stopped |
   interrupted` (upstream set). Unknown status strings keep
   polling until deadline. Poll transport/5xx errors: retry next
   tick; **5 consecutive** failures settle as `Http` error.
   A 404 poll response is a failure (counts toward the 5), not
   terminal success.
5. Deadline or cancellation: best-effort POST
   `apiUrl(base, "/v1/runs/{id}/stop")` (`:828`, failures ignored,
   bounded by a short race so settle cannot hang), then settle
   `timed_out = true` / `cancelled` with errors
   `"timed out after ..."` / `"cancelled"` (Phase 2 §10 strings),
   `exit_code = None` unless a terminal status was already seen.
6. Terminal settle: `completed` → `exit_code = Some(0)`,
   `error = None`; any other terminal → `exit_code = Some(1)`,
   `error` = payload `error`/`message` string truncated to 500,
   else `"hermes run {status}"`. Abort the SSE task and await it
   with the same 2s bound as `run_child` readers (`cli_common.rs:340`).

Usage/Meta at settle (Meta first, then Usage — Phase 2 order):
Usage from the terminal payload: token keys and cost keys pinned
from upstream extraction (`:727` cost: `cost_usd`/`costUsd` at top
or under `usage`; tokens: input/output/cached variants the lane
reads from the terminal-status body — pin exact fallback chains in
unit tests). `UsageFields { provider: "hermes", model: terminal
`model` string if charset-valid else configured-none, complete:
status == completed }`; emit Usage iff any token/cost field was
present. Meta via `meta_value("hermes_gateway", <url-without-
userinfo>, cwd, hermes_session_id_from_terminal_or_none, model,
extras)` with extras `{ "hermesRunId": <validated id>,
"strategy": <strategy> }` (+ `sse` note above). Never put the
base URL userinfo, apiKey, or headers in Meta/Usage/tails.

`probe()`: shape-only (mirror `HttpAdapter::probe`, `lib.rs:1116`):
parse + scheme + plain-http rule + non-empty base; **no** network
contact, no SSRF guard (execute always guards). Details:
`{ "url": <without userinfo>, "adapterType": "hermes_gateway" }`.

Tests (`tests/hermes_gateway.rs`, integration lane): reuse the
`tests/adapters.rs:177` loopback stub pattern (`127.0.0.1:0`,
config `allowPrivate: true`). Stub records requests and serves
scripted create/poll/events/stop. Scenarios: happy path
(create → poll `completed`, assert `Authorization`,
`Idempotency-Key == run_id`, session-key header, SSE data →
stdout tail, Usage cost mapping); create 500 settle; missing
`run_id` settle; 5 poll failures settle; deadline → stop called +
`timed_out`; cancel → stop called; remote plain-http rejected
`Config` (https URL to `127.0.0.1` name or `example.com` http —
shape check only, no connection); dashboard-port normalization
table (unit tests in-file). Hermes lane must not add SSE
reconnect, `eventReconnectMs` handling, or header-template
injection beyond this contract without amending it.

### 12.2 `cursor_cloud` — NO-GO (same slice, negative half)

Gate fails: upstream execution is SDK-only — `Agent.create/resume`
(`execute.ts:535`), concurrent `run.stream()` (`:326`) +
`run.wait()` (`:553`) against the fixed Cursor cloud service,
auth `CURSOR_API_KEY` in env config (`:353`), `costUsd: null`
(`:596`). There is **no REST contract and no operator base URL**
to implement against or stub: a typed Rust adapter would have to
reimplement the vendor SDK's wire protocol against a fixed vendor
endpoint, which Phase 3 constraints forbid (no real network in
tests, no fake working adapter). Verdict: **do not implement, do
not register an arm, do not list in the catalog**. Re-entry
requires upstream to expose a documented REST/base-URL contract
or a supported local stubbing point; then a new contract slice
re-evaluates. (`CLOUD_IMPLEMENT=YES` in section 0 authorizes
section 12.1 only.)

## 13. MCP endpoint — NO-GO (`MCP_IMPLEMENT=NO`)

Gate fails on both prongs. (1) **rmcp latest-stable is
unverified**: prior inspection found `rmcp` only in the local
cargo cache (max seen 3.12.0), absent from `Cargo.lock`, with no
crates.io reachability check performed; this contract does not
claim a latest version. (2) **Transport/parity does not fit**:
upstream MCP is a standalone **stdio** server
(`packages/mcp-server/src/index.ts:28`, `StdioServerTransport`)
forwarding 44 tools to REST with `PAPERCLIP_API_URL`/`API_KEY`
env (`config.ts:22`); there is no upstream HTTP MCP endpoint in
that package to mirror, and axum-0.8 streamable-HTTP integration
with rmcp is unspiked. An HTTP endpoint would be new divergent
surface, not parity.

Verdict: **no MCP route, no MCP binary, no stub in Phase 3**.
Re-entry criteria (all required, in a follow-up contract):
(a) verify rmcp latest stable from crates.io with version+date
recorded; (b) spike rmcp's axum/streamable-HTTP transport against
axum 0.8.9 (or decide the parity-correct stdio binary shape);
(c) explicit product decision on HTTP-endpoint vs stdio-binary
divergence from upstream. Sections 11/14 do not depend on MCP.

## 14. Explicit deferrals (NOT registered, never stubbed)

| Item | Status | Reason / re-entry |
|---|---|---|
| `cursor_cloud` | Deferred, no arm, not in catalog (§12.2) | SDK-only, no base URL (§12.2). |
| `hermes_local` | Deferred, no arm, not in catalog | CLI spawn feasible via fake-exe tests (`hermes chat -q … --yolo`, session regex), but prompt-in-argv + unconditional `--yolo` need their own gate design; Phase 3 scope is already 4 CLI + gateway + catalog + WS. First candidate for Phase 4 CLI slice. |
| `openclaw_gateway` | Deferred, no arm, not in catalog | WS JSON-RPC v4 + Ed25519 device auth + pairing (`execute.ts:45`, `:585`); no WS client dep in adapters crate (section 2 rule 2) — disproportionate this phase. |
| `acpx_local` | Deferred; tombstone parity only | Upstream always errors `acpx_local_retired` (registry `:338`); Rust type is absent from `BUILT_IN_ADAPTER_TYPES` so resolution already errors `Config`. Never implement as working; no catalog entry. |
| ACP lanes (`claude_local`/`codex_local`/`gemini_local` `engine=acp`, `kimi_local` `engine=acp`) | Deferred | Full acpx-runtime reimplementation (session handshake, warm handles, MCP/fs callbacks; `acpx-engine/execute.ts:905`). Phase 2 contract §Scope excludes; kimi rejects `acp` loudly (§8), others treat `engine` as ignored unknown key with no catalog field. |
| `paperclip_runner` | Deferred, no arm, not in catalog | Coordinator + PRP/runnerd duplex protocol; upstream execute is a `coordinator_required` stub (registry `:409`). No HTTP surface exists to contract against. |
| Plugin host (fork/JSON-RPC workers) | Out of scope | Separate subsystem upstream (`plugin-worker-manager.ts:26`); no Rust substrate. Phase 4+ candidate. |
| Retry-fresh resume (cursor/grok/kimi/pi) | Not ported (§5.2) | Single-attempt settle; operator clears `sessionId`. |
| Instructions/skills injection (`--add-dir`, `--skills-dir`, `--skill`, `--extension`, `--append-system-prompt*`, `--rules`) | Not ported | Prompt-templating/remote-target layers over the local spawn; heartbeat prompt already carries context. |
| Hermes SSE reconnect (`eventReconnectMs`) | Simplified (§12.1) | Poll-only fallback after SSE drop; poll is source of truth. |
| Model catalog / `listModels` | Not ported | Catalog emits `modelsCount: 0` (§10.1); no `providerModels` meta. |

## 15. Test plan (all lanes)

- Vendor unit tests (own file): argv tables (gate on/off, dedupe,
  sentinel models, empty-prompt omission), parser feeds (usage/
  cost/session/error extraction, garbage lines), denylist cases.
- `tests/vendor.rs` (integration): fake executables in temp dirs
  per Phase 2 §11 pattern for cursor/grok/kimi/pi — argv capture,
  stdin-vs-argv prompt proof, session resume flag, gate-off
  default (no `--yolo`/`--always-approve` emitted), pi session
  file pre-created empty + resume reuses stem file, kimi env
  additions + caller-wins, timeout/cancel settle via fake sleeper.
- `tests/hermes_gateway.rs`: section 12.1 stub scenarios (only if
  cloud slice lands).
- `tests/adapters_catalog.rs`: board 200 sorted array shape;
  agent 403; schema 200 per concrete type incl. new four;
  unknown + `cursor_cloud` schema 404; field-default literals;
  create with bad model → 400, unknown key → 201 (§10.5).
- `tests/live_events.rs`: section 11.6 scenarios.
- Regression: full workspace tests; `process`/`http` suites and
  `tests/adapters.rs` unmodified; Phase 2 vendor tests unmodified.
- Constraints: section 2 rule 5 (ports 0 / loopback stubs /
  temp-fake executables / in-memory or temp SQLite only).

## 16. Acceptance checklist

- [ ] Four CLI adapters execute through `run_child` with gated
      argv per sections 6-9; registry arms per section 4; catalog
      lists exactly the concrete types (section 10.1).
- [ ] Gates default OFF; denylist covers `--yolo`, `--trust*`,
      `--always-approve` (section 5.3); prompt-in-argv only in the
      four documented exceptions.
- [ ] Kimi `engine=acp` is a loud `Config` error; no ACP field in
      any catalog schema; no deferred type registered or listed.
- [ ] WS endpoint authenticates pre-upgrade (header or `?token=`),
      stays inside its company, polls with bounded cursors
      (section 11); REST events/activity unchanged.
- [ ] Cloud slice: `hermes_gateway` per section 12.1 **or** not
      landed at all (fallback + no catalog entry) — never a stub;
      `cursor_cloud` absent. `MCP_IMPLEMENT=NO` honored: no MCP
      surface shipped.
- [ ] No trait/`ExecCtx`/`ExecResult` change; adapters
      `Cargo.toml` unchanged; only section 2 rule 2 dep exceptions;
      full test suite green on loopback/temp substrates only.
