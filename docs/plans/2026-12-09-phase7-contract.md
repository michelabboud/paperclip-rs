# Phase 7 Contract

Status: normative for implementation lanes. Date: 2026-12-09.
Base: Rust migration HEAD `checkpoint/0.1.7` (`c3a8d1b`, Phase 6
merged, `VERSION=0.1.7`). Upstream reference:
`/home/michel/projects/paperclip`.
Contracts inherited: `docs/plans/2026-12-09-phase6-contract.md`
(section 4 = grok CLI rewrite + ACP spike gate, section 5 =
MCP tranche 3, section 5.4 = deferred MCP slices C–H,
section 6.2 = plugin `http.fetch` design-only, section 8 =
runner NO-GO),
`docs/plans/2026-12-09-phase5-contract.md`,
`docs/plans/2026-12-09-phase4-contract.md`,
`docs/plans/2026-12-09-phase3-contract.md`.
BACKLOG Phase 7 line (`BACKLOG.md:26`) is the scope source; this
contract narrows it to slices S1–S5 below. Everything in that
line not named here stays deferred (section 10).

Global constraints (every lane): `CARGO_HOME=/tmp/pl-cargo-home`
for cargo; in-memory/temp SQLite only, never an existing DB (no
Postgres/Redis); loopback stubs bind `127.0.0.1:0` only, never
3100/10000 (troll-claimed); fake executable scripts and loopback
stubs only — tests never execute real vendor CLIs and never call
real model/cloud APIs. Lanes must NOT run real `grok` prompts:
the only real-run paths are the two capped coordinator checks
in section 4.4, outside lane scope. Read-only `grok`
inspection (`--help`, `--version`, `help` subcommands, and the
`models` listing command) is allowed for forensics only: NO
prompt runs, NO agent runs, NO API calls. Bypass/permission
gates default OFF and DENY; upstream approve-all defaults are
never copied. No fake/stub success paths: deferred items stay
unregistered with error envelopes. Zero new dependencies
(section 2). Disk is at 99% (12G avail at base); if disk-full
`lld` errors appear, delete only `target/debug/incremental`
and retry. Do not commit: the coordinator runs smokes, the
grok consented checks, version bump, and commit at close-out;
lanes do not. Stage by explicit path only — untracked
`.claude`, `.envrc`, `.gemini`, `.mcp.json` are tooling files,
not in `.gitignore`, and must never be staged.

## 0. Decisions (normative tokens — exactly one per slice)

- S1 grok models-catalog finding (section 4.1):
  `GROK_MODELS=APPLY-NARROW` (finding recorded; verbatim-pass
  for an explicitly configured model retained; no default
  reintroduced; `grok-build` never claimed listed/selectable)
- S1 grok `engine=acp` under the Phase 5 deny-all ACP engine
  (section 4.3): `GROK_ACP=SPIKE-GATED` — YES only if the
  fake-harness spike passes AND the section 4.4 coordinator
  real-handshake check later passes; until both, NO and
  `engine:"acp"` stays a loud `Config` error. Never a stub,
  never silent CLI fallback.
- S1 grok live wire proof (sections 4.2/4.4):
  `GROK_LIVE=COORDINATOR-ONLY` (consented, capped, close-out
  only; declined ⇒ stream shapes stay fake-pinned only and
  grok ACP stays NO-GO by default)
- S2 MCP tranche 4 core (section 5): `MCP4_CORE=YES`
  (exactly 9 new tools, 37 total: documents ×5 +
  interactions create/list ×4)
- S2 document locks (section 5.2): `DOC_LOCKS=IN-LITE`
  (columns + board-only lock/unlock + locked-write 409;
  agent redirect and document DELETE out)
- S2 `sourceTrust` (section 5.2): `SOURCE_TRUST=OUT`
  (column only, always NULL)
- S2 interaction wake (section 5.2): `WAKE=OUT-CORE`
  (no resolve endpoints in this slice; wake decided with the
  resolve follow-up)
- S2 heartbeat-context E (section 5.3):
  `HEARTBEAT_CONTEXT=DEFER` (code-size bound proven; one-lane
  ownership bound not met — blocker named in 5.3)
- S3 Lane D store-op swap (section 6): `STORE_SWAP=YES`
- S3 approval-link tightening (section 6.2):
  `APPROVAL_LINK_GATE=UPSTREAM-PARITY` (board OR `ceo` role OR
  `canCreateAgents`; strict board-only rejected — see the
  premise correction in 6.2)
- S4 plugin bounded slice (section 7):
  `PLUGIN_CONFIG=YES` (per-company `config.get` vertical on
  minimal invocation context; worker-initiated company
  binding explicitly not claimed)
- S4 plugin `http.fetch` (section 7.3): `HTTP_FETCH=NO`
  (design only, carried from Phase 6 section 6.2; stays
  `METHOD_NOT_IMPLEMENTED` -32004, asserted)
- S5 workspace preferences (section 8):
  `WORKSPACE_PREFS=YES` (the one API parity slice; search and
  decisions explicitly rejected in section 8.3)
- Paperclip runner / PRP (section 9.1): `RUNNER_IMPLEMENT=NO`
  (reaffirmed)

Spike clauses (S1 only): the grok ACP enable (section 4.3)
requires the fake-harness spike before any spawn-table or
config wiring lands, all-or-nothing; the real-handshake proof
(section 4.4) is a coordinator consented close-out item and
never a lane run. On spike failure nothing ACP ships. The
stream-json parser shipped in Phase 6 is not rewritten on
unproven wire shapes: the section 4.4 coordinator capture maps
to the recorded assumptions (section 4.2) and any mismatch is
recorded for a follow-up contract, never silently patched
from one capture.

## 1. Authority and evidence base

Phase 6 contract (inherited; numbers cite it): section 4.1
(parser spike discipline + fallback STOP), section 4.2 (argv
normative, sentinel retired), section 4.5 (grok ACP spike
gate, all-or-nothing), section 5.4 (deferred MCP slices C–H
with re-entry rows this contract partially discharges),
section 6.2 (`http.fetch` design-only), section 6.3 (plugin
exclusions incl. per-company `config.get` re-entry:
`plugin_configs` + board path + invocation context),
section 8 (runner NO-GO criteria a–c), section 10 (deferred
rows), section 11 (acceptance gates mirrored in section 11
here).

Counts below are grep-derived at base `c3a8d1b` (method +
observed value; re-derive, do not trust prose):

| Count | Method | Observed |
|---|---|---|
| Rust MCP tools | `grep -c "name\s*=" crates/paperclip-cli/src/mcp.rs` | 28 |
| Upstream MCP tools | Phase 6 section 1 (44, `makeTool` incl. definition) | 44 |
| Server `.route(` paths | sum of `grep -c "\.route("` over `routes_*.rs` + `lib.rs` | 85 |
| Migrations | `ls crates/paperclip-db/migrations/` | 9 (`0001`–`0009`) |
| Catalog concrete types | `CONCRETE_TYPES` (`crates/paperclip-server/src/routes_adapters.rs:30`) | 14 |
| DB store `pub async fn` | `grep -c "pub async fn " crates/paperclip-db/src/lib.rs` | 114 |
| Test attributes | `grep -r "#\[test\]\|#\[tokio::test\]" crates --include="*.rs"` | 540 (grep count; the committed suite total is proven by the section 11 test run, not by this count) |
| Installed grok version | `grok --version` (read-only) | `grok 2.0.15 (f5c6f2a85b5a, public 1.0.106) [unified]` |

Rust substrate (inspected at `c3a8d1b`):

- MCP: 28 tools (`crates/paperclip-cli/src/mcp.rs`; tranche 3
  added `paperclipApiRequest` + approval links/comments).
  No documents, interactions, heartbeat-context, skills,
  workspace-runtime, or connection-intent tools exist.
- Grok/cursor today: Phase 6 section 4 shipped (`stream-json`
  parser, equals-form argv, sentinel retired, version probe).
  `grok_local` config carries no engine fields;
  `parse_engine(&obj, TYPE_ID, false)` still discards and
  loudly rejects `engine:"acp"`; no grok spawn-table entry
  exists; catalog `supportsAcp=false` for `grok_local`
  (true only for `claude_local|codex_local|gemini_local|
  kimi_local`, `routes_adapters.rs` `supports_acp` arm;
  spawn table `acp_engine.rs` `resolve_builtin`). Cursor
  stays byte-identical legacy (Phase 6 section 4.6).
- Plugins today: `PluginHost::handle_request` /
  `handle_request_with_delivery` (`plugin_host.rs`) bind
  `plugin_id` server-side from the worker session; delivery
  `Option` rides the Phase 6 events bus. `config.get`
  returns the global seeded clone and ignores `companyId`;
  `state.*` is capability-gated (0006), `entities.*` is
  ungated upstream parity (0007); `events.emit` requires a
  params-asserted `companyId`. Worker singleton sessions
  (`plugin_worker.rs` workers map); `initialize` carries no
  company. No `plugin_configs` table exists (migrations end
  at 0009).
- Store today: migrations 0008 (approval links/comments)
  and 0009 (environments) are registered and their handlers
  run raw pool SQL (`routes_mcp3.rs`, `routes_environments.rs`
  helpers). None of the eleven pinned Lane D ops exists yet;
  `StoreError` already maps `NotFound`→404 / `Conflict`→409
  (`error.rs`). No documents, interactions,
  workspace-preferences, or plugin-configs tables exist.
- Auth primitives: `Actor::require_company` (cross-tenant
  404 never 403), `require_board`, fetch-then-require on
  every by-id handler. `Actor::Agent` carries NO `run_id`
  (run-token validation drops it at actor construction) —
  every run-attribution decision below is written against
  that fact, not against upstream `requireAgentRunId`.

Installed grok forensics (read-only; no prompt/agent runs):

- `grok --version` = `grok 2.0.15 (f5c6f2a85b5a, public
  1.0.106) [unified]` at `~/.local/bin/grok`. Top-level
  `--help` confirms `-m/--model <MODEL>`, `--max-turns <N>`,
  `--output-format [plain,json,streaming-json,
  streaming-messages-json,stream-json]`, `-p/--single
  [<PROMPT>]` (optional value).
- `grok models` (exit 0): line 1 `You are logged in with
  cursor.com.`, `Default model: gemini-4-neon`, then 56
  `  - <id>` / `  * <id> (default)` entries. First entry is
  the pseudo-id `default`; the only `grok-*` ids listed are
  `grok-4.7`, `grok-4.6`, `grok-4.5`; `* gemini-4-neon
  (default)` is marked default. `grok models --help`: "List
  available models and exit", no alias column.
