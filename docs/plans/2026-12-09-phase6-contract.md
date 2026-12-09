# Phase 6 Contract

Status: normative for implementation lanes. Date: 2026-12-09.
Base: Rust migration HEAD `checkpoint/0.1.6` (`10e91d6`, Phase 5
merged, `VERSION=0.1.6`). Upstream reference:
`/home/michel/projects/paperclip`.
Contracts inherited: `docs/plans/2026-12-09-phase5-contract.md`
(section 4 = MCP tranche 2, section 5 = ACP deny-all engine,
section 6.5 = plugin exclusions, section 8 = runner NO-GO),
`docs/plans/2026-12-09-phase4-contract.md`,
`docs/plans/2026-12-09-phase3-contract.md`,
`docs/plans/2026-12-09-phase2-vendor-adapter-contract.md`.
BACKLOG Phase 6 line (`BACKLOG.md:25`) is the scope source; this
contract narrows it to slices S1–S4 below. Everything in that
line not named here stays deferred (section 10).

Global constraints (every lane): `CARGO_HOME=/tmp/pl-cargo-home`
for cargo; in-memory/temp SQLite only, never an existing DB (no
Postgres/Redis); loopback stubs bind `127.0.0.1:0` only, never
3100/10000 (troll-claimed); fake executable scripts and loopback
stubs only — tests never execute real vendor CLIs and never call
real model/cloud APIs. Read-only `--help`/`--version`/`help`
inspection of the installed `grok` binary is allowed for
forensics only: NO prompt runs, NO agent runs, NO API calls.
Bypass/permission gates default OFF and DENY; upstream
approve-all defaults are never copied. No fake/stub success
paths: deferred items stay unregistered with error envelopes.
Zero new dependencies (section 2). Disk is at 99% (19G avail);
if disk-full `lld` errors appear, delete only
`target/debug/incremental` and retry. Do not commit: the
coordinator runs smokes, version bump, and commit at close-out;
lanes do not. Stage by explicit path only — untracked
`.claude`, `.envrc`, `.gemini`, `.mcp.json` are tooling files,
not in `.gitignore`, and must never be staged.

## 0. Decisions (normative tokens — exactly one per slice)

- S1 Grok Build update, CLI engine (section 4):
  `GROK_IMPLEMENT=YES`
- S1 cursor kept as legacy, behavior unchanged (section 4.6):
  `CURSOR_LEGACY=KEEP`
- S1 grok `engine=acp` under the Phase 5 deny-all ACP engine
  (section 4.5): `GROK_ACP=SPIKE-GATED` — YES only if the
  section 4.5 spike proves the ACP wire against a fake harness;
  otherwise NO and `engine:"acp"` stays a loud `Config` error.
  Never a stub, never silent CLI fallback.
- S2 MCP tranche 3 (section 5): `MCP3_IMPLEMENT=YES`
  (exactly 7 new tools, 28 total)
- S3 plugin events bus (section 6.1): `PLUGIN_EVENTS=YES`
- S3 plugin `http.fetch` (section 6.2): `HTTP_FETCH=NO`
  (design only; stays `METHOD_NOT_IMPLEMENTED`)
- S4 environments core registry CRUD (section 7):
  `ENVIRONMENTS_IMPLEMENT=YES` (core registry only)
- Paperclip runner / PRP (section 8): `RUNNER_IMPLEMENT=NO`

Spike clause (S1 only, two gates): the grok CLI parser rewrite
(section 4.1) and the grok ACP enable (section 4.5) each require
a fake-harness capture/spike before the parser or spawn-table
wiring lands. On parser-spike failure the grok adapter keeps
failing loudly (no guessed parser ships). On ACP-spike failure
nothing ACP ships: no spawn-table entry, no catalog flip, grok
keeps the loud `Config` error. Never a stub.

## 1. Authority and evidence base

Phase 5 contract (inherited wholesale; numbers cite it):
section 4 (tranche-2 forwarding rules, `patch_json` addition),
section 5 (ACP wire, deny-all `session/request_permission`,
`mcpServers: []`, spike discipline), section 6.5 (plugin
excluded rows and re-entry criteria), section 8 (runner/PRP
NO-GO criteria a–c), section 10 (deferred MCP rows this
contract partially discharges).

Counts below are grep-derived at base `10e91d6` (method +
observed value; re-derive, do not trust prose):

| Count | Method | Observed |
|---|---|---|
| Rust MCP tools | `grep -c "name\s*=" crates/paperclip-cli/src/mcp.rs` | 21 |
| Upstream MCP tools | `grep -c makeTool packages/mcp-server/src/tools.ts` (45 incl. definition `:32`) | 44 |
| Server `.route(` paths | sum of `grep -c "\.route("` over `routes_*.rs` + `lib.rs` (33+15+8+7+5+3+2+1+5) | 79 |
| Migrations | `ls crates/paperclip-db/migrations/` + `MIGRATIONS` list (`crates/paperclip-db/src/lib.rs:33`) | 7 (`0001`–`0007`) |
| Catalog concrete types | `CONCRETE_TYPES` (`crates/paperclip-server/src/routes_adapters.rs:30`) | 14 |
| Built-in adapter names | `BUILT_IN_ADAPTER_TYPES` (`crates/paperclip-domain/src/lib.rs:350`) | 16 (incl. `paperclip_runner`, `acpx_local`) |
| DB store `pub async fn` | `grep -c "pub async fn " crates/paperclip-db/src/lib.rs` | 114 |
| Test attributes | `grep -r "#\[test\]\|#\[tokio::test\]" crates` | 506 (grep count; the committed suite total is proven by the section 11 test run, not by this count) |
| Installed grok version | `grok --version` (read-only) | `grok 2.0.15 (f5c6f2a85b5a, public 1.0.106) [unified]` |

Rust substrate (inspected at `10e91d6`):

- MCP: 21 tools (`crates/paperclip-cli/src/mcp.rs:26` doc,
  `name=` hits `:295-656`); `Client` exposes
  `get`/`post_json`/`patch_json` over generic `request`
  (`crates/paperclip-cli/src/client.rs:97-138`, redirect-none,
  no-proxy, run-id header). No `put`/`delete` wrappers exist.
  Approval routes: create/list
  (`crates/paperclip-server/src/routes_core.rs:83-84`),
  approve/reject/request-revision/cancel/resubmit `:87-94`;
  fetch-then-require pattern `get_approval` `:1119-1128`;
  issue PATCH/checkout/release/comments
  (`crates/paperclip-server/src/routes_issues.rs:35-44`). No
  approval link/comment, document, interaction,
  heartbeat-context, skills, or execution-workspace routes.
- Grok/cursor today: `grok_local` (`TYPE_ID`, `grok.rs:31`,
  `DEFAULT_COMMAND="grok"` `:32`, `DEFAULT_MODEL="grok-build"`
  sentinel `:33-35` omits `--model` `:87-94`);
  `parse_engine(&obj, TYPE_ID, false)` rejects `engine:"acp"`
  loudly (`grok.rs:79`, `cursor.rs:53-56`;
  `parse_engine` `acp_engine.rs:71-86`). Cursor
  `DEFAULT_COMMAND="agent"` (`cursor.rs:29-30`). Both probes
  are PATH-existence only (`resolve_binary`, `lib.rs:638-657`),
  spawning nothing. Catalog `supportsAcp=true` only for
  `claude_local|codex_local|gemini_local|kimi_local`
  (`routes_adapters.rs:91-94`); ACP spawn table has exactly
  those four (`acp_engine.rs:287-326`).
