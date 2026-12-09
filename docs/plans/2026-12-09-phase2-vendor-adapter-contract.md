# Phase 2 Vendor Adapter Contract

Status: normative for implementation lanes. Date: 2026-12-09.
Scope: Claude, Codex, Gemini, and OpenCode local CLI adapters in Rust.
Out of scope: ACP/acpx lanes, `paperclip_runner`, cloud/gateway adapters,
secret-ref resolution, adapter catalog routes, session persistence in the
server, and any change to `process` or `http` behavior.

## 1. Authority and evidence base

Current Rust substrate (inspected):

- Trait/types: `crates/paperclip-adapters/src/lib.rs:167` (`Adapter`),
  `:68` (`ExecCtx`), `:144` (`AdapterEvent`), `:154` (`ExecResult`),
  `:28` (`AdapterError`).
- Process spawn/env/redaction substrate:
  `crates/paperclip-adapters/src/lib.rs:740`, `:759`, `:812`, `:828`.
- Registry fallback to be replaced for four types only:
  `crates/paperclip-adapters/src/lib.rs:1316`.
- Built-in type list: `crates/paperclip-domain/src/lib.rs:350`.
- Heartbeat prompt/env/timeout/cost wiring:
  `crates/paperclip-server/src/services/heartbeat.rs:281`, `:316`, `:339`,
  `:353`, `:619`, `:646`, `:702`.
- Existing fake-binary tests: `crates/paperclip-adapters/tests/adapters.rs:15`.

Upstream bodies this contract mirrors (CLI lane only):

- Claude: `packages/adapters/claude-local/src/server/execute.ts:883`,
  `parse.ts`, `permissions.ts:11`.
- Codex: `packages/adapters/codex-local/src/server/codex-args.ts:29`,
  `execute.ts`, `parse.ts`, `index.ts:20`.
- Gemini: `packages/adapters/gemini-local/src/server/execute.ts:605`,
  `parse.ts`, `index.ts:10`.
- OpenCode: `packages/adapters/opencode-local/src/server/execute.ts:628`,
  `parse.ts`, `runtime-config.ts:139`, `index.ts:45`.

## 2. Non-goals and hard constraints

1. No `Adapter` trait change. `type_id()`, `probe()`, and `execute()`
   signatures stay exactly as at `lib.rs:167`. `cancel()` stays a default
   no-op; cancellation flows through `ExecCtx::cancellation` only.
2. No `ExecCtx` or `ExecResult` field additions. Model and session travel
   inside the merged `adapterConfig` JSON (see section 5). Usage and
   session travel out inside `AdapterEvent::Usage(Value)` and
   `AdapterEvent::Meta(Value)`, which heartbeat already persists
   (`heartbeat.rs:652`).
3. No new dependencies. `Cargo.toml` of `paperclip-adapters` is unchanged:
   only `tokio`, `async-trait`, `serde_json`, `uuid`, `tracing`, `nix`,
   and workspace crates already present.
4. No shell, ever. Every vendor command is `Command::new(command).args(argv)`
   with piped stdio, mirroring `lib.rs:741`. Prompt, model, issue text, and
   session ids are never interpolated into a shell string.
5. `process` and `http` behavior is byte-for-byte preserved. Their tests
   must pass unmodified.
6. Tests never invoke real vendor CLIs, never touch existing databases,
   and never use the network except loopback port 0 where already used.
   All vendor tests drive fake executables (section 11).
7. The generic built-in fallback in `adapter_from_config` remains for every
   built-in type except the four vendor types in section 4. Unknown
   non-built-in types still return `AdapterError::Config`.

## 3. Module layout and file ownership

Exact new files (all under `crates/paperclip-adapters/`):

| Path | Owner lane | Contents |
|---|---|---|
| `src/lib.rs` (edit only) | core | `pub mod vendor;` declaration, re-exports, `adapter_from_config` arms, visibility lifts in section 4 |
| `src/vendor/mod.rs` | core | Module declarations and public re-exports only |
| `src/vendor/cli_common.rs` | core | Shared child runner, line reader, config helpers, usage/meta builders |
| `src/vendor/claude.rs` | claude lane | `ClaudeAdapter`, config parse, argv builder, stream-json parser |
| `src/vendor/codex.rs` | codex lane | `CodexAdapter`, config parse, argv builder, `--json` parser |
| `src/vendor/gemini.rs` | gemini lane | `GeminiAdapter`, config parse, argv builder, stream-json parser |
| `src/vendor/opencode.rs` | opencode lane | `OpenCodeAdapter`, config parse, argv builder, `--format json` parser |
| `src/vendor/runtime_config.rs` | opencode lane | OpenCode permission config writer used only by `opencode.rs` |
| `tests/vendor.rs` | integration lane | Fake-executable integration tests for all four vendors |

Rules:

- `vendor/mod.rs` declares `pub mod claude; pub mod codex; pub mod gemini;
  pub mod opencode;` and `mod cli_common; mod runtime_config;`, then
  re-exports `ClaudeAdapter`, `CodexAdapter`, `GeminiAdapter`, and
  `OpenCodeAdapter` at crate root via `lib.rs`.
- Only the core lane edits `lib.rs` and `cli_common.rs`. Vendor lanes edit
  only their own file (`runtime_config.rs` belongs to the opencode lane
  but is called only from `opencode.rs`).
- Only the integration lane edits `tests/vendor.rs`. Vendor lanes may add
  `#[cfg(test)]` unit tests inside their own file for pure parser/argv
  functions; integration scenarios in section 11 live in `tests/vendor.rs`.
- Reviewers review against this contract file plus the diff. A reviewer
  must not request trait changes, new dependencies, or real-CLI tests;
  those reopen this contract instead of blocking a lane silently.

Shared-helper refactor rule (core lane, before vendor lanes start):