- `grok agent stdio --help` offers only `--debug`,
  `--debug-file FILE`, `--leader-socket PATH`, `-h`. Parent
  `grok agent --help` lists `--model`, `--reasoning-effort`,
  `--always-approve` as agent-level options. Whether
  `grok agent --model X stdio` composes is UNPROVEN (section
  4.3 pins the bare candidate).

Upstream bodies (inspected; unprefixed paths are upstream):

- Documents: routes `issues.ts:11657-12729` (list/get/
  revisions/upsert/lock/unlock/restore/delete), service
  `services/documents.ts` (965 lines; 3-table join, revision
  numbering, locked redirect, restore), schemas
  `packages/shared/src/validators/issue.ts` (key
  `^[a-z0-9][a-z0-9_-]*$` 1–64 after trim+lowercase, body
  ≤524288 chars, title ≤200, changeSummary ≤500), Drizzle
  `packages/db/src/schema/documents.ts` +
  `document_revisions.ts` + `issue_documents.ts`.
- Interactions: routes `issues.ts:18868-20000` (create +
  resolve family), create service
  `services/issue-thread-interactions.ts` (idempotency
  deep-equality, addressee/source checks), payload schemas
  in `validators/issue.ts`, kind/status/policy constants in
  `packages/shared/src/constants.ts`, Drizzle
  `issue_thread_interactions.ts` (partial unique on
  `(company, issue, idempotencyKey)`).
- Heartbeat-context: composite route `issues.ts:9946-10136`
  (~13 parallel sub-reads), shape `:10047-10132`, sub-read
  bodies in `services/issues.ts` (ancestors depth<50,
  relation summaries, scheduled retry, comment cursor).
- Workspace preferences: routes
  `routes/workspace-preferences.ts` (39 lines), service
  `services/workspace-preferences.ts` (50 lines), schema
  `packages/db/src/schema/user_workspace_preferences.ts`,
  validator `packages/shared/src/workspace-preferences.ts`.
- Plugins: invocation context is absent upstream-shape in
  Rust today (section 1 above); per-company `config.get`
  upstream resolves per-company `configJson` (Phase 5
  section 6 citations carried by Phase 6 section 6.3).

## 2. Dependencies (none new)

No new crate is added by any lane. S1 reuses `serde_json`/
`tokio` in `paperclip-adapters`. S2 reuses `serde_json`/
`sqlx` (hand byte-scan key validator, hand-written payload
checks — no schema crate). S3 adds no dependency. S4 reuses
the in-process host/worker plumbing and `sqlx`. S5 reuses
`sqlx`; the timezone check is pattern-only validation (no
IANA database crate — see section 8.2). Any lane that
believes a new dependency is required must stop and record a
live-verified latest-stable crates.io check in its lane
notes before adding it; the default is none. No lane in this
contract proposes one, so no such check is owed at contract
time.

## 3. Lane ownership and shared-file serialization

Exactly four implementation lanes (G/M/D/A) plus INT
integration wiring. No lane edits another lane's files.

- Lane G (S1 grok, section 4): `crates/paperclip-adapters`
  — edits `src/vendor/grok.rs`, grok sections of
  `tests/vendor.rs`. Owns the `acp_engine.rs` spawn arm
  ONLY if the section 4.3 spike passes (single all-or-nothing
  change with the grok wiring). Does NOT edit
  `routes_adapters.rs` (catalog flip, if any, is INT's
  pinned additive edit in section 4.3 point 5).
- Lane M (S2 MCP tranche 4 core, section 5):
  `crates/paperclip-cli` (`src/client.rs` only if a verb
  wrapper is missing, `src/mcp.rs`, `tests/mcp_stdio.rs`)
  plus NEW server files
  `crates/paperclip-server/src/routes_mcp4.rs` and its
  in-module tests. No `lib.rs` edit (INT wires it). Starts
  only against Lane D's landed migrations 0010/0011.
- Lane D (DB foundation + S3 swap, sections 5.1/6/7.2/8.1):
  sole editor of `crates/paperclip-db/src/lib.rs` plus new
  migration files `0010_*.sql`, `0011_*.sql`, `0012_*.sql`,
  `0013_*.sql`. Owns the S3 handler swaps in
  `crates/paperclip-server/src/routes_mcp3.rs` and
  `src/routes_environments.rs` (section 6) and the
  approval-link gate inside `routes_mcp3.rs` (section 6.2).
  No other lane edits `paperclip-db/src/lib.rs`.
- Lane A (S5 + S4, sections 7/8): NEW server file
  `crates/paperclip-server/src/routes_workspace_preferences.rs`
  (+ its tests), plus — because S4 is assigned to A —
  `crates/paperclip-server/src/plugin_host.rs`,
  `src/plugin_worker.rs`, and additive-only
  `src/routes_plugins.rs` (the S4 board config route,
  section 7.2). Starts S5 routes only against Lane D's
  landed 0012 ops; plugin host work only against Lane D's
  landed 0013 ops.
- Lane INT (integration wiring, owns the reserved files):
  sole editor of `crates/paperclip-server/src/lib.rs`
  (new `pub mod`, `app()` merges, `ROUTE_CATALOG` rows),
  `crates/paperclip-adapters/src/lib.rs` (expected: no
  edit), and `crates/paperclip-server/src/routes_adapters.rs`
  (catalog expectations only: the section 4.3
  `supportsAcp` flip if the spike passes, plus count-pinned
  test flips). INT lands after G/M/D/A and merges
  additively. These three files are the ONLY integration
  edits; no lane routes registration through any other file.

Serialization: D's migrations/store signatures land before
M/A route work that consumes them (sections 5.1/7.2/8.1 pin
the signatures). G's spike runs before any G wiring edit.
S3 handler swaps (D) precede the approval-link test flips
in the same change. INT last, additive only. Regression:
full workspace suite green; existing tests change only
where a section below names the exact flip (grok
`grok-build` pin comment, grok loud-reject matrix iff the
spike passes, MCP `tools/list` count 28→37, catalog
`supportsAcp` matrix iff the spike passes, approval-link
agent tests, plugin `config.get` cases).

## 4. S1 Grok — models finding applied narrowly; ACP spike-gated

The Phase 6 CLI rewrite stands. S1 in this phase is three
bounded things: apply the models-catalog finding (4.1),
hold the shipped parser against recorded assumptions until
the coordinator capture (4.2/4.4), and run the Phase 6
section 4.5 ACP spike gate to a decision (4.3). No parser
rewrite, no new config keys, no new binary name.

### 4.1 Models-catalog finding (normative application)

Finding (live read-only evidence, section 1): `grok-build`
is ABSENT from all 56 ids in `grok models` on this
machine/account — neither a listed selectable id nor a
marked alias. This contradicts Phase 6 section 4.2's
"including the literal `grok-build`, now a model id" and
the pinned test emitting `--model grok-build`. Runtime
effect of `--model grok-build` is UNTESTED and must stay
untested in lanes (it would need a prompt run).

Application (exactly this, nothing wider):

- The verbatim-pass rule is RETAINED for an explicitly
  configured model: an operator who configures
  `model:"grok-build"` gets `--model grok-build` (the
  adapter never silently substitutes or omits an explicit
  value). The in-code rationale changes: the pinned test
  and module comment now read "explicitly configured
  unlisted id — `grok models` lists only `grok-4.7/4.6/4.5`
  plus routed ids; verbatim-pass is operator intent, not a
  listed-id claim." No test assertion value changes.
- No `DEFAULT_MODEL` is reintroduced; absent model still
  omits `--model` and the binary default applies (on the
  forensics machine, `gemini-4-neon`).
- The server catalog emits no model list and no default
  for `grok_local` today; nothing in `routes_adapters.rs`
  changes for this finding. No doc in the repo may describe
  `grok-build` as a listed/selectable model id after this
  slice (Lane G sweeps the grok.rs comment + test).
- The section 4.4 coordinator check must NOT use
  `grok-build` as its sole model evidence: default-path
  run first, `--model grok-4.7` (first listed grok id)
  only as the named explicit variant. If a future capture
  proves the binary rejects `--model grok-build`, that is
  recorded for a follow-up contract — lanes do not add a
  listed-id allowlist in this phase (a free-text model
  field routed beyond the grok family is upstream parity).

### 4.2 Shipped parser: recorded assumptions (no rewrite)

The Phase 6 `stream-json` parser remains fake-pinned only.
Its load-bearing assumptions, recorded for the section 4.4
capture diff (each is falsifiable by one real capture):

- Framing: exactly one JSON object per trimmed line;
  non-JSON/non-object lines ignored; dispatch on top-level
  case-sensitive string `type` (only `assistant`/`result`/
  `thinking`/`error` act; everything else ignored except
  session capture).
- Session: FIRST valid top-level `session_id|sessionId|
  sessionID` string on any line wins permanently (validated:
  trimmed, start alnum, `[A-Za-z0-9._-]`, ≤256 chars).
- Usage: read ONLY on `type=result` lines (nested `usage`
  preferred, else flat keys); unsigned-int values only;
  multiple result lines saturating-add, never replace.
- Cost: ONLY result-event top level
  (`total_cost_usd|cost_usd|cost`, finite number ≥0),
  summed across result lines; nested/`costUsd`/string cost
  is NOT read (yields `costUsd:null` when absent).
- `requestId`/`stopReason`: ONLY on result lines, top-level
  camelCase, validated tokens, last valid wins.
- Assistant text: boolean `final_text_seen` only (text bytes
  discarded); proven shapes are `message.content[].type
  text|output_text` parts, `message` string/array/object
  recursion, top-level `text|content|data`, or result-line
  string `result`.
- Error/complete: first error over the proven keys (≤500
  chars); `Usage` emitted iff ≥1 result line;
  `complete = saw_result && error.is_none()`; provider
  hardcoded `"grok"`, model = configured model only.

No lane changes parser behavior in this phase. The
coordinator capture (4.4) diffs sanitized raw lines against
this list key-by-key; a falsified item is recorded as a
follow-up contract input. Do not silently patch the parser
from one capture.

### 4.3 Grok ACP spike gate (fake harness only; all-or-nothing)

