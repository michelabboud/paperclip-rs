# Phase 5 review — workflow run and coordinator close-out

Workflow (15 agents): 6 research lanes, architect contract
(`docs/plans/2026-12-09-phase5-contract.md`), parallel
MCP-tranche-2 / ACP-core / plugin-completion / cursor_cloud lanes,
integration lane, security + correctness reviews, 2 gap-fix lanes,
and a final integration re-check. Zero new dependencies (ACP and
Cursor Cloud are hand-rolled over serde_json/reqwest already in
the tree).

## Delivered

- **MCP tranche 2**: 7 tools (`paperclipInboxLite`,
  `paperclipCreateApproval`, `paperclipApprovalDecision`,
  `paperclipCheckout`, `paperclipRelease`, `paperclipAddComment`,
  `paperclipUpdateIssue`) — 21 tools total. Additive
  `Client::patch_json`; no server edits (all target routes
  pre-existed). Checkout resolves the acting agent explicit →
  `PAPERCLIP_AGENT_ID` → error without a request; approval
  decision maps the upstream 4-way shape exactly.
- **ACP engine** (`acp_engine.rs`): hand-rolled JSON-RPC stdio
  client for claude/codex/gemini/kimi (`engine=acp`).
  `session/request_permission` is always answered `cancelled`
  (never approved — no config path can approve), other server
  requests get `-32601`, `mcpServers=[]` on session/new|load,
  provisional + terminal usage events, `session/cancel` → grace
  → process-group kill settlement, handshake timeout settles as
  error with the child killed. `engine=acp` on grok/cursor is a
  loud Config error (silent-ignore ended). Proven against a fake
  ACP agent only — real-CLI interoperability is unproven by
  design (tests may not call real vendor CLIs).
- **cursor_cloud**: runner-driver HTTP API (`POST /v1/agents`,
  runs, SSE stream, cancel; Bearer `CURSOR_API_KEY` with env
  fallback), SSRF-pinned base URL, API key scrubbed from every
  event/error, `ctx.env` never forwarded, costUsd stays null.
  Proven against a 127.0.0.1:0 stub only.
- **Plugin completion**: migrations 0006 (plugin_state) and 0007
  (plugin_entities) with portable NULL-distinct coalesce keys;
  `state.get/set/delete` capability gates
  (`plugin.state.read`/`plugin.state.write`), entities ungated
  per upstream, plugin_id always bound from the spawn session.
  UI serving at `GET /_plugins/{id}/ui/{*path}`: board-gated,
  canonical containment, ETag/304. Discovery widened to
  `node_modules` (name-filtered, discovery only — no npm exec).
- **paperclip_runner: NO-GO reaffirmed** — coordinator/PRP-only,
  nothing registered there.

## Security review — dispositions

Two BLOCKERs, both fixed by gap-fix lanes with regression tests
(mutation-counterfactual proven for the second):

- Gemini `--version` probe spawned the ancestor `.bin/gemini`
  with the inherited server env. Now `env_clear()` + PATH-only
  passthrough; regression test plants a secret env var and
  asserts the probe never sees it.
- Plugin `worker_path = root.join(entrypoints.worker)` had no
  containment (`../`, absolute, and symlink escapes executed
  outside the package root on board start). Now canonicalized
  and required inside the package root else skipped, mirroring
  `ui_dir`. Counterfactual: restoring the old join fails the new
  test (evil workers listed); the fix passes it.

Correctness review found no blockers: bypass gates default
OFF/DENY everywhere (ACP permission always cancelled), deferred
surface stays unregistered with error envelopes, tests bind
127.0.0.1:0 only.

## Coordinator verification

- `cargo fmt --all --check` clean.
- `cargo test --workspace`: 503 passed, 0 failed.
- `cargo clippy --workspace --all-targets -- -D warnings` clean
  (coordinator fixed 6 lane lints: collapsible if, redundant
  closure, while-let loop, needless borrows in the new ACP test,
  single-element loop in vendor tests, too-many-args on
  `stream_run` bundled into `StreamParams`, mcp agent-resolve
  iterator flatten, `unwrap_or_else` → `unwrap_or`).
- `cargo audit`: 0 vulnerabilities over 371 crates; 1 allowed
  warning (unmaintained `chrono` via rmcp, RUSTSEC-2026-0543).
- Live smokes PASS: `/tmp/pc-smoke.py` (core flow) and
  `/tmp/pc-smoke15.py` (auth flow) against the built server.
- One host incident mid-run: disk hit 100% (lld bus-error);
  only the regenerable `target/debug/incremental` (~20G) was
  cleared, then the suite went green.

## Residuals (BACKLOG Phase 6)

ACP and Cursor Cloud interoperability are fake/stub-proven only,
never against real CLIs/APIs. Plugin `http.fetch` is deferred
pending an owner decision on a production-safe SSRF test seam;
events/db/secrets/tools/jobs/webhooks, per-company `config.get`,
npm install and manifest.js import stay deferred. MCP tranche 3
(~23 tools) needs server slices that do not exist yet. UI parity
groups and the paperclip_runner PRP mega-slice remain open.