- Lift these currently private items to `pub(crate)` with no logic change:
  `resolve_binary` (`lib.rs:617`), `kill_group` (`lib.rs:667`),
  `terminate_group` (`lib.rs:698`), `stream_reader` (`lib.rs:890`),
  `RedactHoldback` (`lib.rs:419`), `merged_config` (`lib.rs:185`),
  `get_str`/`get_secs`/`get_string_map`/`as_object` (`lib.rs:200`),
  `grace_from_secs` (`lib.rs:279`), `timeout_from_secs` (`lib.rs:270`),
  `append_tail_async` (`lib.rs:500`), `redact_secrets` (`lib.rs:240`),
  `secrets_from_args` (`lib.rs:324`), `sort_secrets` (`lib.rs:292`),
  `status_signal` (`lib.rs:651`), and `TAIL_CAP_BYTES` usage.
- `ProcessConfig` and `HttpConfig` stay private and unchanged.
- If a vendor needs behavior `ProcessAdapter::execute` cannot express
  (line-buffered parsing, Gemini argv prompt, Meta/Usage emission), it
  implements its own spawn loop in `cli_common.rs` reusing the lifted
  helpers. It must not call `ProcessAdapter::execute` and post-process,
  because post-processing cannot recover redacted, chunk-split stdout
  lines reliably and cannot inject argv prompts.

## 4. Public API: constructors, registry keys, probe

Exact public constructors (each vendor file):

```rust
pub struct ClaudeAdapter { /* private fields */ }
impl ClaudeAdapter {
    pub fn new(config: serde_json::Value) -> Result<Self, AdapterError>;
    pub fn from_config(config: serde_json::Value) -> Result<Self, AdapterError>; // delegates to new()
}

pub struct CodexAdapter { /* private fields */ }
impl CodexAdapter {
    pub fn new(config: serde_json::Value) -> Result<Self, AdapterError>;
    pub fn from_config(config: serde_json::Value) -> Result<Self, AdapterError>;
}

pub struct GeminiAdapter { /* private fields */ }
impl GeminiAdapter {
    pub fn new(config: serde_json::Value) -> Result<Self, AdapterError>;
    pub fn from_config(config: serde_json::Value) -> Result<Self, AdapterError>;
}

pub struct OpenCodeAdapter { /* private fields */ }
impl OpenCodeAdapter {
    pub fn new(config: serde_json::Value) -> Result<Self, AdapterError>;
    pub fn from_config(config: serde_json::Value) -> Result<Self, AdapterError>;
}
```

Contract for every constructor:

- `new` eagerly validates config shape exactly like
  `ProcessAdapter::with_type_id` (`lib.rs:584`): wrong JSON types in known
  keys return `AdapterError::Config` immediately; a missing `command` is
  allowed at build time because per-run `ctx.config` may supply it.
- `execute` re-parses `merged_config(stored, ctx.config)` and requires a
  non-empty resolved `command`, mirroring `ProcessAdapter::resolved`
  (`lib.rs:594`). Empty command at execute returns `AdapterError::Config`.
- No `with_type_id` constructor: each type fixes its own `type_id()`.
  A lane must not add one without amending this contract.

Registry keys and resolution (core lane edits `adapter_from_config`,
`lib.rs:1316`):

- `claude_local` -> `ClaudeAdapter`, `codex_local` -> `CodexAdapter`,
  `gemini_local` -> `GeminiAdapter`, `opencode_local` -> `OpenCodeAdapter`.
  These arms come before the generic built-in fallback arm.
- `process` and `http` arms are unchanged.
- Every other built-in type keeps the current fallback:
  `ProcessAdapter::with_type_id(other, config)` with the existing warning.
- `Registry::register` / `Registry::from_config` semantics are unchanged
  (`lib.rs:1352`, `lib.rs:1367`): explicit registration still wins.
- `BUILT_IN_ADAPTER_TYPES` (`paperclip-domain/src/lib.rs:350`) is unchanged
  in this phase; `acpx_local` and `headless` are not added.

`type_id()` values are exactly the registry keys above:
`claude_local`, `codex_local`, `gemini_local`, `opencode_local`.

`probe(ctx)` for every vendor:

- Resolves merged config (same parse as `execute`), then checks the
  binary with the lifted `resolve_binary(command, ctx.env PATH)`
  (`lib.rs:617`), mirroring `ProcessAdapter::probe` (`lib.rs:718`).
- Found: `Ok(ProbeOk::with_details(format!("command {command} found"),
  json!({"command": command, "path": path, "adapterType": type_id})))`.
  `path` is lossy string form, as today.
- Not found: `Err(AdapterError::Probe(format!("command {command:?} not found on PATH")))`.
- Probe never spawns the vendor binary, never runs `--version`, and never
  touches the network. Config-shape errors surface as `AdapterError::Config`
  from the same parse `execute` uses.
- `cancel()` is not overridden by any vendor adapter.

## 5. Shared config rules (all vendors)

Merged config = `merged_config(stored, ctx.config)` (`lib.rs:185`):
per-run ctx keys win per-key over stored keys. All keys below are read
from the merged object.

Common keys:

| Key | Type | Default | Validation |
|---|---|---|---|
| `command` | string | per-vendor default (section 6) | Trimmed; resolved-empty at execute is `Config` error. May contain `/` path or bare name searched on PATH. |
| `args` | string array | `[]` | Legacy raw argv. If present it is appended verbatim after vendor argv, before `extraArgs` is rejected for duplication (see denylist). Non-string entries are `Config` error, as in `lib.rs:532`. |
| `extraArgs` | string array | `[]` | Same validation and denylist as `args`. |
| `cwd` | string | `ctx.cwd` | Non-empty string wins over `ctx.cwd`, mirroring `lib.rs:740`. No canonicalization in this phase (trusted operator config). |
| `timeoutSec` | number | heartbeat ctx default 300s | Passed to `effective_timeout` (`lib.rs:126`): config wins, clamped 3600s, `<= 0` disables, NaN falls back to ctx. |
| `graceSec` | number | 20s vendor default | Clamped by `grace_from_secs` (`lib.rs:279`, max 60s). Diverges from process default 15s intentionally, matching upstream vendor default 20. |
| `env` | object | ignored by adapter | Must not be applied by the adapter; caller folds string values into `ctx.env` (`heartbeat.rs:316`). Non-string values are ignored by caller, never error here. |
| `model` | string | per-vendor (section 6) | Trimmed; empty string means unset. Validated per vendor in section 6. Never derived from prompt/issue data. |
| `sessionId` | string | unset (fresh) | Trimmed; empty means unset. Must match `[A-Za-z0-9][A-Za-z0-9._-]{0,127}` else `Config` error. Only ever taken from merged config, never from prompt or events in the same run. |
| `dangerouslySkipPermissions` | bool | `false` in Rust phase 2 | Explicit opt-in gate (section 9). Non-bool present is `Config` error. Codex alias `dangerouslyBypassApprovalsAndSandbox` and legacy `dangerouslyBypassSandbox` map onto the same gate (section 7). |
| `networkAccess` | bool | `true` | Codex sandbox only. Non-bool present is `Config` error. |