- Plugins today: `handle_request`
  (`crates/paperclip-server/src/plugin_host.rs:122-153`)
  implements `config.get` (global seeded value, `companyId`
  ignored), `log`, gated `state.*` (0006), ungated
  `entities.*` (0007); everything else, including gated
  methods, answers `METHOD_NOT_IMPLEMENTED` (-32004).
  `required_capability` `:422-429` maps unknown methods to a
  capability no manifest carries. No invocation/company
  context, no bus, no fetcher exist. Worker stdin writer is
  `mpsc::<String>(64)` (`plugin_worker.rs:525`); reader demux
  (`:1237-1240`) only debug-logs notifications — no
  host-to-worker `onEvent` send path exists.
- Auth primitives for new routes: `Actor::require_company`
  (`auth.rs:138`, cross-tenant 404 never 403),
  `require_board` (`auth.rs:124`), `require_company_board`
  (`routes_core.rs:138-140`). Every new by-id handler fetches
  the row, then calls `require_company(row.company_id)`.

Installed grok forensics (read-only `--help`/`--version`/`help`
only; no prompt/agent runs):

- One binary: `~/.local/bin/grok ->
  ~/.grok/bin/agent-host ->
  ~/.grok/downloads/agent-host-2.0.15-linux-x86_64` (325MB).
  `agent` and `cursor agent` (via the 1293-byte POSIX shim at
  `~/.local/bin/cursor`, which forwards `cursor agent` to
  `agent`) land on the same binary. No `grok-build` binary
  exists; `grok-build` survives only as a model/config id.
  Bare `cursor` without a Cursor IDE exits 1 by design.
- Version/config: `grok 2.0.15 ... [unified]`;
  `~/.grok/config.toml` `[models] default="gemini-4-neon"`
  (not `grok-build`); unified `~/.grok/auth.json` holds both
  a Cursor session entry and an xAI entry (key names only
  observed). Sessions live under
  `~/.grok/sessions/<cwd>/<uuid>/`.
- Flags the adapter emits all still exist (`--cwd`,
  `--output-format`, `--resume`, `--model`,
  `--reasoning-effort`, `--max-turns`, `--permission-mode`,
  `--always-approve`, `--disable-web-search`, `--single/-p`),
  but `-p/--single [<PROMPT>]` and `-r/--resume
  [<SESSION_ID_OR_TITLE>]` take OPTIONAL values in help, and
  empty-prompt omission now means interactive TUI on a TTY.
- Output formats redefined: `streaming-json` is now
  `NDJSON: one ACP session update per line, the agent's
  native format`; `stream-json` is `NDJSON events: system,
  user, assistant, thinking, tool_call, retry, result`. The
  adapter's `thought/text/end/error` parser matches NEITHER.
  No `--acp` flag exists; ACP surfaces are the
  `streaming-json` ACP updates and `grok agent stdio`
  (`Run the agent over stdio`). Handshake details beyond
  `session/update` / `_meta.usage.inputTokens` strings
  fragments are NOT help-proven.

Upstream bodies (inspected; unprefixed paths are upstream):

- MCP: 44 tools (`packages/mcp-server/src/tools.ts`,
  `makeTool` `:273-689`); `paperclipApiRequest` `:678-689`
  (guard: path starts with `/`, no `..`, `:682-684`; methods
  GET|POST|PUT|PATCH|DELETE `:204-208`); approval links
  (`issues.ts:13540` GET, `:13559` POST, `:13600` DELETE;
  `approvals.ts:452-460` GET issues); approval comments
  (`approvals.ts:701-707` list, `:709+` add); documents
  (`issues.ts:11657-12530` region, upsert extras
  `:12183-12200`, restore `:12472-12530`); interactions
  (`issues.ts:18889` create, resolve `:19084`, `:19429`).
- Plugins: capability map (`host-client-factory.ts:391-548`);
  SSRF-complete `http.fetch`
  (`plugin-host-services.ts:127-338`, handler `:1789-1805`);
  in-process event bus (`plugin-event-bus.ts:56-279`);
  `db.*` Postgres-namespace model
  (`plugin-database.ts:246-419`); `secrets.resolve`
  (`plugin-secrets-handler.ts:153-261`).
- Environments: 21 routes in `routes/environments.ts`
  (core registry `:754-837`, `:1080-1193` region); instance
  table `environments` (`schema/environments.ts`, no
  `company_id`); board-only auth. Runner groups counted in
  BACKLOG remain out of scope except section 7.

## 2. Dependencies (none new)

No new crate is added by any lane. S1 reuses `serde_json`/
`tokio` already in `paperclip-adapters`. S2 reuses `rmcp`/
`reqwest` already in `paperclip-cli` and `sqlx` in
`paperclip-db`. S3 adds no dependency (in-process bus over
`tokio::sync::mpsc` already used in `plugin_worker.rs`). S4
adds no dependency (no multipart, no storage service).
Any lane that believes a new dependency is required must
stop and record a live-verified latest-stable crates.io
check in its lane notes before adding it; the default is
none, and the Phase 5 ACP decision (hand-rolled wire over
`serde_json`, no pin) stands.

## 3. Lane ownership and shared-file serialization

- Lane G (S1 grok + cursor legacy, section 4):
  `crates/paperclip-adapters` — edits
  `src/vendor/grok.rs`, comment-only in `src/vendor/cursor.rs`,
  grok sections of `tests/vendor.rs`, and the grok/catalog
  duties in `crates/paperclip-server/src/routes_adapters.rs`
  (section 4 duties only). Parallel with lanes D and P.
- Lane D (DB foundation for S2+S4, sections 5.2/7.1): sole
  editor of `crates/paperclip-db/src/lib.rs` plus new
  migration files `0008_*.sql`, `0009_*.sql`. No other lane
  edits `paperclip-db/src/lib.rs`. Parallel with G and P;
  lanes M and E consume its pinned signatures (sections
  5.2/7.1) and must not edit the file.
- Lane M (S2 MCP tranche 3 + approval routes, section 5):
  `crates/paperclip-cli` (`src/client.rs`, `src/mcp.rs`,
  `tests/mcp_stdio.rs`) plus approval handlers in
  `crates/paperclip-server/src/routes_core.rs` and
  `src/routes_issues.rs`, and DB-level tests for migration
  0008 behavior through the public store API (new test file;
  no `paperclip-db/src/lib.rs` edit). Starts route/tool work
  only against Lane D's landed signatures.
- Lane P (S3 plugin events, section 6):
  `crates/paperclip-server` — edits `src/plugin_host.rs`
  and `src/plugin_worker.rs` only (plus its test cases in
  `tests/plugins.rs`). Parallel with G and D.
- Lane E (S4 environments routes, section 7): new
  `crates/paperclip-server/src/routes_environments.rs` and
  `tests/routes_environments.rs` only. No `lib.rs` edit
  (integration wires it). Starts only against Lane D's
  landed signatures.
- Lane INT (integration wiring, owns section 3's reserved
  files): sole editor of `crates/paperclip-server/src/lib.rs`
  (new `pub mod`, `app()` merge, `ROUTE_CATALOG` entries)
  and `crates/paperclip-adapters/src/lib.rs` (registry arm
  only if the section 4.5 spike lands a grok spawn entry —
  expected: no edit). INT lands after G/D/M/P/E and merges
  additively.

Serialization: D before M/E route work (pinned store
signatures). G's `routes_adapters.rs` edits (S1) and INT's
`lib.rs` wiring are disjoint files; if both must touch
`routes_adapters.rs` catalog expectations, G first, INT
second, additive only. M and E both add `ROUTE_CATALOG`
rows only through INT. No lane edits another lane's files.
Global test constraints as in the header. Regression: full
workspace suite green; existing tests change only where a
section below names the exact flip (grok parser/argv pins,
catalog `supportsAcp` matrix if the spike lands, MCP
`tools/list` count 21→28, new plugin/environments suites).

## 4. S1 Grok Build update — YES (CLI rewrite; ACP spike-gated)