Carries Phase 6 section 4.5 forward unchanged in discipline:
help/strings do NOT prove ACP `protocolVersion=1`
initialize / `session/new` / `session/prompt` semantics, so
enabling `engine=acp` is NO-GO on help evidence alone. Lane G
runs the fake-harness spike BEFORE any grok wiring exists, so
the harness drives the Phase 5 client directly (custom
command → `split_custom_command` → `SpawnSpec` →
`acp_engine::execute_with_options`), exactly as the shipped
`acp_engine` tests do. A second fake named `grok` asserts the
candidate spawn argv. No real `grok agent stdio` runs in
lanes, ever.

Candidate spawn (pinned): program `grok` (bare
`PathBuf::from("grok")`, kimi-style — a native unified binary
is not an npm `node_modules/.bin` shim, so the claude/codex
ancestor walk is rejected here and the choice is recorded in
the spike evidence), args exactly `["agent", "stdio"]`.
`grok agent stdio --help` offers no `--model`/`--cwd`/format
flags; agent-level flags on `grok agent` are UNPROVEN to
compose with `stdio`. Consequence: the ACP lane forwards no
model/effort/permission/web-search flags; those keys stay
CLI-lane only. The close-out check (4.4) uses bare candidate
argv first; any flag need is a separate spike addendum.

The spike must prove (Phase 5 section 5.6 cases (a)–(j)
replayed for grok; any failure = NO-GO, ship nothing):

1. Spawn shape: candidate resolves to `grok [agent, stdio]`;
   fake asserts those tokens; custom `acpCommand` wins and
   skips resolution; empty/metachar command = `Config` error
   before spawn.
2. Initialize gate: client sends `protocolVersion:1`,
   fs/terminal capabilities false; fake `protocolVersion:1`
   proceeds; fake version 2 (or missing) → exit 1
   `unsupported ACP protocolVersion`, child terminated, no
   `session/new` captured. Handshake timeout (test-only
   300ms override, never a config key) → `acp handshake
   timeout`, child dead.
3. Session: no sessionId → `initialize → session/new →
   session/prompt` with `{cwd, mcpServers:[]}` (empty array
   asserted on every session line); configured sessionId →
   `session/load` first; load failure → exactly one
   `session/new` retry (`Meta.acpSessionId` = new id);
   missing sessionId in result → exit 1. `Meta` +
   `Dispatched` precede the prompt.
4. Streaming: prompt params verbatim
   `[{type:"text", text:<prompt>}]`; `agent_message_chunk`
   texts concatenate in order to stdout logs;
   `agent_thought_chunk` → thought logs; placeholder
   `tool_call` coalesces to exactly one line carrying the
   real title from `tool_call_update`; malformed stdout line
   dropped, turn completes; unknown update kind dropped,
   never fatal; every captured client line is valid
   JSON-RPC (stdout purity).
5. Deny-all: mid-turn `session/request_permission` answered
   `{outcome:{outcome:"cancelled"}}` with no error field,
   captured before turn end, turn still completes
   `end_turn` exit 0 — byte-identical outcome with
   `dangerouslySkipPermissions:true` set (the gate never
   auto-approves; documented divergence). Unknown
   server→client request → `-32601` reply. Any approve
   outcome, hang, or abort = NO-GO.
6. Usage: `usage_update` checkpoint → provisional
   `Usage(complete:false)` + `acp.usage_update` log;
   prompt result without usage repeats the checkpoint as
   terminal `Usage(complete:true)`; prompt-result
   `usage{inputTokens,outputTokens}` → single terminal
   `Usage` via `usage_value`; neither present → zero Usage
   events (never fabricated). `_meta.usage` fragments are
   NOT consumed by the Phase 5/6 client; the spike records
   them unconsumed and must not claim them proven.
7. Stop mapping: `end_turn`→exit 0; `refused`/`cancelled`
   →exit 1 with that error; absent stopReason → exit 1
   `acp turn ended without stopReason`; prompt RPC error →
   exit 1 with the RPC message.
8. Cancel/timeout: `session/cancel` notification captured;
   `cancel_grace` test override (200ms) then process-group
   kill; exit 1 `cancelled` (`timed_out:false` for cancel,
   `true` for overall timeout); child pid dead; settles
   <15s. Early EOF → exit 1 with redacted stderr excerpt.
9. Env hygiene: fake envdump contains only `PATH` +
   `PAPERCLIP_RUN_ID`/`PAPERCLIP_AGENT_ID`/
   `PAPERCLIP_COMPANY_ID`; a canary parent secret must NOT
   appear (`env_clear` proof). Prompt redaction rides the
   existing engine behavior when exercised.
10. Recorded-handshake note (lane evidence): every consumed
    wire field enumerated — initialize `protocolVersion`;
    session `sessionId`; update kind + `content.text` +
    tool title/status + `used/size/cost/breakdown`; prompt
    `stopReason` + `usage.inputTokens/outputTokens`;
    permission reply `outcome.outcome`. Anything beyond
    this list stays unconsumed.

What the spike cannot prove (real server handshake): that
real grok answers NDJSON initialize with
`protocolVersion==1` (vs banner/non-JSON greeting), session
semantics and real session-id charset vs
`validate_session_id`, the live `session/update` vocabulary
(a mismatch silently drops text while the fake passes),
whether grok ever sends permission requests and whether
`cancelled` lets the turn continue, real usage emission
(incl. `_meta`-only usage), leader-socket/login/latency
behavior. Only the section 4.4 coordinator check can prove
these; until it passes grok ACP stays NO-GO even if the
fake spike passes and wiring lands — see the two-gate token
in section 0.

On spike pass (single change, Lane G + INT): (1) spawn arm
`resolve_builtin` `"grok"` → `grok [agent, stdio]` (bare
program per above; module doc spawn-table sentence updated);
(2) `GrokConfig` gains `engine`/`acp_command`/
`acp_cancel_grace_sec` via `parse_engine(...,true)` +
`parse_acp_command` + `parse_acp_cancel_grace` (mirror
kimi/claude wiring; invalid values stay loud `Config`
errors; CLI-only keys keep CLI validation;
`dangerouslySkipPermissions` retains CLI meaning only,
module doc gains the deny-all divergence note); (3)
`execute` top ACP branch through `acp_engine::execute`
before `build_argv` (Phase 5 wire verbatim: deny-all,
`mcpServers: []`, `env_clear`, 60s handshake,
`protocolVersion==1`); probe gains the shape-only ACP arm
(custom-command metachar check; details `{adapterType,
engine:"acp"}`), CLI probe byte-unchanged; (4) INT flips
catalog `supportsAcp=true` for `grok_local` only (five
vendors; cursor stays false; no `engine` descriptor ever —
header rule); (5) INT lands any `adapters/lib.rs` registry
arm only if one proves necessary (expected: none — the
spawn arm lives in `acp_engine.rs`); (6) loud-reject tests
invert to accept+fake-run (spawn-table row, `acp_client`
dispatch + loadfail rows, catalog expected-acp matrix,
grok engine-matrix + ACP probe pins). On any spike failure:
ship nothing ACP — no spawn arm, no config fields, no
catalog flip, `parse_engine(...,false)` and the verbatim
loud error `grok_local engine "acp" is not supported; set
engine "cli" or remove it` stay. Any grok ACP path weaker
than deny-all is NO-GO.

### 4.4 Consented coordinator checks (close-out only; never lanes)

Two capped real-run protocols, coordinator-only, at
close-out, outside lane scope. Lanes never run either. Both
require explicit owner consent before any spend.

(A) Minimal stream-json run (CLI parser proof). Exact argv
(adapter-equivalent: Phase 6 section 4.2 default config,
`maxTurns=1`, no `--model` so the binary default applies,
no session/permission flags):

```bash
CHECK_DIR=$(mktemp -d /tmp/grok-live.XXXXXX)
timeout 120 ~/.local/bin/grok --cwd "$CHECK_DIR" \
  --output-format stream-json --max-turns 1 \
  --disable-web-search '--single=Reply with exactly: ok' \
  </dev/null >"$CHECK_DIR/stream.jsonl" 2>"$CHECK_DIR/stderr.txt"
echo exit:$?
```

Explicit-model variant (only if the coordinator prefers
determinism): insert `--model grok-4.7` after
`--output-format stream-json`; record which variant ran —
results apply only to that model. Capture/record: exit
code; stderr size/first lines; line count; exact top-level
key sets of any `system` (session key spelling/location),
`assistant` (exact text path; whether `ok` appears
verbatim), `result` (result-line count; usage location —
nested vs flat, exact token key spellings + JSON types;
cost key/level/value; `requestId` spelling/presence;
`stopReason` spelling/value; `subtype`/`is_error`/`result`
fields); any `error`/`thinking`/`tool_call`/`retry` lines
verbatim key sets. Then offline-feed a sanitized copy
through `GrokParser` (fake fixture harness, no binary) and
diff `Meta{sessionId,requestId,stopReason}` /
`Usage{input,output,cached,costUsd,complete}` /
`final_text_seen` against the raw lines key-by-key against
section 4.2. Redact session/request id VALUES (keep key
spelling, charset, length) before any commit/fixture use.
Note: the run may create `~/.grok/sessions/<CHECK_DIR>/…`;
the coordinator decides removal after evidence is copied.

(B) ACP real-handshake check (only relevant if the lane
spike passed and wiring landed; if the spike failed this
check does not run and grok ACP remains NO-GO). Single
manual run through the wired adapter (`engine:"acp"`,
`acpCommand:"grok agent stdio"` candidate verbatim, trivial
prompt `reply ok`, default model — no `--model`, the stdio
surface has none) with a 60s cap in a throwaway temp-dir
driver (never committed). Capture verbatim (redacted):
initialize result, `session/new` result, distinct
`sessionUpdate` kinds seen, any permission request + client
reply outcome, prompt `stopReason` + usage fields, stderr
tail. Pass: `protocolVersion==1`; sessionId returned;
prompt reaches `end_turn`; permission (if any) answered
`cancelled` and the turn still completes; no approval ever
sent.

Fallback STOP (both checks, recorded at close-out):

- DECLINED (either check): do not run; record "live check
  declined, stream shapes fake-pinned only" (resp. "grok ACP
  NO-GO by default") as unresolved at close-out. No retry,
  no alternate consent path, no live claim. Decline does not
  block the fake-pinned ship; it blocks only the live claim
  (and, for ACP, the enable itself per section 0).