- Unknown keys are ignored (forward compatibility), as today.
- `modelReasoningEffort`/`reasoningEffort`, `effort`, `chrome`,
  `maxTurnsPerRun`, `search`, `fastMode`, `variant`, `sandbox` are
  vendor-scoped keys defined in section 6; on other vendors they are
  ignored unknown keys.
- String-number coercion is forbidden: a numeric `model` or string
  `timeoutSec` that does not parse as the declared type is a `Config`
  error when the key is read, not a silent default. (`timeoutSec` keeps
  current `get_secs` leniency: absent/non-number means unset.)

## 6. Per-vendor config, argv, stdin, cwd, env

Order notation: argv is built left to right exactly as listed. `args` then
`extraArgs` (each in stored order) are appended last, after the terminal
prompt element where one exists, except Codex/OpenCode/Gemini notes below.
`--` separator is never inserted by the adapter.
Env construction is always the shared rule in section 8 plus the
vendor additions listed here. Cwd is always: resolved `config.cwd` if
non-empty, else `ctx.cwd` (which heartbeat sets from agent config or `.`).

### 6.1 Claude (`claude_local`, `src/vendor/claude.rs`)

Config keys beyond section 5:

| Key | Type | Default | Validation |
|---|---|---|---|
| `command` default | string | `claude` | Upstream `execute.ts:185`. |
| `model` | string | unset (`--model` omitted) | Trimmed; must match `[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}` else `Config`. Rust phase 2 always passes `--model <model>` when set; Bedrock gating from upstream is not ported (no Bedrock env detection in Rust). |
| `effort` | string | unset | One of `low,medium,high,xhigh,max` else `Config`. |
| `chrome` | bool | `false` | Non-bool present is `Config`. |
| `maxTurnsPerRun` | number | `0` (omitted) | Must be finite integer `>= 0` else `Config`; `> 0` adds `--max-turns <n>`. |
| `managedAiConnection` | bool | `false` | Non-bool present is `Config`. |
| `dangerouslySkipPermissions` | bool | `false` (Rust) | Upstream default is `true` (`execute.ts:449`); Rust deliberately defaults off (section 9). |

Argv (upstream `execute.ts:883` minus MCP/instructions-file features):

```text
--print --output-format stream-json --verbose
[--setting-sources user]                     if managedAiConnection
[--resume <sessionId>]                       if sessionId set
[--dangerously-skip-permissions]             if dangerouslySkipPermissions
[--chrome]                                   if chrome
[--model <model>]                            if model set
[--effort <effort>]                          if effort set
[--max-turns <n>]                            if maxTurnsPerRun > 0
<args...> <extraArgs...>                     (denylist-checked)
```

Prompt delivery: stdin only. Non-empty `ctx.prompt` is written verbatim
to child stdin and stdin is closed, exactly like `lib.rs:812`. The prompt
never appears in argv. Empty prompt means stdin is still piped and closed
with no bytes (vendor CLI must not block on a terminal; stdin is never
inherited).

Not ported in phase 2: `--append-system-prompt-file`, `--mcp-config` /
`--strict-mcp-config`, `--add-dir` prompt bundle, `IS_SANDBOX` env,
Bedrock model gating, ACP lane. Keys for those features, if present, are
ignored unknown keys; a lane must not synthesize file paths from config
without a contract amendment.

### 6.2 Codex (`codex_local`, `src/vendor/codex.rs`)

Config keys beyond section 5:

| Key | Type | Default | Validation |
|---|---|---|---|
| `command` default | string | `codex` | Upstream `execute.ts:610`. |
| `model` | string | unset | Alias-normalized before argv: `gpt-5.6` -> `gpt-5.6-sol` (upstream `index.ts:67`). Trimmed; same charset as Claude model else `Config`. Empty after trim means unset. |
| `modelReasoningEffort` (fallback `reasoningEffort`) | string | unset | Trimmed; non-empty adds `-c model_reasoning_effort=<json-string>`. |
| `search` | bool | `false` | Non-bool present is `Config`. |
| `fastMode` | bool | `false` | Applied iff `fastMode` is true and normalized model is in the upstream five-model set (`gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna`, `gpt-5.5`, `gpt-5.4`). Otherwise ignored with the upstream ignore-reason recorded in Meta; never silently enables fast mode. |
| `dangerouslyBypassApprovalsAndSandbox` | bool | unset | Primary Codex gate key. |
| `dangerouslyBypassSandbox` | bool | unset | Legacy alias. Precedence: `dangerouslySkipPermissions` if present, else `dangerouslyBypassApprovalsAndSandbox`, else `dangerouslyBypassSandbox`, else `false` (Rust). Upstream default `true` (`index.ts:20`) is intentionally not copied. |
| `skipGitRepoCheck` | bool | `false` | Non-bool present is `Config`. |
| `networkAccess` | bool | `true` | See argv sandbox rules. |

Argv (upstream `codex-args.ts:47`, Rust-gated):