The `grok_local` adapter targets the new merged binary
(section 1 forensics). `TYPE_ID` stays `"grok_local"` and
`DEFAULT_COMMAND` stays `"grok"` (`grok.rs:31-32`; the
duplicated catalog literal in `routes_adapters.rs` moves only
if these move — they do not). No new binary name is invented:
there is no `grok-build` binary. Stored-config aliases
(`alwaysApprove`, `maxTurnsPerRun`) keep parsing even where
argv spellings change, so existing `grok_local` agents do not
break.

### 4.1 Parser spike gate (runs before any parser rewrite)

The current parser (`grok.rs:417-575`: `thought` log-only,
`text`+`data` → final text, `end` sole accounting source with
REPLACE semantics, `error` first-wins ≤500 chars) matches
neither documented 2.0.15 vocabulary. Do not ship a guessed
parser. Lane G first captures wire lines with a fake
executable harness ONLY (temp-dir fake `grok` script emitting
recorded-shaped lines; no real binary runs, no prompt runs):
feed candidate `stream-json` lines (`system`/`user`/
`assistant`/`thinking`/`tool_call`/`retry`/`result`) and
candidate `streaming-json` ACP-update lines through the
adapter and record where session id, final text, usage
tokens, cost, and stop reason can be read. The committed
`tests/vendor.rs` grok fixtures (`GROK_HAPPY_LINES`,
`:1311-1315`, sess-7 shape) are then rewritten to the chosen
format in the same change — fixtures never assert a format
the spike did not prove readable.

Normative format choice (decided here, spike-confirmed):
primary is `--output-format stream-json` with an
`assistant`/`thinking`/`result`-line parser, because it keeps
the CLI-engine line-JSON shape closest to the current code
and to the in-tree cursor `stream-json` reference pattern
(`cursor.rs` result-accumulate accounting). `streaming-json`
ACP updates are NOT the CLI parser's input; they belong to
the section 4.5 ACP lane if it lands. Fallback: if the spike
proves `stream-json` carries no readable usage/cost/session
fields, STOP and record the evidence for a follow-up
contract — do not silently fall back to an ACP-update CLI
parser. Required parser semantics on the chosen format:
non-JSON/non-object lines ignored; `thinking` log-only;
`assistant` text sets final text (last non-empty wins);
`result` is the accounting source (accumulate tokens, sum
cost — cursor pattern, not grok REPLACE); missing `result`
⇒ no `Usage` event at all (current no-`end` rule,
`grok.rs:539`, preserved); error text first-non-empty over
the proven keys, ≤500 chars; `complete` true only when a
terminal result was seen with no error. Provider stays
`"grok"`; model in usage meta is the effective configured
model (section 4.2). Test pins `grok.rs:803-909` and
`vendor.rs:1311-1402` move together with the parser.

### 4.2 Argv and config (normative)

`build_argv` (`grok.rs:209-252`) order is preserved except
as amended here: `--cwd <cwd> --output-format stream-json
[--resume=<sessionId>] [--model <m>] [--reasoning-effort
<e>] [--max-turns <n> if >0] [--permission-mode <p>]
[--always-approve if gate && !deduped] [--disable-web-search
if set] <args...> <extraArgs...> [--single=<prompt>]`.

- Optional-value binding: `--resume` and `--single` MUST use
  `--flag=value` form (`--resume=<id>`, `--single=<prompt>`),
  never separate argv elements. Empty prompt MUST still pass
  `--single=` explicitly — never omit `--single` (bare
  omission now risks the interactive TUI) and never pass a
  bare value-less `--single`. Both lists appended in order
  (documented divergence, unchanged). Prompt stays argv-only
  (visible in process table — recorded tradeoff, upstream
  parity); `stdin_bytes` stays `None` (closed empty) unless
  the spike proves the binary rejects `--single=` empty
  prompt, in which case STOP per section 4.1 fallback.
- Model sentinel RETIRED: delete the `grok-build` → omit
  mapping (`grok.rs:33-35,87-94`). A configured model
  (including the literal `grok-build`, now a model id) is
  passed verbatim as `--model <m>`; absent model omits the
  flag and the binary default applies. Rationale: omitting
  silently ran `gemini-4-neon` on the forensics machine
  (`[models] default` differs per machine/config).
  `DEFAULT_MODEL` constant is removed; catalog grok model
  field keeps no default (`routes_adapters.rs` grok arm).
  Case-sensitivity pin (`Grok-Build` ≠ sentinel,
  `grok.rs:724-728`) is deleted with the sentinel; a test
  pins `--model grok-build` emitted when configured.
- `permissionMode`: free-token validation (`grok.rs:104-112`)
  is replaced by enum validation against the help values
  `default|acceptEdits|auto|dontAsk|bypassPermissions|plan`;
  any other value is a `Config` error. Gate rule:
  `permissionMode=bypassPermissions` with the bypass gate
  CLOSED (neither `dangerouslySkipPermissions` nor
  `alwaysApprove` open) is a `Config` error — a bypass
  permission mode must never ride outside the gate.
- Session split (back-compatible): `sessionId` keeps meaning
  resume (`--resume=<id>`, `validate_session_id` unchanged).
  New optional keys: `newSessionId` (string UUID-shaped per
  existing validator → `-s/--session-id <id>`, new
  conversation only), `forkSession` (bool →
  `--fork-session`; valid only with `sessionId` or
  `newSessionId`, else `Config` error), `continueSession`
  (bool → `-c/--continue`; conflicts with `sessionId`/
  `newSessionId` → `Config` error). No other new session
  keys ship (`--restore-code`, title resume stay operator
  `args` only).
- Kept unchanged: `reasoningEffort` token validation,
  `maxTurns`/`maxTurnsPerRun` precedence (integer ≥0, no
  string coercion, 0 omits), bypass gate precedence
  (`dangerouslySkipPermissions` > `alwaysApprove`), shared
  denylist via `check_bypass_denylist` plus grok's local
  `--always-approve` loop (`grok.rs:162-186` — dedupe
  verbatim-token semantics `cli_common.rs:624-627` preserved;
  the loop's redundancy note is fixed in a comment since the
  shared `DENIED_BYPASS_FLAGS` already contains the flag),
  `disableWebSearch` default TRUE, grace default 20s,
  `vendor_env` empty. New help-proven flags (`--allow/--deny/
  --tools`, `--system-prompt*`, `--json-schema`, `--sandbox`,
  `--prompt-file/json`, `--add-dir`, `--worktree`,
  `--agent/--agents`, `--no-memory`) are NOT new config keys
  this phase; they remain reachable only through operator
  `args`/`extraArgs` (trusted agent-config — see section 9).
- Prompt redaction (required fix): the `--single` prompt
  value MUST be added to run secrets (the `secrets_from_args`
  needle list in `lib.rs` misses `--single`, unlike Gemini
  `--prompt`). Prove with a failing-then-passing fake-exe
  test: prompt echoed to stdout never appears in tails/logs.

### 4.3 Probe (deliberate invariant break, bounded)

PATH-only probe (`grok.rs:332-348`) cannot distinguish
legacy 1.0.x (old parser) from unified 2.0.15, and on merged
machines `grok`/`agent`/`cursor agent` resolve identically.
Probe therefore MUST run read-only `<command> --version`
(bounded: 2s timeout, `env_clear` + PATH + `ctx.env` only,
output capped 4KiB, no shell) and parse
`grok <ver> ... [unified]` (or `version --json`
`channel:"unified"`). Outcomes: version parses and channel
is unified → `ProbeOk` (details keep `{command, path,
adapterType}` plus `version` string); version parses but is
legacy (no `[unified]`) → `AdapterError::Probe` naming the
legacy binary unsupported by the rewritten parser (never
silent fallthrough to the old parser, which is deleted);
binary missing → existing `Probe` not-found error; version
exec failure/timeout → `Probe` error (never `ProbeOk`).
This deliberately breaks the spawns-nothing invariant
(`vendor.rs:884-923`): that test's grok row flips to the
new probe contract (fake `grok` answering `--version` in a
temp dir); every other vendor's spawns-nothing assertion is
unchanged. Probe never runs prompts.