- FAILS (nonzero/auth/network/timeout/argv rejection):
  preserve exact stderr first lines + exit code + partial
  capture, classify once, STOP. Do not retry with
  `--always-approve`/`bypassPermissions`/a different
  `--output-format`/a different model without NEW consent.
  Stream-json argv rejection falsifies the Phase 6
  section 4.2 argv assumption; shape mismatch falsifies the
  specific section 4.2 item(s) mapped above — record for a
  follow-up contract, do not silently patch. ACP divergence
  (banner, version mismatch, auth rejection, hang) ⇒ NO-GO:
  ship nothing ACP (revert the wiring change at close-out
  under coordinator direction), CLI-only loud reject stays.

### 4.5 Tests (Lane G)

Section 4.1: grok.rs pinned `--model grok-build` test keeps
its assertion, gains the corrected comment; no other grok
test changes. Sections 4.2/4.4 are coordinator evidence, not
lane tests (no committed fixture may carry unredacted real
ids; a sanitized fixture lands only via the coordinator
close-out, if at all). Section 4.3: spike harness cases
1–9 as committed fake-agent tests ONLY on pass (grok rows
join the `acp_engine` fake suite + `acp_client` dispatch/
loadfail; engine-matrix pins: `acp` ok, `ACP`/`turbo`/`3`/
empty `acpCommand`/out-of-range grace = `Config` errors;
ACP probe shape pin). On failure: existing loud-reject
assertions stay unmodified-green. Cursor rows in every
shared suite pass unmodified in all outcomes.

## 5. S2 MCP tranche 4 core — YES (exactly 9 new tools, 37 total)

Discharges Phase 6 section 5.4 rows C (documents) and D
(interactions) at CORE scope only: documents full read/write
core; interactions create+list only. `tools/list` after this
slice returns exactly the 28 tranche-1+2+3 names plus these
9. No other tool is registered. Missing after this slice:
44 − 37 = 7 (E ×1 deferred in 5.3, F ×1, G ×3, H ×2; section
10). Arithmetic: shipped core 9 + deferred 7 + already
shipped 28 = 44 upstream.

| Tool | Params (camelCase) | REST (Rust form) | Why now |
|---|---|---|---|
| `paperclipListDocuments` | `{issueId, includeSystem?}` | `GET /api/issues/{id}/documents?includeSystem=` | Slice C |
| `paperclipGetDocument` | `{issueId, key}` | `GET /api/issues/{id}/documents/{key}` | Slice C |
| `paperclipListDocumentRevisions` | `{issueId, key}` | `GET /api/issues/{id}/documents/{key}/revisions` | Slice C |
| `paperclipUpsertIssueDocument` | `{issueId, key, title?, format?, body, changeSummary?, baseRevisionId?}` | `PUT /api/issues/{id}/documents/{key}` (201/200) | Slice C |
| `paperclipRestoreIssueDocumentRevision` | `{issueId, key, revisionId}` | `POST /api/issues/{id}/documents/{key}/revisions/{revisionId}/restore` | Slice C |
| `paperclipSuggestTasks` | `{issueId, idempotencyKey?, sourceCommentId?, sourceRunId?, title?, summary?, resolverPolicy?, addresseeAgentId?, addresseeUserId?, continuationPolicy?, payload}` | `POST /api/issues/{id}/interactions` (kind injected) | Slice D |
| `paperclipAskUserQuestions` | same common shape | `POST /api/issues/{id}/interactions` | Slice D |
| `paperclipRequestConfirmation` | same common shape | `POST /api/issues/{id}/interactions` | Slice D |
| `paperclipRequestCheckboxConfirmation` | same common shape | `POST /api/issues/{id}/interactions` | Slice D |

Placement (Lane M; no new dependency): NEW file
`crates/paperclip-server/src/routes_mcp4.rs` (raw SQL over
`Store::pool`, transactions via `pool.begin()` — the
`routes_mcp3` precedent), wired by INT (`pub mod`, `app()`
merge, `ROUTE_CATALOG` rows). CLI +9 tools in
`crates/paperclip-cli/src/mcp.rs` (28→37) over existing
client verbs; `put_json` already exists from tranche 3.
Migrations are Lane D's (5.1); route code never edits
`paperclip-db/src/lib.rs`.

### 5.1 Migrations (Lane D, sole editor)

`0010_issue_documents.sql` and `0011_issue_thread_interactions.sql`
(register in `MIGRATIONS` after 0009, portable TEXT/INTEGER
style of 0008/0009; upstream `jsonb`/`timestamptz`/`boolean`
map to TEXT/INTEGER, recorded):

```sql
CREATE TABLE IF NOT EXISTS documents (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  title TEXT, format TEXT NOT NULL DEFAULT 'markdown',
  latest_body TEXT NOT NULL, latest_revision_id TEXT,
  latest_revision_number INTEGER NOT NULL DEFAULT 1,
  created_by_agent_id TEXT, created_by_user_id TEXT,
  updated_by_agent_id TEXT, updated_by_user_id TEXT,
  locked_at TEXT, locked_by_agent_id TEXT, locked_by_user_id TEXT,
  source_trust TEXT,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS document_revisions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  revision_number INTEGER NOT NULL,
  title TEXT, format TEXT NOT NULL, body TEXT NOT NULL,
  change_summary TEXT,
  created_by_agent_id TEXT, created_by_user_id TEXT,
  created_by_run_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (document_id, revision_number)
);
CREATE TABLE IF NOT EXISTS issue_documents (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  UNIQUE (company_id, issue_id, key),
  UNIQUE (document_id)
);
CREATE TABLE IF NOT EXISTS issue_thread_interactions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending',
  continuation_policy TEXT NOT NULL DEFAULT 'wake_assignee',
  requested_resolver_policy TEXT NOT NULL DEFAULT 'anyone',
  effective_resolver_policy TEXT NOT NULL DEFAULT 'anyone',
  resolver_policy_provenance TEXT NOT NULL DEFAULT 'inherited',
  effective_resolver_policy_source TEXT NOT NULL DEFAULT 'requested',
  idempotency_key TEXT,
  origin_comment_ids TEXT NOT NULL DEFAULT '[]',
  source_comment_id TEXT, source_run_id TEXT,
  title TEXT, summary TEXT,
  created_by_agent_id TEXT, addressee_agent_id TEXT,
  addressee_user_id TEXT, created_by_user_id TEXT,
  resolved_by_agent_id TEXT, resolved_by_run_id TEXT,
  resolved_by_user_id TEXT,
  payload TEXT NOT NULL, result TEXT,
  resolved_at TEXT, dismissed_at TEXT, dismissed_by_user_id TEXT,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS issue_thread_interactions_by_issue
  ON issue_thread_interactions (company_id, issue_id, created_at, id);
CREATE UNIQUE INDEX IF NOT EXISTS issue_thread_interactions_idem
  ON issue_thread_interactions (company_id, issue_id, idempotency_key)
  WHERE idempotency_key IS NOT NULL;
```

The upstream 3-table document split is kept for shape
parity (join cost is trivial). `locked_*` and
`source_trust` columns land NOW even where handlers defer
(avoids later migration churn). `source_identity_context_id`
is OMITTED (no Rust identity contexts; recorded deviation).
`created_by_run_id` on revisions is plain TEXT, always NULL
in CORE (Rust `Actor` has no `run_id`; section 5.2).

### 5.2 CORE semantics (Lane M handlers)

Common gate: every handler loads the issue first
(`get_issue` then `actor.require_company`, cross-tenant 404
never 403; malformed issue UUID 404), mirroring
`routes_mcp3` `load_issue`. Key validation runs AFTER the
load (no existence-oracle change). Authorship is always
server-derived (`routes_mcp3` `authorship()` precedent);
body author fields are ignored. Activity is best-effort
through the existing helper (`issue.document_created`/
`updated`/`restored`, `issue.thread_interaction_created`;
details carry ids/kind only, no body text — redaction rides
the existing activity write path).

Documents endpoints: `GET .../documents?includeSystem=true`
(key ASC, updated DESC; system keys `continuation-summary`/
`pipeline-case-body` filtered unless `includeSystem=true`;
bodies included), `GET .../documents/{key}`,
`GET .../documents/{key}/revisions` (revisionNumber DESC,
bodies included, no limit — upstream parity, risk recorded
in section 10), `GET .../documents/{key}/revisions/
{revisionId}` (404 if the revision is not of this document;
adds `isLatest`), `PUT .../documents/{key}`,
`POST .../documents/{key}/revisions/{revisionId}/restore`
(body must be a JSON object; `{}` upstream parity),
`POST .../documents/{key}/lock` + `/unlock` (5.2 locks).
Document shape = upstream `mapIssueDocumentRow`
(`id,companyId,issueId,key,title,format,body,
latestRevisionId,latestRevisionNumber,createdByAgentId,
createdByUserId,updatedByAgentId,updatedByUserId,lockedAt,
lockedByAgentId,lockedByUserId,sourceTrust,createdAt,
updatedAt`); revision shape adds `documentId,
revisionNumber,changeSummary,createdByRunId` (+`isLatest`
on single-get). Document DELETE does NOT ship (board-only
upstream; add with the lock follow-up if wanted — no route,
no stub).

- Key: trim+lowercase, then 1–64 chars matching
  `^[a-z0-9][a-z0-9_-]*$` (hand byte-scan). Invalid → 422
  (Rust `ApiError::Validation`; upstream route 400/service
  422 split recorded as a deviation, 422 keeps tranche
  consistency).
- PUT validation (422): `format` required, only
  `markdown`; `body` required string ≤524288 chars AFTER
  multiline normalization (no real CR/LF → replace literal
  `\r\n`/`\n`/`\r` with `\n`); `title` optional nullable,
  trimmed ≤200, fully replaced each PUT (absent = null);
  `changeSummary` optional nullable trimmed ≤500;
  `baseRevisionId` optional nullable UUID (malformed →
  422). Unknown fields ignored (`serde_json::Value`
  parsing like `routes_mcp3`).
- Revision semantics (one tx per write): create (no
  existing doc): non-null `baseRevisionId` → 409; else
  insert document+revision #1+link, 201. Update:
  locked check first (below); missing/null
  `baseRevisionId` → 409; mismatch → 409 (Rust error body
  is `{error}` only — no `details.currentRevisionId`;
  clients re-GET; recorded deviation); else revision
  latest+1 + denormalized `latest_*` update, 200. Restore:
  404 doc/revision mismatch; 409 if already latest; else
  INSERT new revision copying source title/format/body,
  `changeSummary='Restored from revision {n}'`, 200.
  Revision rows are immutable.