```text
[exec --json]                                always first two elements
[-c features.shell_snapshot=false
 -c shell_environment_policy.inherit=all
 -c shell_environment_policy.set.<KEY>=... ] see env note; only keys actually set in child env, sorted
[--skip-git-repo-check]                      if skipGitRepoCheck and not already in extraArgs
[--search]                                   if search: logically before exec; implementation unshifts to front of final argv including before "exec" only when this contract's test expects ["--search","exec",...]; otherwise immediately after "exec". Lane must pick ONE and pin it in tests; recommended: ["--search","exec","--json",...] to mirror upstream unshift.
[-c sandbox_mode="workspace-write"
 -c sandbox_workspace_write.network_access=<true|false>]
                                             if NOT bypassed; networkAccess=false forces false here
[--dangerously-bypass-approvals-and-sandbox] if bypass gate true
[--model <normalizedModel>]                  if model set
[-c model_reasoning_effort="<effort>"]       if effort set (JSON-encoded string)
[-c service_tier="fast" -c features.fast_mode=true] if fastModeApplied
<args...> <extraArgs...>                     (denylist-checked; explicit sandbox tokens in extraArgs suppress injected sandbox -c pair, mirroring upstream resolveCodexLocalCliPolicy)
[resume <sessionId> -]                       if sessionId set
[-]                                          otherwise (terminal stdin marker)
```

Explicit-sandbox detection (upstream policy): if `args`/`extraArgs`
contain any of `--full-auto`, `--yolo`, `-c sandbox_mode=...`,
`sandbox_workspace_write.network_access=false`, or a profile flag
(`--profile`), the adapter suppresses its injected sandbox `-c` pair and
treats the run as operator-sandboxed. Such tokens are allowed only
because they come from trusted stored config, and the bypass flag itself
is still emitted only when the gate bool is true. This interaction must
be unit-tested with pure argv tests (no process spawn needed).

Prompt delivery: stdin only, to the terminal `-` argument. Never in argv,
never in `-c` values.

Env additions: `CODEX_HOME` only if already present in `ctx.env` (caller
supplied); the adapter never invents a home directory. Shell-snapshot
`-c` keys (above) are derived from the final child env key set sorted
ascending; values are never embedded in argv. If the env key set is
empty, only `features.shell_snapshot=false` and `inherit=all` are passed.

### 6.3 Gemini (`gemini_local`, `src/vendor/gemini.rs`)

Config keys beyond section 5:

| Key | Type | Default | Validation |
|---|---|---|---|
| `command` default | string | `gemini` | Upstream `execute.ts:243`. |
| `model` | string | `auto` | `auto` (case-sensitive) means omit `--model`. Other values: same charset as Claude model else `Config`. |
| `sandbox` | bool | `false` | Non-bool present is `Config`. Controls `--sandbox` vs `--sandbox=none`; distinct from the permissions gate. |
| `dangerouslySkipPermissions` | bool | `false` (Rust) | Gates `--approval-mode yolo` (below). Upstream emits yolo unconditionally (`execute.ts:609`); Rust phase 2 emits it only under this gate. Without the gate the CLI may wait for approval; that is the operator's explicit choice and timeout will settle the run. |

Argv (upstream `execute.ts:605`, Rust-gated):

```text
--output-format stream-json
[--resume <sessionId>]                       if sessionId set
[--model <model>]                            if model set and != "auto"
[--approval-mode yolo]                       if dangerouslySkipPermissions
[--sandbox]                                  if sandbox == true
[--sandbox=none]                             otherwise (exactly one of the two)
<args...> <extraArgs...>                     (denylist-checked)
--prompt <prompt>                            last two elements when prompt non-empty (single argv element, verbatim); both omitted when ctx.prompt is empty
```

Prompt delivery: argv only, as the single element after `--prompt`.
Stdin is piped and closed with no bytes; the prompt must never also be
written to stdin. This is the sole vendor exception to stdin-only prompt
delivery and exists because the Gemini CLI has no stdin prompt mode.
Security note: argv is visible in the process table on multi-user hosts;
this is inherent to the upstream CLI contract and must be called out in
the lane PR description. Secrets must therefore never be folded into the
prompt by callers who rely on process-table secrecy (heartbeat prompt is
snapshot JSON + issue text, `heartbeat.rs:281`).

Env additions (only when not already set by caller): `TERM` is left as
caller supplied (adapter sets no TERM), `NO_BROWSER=1`,
`COLORTERM=truecolor`. `GEMINI_API_KEY` / `GOOGLE_API_KEY` pass through
only via `ctx.env`. `GEMINI_CLI_TRUST_WORKSPACE=true` is set only when
`dangerouslySkipPermissions` is true. Resume retry-fresh behavior from
upstream (`execute.ts:797`) is not ported; see section 10.

### 6.4 OpenCode (`opencode_local`, `src/vendor/opencode.rs` + `runtime_config.rs`)

Config keys beyond section 5:

| Key | Type | Default | Validation |
|---|---|---|---|
| `command` default | string | `opencode` | Upstream `execute.ts:243`. |
| `model` | string | `openai/gpt-5.2-codex` | Must contain exactly one `/` separating non-empty provider and model parts, each matching `[A-Za-z0-9][A-Za-z0-9._-]{0,127}` with no whitespace, else `Config`. Upstream calls model required (`index.ts:103`); Rust applies the default above when unset so existing agents with `{command}` only keep working. |
| `variant` | string | unset | Trimmed; must match `[A-Za-z0-9][A-Za-z0-9._-]{0,127}` else `Config`. |
| `dangerouslySkipPermissions` | bool | `false` (Rust) | Gates runtime-config permission injection only; there is no CLI flag (upstream `runtime-config.ts:139`). |
| `printLogs` | bool | unset | When unset, presence of env `PAPERCLIP_OPENCODE_PRINT_LOGS` in `ctx.env` with value `1`/`true` (case-insensitive) enables `--print-logs`. Non-bool present is `Config`. Env values are redacted from logs by the shared substrate regardless. |

Argv (upstream `execute.ts:628`):