### 4.4 Vendor integration and catalog (CLI branch)

`execute` keeps the single CLI path (`build_argv` +
`run_child`, `grok.rs:280-299`): no `Engine` branch lands
unless section 4.5 passes. Catalog (`routes_adapters.rs`,
Lane G): grok `config_fields` arm updates to the section 4.2
keys (`permissionMode` stays a text field — enum enforced
server-side in the adapter, descriptor text unchanged;
add `newSessionId` text, `forkSession`/`continueSession`
toggles default false). `supportsAcp` for `grok_local` stays
`false` unless section 4.5 lands (then section 4.5's flip
applies). Add the missing `grok_local` schema-default
assertion to `adapters_catalog.rs` in the same change (none
exists today; cursor's is the pattern). No `engine`
descriptor is ever emitted (header rule).

### 4.5 Grok ACP spike gate (deny-all; all-or-nothing)

Today grok hard-rejects ACP (`parse_engine(...,false)`,
`grok.rs:79`; no spawn-table entry; catalog false). The
merged binary is ACP-capable in shape (`streaming-json` ACP
session updates; `grok agent stdio`) but help/strings do NOT
prove ACP `protocolVersion=1` initialize / `session/new` /
`session/prompt` semantics. Enabling `engine=acp` for grok
is therefore NO-GO on help evidence alone. Gate (all
required, fake harness only — temp-dir fake ACP agent
speaking the Phase 5 section 5.2 wire, recording inbound
lines; no real `grok agent stdio` runs):

1. Fake-harness spike through custom command proving:
   initialize version check, `session/new`+`load`, prompt
   streaming, `session/update` mapping, usage checkpoint +
   terminal `Usage(complete:true)`, permission request
   answered `cancelled` (never approved) with the turn still
   completing, handshake timeout kill, cancel grace kill —
   the Phase 5 section 5.6 cases (a)–(j) replayed for grok.
2. A recorded-handshake note in the lane evidence naming
   every grok wire field the client depends on beyond the
   strings fragments (`session/update`,
   `_meta.usage.inputTokens`). Fields without harness proof
   are not consumed.

On pass (single change, Lane G + INT wiring): add
`resolve_builtin` arm `"grok"` → `grok agent stdio`
(candidate argv subject to spike-recorded spawn shape;
ancestor-or-bare binary resolution mirroring claude/codex),
flip `parse_engine(...,true)` for grok only, branch
`execute` through `acp_engine::execute` (Phase 5 wire
verbatim: deny-all, `mcpServers: []`, `env_clear`, 60s
handshake, `protocolVersion==1`), flip catalog
`supportsAcp=true` for `grok_local` only, and invert the
grok loud-reject tests to accept+fake-run. Cursor's reject
never flips. On any failure: ship nothing ACP — no spawn
arm, no catalog flip, `parse_engine(...,false)` and the
loud `Config` error `grok_local engine "acp" is not
supported; set engine "cli" or remove it` stay verbatim.
Any grok ACP path weaker than deny-all is NO-GO.

### 4.6 Cursor kept as legacy (behavior byte-identical)

`cursor` (`cursor.rs`, `DEFAULT_COMMAND="agent"`) is
retained byte-identical so existing `cursor` configurations
keep executing. Stays identical: `TYPE_ID`, config fields
and every validation/error string, `parse_engine(...,
false)` rejection, empty-command rule, 20s grace, empty
`vendor_env`, `build_argv` spellings AND order
(`-p --output-format stream-json --workspace ...`), stdin-only
prompt, existence-only probe and its details keys,
denylist delegation (gate = `dangerouslySkipPermissions`
only), and `CursorParser` in full (first-session-wins,
result/step_finish accumulation, system log-only,
`provider="cursor"`, `complete=saw_result`, 500-char cap).
Registry resolution and catalog entry for `cursor` stay
byte-identical (`loaded:true, disabled:false,
supportsAcp:false`); `cursor_cloud` is a different adapter
and is NOT marked legacy. Collision note: on merged
machines `agent` resolves to the Grok binary, so the cursor
probe can pass against Grok — recorded as known merged-host
behavior; S1 does not repoint cursor (no behavior change).

Marking (the only intended delta, zero behavior): module-doc
sentence in `cursor.rs` ("Legacy adapter: retained
byte-identical so existing `cursor` configurations keep
executing; new configurations should use `grok_local`.")
plus a comment above the `cursor` arm in `routes_adapters.rs`.
No `#[deprecated]`, no renamed literals, no wire change: the
catalog has no per-type description/deprecation field today
(`label==type`), so the default is NO wire change. A
UI-visible `deprecated` boolean or field hint is a separate
wire-contract decision (owner-recorded, with its own
`adapters_catalog.rs` assertion) — not smuggled in here.
Never flip `loaded`/`disabled`, never remove `cursor` from
`CONCRETE_TYPES`. All cursor tests pass unmodified — that
is the regression proof of "legacy".

### 4.7 Tests (Lane G)

Inline `grok.rs` suite flips: default/loaded argv (equals
forms, `--model grok-build` emitted, `stream-json`, empty
prompt `--single=`), sentinel tests deleted, `permissionMode`
enum matrix + closed-gate `bypassPermissions` rejection,
session-split matrix (`newSessionId`/`forkSession`/
`continueSession` combos), parser pins on the spike-proven
`stream-json` shape (result-accumulate, no-result ⇒ no
Usage, 500-char cap). `tests/vendor.rs`: grok happy path on
fake exe (argv/cwd/stdin-empty/meta/usage/error precedence),
probe version matrix (unified ok / legacy Probe error /
missing Probe error / timeout Probe error) with fake
`--version` scripts, `--single` prompt-redaction case.
Cursor rows in every shared suite pass unmodified. ACP
cases only if section 4.5 passes (fake-agent suite replay);
otherwise grok/cursor loud-reject assertions stay.

## 5. S2 MCP tranche 3 — YES (exactly 7 new tools, 28 total)

Discharges Phase 5 section 10 rows for the named subset only:
the ready-now generic tool plus two server slices (approval
issue links, approval comments) in one approvals-domain lane.
`tools/list` after this slice returns exactly the 21
tranche-1+2 names plus these 7. No other tool is registered.
Missing after this slice: 44 − 28 = 16 (section 5.5).

| Tool | Params (camelCase) | REST (Rust form) | Why now |
|---|---|---|---|
| `paperclipApiRequest` | `{method, path, bodyJson?}` (`tools.ts:678-689`, `:204-208`) | any existing `/api/...` route | Ready-now: no server route needed; MCP+client only (section 5.3) |
| `paperclipListIssueApprovals` | `{issueId}` (`tools.ts:374-378`) | `GET /api/issues/{id}/approvals` | Slice A |
| `paperclipLinkIssueApproval` | `{issueId, approvalId}` (`tools.ts:628-635`) | `POST /api/issues/{id}/approvals` `{approvalId}` (201 + list) | Slice A |
| `paperclipUnlinkIssueApproval` | `{issueId, approvalId}` (`tools.ts:637-645`) | `DELETE /api/issues/{id}/approvals/{approvalId}` (`{ok:true}`) | Slice A |
| `paperclipGetApprovalIssues` | `{approvalId}` (`tools.ts:503-507`) | `GET /api/approvals/{id}/issues` | Slice A |
| `paperclipListApprovalComments` | `{approvalId}` (`tools.ts:509-513`) | `GET /api/approvals/{id}/comments` | Slice B |
| `paperclipAddApprovalComment` | `{approvalId, body}` (`tools.ts:669-676`) | `POST /api/approvals/{id}/comments` `{body}` (201) | Slice B |

### 5.1 Server slices A+B (Lane D store, Lane M handlers)

One migration, one DB owner (Lane D), two handlers files
(Lane M). Upstream handlers: `issues.ts:13540` (list),
`:13559` (link, 201 + approvals list), `:13600` (unlink);
`approvals.ts:452-460` (issues-for-approval), `:701-707`
(list comments), `:709+` (add comment, activity
`approval.comment_added` — activity write lands only if the
existing activity helper is reached without new plumbing;
otherwise record the cut in the lane evidence, never fake
the event).

Migration `crates/paperclip-db/migrations/0008_approval_links_comments.sql`
(register in `MIGRATIONS` after 0007):

```sql
CREATE TABLE IF NOT EXISTS issue_approvals (
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  approval_id TEXT NOT NULL REFERENCES approvals (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  PRIMARY KEY (issue_id, approval_id)
);
CREATE TABLE IF NOT EXISTS approval_comments (
  id TEXT PRIMARY KEY,
  approval_id TEXT NOT NULL REFERENCES approvals (id) ON DELETE CASCADE,
  author_agent_id TEXT,
  author_user_id TEXT,
  body TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS approval_comments_by_approval
  ON approval_comments (approval_id, created_at, id);
```

Store ops (Lane D, `crates/paperclip-db/src/lib.rs` only;
signatures pinned here so Lane M never edits the file):

```rust
pub async fn link_issue_approval(&self, issue_id: Uuid,
    approval_id: Uuid, company_id: Uuid,
    created_by_agent_id: Option<Uuid>,
    created_by_user_id: Option<Uuid>) -> StoreResult<()>;
pub async fn unlink_issue_approval(&self, issue_id: Uuid,
    approval_id: Uuid) -> StoreResult<bool>;
pub async fn list_approvals_for_issue(&self, issue_id: Uuid)
    -> StoreResult<Vec<ApprovalRow>>;
pub async fn list_issues_for_approval(&self, approval_id: Uuid)
    -> StoreResult<Vec<IssueRow>>;
pub async fn list_approval_comments(&self, approval_id: Uuid)
    -> StoreResult<Vec<ApprovalCommentRow>>;
pub async fn add_approval_comment(&self, approval_id: Uuid,
    author_agent_id: Option<Uuid>,
    author_user_id: Option<Uuid>, body: &str)
    -> StoreResult<ApprovalCommentRow>;
```

Link enforces same-company in the store op (issue.company_id
== approval.company_id == passed `company_id`, else
`StoreError` mapped to 404 by the handler — never 403, never
a cross-tenant row). Link is idempotent-safe: re-linking the
same pair succeeds without duplicating (PK + `INSERT OR
IGNORE`/select-first inside one transaction, mirroring the
0006/0007 dedupe pattern). Unlink of an absent pair is
`{ok:true}` success (upstream shape), not an error. Comment
`body` required non-empty after trim (handler `Config`-style
400 via existing `ApiError` validation path).

Routes (Lane M; `ROUTE_CATALOG` rows via INT only):
`GET+POST /api/issues/{id}/approvals` and
`DELETE /api/issues/{id}/approvals/{approvalId}` in
`routes_issues.rs`; `GET /api/approvals/{id}/issues` and
`GET+POST /api/approvals/{id}/comments` in `routes_core.rs`
(after the `:86-94` approval actions). Every handler:
fetch parent row(s) first, then
`actor.require_company(parent.company_id)` (pattern
`routes_core.rs:1119-1128`); mutations additionally
`require_company_board` where the sibling approval mutations
require it — mirror `decide` (`:138-140` region), never
weaker. Agent actors may read/link only within their own
company (server-derived `Actor` is sole authority; MCP-
supplied `companyId`/`agentId` fields are never trusted —
section 9). Responses reuse existing approval/issue row
serializers (`to_json` shapes); comments return
`{id, approvalId, authorAgentId, authorUserId, body,
createdAt}` exactly.

### 5.2 Client verbs and `paperclipApiRequest` guard

Client (`crates/paperclip-cli/src/client.rs`, additive):
`put_json`/`delete_json` over the existing generic
`request()` (`:133-138`) with identical semantics
(redirect-none, no-proxy, one 401 env-key retry, run-id
header) — plus a generic `request_json(method, path, body)`
only if `paperclipApiRequest` needs verbs beyond the named
wrappers; no new code path. `mcp.rs` gains `forward_put`/
`forward_delete` mirrors of `forward_post`/`forward_patch`
(Phase 5 section 4 shape), each mapping `Err` through
`tool_error` with the real HTTP method string.

`paperclipApiRequest` forwarding (upstream guard ported,
never raw passthrough): `method` ∈ GET|POST|PUT|PATCH|DELETE
(any other value → tool error, no request); `path` MUST
start with `/`, MUST NOT contain `..` (raw or
percent-encoded), MUST normalize to the `/api`-prefixed
Rust form per `mcp.rs:18-24` (a path already starting with
`/api/` is used verbatim; a leading-`/` path without it
gets `/api` prepended — never double-prefix); `bodyJson`
parsed via `parseOptionalJson` semantics (absent/blank →
no body; malformed → tool error before any request).
Absolute URLs, scheme-relative `//host` paths, and backslash
paths are tool errors. The server still derives the actor
from the credential; the guard is defense-in-depth, not
authorization. Update the `mcp.rs` module doc tranche count
(`:26`) to 28 tools.

### 5.3 Tests (Lane M)

`tests/mcp_stdio.rs` (extend, `127.0.0.1:0` stub REST):
`tools/list` exact-set flips 21→28. Per tool: method, path,
Bearer + run-id headers, body. `paperclipApiRequest`:
five methods forward; missing leading `/`, `..` traversal
(raw + `%2e%2e`), absolute URL → tool error AND stub saw
nothing; malformed `bodyJson` → error-no-request; `/api`
normalization both ways. Slices A/B tools against the stub
(201/link/list/unlink shapes, comment add/list). Server
integration (in-memory SQLite, `oneshot`): link same-company
ok, cross-company link 404 + no row, unlink absent ok,
comment add/list round-trip, agent-of-A vs company-B 404s,
company-scoped key reaching B → 404. No bound ports, no
real server.

### 5.4 Deferred MCP (still 16 missing; never registered)

| Slice | Tools | Why deferred | Re-entry |
|---|---|---|---|
| C documents | 5 (`list/get/revisions/upsert/restore`, `tools.ts:380-401`, `:602-626`) | Revision-conflict/lock/`sourceTrust`/reference-sync semantics (`issues.ts:12183-12200`, `:12472-12530`) exceed A+B combined | Own documents contract pricing locks/`sourceTrust`/annotations explicitly; needs `put_json` (now landed) |
| D interactions | 4 (all POST `/interactions`, `tools.ts:554-600`) | Create-without-resolve/expiry (`issues.ts:19084`, `:19429`) is an incomplete feature; wake hook undecided | Resolve/accept/reject + expiry + wake decision contract |
| E heartbeat-context | 1 (`tools.ts:345-352`) | Composite read-model (ancestors/relations/workspace/recovery), not one table | Read-model contract composing existing store reads |
| F skills-catalog | 1 (`tools.ts:309-313`) | Catalog subsystem (sources/ingest/versions), not a route | Skills catalog contract (also S4-adjacent group, section 10) |
| G workspace runtime | 3 (`tools.ts:418-465`) | Blocked on E + execution-workspace supervisor subsystem | E + G subsystem contracts |
| H connection-intent runtime | 2 (`tools.ts:273-289`) | Per-run issued URLs/token + intents domain; routes alone insufficient | Runtime-tools host slice |

Counts check (grep-derived universe, section 1): ready-now 1
+ A 4 + B 2 shipped (7) + C 5 + D 4 + E 1 + F 1 + G 3 + H 2
deferred (16) = 23 missing at base; 44 upstream − 21 Rust = 23.
Arithmetic is shown, not asserted.

## 6. S3 Plugin bounded slice — events bus YES; http.fetch NO

Discharges Phase 5 section 6.5 `events` row for the two
in-process methods only. Everything else in 6.5 stays
error-envelope (section 6.3). Worker→host auth unchanged:
capability gate in `PluginHost::handle_request`, `plugin_id`
bound server-side from the worker session, never from params.

### 6.1 Events emit/subscribe (Lane P)

Contract: `events.emit {name, companyId, payload}` +
`events.subscribe {eventPattern, filter?}`
(`protocol.ts:1788-1796`); caps `events.emit` /
`events.subscribe` (`host-client-factory.ts:421` region);
bus semantics `matchesPattern` (exact or trailing `.*`),
`passesFilter` (`companyId`/`projectId`/`agentId` ANDed),
scoped emit namespacing + `plugin.`-prefix spoof guard +
required `companyId` (`plugin-event-bus.ts:56-279` region).
Delivery in upstream is `notifyWorker('onEvent', {event})`.

Rust design (no storage, no migration, no new dependency):

- Registry inside `PluginHost`:
  `Mutex<HashMap<String, Vec<Subscription>>>` where
  `Subscription{pattern: String, filter: Option<EventFilter>,
  tx: mpsc::Sender<String>}`. The sender is a clone of that
  worker incarnation's existing stdin writer (cap 64,
  `plugin_worker.rs:525`) — plumbing that already exists.
- Delivery plumbing (`plugin_worker.rs` only): new
  `PluginHost::handle_request_with_delivery(plugin_id,
  method, params, Option<mpsc::Sender<String>>)`; existing
  `handle_request` delegates with `None` (signatures for
  current callers/tests unchanged). Reader demux
  (`:1237-1240`) passes `Some(tx.clone())`; `subscribe` with
  `None` → `UNKNOWN_ERROR` "no delivery channel". On reader
  EOF and on supervisor stop, call
  `host.clear_subscriptions(plugin_id)`.
- Caps checked first inside the handlers (mirroring
  `handle_state`): extend `required_capability` (`:422-429`)
  with `events.emit`→`"events.emit"`,
  `events.subscribe`→`"events.subscribe"`; extend `allows()`
  accordingly. No capability → `CAPABILITY_DENIED` envelope
  naming the capability (existing shape). Capability held
  but method otherwise unimplemented (lifecycle pair below)
  → `METHOD_NOT_IMPLEMENTED`.
- Validation (deliberate bounds, recorded deviations):
  `pattern` non-empty ≤128 chars, exact or single trailing
  `.*`; `filter` optional object, known fields
  (`companyId`/`projectId`/`agentId`) must be strings,
  unknown fields ignored (upstream semantics); max 100
  subscriptions per plugin incarnation → `UNKNOWN_ERROR`
  beyond. Emit `name` non-empty ≤128 chars, MUST NOT start
  with `plugin.`; `companyId` required + valid UUID;
  `payload` serialized ≤64KiB else `UNKNOWN_ERROR`.
  Violations → `UNKNOWN_ERROR` (-32099) envelope.
- Delivery: port `matchesPattern`/`passesFilter` verbatim;
  snapshot matching subscriptions, `try_send` per subscriber
  (never block the emitter on a slow/dead worker;
  drop-on-full with `tracing::warn`, prune closed senders —
  documented deviation from upstream await-all fan-out).
  Line: `{"jsonrpc":"2.0","method":"onEvent","params":
  {"event":{eventId,eventType,companyId,occurredAt,
  actorType:"plugin",actorId,payload}}}` (no `id`).
  Emitter reply `ok/null`. Self-delivery allowed when the
  pattern matches (upstream parity).
- Honest boundary (stated in code docs + lane evidence):
  only plugin-emitted events flow. Host core-domain
  publication (`issue.created` etc.), lifecycle inbox,
  persistence/replay, and invocation-scope company
  enforcement are OUT (pre-existing gap class shared with
  `config.get`'s global-value deviation; not worsened —
  emit already requires `companyId` upstream even with
  scope). `events.listLifecycle`/`acknowledgeLifecycle`
  stay `METHOD_NOT_IMPLEMENTED` (durable inbox storage
  upstream is a separate slice).

Files: `plugin_host.rs` (bus, handlers, caps, unit tests),
`plugin_worker.rs` (pass sender, clear on exit/stop,
delivery integration test). No `lib.rs` edit.

### 6.2 http.fetch — DEFERRED, design only (stays envelope)

`http.fetch` (`http.outbound`, `host-client-factory.ts:424`)
stays `METHOD_NOT_IMPLEMENTED` (-32004) behind its gate.
No fetcher is built, no seam is wired, no success path
exists. The design on paper (for the owner SSRF-seam
decision; NOT implemented here): inject
`Option<Arc<dyn PluginHttpFetcher>>` into `PluginHost`
(new `with_fetcher` beside `with_store`); `None` ⇒
`METHOD_NOT_IMPLEMENTED` behind the `http.outbound` gate
(capability checked first, mirroring `handle_state`).
Production impl when approved MUST reuse the adapters SSRF
guard verbatim (`guard_url`: resolve+vet every IP,
DNS-pin via `resolve()`, unconditional cloud-metadata block
incl. IPv4-mapped IPv6, redirect `Policy::none` +
`no_proxy`) with: http/https only; resolve-all with 5s
timeout; reject when zero public addresses; pin first
public IP preserving Host header + TLS SNI (no DNS TOCTOU);
30s total timeout; no redirect following; response body
cap (upstream 200MB — owner picks, e.g. 10MB); proxy-env
handling decided. Tests when built: trait substituted with
a loopback stub; production transport never exercised;
validator unit tests offline; never weaken SSRF for
loopback-only tests (fake resolver seam only). Owner
decisions pending: deny-private vs allowlist, redirects,
body cap, proxy handling, worker-network egress (capability
gates do not sandbox worker egress today — credential
headers are stripped pre-proxy, `routes_plugins.rs:236-245`,
but workers hold host network access). Re-entry: owner
decision recorded + seam as above + allowlist/DNS-pin tests.

### 6.3 Excluded plugin surface (NO-GO; envelopes stay)

Unchanged from Phase 5 section 6.5 except the events row:
`db.*` (Postgres-namespace model, needs SQLite namespace
decision), `secrets.resolve` (needs bindings storage +
invocation scope), per-company `config.get` (needs
`plugin_configs` + board write path + invocation context),
tools/jobs/webhooks registries (manifest fields currently
dropped by serde in `PluginManifest`), scoped entity APIs,
`localFolders.*`, npm install execution + `manifest.js`
import (supply-chain decision; discovery stays read-only),
UI hashed-immutable/CORS/`devUiUrl`. `entities.*` stays
ungated upstream-parity this phase (its `companyId`-from-
params behavior is recorded hardening debt, section 10;
S3 does not widen it). Every excluded method answers its
error envelope, never `ok:true`.

### 6.4 Tests (Lane P)

`plugin_host.rs` unit tests (mirror existing style,
`:446-694`): capability denied without caps (both methods);
emit validation (`plugin.` prefix, missing/bad `companyId`,
oversize payload, bad pattern, non-string filter field);
subscription cap (101st → error); pattern/filter unit rows
ported from upstream semantics; `subscribe` with `None`
delivery → `UNKNOWN_ERROR`. Integration
(`tests/plugins.rs`, fake NDJSON workers, in-memory only):
worker B subscribes `plugin.acme.a.*`, worker A emits, B
receives the `onEvent` line (fake records + echoes via
health); stop B → subscriptions cleared, later emit delivers
nowhere and does not error; crash/restart does not duplicate
subscriptions. `http.fetch`/`db.*`/`secrets.resolve` with
caps → still `METHOD_NOT_IMPLEMENTED` (asserted, not
assumed). No network, no bound ports, temp dirs only.

## 7. S4 API parity slice — environments core registry YES

Exactly one API-parity vertical slice (BACKLOG groups
otherwise stay deferred, section 10): the environments core
registry. Smallest-complete boundary: 1 table, 5 routes, 5
store ops, zero FKs to missing tables, zero external systems
(no plugins/filesystem/cloud/OAuth), auth shape already
implemented. Upstream file is 21 routes; this slice ships
the 5-route registry core and explicitly defers the
execution lanes (probes/leases/images) living in the same
file.

### 7.1 Migration and store (Lane D)

Migration `crates/paperclip-db/migrations/0009_environments.sql`
(register after 0008; instance-scoped — upstream
`environments` has NO `company_id`, board-only auth):

```sql
CREATE TABLE IF NOT EXISTS environments (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL UNIQUE,
  description TEXT,
  driver TEXT NOT NULL DEFAULT 'local',
  status TEXT NOT NULL DEFAULT 'active',
  config_json TEXT NOT NULL DEFAULT '{}',
  env_vars_json TEXT NOT NULL DEFAULT '{}',
  metadata_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS environments_status_driver
  ON environments (status, driver);
```

Portable pattern after `0006_plugin_state.sql`; PG-only
`jsonb` partial indexes are skipped (recorded). The
single-`local`-environment rule (upstream conflict,
`environments.ts:1084-1089`) is enforced in the store op:
creating/updating a second `driver='local'` row when one
exists is a `StoreError` (handler-mapped 409 via existing
conflict path); duplicate `name` likewise 409. No
secret-binding sync on `env_vars` (deferred, section 7.3) —
values are stored verbatim as JSON text; secret-shaped
values ride the existing redaction/secret handling, never
logged.

Store ops (Lane D, pinned):

```rust
pub async fn create_environment(&self, name: &str,
    description: Option<&str>, driver: &str,
    config: &Value, env_vars: &Value, metadata: &Value)
    -> StoreResult<EnvironmentRow>;
pub async fn get_environment(&self, id: Uuid)
    -> StoreResult<Option<EnvironmentRow>>;
pub async fn list_environments(&self,
    status: Option<&str>, driver: Option<&str>)
    -> StoreResult<Vec<EnvironmentRow>>;
pub async fn update_environment(&self, id: Uuid,
    description: Option<&str>, driver: Option<&str>,
    status: Option<&str>, config: Option<&Value>,
    env_vars: Option<&Value>, metadata: Option<&Value>)
    -> StoreResult<EnvironmentRow>;
pub async fn delete_environment(&self, id: Uuid)
    -> StoreResult<bool>;
```

Updates bump `updated_at`; delete of absent id returns
`false` (handler 404). `status`/`driver` are free strings
with upstream defaults (`local`/`active`); no enum invented.

### 7.2 Routes (Lane E handlers; INT wiring)

New file `crates/paperclip-server/src/routes_environments.rs`
(patterned on `routes_core.rs`):

- `GET /api/companies/{cid}/environments` — list
  (query `status`/`driver` filters; `{cid}` validated as
  UUID + `require_company` for audit parity, environments
  themselves are instance-scoped — recorded divergence from
  a pure instance list, mirroring upstream's company-
  prefixed path shape).
- `POST /api/companies/{cid}/environments` — create (201).
- `GET /api/environments/{id}` — get (404 unknown).
- `PATCH /api/environments/{id}` — update.
- `DELETE /api/environments/{id}` — delete (`{ok:true}`).

Board-only via existing `require_board` (`auth.rs:124`):
agents 403, anonymous 401 (instance-board upstream shape;
`Actor::Board` already exists). Row JSON:
`{id, name, description, driver, status, config, envVars,
metadata, createdAt, updatedAt}` (camelCase, JSON values
parsed from stored text; unparseable stored JSON is a 500
`StoreError::Database`, never fabricated `{}`). INT adds
`pub mod routes_environments`, the `app()` merge, and 5
`ROUTE_CATALOG` rows in `crates/paperclip-server/src/lib.rs`.

### 7.3 Scope out (explicit follow-ups, never stubbed)

`capabilities`, `probe`/`probe-config` (driver probe
semantics untraced — owner confirms deferral),
`secret-refs` + envVars secret-binding sync, `leases`
list/get, `delete-blast-radius`, all custom-image-template
and setup-session routes (plugin-driver gated upstream).
No route, table, or `ok:true` stub for any of these.

### 7.4 Tests (Lanes D+E)

DB tests (in-memory SQLite): create/get/list/update/delete
round-trip, duplicate-name conflict, second-`local`
conflict, list filters, delete-absent false. Route tests
(`tests/routes_environments.rs`, `oneshot`, port-0 pattern):
CRUD happy path, agent-forbidden 403, anonymous 401,
unknown-id 404, duplicate/second-local 409s, list filters
end-to-end, `{cid}` non-UUID 400. No bound ports.

### 7.5 Runner-up groups (deferred with reasons)

Search (2 routes/0 tables but result kinds span
documents/work-products/assets tables Rust lacks, plus
extract + rate limiter — subset would be parity-caveated);
workspace preferences (2 routes/1 table, completable but a
personal UI toggle that does not advance execution
workspaces); artifacts/assets (blocked on blob-storage +
multipart decisions); decisions core (9 routes but
803-line service: signing, effect execution, continuations
— CRUD-only would be hollow at `decide()`). All other
BACKLOG groups are larger (skills ~84 routes, chat ~65,
responsibilities 46, cases 27, connections ~34 with OAuth,
import/export transfer engine, execution workspaces plugin
runtime) — section 10.

## 8. Paperclip runner / PRP — NO (reaffirmed)

No `paperclip_runner` arm, catalog entry, or tool ships.
Phase 5 section 8 stands verbatim: upstream `execute()` is a
coordinator-required error (`registry.ts:399-409`); PRP is a
coordinator↔runnerd mega-slice (control plane + ticket/
`connectUrl` + `runnerd` binary), not an adapter
registration. The name stays only in `BUILT_IN_ADAPTER_TYPES`
(`crates/paperclip-domain/src/lib.rs:350`, grep-derived 16
names incl. `paperclip_runner` + `acpx_local`). Caution made
explicit this phase: the registry `ProcessAdapter` fallback
for `paperclip_runner` is unchanged fallback behavior —
never present it as a runner, never add a catalog arm to
"complete" it. Re-entry criteria (all required, dedicated
follow-up contract): (a) coordinator decision incl. ticket
issuance/`connectUrl` lifecycle; (b) fake-WS spike on
`127.0.0.1:0` proving handshake/version/`protocol/fixtures`;
(c) per-provider fake-transport mapping scoped to the spike.

## 9. Cross-lane constraints (all lanes)

- No trait change: `Adapter`, `ExecCtx`, `ExecResult`,
  `AdapterEvent` keep Phase 3–5 shapes. Upstream-only fields
  collapse into `ExecResult.error` text or `Meta`/`Usage`
  JSON; no lane invents a parallel channel.
- Tenant/actor: server-derived `Actor` (key/JWT) +
  `require_company` is sole authority on every new route.
  Fetch-then-`require_company(row.company_id)` on EVERY
  by-id handler (pattern `routes_core.rs:1119-1128`);
  cross-tenant answers 404 never 403. MCP-supplied
  `companyId`/`agentId`/`userId`/assignee fields are never
  trusted (server re-derives from credential; run-JWT binds
  company/agent/status-live). No new tool trusts MCP-layer
  overrides beyond existing tranche-1/2 resolution orders.
- Permission/bypass gates default OFF and DENY. Grok
  `permissionMode=bypassPermissions` requires the gate open
  (section 4.2); ACP permission requests always denied
  (section 4.5); plugin capabilities follow the manifest
  gate exactly (section 6). Operator `args`/`extraArgs`
  remain trusted agent-config: new grok flags reachable
  there (`--sandbox disabled`, `--tools`, `--allow/--deny`,
  `--add-dir`, `--agent`, `--worktree`) are NOT denied —
  contract states this explicitly; never expose `args` to
  lower-trust actors. Child env: minted run token inserted
  AFTER config env; `LD_*`/`DYLD_*`/`PAPERCLIP_RUN_TOKEN`/
  `PAPERCLIP_RUN_ID` stripped from agent config (existing
  heartbeat rules extend to all S1/S2/S4 paths); never
  inject the long-lived `PAPERCLIP_API_KEY` into child env.
- Secret hygiene: `--single` prompt values scrubbed
  (section 4.2); API keys, plugin state, environment
  `envVars` values never appear in logs/tails/envelopes/
  catalog descriptors. Worker spawn stays `env_clear` +
  PATH + `PAPERCLIP_PLUGIN_ID`, argv-direct, no shell;
  credential headers stripped before plugin proxy (existing).
- No fake success: every deferred item (sections 5.4, 6.3,
  7.3, 10) is absent — no arm, route, catalog entry, tool,
  or `ok:true` envelope. Spike failures ship nothing
  (sections 4.1/4.5).
- Serialization per section 3: only Lane D edits
  `paperclip-db/src/lib.rs`; only INT edits server
  `lib.rs` and adapters `lib.rs`; route registration wiring
  (`pub mod`/`app()` merge/`ROUTE_CATALOG`) belongs to INT.
  Additive edits only on shared files.
- Test hygiene per header: `CARGO_HOME=/tmp/pl-cargo-home`;
  `127.0.0.1:0` stubs, temp-dir fake executables (incl. fake
  `grok --version`/fake ACP agent/fake NDJSON workers),
  in-memory/temp SQLite only; nothing binds 3100/10000; no
  real vendor CLI (incl. no real `grok agent stdio`), gateway,
  plugin worker (node), or model/cloud API invoked by tests.
  Read-only `grok --version` forensics is the sole exception
  and runs no prompts.
- Disk gate: 99% full at base (19G avail, `target/` is the
  bulk). On `lld` disk-full errors delete ONLY
  `target/debug/incremental` and retry. Never `git add -A`
  (untracked tooling files would stage).

## 10. Deferred slices and re-entry criteria (never registered)

| Item | Status this phase | Re-entry criteria (all required) |
|---|---|---|
| MCP slices C–H (section 5.4: documents ×5, interactions ×4, heartbeat-context, skills, workspace runtime ×3, connection runtime ×2) | Deferred; not in `tools/list` (28 total) | Per-slice contract landing store+route+catalog first, then tool with stub tests; D needs resolve/expiry/wake decision; G needs E + supervisor; H needs runtime-tools host |
| Grok ACP beyond spike (warm handles, skills/env prep, remote/sandbox, fs/terminal caps, MCP injection) | Deferred; deny-all shipped behavior if 4.5 passes, else loud reject | Per-item contract + fake-harness cases; any approval path needs its own gate contract (default DENY) |
| Grok new-flag config keys (`--allow/--deny/--tools`, system prompt, json schema, sandbox, prompt-file, worktree, agent) | Deferred; operator `args` only | Per-key validation contract (token/enum rules like section 4.2) + argv pins; never expose to lower-trust actors |
| Cursor deprecation wire flag | Deferred; comment-only legacy marking (4.6) | Owner-recorded wire decision + `adapters_catalog.rs` assertion; never flip `loaded`/`disabled` |
| Plugin `http.fetch` | Design only (6.2); `METHOD_NOT_IMPLEMENTED` | Owner SSRF-seam decision (deny-private vs allowlist, redirects, cap, proxy, egress) + fetcher seam + DNS-pin/allowlist tests |
| Plugin events lifecycle pair + core-domain publication + invocation scope | Deferred; error envelopes / no publication | Durable lifecycle inbox design; invocation-context (`WorkerHostCallContext`) contract (also gates per-company `config.get` + `secrets.resolve`) |
| Plugin `db.*`, `secrets.resolve`, per-company `config.get`, tools/jobs/webhooks, `localFolders.*`, npm install + `manifest.js` | Error envelopes only | Per-row Phase 5 6.5 criteria continue (SQLite namespace decision; bindings storage; `plugin_configs` + board write path; registries/scheduler; supply-chain decision) |
| `entities.*` capability/scope hardening | Recorded debt; ungated parity kept (6.3) | Gate behind capability + server-validated configured company scope before any widening; migration test for stored plugins |
| Environments execution lanes (probe, secret-refs/binding sync, leases, capabilities, blast-radius, images/sessions) | Deferred (7.3); registry core only | Driver-probe semantics contract (owner confirms probe deferral); secret-binding design; lease lifecycle tests |
| API parity groups: teams/skills catalogs, company import/export, decisions/responsibilities/cases, connections, artifacts, chat, workspaces (execution), search, workspace preferences | Out of Phase 6 scope; S4 ships environments core only | Server-first slice per group (store+route+catalog+tests) like section 7; artifacts need storage+multipart decisions; search needs documents/assets tables first |
| Cursor Cloud live-API proof; ACP real-CLI interoperability proof | Deferred (BACKLOG line) | Explicitly scoped real-CLI smoke outside fake-exe harness (owner-authorized), never in lane tests |
| Runner/PRP (section 8) | NO-GO | Section 8 criteria (a)–(c) |
| Real JS plugin workers (node fork) | Deferred | Interpreter decision + real-node smoke explicitly scoped |

## 11. Acceptance checklist

Gates (coordinator runs close-out gates; lanes run their
slice suites continuously and report slice evidence — lanes
do NOT run smokes, bump `VERSION`, or commit):

```bash
export CARGO_HOME=/tmp/pl-cargo-home
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo audit
# both live smokes (coordinator only, at close-out)
```

- [ ] Section 0 tokens honored exactly once each; spike
      clauses honored (4.1 parser and 4.5 ACP all-or-nothing;
      on failure: no guessed parser / no ACP arm, catalog,
      or wiring).
- [ ] S1: grok targets merged binary (`stream-json` parser
      spike-proven, equals-form argv, sentinel retired,
      `permissionMode` enum + gate, session split, version
      probe, `--single` redaction); cursor behavior
      byte-identical with comment-only legacy marking and
      all cursor tests unmodified-green; `supportsAcp`
      true only for the four Phase 5 vendors (+ `grok_local`
      iff 4.5 passes); no `engine` in any descriptor.
- [ ] S2: `tools/list` = exactly 28 names; 7 new tools
      forward per section 5 tables against the stub;
      `paperclipApiRequest` guard rejects traversal/
      absolute/malformed with stub-saw-nothing; migration
      0008 applies on fresh + 0007 DBs; cross-tenant links/
      comments 404 with no row written.
- [ ] S3: events delivery proven fake-worker-to-fake-worker
      (pattern/filter/caps/clear-on-stop); lifecycle pair +
      every 6.3 row still answers an error envelope, never
      success; `http.fetch` still `METHOD_NOT_IMPLEMENTED`
      with caps held (asserted).
- [ ] S4: migration 0009 applies on fresh + 0008 DBs;
      environments CRUD + conflicts proven (DB + `oneshot`);
      board-only enforced (agent 403, anon 401); every 7.3
      lane absent (no route/table/stub).
- [ ] Runner: no arm, no catalog entry, fallback unchanged
      and never presented as a runner; `paperclip_runner`
      still only a built-in name.
- [ ] No trait/`ExecCtx`/`ExecResult`/`AdapterEvent` change;
      zero new dependencies; gates default OFF/DENY;
      `cargo fmt --check`, workspace tests, clippy
      `-D warnings`, `cargo audit` clean under
      `CARGO_HOME=/tmp/pl-cargo-home`; both live smokes PASS
      (coordinator-run at close-out).
- [ ] Every section 10 item absent with re-entry criteria
      intact; BACKLOG Phase 6 line narrowed only as named
      in sections 4–7 (coordinator updates it at close-out,
      lanes do not).