- Write auth CORE-lite (upstream's access-decide/watchdog/
  checkout-override/status-only-run gates have no Rust
  substrate and are NOT ported; recorded deviation):
  Board always; Agent only when `issue.assignee_agent_id`
  is the actor OR is NULL, else 403. Reads: any
  same-company Board/Agent.
- Redaction decision: document body/title/changeSummary
  are stored and returned VERBATIM (upstream parity;
  redacting corrupts content). The caps above are the abuse
  bound. Redaction applies only inside activity details
  via the existing write path, which carries no body text.

Locks IN-LITE (decision `DOC_LOCKS=IN-LITE`): `POST lock`/
`unlock` are board-only (403 for non-board after load);
lock sets `locked_at`/by-actor, unlock clears; idempotent
no-change returns the document 200. PUT/restore on a
locked document → 409 for Board and Agent alike (after the
key/base checks that precede it per handler order: load →
key → locked → baseRevision). OUT with reasons: agent
locked-redirect (`create_new_document` suffix keys with
3 retries — silently mints surprise keys and interacts
with batches/import; the safe 80% is the board lock), and
document DELETE (above).

`sourceTrust` OUT (decision `SOURCE_TRUST=OUT`): column
only, always NULL, returned as `null`. Full parity needs a
trust-preset resolver over company/agent/project/issue/run
`executionPolicy` — Rust issues/projects carry no
`executionPolicy`, so inventing presets is policy creation,
not a slice. Quarantined-body redaction for higher-trust
readers is likewise out (no low-trust readers exist).
Re-entry: a trust-policy spec (section 10).

Interactions endpoints CORE: `GET /api/issues/{id}/
interactions` (load + require_company; `created_at ASC,
id ASC`; read-time presentation below) and
`POST /api/issues/{id}/interactions` → 201 full row
(camelCase; `resolverPolicy` = canonical requested policy).
Stored status is only ever `pending` in CORE; the
result/status columns exist for the resolve follow-up.
No resolve endpoints ship — stated plainly so no client
expects them (`accept`/`reject`/`respond`/`verdicts`/
`withdraw`/`skip`/`cancel`/`dismiss`/
`resolve-from-comment` all absent, no stubs).

- Kinds CORE = the 4 MCP kinds only (`suggest_tasks`,
  `ask_user_questions`, `request_confirmation`,
  `request_checkbox_confirmation`).
  `request_item_verdicts`, `connection_intent`, and
  server-authored kinds → 422 unsupported kind.
- Common create fields: `resolverPolicy` optional enum
  `anyone|not_creator|human_only` + legacy
  `board_or_agents`→`anyone`, `board_only`→`human_only`
  (canonicalized on write; provenance `explicit` if
  supplied else `inherited`; effective=requested,
  source=`requested` — no company governance column
  exists); addressees optional (both set → 422; agent ==
  creator agent → 422; addressee agent must exist
  same-company else 422; invokability OUT);
  `idempotencyKey` optional trimmed ≤255 (empty → null);
  `sourceCommentId` optional guid, must exist on same
  issue+company else 422; `title` trimmed ≤240 nullable;
  `summary` trimmed ≤1000 nullable; `continuationPolicy`
  optional enum `none|wake_assignee|
  wake_assignee_on_accept` with per-kind defaults
  (suggest `wake_assignee`, ask `wake_assignee`,
  confirmation `none`, checkbox `wake_assignee`).
  Legacy `legacyResolverPolicyAliases` in responses is
  omitted in CORE (recorded deviation; cheap to add later).
- `sourceRunId` (run attribution decision): accepted from
  the BODY, validated by SELECT on `heartbeat_runs`
  (company match; for `ask_user_questions` also agent
  match) else 422; Board same validation when supplied.
  Run-token REQUIREMENT is OUT: Rust `Actor::Agent`
  carries no `run_id`, so upstream `requireAgentRunId`
  401 parity needs an `auth.rs` extension scoped
  separately (section 10); long-lived agent keys may
  create in CORE (recorded deviation).
  `origin_comment_ids` = `[sourceCommentId]` or `[]`
  (continuation-origin expansion OUT).
- Payload validation (hand-written, 422; `version==1`
  enforced literally; stored VERBATIM as validated JSON
  text with only the four named defaults applied so
  stored = returned): `suggest_tasks` — `tasks[1..50]`,
  unique `clientKey` 1–120, `title` 1–240, description
  ≤20000, `initialPlan` ≤200000, mutually exclusive
  assignees, priority enum, labels ≤20×≤48;
  `ask_user_questions` — legacy form ONLY, `questions
  [1..64]` unique ids 1–160, prompt 1–4000,
  `selectionMode single|multi`, `options[1..129]` unique
  ids per question, ≤1 freeText option per question
  (dual-representation `questionSet` form OUT; no full
  zod superRefine parity — quality-review binding and
  governance checks deferred, recorded);
  `request_confirmation` — prompt 1–1000, labels ≤80,
  `detailsMarkdown` ≤20000, `target` shape-validated only
  (`issue_document` needs valid key + guid revisionId;
  in-tx current-revision check OUT, 5.2 expiry covers
  staleness after writes), `toolAction`/`secretProposal`
  present → 422 server-owned (upstream parity);
  `request_checkbox_confirmation` — prompt 1–1000,
  `options[1..200]` unique ids, `defaultSelectedOptionIds`
  unique+subset, `minSelected` ≤ options, `maxSelected`
  null-or-range cross-checked against min/defaults.
- Idempotency (upstream parity): pre-check SELECT by
  `(company, issue, key)`; found + equivalent → return
  existing row (route still 201); found + different → 409.
  Equivalence = deep-equal on kind, canonical requested
  policy, addressees, continuationPolicy, sourceCommentId,
  sourceRunId, title, summary, creator ids, and payload
  (`serde_json::Value` equality). INSERT inside the tx;
  partial-unique violation → re-read + equivalence →
  existing or 409. No key → always insert. Idempotency is
  checked BEFORE the terminal-issue guard, so a replay of
  a pre-close create still returns its row.
- Create guards: terminal issue (`done`/`cancelled`) →
  409. Board → ok after load. Agent → same assignee/unassigned
  gate as documents (upstream `allowVisibleIssueWrite`
  is broader; CORE-lite deviation recorded). NO addressee
  wake, NO sibling supersede, NO chat/quality/governed
  side-effects in CORE.
- Wake OUT (decision `WAKE=OUT-CORE`): with no resolve
  endpoints, continuation wake is moot (nothing resolves);
  addressee-on-create wake needs invokability+attention
  gating that CORE deliberately omits. First resolve
  follow-up item is the minimal gate via the existing
  `enqueue_wakeup` (policy `wake_assignee` always,
  `wake_assignee_on_accept` only on accepted/answered;
  idempotency `interaction:{id}:{status}`) — priced there,
  not here.
- Expiry PARTIAL IN: (i) read-time presentation — a
  pending row on a terminal issue is presented as
  `status:"expired"` with a synthetic result (confirmation/
  checkbox: outcome form; ask: answers form) WITHOUT
  writing; (ii) stale-target flip — after a successful
  document PUT/restore, pending confirmation/checkbox rows
  whose `payload.target` names this key+issue with a
  superseded `revisionId` flip to `expired` with
  `result{version:1,outcome:"stale_target",…}`,
  `resolvedBy`=actor, `resolvedAt` set (single tx, ~50
  lines; no wake/telemetry). Background sweeper,
  supersede-on-user-comment, and sibling-supersede OUT
  (no sweeper infra; hooks belong to comment/resolve
  slices).

Extras summary (each OUT reason recorded above): locks
IN-LITE; `sourceTrust` column-only; reference sync OUT
(needs `issue_reference_mentions` + extraction; doc writes
must not depend on it); annotations OUT (own slice,
1472-line upstream service + tables + anchor remap; remap
hook deliberately absent from PUT/restore); resolve family
OUT (sequenced follow-ups per 5.2; full parity needs the
480-line resolver-audience evaluator CORE does not
half-build); governed `toolAction`/`secretProposal`
effects OUT (422 server-owned on create).

### 5.3 Heartbeat-context E — DEFERRED (blocker named)

Research proves the endpoint is code-size bounded:
~150-line handler + ~200 lines of store queries (ancestors,
both-direction relation summaries, comment cursor, wake
comment, current scheduled retry — all over tables that
exist), with every missing sub-read (`continuationSummary`
pre-S2, recovery actions, attachments, execution workspace,
attention) honestly null/empty/omitted. Size was never the
blocker. The one-lane bound fails on OWNERSHIP in the
four-lane map: bounded E needs (a) new `paperclip-db` ops
(Lane D, already carrying S2 migrations + the S3 swap +
S4/S5 ops), (b) domain projection edits — `Issue`
`workMode`/`originKind`/`originId` and `Project`
`targetDate` columns exist but are dropped by
`issue_from`/`project_from`, and `HeartbeatRun` retry
columns are unprojected — in `crates/paperclip-domain`,
which NO lane in the G/M/D/A map owns, and (c) the handler
in existing `routes_issues.rs` (upstream `{ref}` identifier
resolution via `load_issue_by_ref`), not a new S2 file Lane
M owns. Folding E into M would silently annex the domain
crate and a second editor's queue; folding it into D would
make D the critical path for three slices. Decision:
`HEARTBEAT_CONTEXT=DEFER`. No route, no MCP tool (`tools/
list` stays 37), no stub. Re-entry (all required): a lane
assignment covering `paperclip-domain` projections + the
`routes_issues.rs` handler (or an approved new-file split
reusing `load_issue_by_ref`), the deferred-field deviation
list from research accepted verbatim (blocker/review
attention omitted, `activeRecoveryAction:null`,
`attachments:[]`, `continuationSummary` from landed S2
documents, plan/document review contexts null,
`taskQuestionContext` empty-shape, workspace/channel null,
low-trust sanitize + relation-edge redaction explicitly
deferred), and store/route/MCP-stub tests per the research
matrix. See section 10.

### 5.4 Tests (Lane M)