```text
run --format json
[--print-logs]                               per printLogs rule above
[--session <sessionId>]                      if sessionId set
[--model <model>]                            always (default applies)
[--variant <variant>]                        if variant set
[--dir <effectiveCwd>]                       unless args/extraArgs already contain --dir or --dir=...
<args...> <extraArgs...>                     (denylist-checked)
```

`<effectiveCwd>` is the resolved cwd string (config cwd else `ctx.cwd`
lossy). It is passed both as process cwd and as `--dir`, matching upstream.

Prompt delivery: stdin only, verbatim `ctx.prompt`. Never in argv.

Runtime config (`runtime_config.rs`, opencode lane only):

- Function: `pub(crate) fn prepare_runtime_config(config_dir: &Path,
  skip_permissions: bool) -> Result<PathBuf, AdapterError>` returning the
  config file path to expose via env (below). It writes
  `opencode.json` containing `{"permission":"allow"}` merged over any
  existing JSON object in that file, when `skip_permissions` is true.
  When false, it writes nothing and returns the dir unchanged.
- The config dir is `ctx.cwd/.paperclip-opencode/` created on demand
  (mode default). No global `~/.config/opencode` writes in phase 2.
- Env `OPENCODE_CONFIG_DIR` is set to that dir only when
  `skip_permissions` is true. `OPENCODE_DISABLE_PROJECT_CONFIG=true` is
  always set after caller env (upstream `execute.ts:328`), overriding any
  caller value. `OPENCODE_ALLOW_ALL_MODELS` and
  `PAPERCLIP_OPENCODE_*` provider/small-model env pass through only via
  `ctx.env`; the adapter never sets them.
- Failure to create/write the runtime config is an `AdapterError::Config`
  before spawn; the run must not silently fall back to permissive defaults.

## 7. Shared execution substrate (cli_common.rs)

Every vendor `execute` must use this exact substrate, implemented once in
`src/vendor/cli_common.rs` by the core lane:

```rust
pub(crate) struct ChildRunSpec {
    pub command: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub stdin_bytes: Option<String>, // None = pipe closed empty; Some = write then close
    pub timeout: Option<std::time::Duration>,
    pub grace: std::time::Duration,
}

pub(crate) struct ChildRunOutcome {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub spawn_pid: Option<u32>,
}
```

Substrate rules (identical to `ProcessAdapter::execute`, `lib.rs:733`):

1. `Command::new(command).args(argv)`, stdin/stdout/stderr piped,
   `kill_on_drop(true)`, unix `process_group(0)`, `current_dir(cwd)` when
   non-empty.
2. Env: `env_clear()`, then `PATH` (ctx value else server PATH), then
   exactly `ctx.env`, then vendor env additions (section 6), then always
   `PAPERCLIP_RUN_ID`, `PAPERCLIP_AGENT_ID`, `PAPERCLIP_COMPANY_ID` from
   ctx (these three win over any caller value, as at `lib.rs:773`).
   Config `env` is never applied here. Loader keys and run-token spoofing
   remain the caller's job (`heartbeat.rs:316`); the adapter must not
   re-add stripped keys.
3. On spawn: emit `AdapterEvent::Spawn { pid }` if pid known.
4. Secrets list = `ctx.secret_values()` (`lib.rs:110`) extended with
   `secrets_from_args(&argv)` (`lib.rs:324`), sorted longest-first.
   This must include values following secret-ish flags in vendor argv.
5. Stdout is read line-buffered through `RedactHoldback`
   (`lib.rs:419`): complete lines (including `\n`) are redacted whole,
   appended to the 8 KiB stdout tail (`TAIL_CAP_BYTES`, `lib.rs:24`), and
   emitted as `AdapterEvent::Log { stream: "stdout", chunk }` chunks.
   Line buffering must not delay partial-line output by more than one
   read chunk: a chunk with no newline is held only for secret-boundary
   safety (holdback semantics), then flushed redacted. Stderr uses the
   existing `stream_reader` (`lib.rs:890`) unchanged and emits
   `Log { stream: "stderr", .. }`.
6. The parser callback receives each complete redacted stdout line as
   `&str` (without trailing newline handling requirements; parsers trim).
   It returns events to emit in order: `Meta`, `Usage`, additional `Log`
   chunks if needed. The raw line is already emitted as `Log` by rule 5
   before parsing, so persisted run logs retain full vendor output.
7. Wait/timeout/cancel race is exactly `lib.rs:828`: biased `select!` on
   child wait, timeout sleep (only when timeout is `Some`), and
   `ctx.cancellation.cancelled()`; timeout and cancel both call
   `terminate_group(child, grace)` (`lib.rs:698`, TERM group, grace,
   KILL group). Reader tasks are awaited with a 2s bound (`lib.rs:843`)
   so detached grandchildren cannot hang settle.
8. Exit mapping to `ExecResult` is exactly `lib.rs:850`: `exit_code` from
   status, `signal` from `status_signal`, `timed_out`/`cancelled` flags,
   error string `timed out after ...` / `cancelled` / `exit code N` /
   `terminated by signal ...`, tails re-redacted with `redact_secrets`.
   Vendor parsers may override `error` (section 10) but must never change
   `exit_code`, `signal`, or `timed_out`.
9. Spawn failure returns `AdapterError::Spawn` naming only the command
   (never argv), as at `lib.rs:777`.

Timeout inheritance (no vendor divergence):

- `effective_timeout(config.timeout_sec)` (`lib.rs:126`) decides:
  config `timeoutSec` (non-NaN) wins over `ctx.timeout`; clamped 3600s;
  `<= 0` disables; ctx `ZERO` means none. Heartbeat already puts its
  300s default into `ctx.timeout` (`heartbeat.rs:339`), so vendors
  inherit 300s with no config key.
- Grace: `grace_from_secs(config.grace_sec)` with vendor default 20s
  when the key is absent (each vendor parser supplies `Some(20.0)` as
  the absent-case default before calling the helper; helper still clamps
  to max 60s).

Cancellation inheritance:

- Only `ctx.cancellation` is honored. Trait `cancel()` stays default.
- Cancelled runs settle via heartbeat checking `cancellation.is_cancelled()`
  (`heartbeat.rs:716`); the adapter returns `error = "cancelled"` and the
  child's real exit status, exactly like process at `lib.rs:854`.

## 8. Output parsing, Meta/Usage/session mapping

General rules for all vendors:

- Each parser is a pure function over one line:
  `fn feed_line(&mut self, line: &str)` plus `fn finish(self) -> ParseOutcome`
  where `ParseOutcome { meta: Option<Value>, usage: Option<Value>, error: Option<String>, final_text_seen: bool }`.
  Unit tests drive parsers directly without spawning.
- Non-JSON lines on stdout are ignored by the parser (still logged raw).
  A run with zero parseable lines and exit code 0 still succeeds with no
  Meta/Usage; a run with zero parseable lines and non-zero exit fails via
  the substrate exit-code error.
- `Meta` is emitted at most once per run, after parsing completes (or
  incrementally when session id first appears, then updated at finish;
  lanes must pick finish-only emission for simplicity). Meta payload keys:
  `adapterType`, `sessionId` (when known), `model` (resolved model when
  known), `command`, `cwd`, plus vendor extras below. Meta must never
  contain env values, prompt text, or argv elements beyond `command`.
- `Usage` is emitted at most once per run, at finish, only when the
  parser produced token counts or a cost. Payload keys follow heartbeat
  cost extraction (`heartbeat.rs:353`): `provider`, `model`,
  `inputTokens`, `outputTokens`, `cachedInputTokens` (Codex/Gemini),
  `cacheReadInputTokens`, `cacheCreationInputTokens` (Claude),
  `reasoningTokens` (when present), `costUsd` (number or `null`),
  `amountSubCents` (integer, only when cost known), `complete` (bool).
  Heartbeat reads `amountSubCents` else `costCents` else `costUsd`;
  adapters must emit `amountSubCents` computed as
  `round(costUsd * 1_000_000_000)` clamped `>= 0` when cost is known,
  and omit it (with `costUsd: null`, `complete: false`) when unpriced.
  Token counts are `u64` parsed from JSON numbers; negative, fractional,
  or non-number values are treated as absent, never clamped silently.
- Session id validation on output: trimmed non-empty string matching the
  section 5 session charset, max 256 chars; otherwise ignored (treated
  as unknown session). Session ids are data, never argv in the same run.

Per-vendor line mapping:

Claude (`claude.rs`, JSONL stream-json, upstream `parse.ts`):

- `system`/`assistant` events: capture `session_id`.
- `assistant.message.usage`: accumulate per `message.id` (dedupe by id):
  `input_tokens + cache_creation_input_tokens` = input,
  `cache_read_input_tokens` = cached, `output_tokens` = output.
- Terminal `type=result`: `is_error` true, subtype starting `error`, or
  `api_error_status`/`error_status` 401/403, or non-empty `error`/`errors[]`
  sets parser error (first message, redacted by substrate since lines are
  pre-redacted; still truncate to 500 chars).
- Usage at finish: prefer per-model `modelUsage` when present
  (`inputTokens + cacheCreationInputTokens`, `cacheReadInputTokens`,
  `costUSD` summed); `costUsd` = `total_cost_usd` else summed model cost
  else `null`. `provider` = `anthropic`; `model` = result model when
  single-model else `"mixed"` when multiple models present, mirroring
  upstream `execute.ts:1002`. `complete` = terminal result seen.
- Timeout error text reuses substrate `timed out after ...`; parser must
  not invent a second timeout message.

Codex (`codex.rs`, `--json` JSONL, upstream `parse.ts`):

- `thread.started.thread_id` = session id.
- `item.completed` with `item.type=agent_message`: record final text
  presence (`final_text_seen`); text itself stays in raw Log lines.
- Errors: `error.message`, `turn.failed.error.message`. Harness crash:
  child exit non-zero with protocol events but no terminal
  `error`/`turn.completed`/`turn.failed` event: parser error =
  `codex exited without terminal event (exit code N)`.
- Usage only from terminal events (`turn.completed`): `input_tokens`,
  `output_tokens`, `cached_input_tokens`; stored `inputTokens` =
  `input - cached` clamped `>= 0`. `costUsd` is always `null` and
  `complete` false unless a terminal usage object was seen (then
  `complete` true, cost still null/unpriced). `provider` = `openai`.

Gemini (`gemini.rs`, stream-json JSONL, upstream `parse.ts`):

- Session id from any event field `session_id|sessionId|sessionID|
  checkpoint_id|thread_id` (first valid wins).
- Text events (`assistant.message`, `message` role assistant) set
  `final_text_seen`; result text is fallback only.
- Errors: `type=result` with `is_error=true`, subtype error, or status
  error/failed; plus `type=error` and `system/error` events. Exit code
  53 with turn-limit content is an error (`gemini turn limit reached`).
- Usage accumulated from `usage|usageMetadata|stats`:
  `promptTokenCount` (minus cached), `cachedContentTokenCount`,
  `candidatesTokenCount` + `thoughtsTokenCount` = output,
  `toolUsePromptTokenCount` ignored for billing totals but included in
  Meta when present. `costUsd` from `total_cost_usd|cost_usd|cost` else
  null. `provider` = `google`.

OpenCode (`opencode.rs`, `--format json` JSONL, upstream `parse.ts`):

- `sessionID` on every event = session id (first valid wins).
- `type=text`: record `part.text` presence keyed by `part.messageID`;
  final text considered seen only when last `step_finish` has
  `part.reason == "stop"`.
- `step_finish`: accumulate `part.tokens.input/output`,
  `cache.read`, `cache.write`, `reasoning`; sum `part.cost`.
  Missing tokens or cost at finish => `costUsd: null`, `complete: false`.
- Errors: `type=error` (`error.message|name|code` fallback, truncated
  500 chars) and `tool_use` parts with `state.status=error`.
  `provider` = first segment of resolved `provider/model` model string.

## 9. Security gates

These gates are normative. A lane that weakens one must amend this file
in the same change with reviewer sign-off.