In-module `routes_mcp4` tests (in-memory SQLite, loopback
board peer, Bearer agent key — the `routes_mcp3` pattern):
documents — create 201 rev-1 exact shape keys, get/list
ordering + `includeSystem` filter, update missing
`baseRevisionId` 409, stale `baseRevisionId` 409 with no
new revision, correct base 200 rev 2 + latest pointers,
create-with-`baseRevisionId` 409, keys (uppercase
normalized ok; bad chars/empty/65 chars 422), body
524289 chars 422, title/changeSummary caps 422, non-
`markdown` format 422, restore creates rev 3 with
Restored-from summary + 404 foreign revision + 409
already-latest, board lock/unlock + locked PUT/restore
409 + agent lock 403, cross-company 404 on every route,
non-assignee agent PUT 403 vs assignee/unassigned/Board
ok, spoofed author fields ignored, stale-target flip on
PUT. Interactions — create each kind 201 pending with
defaults (per-kind continuation, legacy policy
canonicalization), list order incl. synthetic-expired
presentation on terminal issues, idempotent replay returns
same id with no duplicate row, same key + different
payload/creator 409, terminal-issue create 409 but
replay-after-close returns existing, both-addressees 422,
self-addressee 422, foreign addressee/`sourceCommentId`/
`sourceRunId` 422, `toolAction` payload 422, per-kind
violations (dup clientKey/questionId/optionId, >50 tasks,
>64 questions, checkbox min>max, defaultSelected not
subset) 422, cross-company 404, non-assignee agent 403,
bad kind/continuationPolicy/missing payload 422.
`tests/mcp_stdio.rs`: `tools/list` exact-set flips
28→37; per-tool method/path/headers/body against the
`127.0.0.1:0` stub (PUT for upsert). No bound ports, no
real CLIs/APIs.

## 6. S3 Lane D store-op swap — YES (handlers stop running pool SQL)

Migrations 0008/0009 already landed and registered; their
handlers still run raw pool SQL (`routes_mcp3.rs` helpers:
`approvals_for_issue`, `issues_for_approval`, link INSERT
`ON CONFLICT DO NOTHING`, unlink DELETE, comment
SELECT/INSERT; `routes_environments.rs` helpers:
fetch/list/name-exists/local-exists/insert + inline PATCH
UPDATE/DELETE). Lane D (sole editor of
`crates/paperclip-db/src/lib.rs`) adds the eleven pinned
ops below and swaps both handler files onto them. No
migration. `Store::pool()` itself stays (heartbeat and
auth routes still use it — outside this swap).

### 6.1 Pinned ops (Lane D; signatures normative)

Returns use EXISTING domain types where they exist
(`get_issue`/`get_approval` return domain `Issue`/
`Approval`; the Phase 6 `ApprovalRow`/`IssueRow` names were
never created — coordinator naming resolved here in favor
of domain types). Two new row structs follow the
`PluginEntityRow` pattern. Naming deviation from Phase 6
section 5.1 is recorded, not silent:

```rust
pub async fn link_issue_approval(&self, issue_id: Uuid,
    approval_id: Uuid, company_id: Uuid,
    created_by_agent_id: Option<Uuid>,
    created_by_user_id: Option<String>) -> StoreResult<()>;
pub async fn unlink_issue_approval(&self, issue_id: Uuid,
    approval_id: Uuid) -> StoreResult<bool>;
pub async fn list_approvals_for_issue(&self, issue_id: Uuid)
    -> StoreResult<Vec<Approval>>;
pub async fn list_issues_for_approval(&self, approval_id: Uuid)
    -> StoreResult<Vec<Issue>>;
pub async fn list_approval_comments(&self, approval_id: Uuid)
    -> StoreResult<Vec<ApprovalCommentRow>>;
pub async fn add_approval_comment(&self, approval_id: Uuid,
    author_agent_id: Option<Uuid>,
    author_user_id: Option<String>, body: &str)
    -> StoreResult<ApprovalCommentRow>;
pub async fn create_environment(&self, name: &str,
    description: Option<&str>, driver: &str,
    config: &Value, env_vars: &Value, metadata: &Value)
    -> StoreResult<EnvironmentRow>;
pub async fn get_environment(&self, id: Uuid)
    -> StoreResult<Option<EnvironmentRow>>;
pub async fn list_environments(status: Option<&str>,
    driver: Option<&str>) -> StoreResult<Vec<EnvironmentRow>>;
pub async fn update_environment(&self, id: Uuid,
    description: Option<&str>, driver: Option<&str>,
    status: Option<&str>, config: Option<&Value>,
    env_vars: Option<&Value>, metadata: Option<&Value>)
    -> StoreResult<EnvironmentRow>;
pub async fn delete_environment(&self, id: Uuid)
    -> StoreResult<bool>;
```

Semantics: link runs in one tx — load both parents,
triple same-company (`issue.company_id ==
approval.company_id == company_id`) else `NotFound`
(handler 404, never 403, no row written);
`INSERT … ON CONFLICT (issue_id, approval_id) DO NOTHING`
(portable both engines; idempotent re-link succeeds).
Unlink returns `rows_affected > 0`; the handler maps both
true and false to `{ok:true}` (upstream shape). Lists JOIN
with the link row's `company_id` filter in SQL (replacing
the per-row `get_*` loops and their corrupted-row
exclusion), `created_at DESC` + id ASC tiebreak.
`add_approval_comment` mints id/timestamp in the store.
DEVIATION from Phase 6's pinned `Option<Uuid>`:
`author_user_id: Option<String>` — authorship is stored
TEXT including the local-board sentinel
(`routes_mcp3` `board_user_id()`), which a `Uuid` cannot
represent; the store signature follows the column, and the
handler passes the sentinel string through `authorship()`
unchanged. Environment ops: duplicate name → `Conflict`;
second `driver='local'` row (create, or patch-to-local
excluding self) → `Conflict` with the Phase 6 messages;
update is COALESCE keep-unchanged + `updated_at` bump;
delete-absent → `false`; get-absent → `None`; list orders
`created_at ASC, name ASC` with status/driver filters;
unparseable stored JSON → `StoreError::InvalidJson`
(replacing handler-side 500s). Error mapping already
exists (`NotFound`→404, `Conflict`→409 in `error.rs`);
handlers delete their `db_err`/conflict helpers.

Handler swaps (Lane D): `routes_mcp3.rs` deletes
`row_text`/`row_uuid`/`comment_from_row`/
`approvals_for_issue`/`issues_for_approval` and the five
pool queries; keeps `load_issue`/`load_approval` +
`require_company`, `authorship()`, body validation, and
best-effort activity AFTER store success (link may drop
its approval pre-load where store `NotFound` messaging
suffices). `routes_environments.rs` deletes its data
helpers and inline UPDATE/DELETE; keeps the validations
forced by pinned shapes (create `status != active` → 400,
patch with `name` present → 400), board/company gates, and
the 400/`{cid}` non-UUID path. Wire shapes, status codes,
and response bodies are byte-unchanged by the swap except
section 6.2.

### 6.2 Approval-link tightening (Lane D, same change)

Premise correction (normative): upstream is NOT board-only.
`assertCanManageIssueApprovalLinks` (`issues.ts:5305-5328`)
allows Board, OR an agent whose role is `ceo`, OR an agent
with `permissions.canCreateAgents`; everyone else 403
"No permission to link approvals" shape. Rust today allows
any same-company agent. Decision `APPROVAL_LINK_GATE=
UPSTREAM-PARITY` (option B): strict board-only (option A)
is rejected as stricter-than-upstream without a recorded
owner reason.

Small by construction (research-priced): one helper +
two call sites + three test edits, no migration, no CLI
change (MCP link/unlink tools surface the server 403 as a
tool error).

- Helper `require_can_manage_approval_links(actor,
  company_id)` in `routes_mcp3.rs`: Board → Ok. Agent →
  load the agent row (company already proven by the
  preceding `load_issue` + `require_company`; mismatch is
  defensively 404); allow iff role is `ceo` OR permissions
  JSON `canCreateAgents == true`; else
  `ApiError::forbidden("Missing permission to link
  approvals")`. None → existing 401 path.
- Insert AFTER `load_issue` and BEFORE body parse/DELETE
  in both link and unlink handlers (fetch-then-gate
  preserves cross-tenant 404 and writes no row/log on
  denial). Approval COMMENTS stay open to same-company
  agents (unchanged).
- Explicit non-goals: upstream's additional
  `assertAgentIssueMutationAllowed` (assignee) and
  status-only-run-context gates are NOT in this slice.
- Tests: the link round-trip test flips its first agent
  POST 201→403 (plain Engineer `key-a`), asserts the list
  is still empty, board POST stays 201; new
  plain-agent link+unlink-forbidden test (unlink denial
  leaves the board-created row intact, GET len 1, board
  unlink 200 `{ok:true}`); new ceo/canCreateAgents test
  (seeded privileged agent links 201, unlinks 200).

### 6.3 DB-half tests (Lane D)

New `crates/paperclip-db/tests/` cases over the public
Store API (in-memory SQLite): 0008 — link ok/idempotent/
cross-company `NotFound` + no row/missing-parent
`NotFound`, unlink true+false, list ordering +
cross-company-row exclusion, comment add/list order +
authorship (agent uuid vs user sentinel string), cascade
delete. 0009 — CRUD round-trip, COALESCE-unchanged +
`updated_at` bump, duplicate-name `Conflict`,
second-`local` `Conflict` on create and on patch-to-local
(own-local patch ok), delete-absent `false`, get-absent
`None`, list filters, seeded bad-JSON → `InvalidJson`.
Existing route halves (`routes_mcp3` in-module tests,
`tests/routes_environments.rs`) stay green; the
environments test's pool-DDL setup becomes redundant and
is removed in the same change. Postgres live proof of
`ON CONFLICT`/`COALESCE` ops is NOT run in lanes (SQLite
only per header constraints; recorded unresolved, section
10 — the BACKLOG 0006–0009 Postgres item stays deferred).

## 7. S4 Plugin bounded slice — per-company `config.get` YES; `http.fetch` NO

Exactly one bounded plugin slice (research recommendation):
the per-company `config.get` vertical on minimal invocation
context. It discharges the Phase 6 section 6.3 re-entry row
(`plugin_configs` + board write path + invocation context)
for `config.get` only. Everything else in Phase 6
section 6.3 stays error-envelope (section 7.3 order:
ctx threading is groundwork, not a claim of binding).

### 7.1 Invocation context (Lane A: `plugin_host.rs`, `plugin_worker.rs`)

`WorkerHostCallContext { plugin_id, company_id:
Option<Uuid>, delivery: Option<Sender> }` threaded as the
context param of `handle_request_with_delivery` (the
existing entry + Phase 6 delivery plumbing stay; plain
`handle_request` delegates with the instance context).

- Worker-initiated calls (the `plugin_worker` reader
  demux, the ONE production dispatch path): context
  company = `None`. A long-running singleton worker has
  NO trustworthy company source; the contract does not
  pretend otherwise.
- Host-API calls (`call_api` / plugin proxy path): context
  company comes from the server `Actor` (`company_scope`
  when present; memberships never yield a single company —
  a future company-prefixed route may supply it).
- Handler rule: when context company is `Some`, a params
  `companyId` must EQUAL it else `UNKNOWN_ERROR`; when
  `None`, params `companyId` stays self-asserted (recorded
  debt, unchanged — `events.emit` today, `entities.*`
  below). Honest boundary, stated in code docs: context
  threading binds only host-API calls. Full upstream parity
  needs spawn-per-company workers or a host-configured
  per-plugin company binding, which breaks the singleton
  Session model and is NOT bounded here (section 10).

### 7.2 Per-company `config.get` vertical (Lane D ops; Lane A handlers)

Lane D (pinned, sole-editor): migration
`0013_plugin_configs.sql` after 0012 —
`plugin_configs(plugin_id TEXT, company_id TEXT,
config_json TEXT NOT NULL, created_at TEXT NOT NULL,
updated_at TEXT NOT NULL, PRIMARY KEY (plugin_id,
company_id))` (company FK cascade) — plus ops
`get_plugin_config(&self, plugin_id: &str, company_id:
Uuid) -> StoreResult<Option<Value>>` and
`set_plugin_config(&self, plugin_id: &str, company_id:
Uuid, config: &Value) -> StoreResult<()>` (upsert +
`updated_at` bump, 0006/0007 pattern).

Lane A: `config.get` keys off CONTEXT ONLY, never params:
context company `Some` → per-company row, falling back to
today's global seeded clone when no row exists; context
`None` → global clone (byte-unchanged today-behavior;
worker-initiated per-company reads by params `companyId`
are REFUSED to fall through to params — they read global,
recorded). `initialize` config stays global (no company
exists at spawn). Board write/read path rides the existing
`routes_plugins.rs` board gate (`actor.require_board()` +
`require_company(cid)`; `routes_plugins.rs` additive edit
only, Lane A): `PUT /api/plugins/{id}/config` with
`{companyId, config}` (manifest must be
discovered/registered; credential-header stripping
unchanged). No `lib.rs` edit (route already registered;
INT adds `ROUTE_CATALOG` row only if the catalog covers
plugin routes — additive if so).

Tests (Lane A + D): DB round-trip get/set/upsert/fallback-
absent; host cases — context-company row returned,
global fallback when absent, params-spoof with `Some`
context → `UNKNOWN_ERROR`, `None` context → global
(unchanged-behavior pin), cross-company board write 404,
agent write 403. Existing `config.get` seeded-value pins
stay green for the `None` path.

### 7.3 Explicitly NOT in S4

- `http.fetch`: stays `METHOD_NOT_IMPLEMENTED` (-32004)
  behind the `http.outbound` capability gate, design-only
  exactly as Phase 6 section 6.2 (fetcher seam
  `Option<Arc<dyn PluginHttpFetcher>>`, SSRF guard reuse,
  owner decisions pending: deny-private vs allowlist,
  redirects, body cap, proxy handling, worker egress).
  Asserted by test WITH the capability held (mirrors the
  Phase 6 section 6.4 pin) — never assumed.
- `entities.*` capability/scope gating: STAYS ungated
  (upstream parity confirmed: no cap check today).
  Gating alone fixes nothing while `companyId` remains
  params-asserted, and breaks stored plugins lacking a new
  cap; gate+bind lands as ONE later slice with a migration
  test (Phase 6 section 10 conjunctive criterion stands).
- `secrets.resolve`, `db.*`, tools/jobs/webhooks, lifecycle
  pair, core-domain event publication, npm install +
  `manifest.js`: error envelopes stay (Phase 6 section 6.3
  criteria continue; section 10).

## 8. S5 API parity slice — workspace preferences YES (the only one)

Exactly one API-parity vertical slice (research pick):
workspace preferences. It is the only candidate group
completable without prerequisite subsystems — its value is
admittedly low (a personal UI toggle, Phase 6 section 7.5),
and that is precisely why it is safe: no hollow core, no
fidelity-partial subset. Everything else in the BACKLOG
API groups stays deferred (8.3, section 10). Migration
numbering note: research priced this slice as `0010`;
numbering is renumbered here to `0012` because 0010/0011
are taken by S2 (documents/interactions) — D registers all
four in order.

### 8.1 Migration and store (Lane D)

`0012_user_workspace_preferences.sql` (portable 0009 style;
instance-wide per-user row — upstream has NO company scope
on the row, `companyId` is audit context only):

```sql
CREATE TABLE IF NOT EXISTS user_workspace_preferences (
  id TEXT PRIMARY KEY,
  user_id TEXT NOT NULL UNIQUE,
  coordinator_workspace_enabled INTEGER NOT NULL DEFAULT 1,
  classic_workspace_enabled INTEGER NOT NULL DEFAULT 0,
  time_zone TEXT NULL,
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
```

Store ops (Lane D, pinned):
`get_workspace_preference(user_id) -> Option<row>` and
`set_workspace_preference(user_id, coordinator:
Option<bool>, time_zone: Option<String>)` (upsert,
supplied-fields-only, `classic = !coordinator` mirrored in
the store, `updated_at` bump). The local-implicit board
actor's `user_id` is the nil-UUID singleton
(`auth.rs` today) — pinned as the one local row, documented.
GET NEVER creates a row (absent → defaults
`{coordinatorWorkspaceEnabled:true, timeZone:null,
updatedAt:null}` at the route layer).

### 8.2 Routes (Lane A; INT wiring)

New file `crates/paperclip-server/src/routes_workspace_preferences.rs`:
`GET /api/workspace-preferences/me` and
`PUT /api/companies/{cid}/workspace-preferences/me`
(Rust `/api` prefix per server pattern; INT adds `pub mod`,
`app()` merge, 2 `ROUTE_CATALOG` rows). Response
`{userId, coordinatorWorkspaceEnabled, timeZone,
updatedAt}`; `Cache-Control: private, no-store` on both.

Auth/validation (pinned): `require_board` first (agent
403, anon 401). PUT then: company exists else 404;
scoped-key company mismatch 404 (`require_company`
semantics); access = local-implicit OR instance-admin OR
an ACTIVE `company_memberships.status='active'` row for
the user (re-checked in the store — `Actor.memberships`
carries no status) else 403 (deliberate: a board user
enumerating own memberships leaks nothing beyond own
access; the 403-vs-404 split is recorded). Read-only board
key PUT is refused at extraction (existing). Body strict:
unknown fields → 400 (Rust `ApiError::Validation` is 422
elsewhere; upstream is 400 here — recorder: this slice
uses 400 validation to match upstream route shape, via the
existing validation error path with its status; if the
shared path cannot emit 400 without widening `ApiError`,
record 422 as the deviation in lane evidence — never widen
the error type for one route); neither field → 400-class;
`coordinatorWorkspaceEnabled` must be bool; `timeZone`
string 1..64 chars, pattern-validated ONLY
(`Area[/Area[_Area]]` + `[A-Za-z0-9_+-/]`, `UTC` allowed)
as a zero-dependency fidelity-partial — the server stores
and displays the zone, never computes with it; stricter
IANA validation needs a live-verified crates.io check
first (section 2 gate). Audit: `log_activity`
action=workspace_preferences.updated, entity=user_preference/
userId, `companyId`=path company (audit context only);
audit-write failure after upsert commit logs warn and
still returns the preference (upstream publish semantics).

### 8.3 Runner-up groups (rejected/deferred with reasons)

Search DEFER (needs documents/work-products/assets tables
plus the 1186-line service + extract + rate limiter; an
issues-only subset misreports scopes/typeCounts/facets —
S2 documents landing does not discharge it). Decisions
core DEFER (802-line service: signing, effect execution,
continuations, expiry/recovery; CRUD-only would be hollow
at `decide()`). All other BACKLOG groups (teams/skills
catalogs, import/export, responsibilities, cases,
connections, artifacts, chat, execution workspaces) are
larger and stay in section 10. No stubs for any of them.

### 8.4 Tests (Lanes D+A)

DB (in-memory SQLite): round-trip create/get/update-partial
both directions, classic inverse, unique user, absent →
service-layer defaults. Routes (`oneshot`, port-0 only):
GET default (no row created), PUT round-trip, agent 403,
anon 401, unknown company 404, non-member 403,
inactive-member 403, admin bypass, local-implicit singleton
reuse, scoped-key wrong-company 404, validation matrix
(empty/unknown-field/bad-chars/>64/wrong-type),
`Cache-Control` asserted, activity row asserted.

## 9. Runner NO-GO reaffirmed; cross-lane constraints

### 9.1 Paperclip runner / PRP — NO (reaffirmed)

No `paperclip_runner` arm, catalog entry, or tool ships.
Phase 5 section 8 and Phase 6 section 8 stand verbatim:
upstream `execute()` is a coordinator-required error; PRP
is a coordinator↔runnerd mega-slice (control plane +
ticket/`connectUrl` + `runnerd` binary), not an adapter
registration. The name stays only in
`BUILT_IN_ADAPTER_TYPES` (`crates/paperclip-domain/src/
lib.rs`). The registry `ProcessAdapter` fallback for
`paperclip_runner` is unchanged fallback behavior — never
present it as a runner, never add a catalog arm to
"complete" it. Re-entry criteria (all required, dedicated
follow-up contract): (a) coordinator decision incl.
ticket issuance/`connectUrl` lifecycle; (b) fake-WS spike
on `127.0.0.1:0` proving handshake/version/`protocol/
fixtures`; (c) per-provider fake-transport mapping scoped
to the spike.

### 9.2 Cross-lane constraints (all lanes)

- No trait change: `Adapter`, `ExecCtx`, `ExecResult`,
  `AdapterEvent` keep Phase 3–6 shapes. Upstream-only
  fields collapse into existing envelopes/`Meta`/`Usage`
  JSON; no lane invents a parallel channel.
- Tenant/actor: server-derived `Actor` + `require_company`
  is sole authority on every new route (fetch-then-require;
  cross-tenant 404 never 403). MCP/body-supplied
  `companyId`/`agentId`/`userId`/assignee/author fields
  are never trusted (server re-derives; S2 `sourceRunId`
  is validated against the store, never trusted as
  attribution proof — see 5.2).