1. Permission-bypass gate (deliberate divergence from upstream):
   Upstream defaults bypass ON (Claude `execute.ts:449`, Codex
   `index.ts:20`, OpenCode `runtime-config.ts:139`, Gemini yolo
   unconditional). Rust phase 2 defaults `dangerouslySkipPermissions`
   (and Codex aliases) to `false`. The bypass artifact is emitted only
   when the merged config explicitly sets the gate to `true`:
   Claude `--dangerously-skip-permissions`, Codex
   `--dangerously-bypass-approvals-and-sandbox`, Gemini
   `--approval-mode yolo` (+ `GEMINI_CLI_TRUST_WORKSPACE=true`),
   OpenCode runtime-config `{"permission":"allow"}`.
   The gate must never be inferred from model, prompt, issue fields,
   env vars, or event output. Operators migrating upstream agents with
   the key absent will run sandboxed; that is intentional.
2. `extraArgs`/`args` denylist (checked before spawn, `Config` error
   naming the offending token index, never the token value from a secret
   flag): reject any element equal to, or `--flag=value` form of,
   `--dangerously-skip-permissions`, `--dangerously-bypass-approvals-and-sandbox`,
   `--full-auto`, `--yolo`, `--approval-mode` (Gemini lane only rejects
   a following value of `yolo`; other approval modes pass through),
   `--trust` / `--trust-workspace*` prefixes, unless the section 9.1
   gate is `true` for that vendor. Codex explicit-sandbox tokens listed
   in section 6.2 (`sandbox_mode=`, `network_access=false`, `--profile`)
   are not denied; they suppress injected sandbox `-c` instead.
   Rationale: stored config is trusted-operator input, but a deny-by-
   default gate prevents copied upstream configs from silently widening
   permissions. Denylist matching is exact-token and `--flag=value`
   prefix only; lanes must unit-test both forms.
3. Env allowlist inheritance: children get `env_clear()` + PATH +
   `ctx.env` + PAPERCLIP ids only (section 7.2). Server env (HOME,
   secrets) must never leak. Vendor additions are limited to the named
   non-secret keys in section 6. Caller stripping of `LD_*`/`DYLD_*` and
   `PAPERCLIP_RUN_TOKEN`/`PAPERCLIP_RUN_ID` spoofing
   (`heartbeat.rs:316`) must be preserved; adapters set
   `PAPERCLIP_RUN_TOKEN` only via `ctx.env` pass-through, never from
   config.
4. Redaction inheritance: every stdout line, stderr chunk, tail, parser
   error string, Meta, and Usage payload passes the substrate secret set
   (`ctx.secret_values` + argv secrets, `lib.rs:110`) through
   `RedactHoldback` semantics. Usage/Meta builders must accept only
   validated numbers and charset-checked ids/models; they must never
   copy arbitrary vendor JSON fields wholesale into payloads, because
   DB persistence redaction (`paperclip-db` shaped-secret redaction) is
   only a second layer. Secrets under 4 bytes are unredactable in both
   layers today (known residual); lanes must not log env values to
   "help" debugging.
5. Model/session/cwd are config-only: argv fragments for `--model`,
   `--resume`/`resume`, `--session`, `--dir`, `-c` effort values, and
   cwd come solely from validated merged config (sections 5-6). Issue
   title/description and snapshot JSON in `ctx.prompt` are untrusted
   data (`heartbeat.rs:281`); they may only reach the child via stdin
   (Claude/Codex/OpenCode) or the single Gemini `--prompt` element.
   Output-derived session ids are never fed back into argv in the same
   run; resume-next-run persistence is a server concern outside this
   phase (Meta `sessionId` is the hand-off).
6. No network in adapters: vendor adapters spawn local processes only.
   They must not open sockets, resolve DNS, or honor URL/IP config keys.
   The HTTP adapter SSRF guard (`lib.rs:1001`) is untouched and not
   reused here.
7. OpenCode runtime config: written only under resolved cwd
   (`.paperclip-opencode/`), never to user-global config dirs, never
   when the gate is false. Existing file content other than the
   `permission` key is preserved by JSON merge; non-object existing
   JSON is a `Config` error, not an overwrite.

## 10. Final/error/session mapping and resume

Precedence when settling `ExecResult` (highest first):

1. Spawn/config failure: `Err(AdapterError)` from `execute`; heartbeat
   settles Failed (`heartbeat.rs:723`). No Meta/Usage emission required.
2. Timeout (`timed_out=true`): substrate error `timed out after ...`
   wins over any parser error. Heartbeat settles TimedOut
   (`heartbeat.rs:714`) before checking parser errors.
3. Cancellation (`cancelled`): substrate error `cancelled` wins over
   parser error. Heartbeat settles Cancelled via token check.
4. Parser error (terminal error event, auth 401/403 for Claude, Codex
   harness-crash rule, Gemini exit 53, OpenCode error event): if child
   exited 0 but parser saw a terminal error, override `error` with the
   parser message (truncated 500 chars, pre-redacted) while keeping
   `exit_code=Some(0)`; heartbeat then settles Failed because
   `error.is_some()` (`heartbeat.rs:712`). If child already exited
   non-zero, keep substrate `exit code N` unless parser error is more
   specific and child exit was 1; lanes must document their choice in
   unit tests. Never clear a substrate error with a successful parse.
5. Success: exit 0, no parser error => `error=None`, heartbeat Succeeded.

Session/resume rules:

- Fresh run: no `sessionId` in merged config => no resume argv tokens.
- Resume run: validated `sessionId` adds exactly the vendor resume
  tokens in section 6. No cwd/remote-identity matching and no
  retry-fresh-on-unknown-session in phase 2 (upstream does both for
  Gemini/OpenCode); an unknown session surfaces as a normal vendor
  error for that run. This divergence must be noted in the lane PR.
- Emitted `Meta.sessionId` is the only session hand-off. Clearing or
  persisting it into agent runtime config is out of scope here.

Usage emission order: `Spawn` (at spawn), then `Log` lines as read, then
`Meta`, then `Usage`, before `execute` returns. Heartbeat keeps the last
Usage (`heartbeat.rs:653`), so single-emission keeps accounting exact.