- Permission/bypass gates default OFF and DENY. Grok ACP
  permission requests always denied (4.3); plugin
  capabilities follow the manifest gate exactly (7);
  documents/interactions write gates are CORE-lite and
  recorded as deviations, never silently weaker than
  specified. Operator `args`/`extraArgs` remain trusted
  agent-config (Phase 6 section 9 rule stands). Child env:
  minted run token after config env; `LD_*`/`DYLD_*`/
  `PAPERCLIP_RUN_TOKEN`/`PAPERCLIP_RUN_ID` stripped from
  agent config; never inject the long-lived
  `PAPERCLIP_API_KEY` into child env.
- Secret hygiene: prompt values scrubbed (Phase 6);
  document bodies stored verbatim BY DECISION (5.2) and
  never copied into activity/logs; plugin state/config,
  preference rows, and environment values never appear in
  logs/tails/envelopes/catalog descriptors. Worker spawn
  stays `env_clear` + PATH + `PAPERCLIP_PLUGIN_ID`,
  argv-direct, no shell.
- No fake success: every deferred item (sections 5.2
  extras, 5.3, 7.3, 10) is absent — no arm, route, catalog
  entry, tool, or `ok:true` envelope. Spike/check failures
  ship nothing (4.3/4.4).
- Serialization per section 3: only Lane D edits
  `paperclip-db/src/lib.rs`; only INT edits server
  `lib.rs`, adapters `lib.rs`, `routes_adapters.rs`;
  registration wiring belongs to INT. Additive edits only
  on shared files (`routes_plugins.rs` S4 route is Lane
  A's additive-only exception, section 7.2).
- Test hygiene per header: `CARGO_HOME=/tmp/pl-cargo-home`;
  `127.0.0.1:0` stubs, temp-dir fake executables (incl.
  fake `grok`/fake ACP agent/fake NDJSON workers),
  in-memory/temp SQLite only; nothing binds 3100/10000; no
  real vendor CLI (incl. no real `grok agent stdio`, no
  grok prompt/agent runs), gateway, plugin worker (node),
  or model/cloud API invoked by tests.
- Disk gate: 99% full at base (12G avail). On `lld`
  disk-full errors delete ONLY `target/debug/incremental`
  and retry. Never `git add -A` (untracked tooling files
  would stage); stage by explicit path only.

## 10. Deferred slices and re-entry criteria (never registered)

| Item | Status this phase | Re-entry criteria (all required) |
|---|---|---|
| MCP heartbeat-context E ×1 | Deferred (5.3); not in `tools/list` (37) | Lane covering `paperclip-domain` projections + handler file; deferred-field list accepted; store/route/stub tests |
| MCP skills F ×1, workspace-runtime G ×3, connection-intents H ×2 | Deferred; not registered | F: skills catalog contract (ingest/reconcile/storage — empty-list stub rejected as silently divergent). G: E + execution-workspace supervisor subsystem. H: runtime-tools host slice issuing per-run credentials into heartbeat env |
| Interaction resolve family (accept/reject/respond/verdicts/withdraw/skip/cancel/dismiss/resolve-from-comment) + resolver-audience evaluator + wake | Deferred; create/list CORE only (5.2) | Resolve contract sequencing respond → confirmation/checkbox → suggest-accept (via existing issue-create path) → board ops; wake gate priced there; CAS terminal transitions per `decide_approval` precedent |
| `Actor::Agent.run_id` extension (`auth.rs`) | Deferred; CORE uses body `sourceRunId` validation | Scoped auth contract (wide match-site blast radius); then upstream run-attribution + status-only-run-context parity for documents/interactions |
| Documents: agent lock-redirect, document DELETE, annotations, reference sync, full `sourceTrust` (+ quarantined redaction), background expiry sweeper/supersede | Deferred (5.2); columns/logic IN-LITE only where stated | Per-item specs: trust-policy spec for `sourceTrust`; annotations service+tables contract; reference-mention table+extraction spec; sweeper infra decision. GET-revisions unbounded-bodies risk revisited if sizes bite |
| Grok ACP beyond spike (warm handles, skills/env prep, remote/sandbox, fs/terminal caps, MCP injection, `_meta.usage` consumption, agent-level flag placement) | Deferred; deny-all-if-enabled else loud reject (4.3) | Per-item contract + fake-harness cases; any approval path needs its own gate contract (default DENY); `_meta` needs close-out capture evidence first |
| Grok listed-id allowlist / `grok-build` runtime verdict | Deferred (4.1); verbatim-pass retained | Section 4.4 capture evidence (argv rejection or acceptance) + follow-up contract; never a lane prompt run |
| Plugin `http.fetch` | Design only (7.3, Phase 6 6.2); -32004 asserted | Owner SSRF-seam decision (deny-private vs allowlist, redirects, cap, proxy, egress) + fetcher seam + DNS-pin/allowlist tests |
| Plugin worker-initiated company binding (spawn-per-company / host-configured binding), `entities.*` gate+bind, `secrets.resolve`, `db.*`, tools/jobs/webhooks, lifecycle pair + core-domain publication, npm install + `manifest.js` | Deferred; error envelopes / `None`-context debt (7) | Binding model decision breaking the singleton Session knowingly; gate+bind as one slice with migration test; per-row Phase 5 6.5/Phase 6 6.3 criteria continue |
| Environments hardening (restricted-view redaction, instance-admin writes beyond board gate, enums, rename, blast-radius DELETE gating, single-local TOCTOU) + execution lanes (probe, secret-refs/binding sync, leases, capabilities, images/sessions) | Deferred; S3 swap only this phase | Driver-probe semantics contract; store-op race proof for single-local under concurrency; per-lane specs like Phase 6 section 7 |
| API parity groups: teams/skills catalogs, company import/export, decisions/responsibilities/cases, connections, artifacts, chat, execution workspaces, search | Out of Phase 7 scope; S5 ships preferences only (8.3) | Server-first slice per group (store+route+catalog+tests); search needs work-products/assets tables + service port; decisions need signing/effects subsystem contract |
| UI parity groups (BACKLOG Phase 7 line) | Deferred entirely this phase | UI contracts per group; no UI file is owned by G/M/D/A here |
| Postgres live proof (0006–0013 incl. `ON CONFLICT`/`COALESCE` ops) | Deferred; SQLite-only lane proof | Owner-authorized real Postgres run explicitly scoped (never an existing DB without consent); dual-dialect CI decision (BACKLOG Phase 1.5 decision item) |
| Cursor Cloud live-API proof; ACP real-CLI interoperability beyond grok close-out check | Deferred | Explicitly scoped real-CLI smoke outside fake-exe harness (owner-authorized), never in lane tests |
| Runner/PRP (9.1) | NO-GO reaffirmed | Section 9.1 criteria (a)–(c) |
| Real JS plugin workers (node fork) | Deferred | Interpreter decision + real-node smoke explicitly scoped |

## 11. Acceptance checklist

Gates (coordinator runs close-out gates; lanes run their
slice suites continuously and report slice evidence — lanes
do NOT run smokes, the grok consented checks, bump
`VERSION`, or commit):

```bash
export CARGO_HOME=/tmp/pl-cargo-home
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo audit
# both live smokes (coordinator only, at close-out)
# grok consented checks (coordinator only, at close-out,
# section 4.4 — only with explicit owner consent)
```

- [ ] Section 0 tokens honored exactly once each; spike
      clause honored (4.3 fake-harness all-or-nothing; on
      failure: no spawn arm, config fields, catalog flip,
      or wiring; on 4.4 decline/failure: STOP recorded, no
      live claim, ACP stays NO-GO).
- [ ] S1: `grok-build` no longer described as
      listed/selectable anywhere (grep-clean in grok.rs
      comment/test); verbatim-pass assertion value
      unchanged; parser behavior unchanged; cursor
      byte-identical, all cursor tests unmodified-green;
      `supportsAcp` true for the four Phase 5 vendors
      (+ `grok_local` iff 4.3 passes AND 4.4(B) passes);
      no `engine` in any descriptor.
- [ ] S2: `tools/list` = exactly 37 names; 9 new tools
      forward per section 5 table against the stub;
      migrations 0010/0011 apply on fresh + 0009 DBs;
      document revision conflicts 409 with no new revision;
      locked writes 409; interaction idempotent replay +
      409-on-different; synthetic-expired presentation +
      stale-target flip proven; cross-tenant 404s with no
      row written; wake absent (no wakeup row on create/
      list); heartbeat-context absent (no route, no tool).
- [ ] S3: eleven pinned ops proven DB-half (in-memory
      SQLite) + route halves green; both handler files free
      of pool-SQL helpers for 0008/0009; approval-link gate:
      plain agent 403 link+unlink with no row change,
      `ceo`/`canCreateAgents` agent 201/200, board
      unchanged, comments unchanged for agents.
- [ ] S4: context-company `config.get` proven (row +
      global fallback + params-spoof `UNKNOWN_ERROR` +
      `None`-context global pin); migration 0013 applies
      on fresh + 0012 DBs; `http.fetch` still
      `METHOD_NOT_IMPLEMENTED` -32004 WITH capability held
      (asserted); `entities.*` still ungated; every other
      7.3 row still an error envelope, never success.
- [ ] S5: migration 0012 applies on fresh + 0011 DBs;
      GET-default (no row created) + PUT round-trip proven;
      auth matrix (agent 403/anon 401/unknown 404/
      non-member+inactive 403/scoped-key 404) green;
      `Cache-Control` asserted; search/decisions absent
      (no route/table/stub).
- [ ] Runner: no arm, no catalog entry, fallback unchanged
      and never presented as a runner; `paperclip_runner`
      still only a built-in name.
- [ ] No trait/`ExecCtx`/`ExecResult`/`AdapterEvent`
      change; zero new dependencies; gates default
      OFF/DENY; `cargo fmt --check`, workspace tests,
      clippy `-D warnings`, `cargo audit` clean under
      `CARGO_HOME=/tmp/pl-cargo-home`; both live smokes
      PASS (coordinator-run at close-out); grok consented
      checks run-or-declined-and-recorded per 4.4 STOP
      (coordinator-run at close-out, never by lanes).
- [ ] Every section 10 item absent with re-entry criteria
      intact; BACKLOG Phase 7 line narrowed only as named
      in sections 4–8 (coordinator updates it at close-out,
      lanes do not).