## 11. Test scenarios (fake executables only)

Harness (integration lane, `crates/paperclip-adapters/tests/vendor.rs`):

- Reuse `ctx_with`/`collect_events`/`finish_events` patterns from
  `tests/adapters.rs:15`. Each test creates a temp dir, writes an
  executable fake (python3 script with shebang, `0o755`) that records
  `argv`, selected env keys, cwd, and stdin bytes to a capture JSON file
  whose path is passed via `ctx.env["FAKE_CAPTURE"]`, then emits canned
  vendor JSONL on stdout (and optionally stderr) and exits with a chosen
  code. Tests set `command` to the fake path. No test may reference a
  real `claude`/`codex`/`gemini`/`opencode` binary.
- Timeouts in tests ≤ 30s ctx timeout; timeout/cancel tests use a fake
  that sleeps 30s and assert settle in < 5s, mirroring
  `tests/adapters.rs:117`.
- HTTP/port-0 and in-memory SQLite rules from existing tests are
  unchanged; vendor tests need no server or DB.

Shared scenarios (run once per vendor where marked):

1. Probe found/missing: fake on PATH-less ctx returns `ProbeOk` with
   path; missing command returns `AdapterError::Probe`. Probe spawns
   nothing (assert capture file absent).
2. Argv exactness: capture argv equals the section 6 list for default
   config (bypass off, no model/session) and for fully-loaded config
   (model, session, gate on, extraArgs). Assert order exactly.
3. Prompt delivery: Claude/Codex/OpenCode capture stdin == prompt and
   prompt absent from every argv element; Gemini capture argv last two
   elements == `--prompt`, prompt; stdin empty. Empty prompt: Claude/
   Codex/OpenCode stdin empty, Gemini omits `--prompt` pair.
4. Env allowlist: set a server-side sentinel env var in the test
   process; assert fake env lacks it, contains ctx var + PATH +
   `PAPERCLIP_RUN_ID`, and lacks `LD_PRELOAD` even when config env
   tries to set it via ctx (caller-strip behavior documented; adapter
   test asserts adapter itself does not add it).
5. Redaction: fake prints a ctx secret split across two writes/chunks
   on stdout and stderr; assert `Log` chunks and both tails contain
   `***` and never the secret. Reuse split-secret pattern from
   `tests/adapters.rs:407`.
6. Timeout: fake sleeps; ctx timeout 1s (or config `timeoutSec: 1`);
   assert `timed_out`, error mentions timed out, wall time < 5s, child
   group dead (`sleep` grandchild variant optional).
7. Cancel: cancel token after spawn; assert error `cancelled`, settle
   < 5s.
8. Usage/Meta mapping: fake emits vendor terminal lines (section 8
   fixtures inline in the fake script); assert exactly one `Meta` with
   expected `sessionId`/`model` and one `Usage` with expected tokens,
   `costUsd`, `amountSubCents = round(costUsd*1e9)`, `provider`,
   `complete`. Unpriced variant (Codex always; others with cost fields
   removed) asserts `costUsd: null`, no `amountSubCents`.
9. Parser error with exit 0: fake emits terminal error line, exits 0;
   assert `ExecResult.error` is parser message, exit_code preserved.
10. Non-zero exit passthrough: fake exits 3 with stderr text; assert
    error `exit code 3` (or documented parser override), tails bounded
    8 KiB.
11. Config validation matrix (pure, no spawn): numeric `model`, bad
    `sessionId` chars, non-bool gate, non-string-array `extraArgs`,
    bad `effort`, OpenCode model without `/`, Gemini model with space:
    each `new()` or `execute` returns `AdapterError::Config`. Empty
    command at execute is `Config`; at `new()` is allowed.
12. Denylist: `extraArgs: ["--yolo"]` (and `--dangerously-skip-permissions`
    form) with gate off => `Config` error, fake never spawned (capture
    absent); with gate on => argv contains token exactly once (adapter
    must dedupe its own emitted bypass token against extraArgs).

Per-vendor scenarios:

- Claude: resume argv `--resume <id>`; `--model` omitted when unset;
  `maxTurnsPerRun: 3` => `--max-turns 3`, `0` omitted; multi-model
  `modelUsage` => Usage `model == "mixed"`; 401 result => parser error.
- Codex: default sandbox `-c` pair present, bypass flag absent;
  gate on => bypass flag present and sandbox pair absent;
  `networkAccess: false` => `network_access=false` asserted;
  `gpt-5.6` model normalized to `gpt-5.6-sol` in argv; resume argv
  `resume <id> -`; harness-crash fixture (events, exit 1, no terminal)
  => parser error; `--search` position pinned per section 6.2 choice.
- Gemini: default model `auto` omits `--model`; explicit model adds it;
  `sandbox: true/false` toggles `--sandbox`/`--sandbox=none`; gate off
  omits `--approval-mode yolo`; exit 53 fixture => turn-limit error.
- OpenCode: default model `openai/gpt-5.2-codex` in argv; `--dir`
  equals resolved cwd and is suppressed when extraArgs supplies `--dir`;
  gate on writes `.paperclip-opencode/opencode.json` with
  `permission=allow` and sets `OPENCODE_CONFIG_DIR` in fake env; gate
  off writes no file; `OPENCODE_DISABLE_PROJECT_CONFIG=true` always in
  fake env; step_finish accumulation fixture => Usage sums asserted.

Pure unit tests (inside each vendor file): argv builder table tests and
parser `feed_line`/`finish` fixture tests. These must cover every line
kind in section 8 plus malformed JSON, missing fields, negative/fractional
token counts, and invalid output session ids (ignored).

Acceptance gate for all lanes: `cargo test -p paperclip-adapters` green,
including pre-existing `tests/adapters.rs` unmodified; no test spawns a
real vendor binary (grep review: no test may pass a bare vendor command
name as `command` except probe-missing cases using a nonsense name like
`definitely-missing-binary-xyz`).




