# Phase 4 review — workflow run and coordinator close-out

Workflow (15 agents): 5 research lanes, architect contract
(`docs/plans/2026-12-09-phase4-contract.md`), parallel
Hermes-local/MCP lanes, OpenClaw lane, plugin-host lane,
integration lane, security + correctness reviews, 2 gap-fix
lanes. Deps were live-verified on crates.io before pinning:
rmcp 3.12.1 (CLI), tokio-tungstenite 0.30.0 + ed25519-dalek 3.0.0
(adapters), nix 0.32.0 (server).

## Delivered

- **MCP**: `paperclipai mcp` stdio server (rmcp), 14 tranche-1
  tools forwarding to the REST API as the configured actor.
  Remaining upstream tools are deferred (see BACKLOG).
- **Plugin host** (bounded slice): discovery off unless
  `PAPERCLIP_PLUGIN_DIR` is set; argv-only spawn with env_clear,
  NDJSON JSON-RPC lifecycle (initialize 15s, drain 10s → SIGTERM
  5s → SIGKILL, crash backoff 1s·2^n cap 300s, max 10 crashes per
  10 min), board-gated routes, `config.get`/`log` host handlers,
  `state.get` capability-denied without `plugin.state.read`.
  npm discovery, UI serving, DB-backed state, and other
  capabilities are deferred per contract section 12.
- **hermes_local** CLI adapter (`--yolo` gated off by default,
  denylisted when closed) and **acpx_local** parity tombstone
  (always the upstream retired error, spawns nothing, excluded
  from the catalog).
- **openclaw_gateway** WS adapter: protocol-4 connect, Ed25519
  device signature (PKCS8 PEM, XOR-enforced vs
  `disableDeviceAuth`), SSRF-guarded ws/wss URL gate, stub-verified
  on loopback with independent signature verification.
- **ACP engine lanes: NO-GO** per contract — the wire lives in the
  external acpx runtime with no verified Rust dependency. No ACP
  surface was registered. cursor_cloud (SDK-only) and
  paperclip_runner (coordinator-only) remain NO-GO with re-entry
  criteria in the contract.

## Security review — dispositions

Both blockers were fixed by the workflow's gap-fix lanes with
mutation-proven regression tests:

- Plugin API proxy forwarded board `Authorization`/session cookie
  to workers. Now stripped at both layers (route + worker
  `call_api`), case-insensitive, incl. `proxy-authorization`;
  benign headers preserved. Upstream parity: `sanitizePluginRequestHeaders`.
- Hermes `-q` prompt value was never collected for redaction.
  Exact `-q`/`-q=` argv values are now secret-carrying in
  `secrets_from_args` (boolean `-Q` excluded); covered sinks are
  stdout holdback/Log, tails, and `ExecResult.error`.

Residuals accepted and recorded in BACKLOG: `engine=acp` on
claude/codex is silently ignored (normal CLI runs; kimi rejects
loudly); `OpenClawConfig` derives `Debug` including the PEM but
has no log sites; MCP `--api-key` CLI flag is `/proc`-visible
(documented, env preferred); audit shows one unmaintained-dependency
warning (`chrono` via the rmcp tree) and zero vulnerabilities.

## Verification

- 459 workspace tests green (393 → 459), clippy `-D warnings`
  clean, `cargo audit` exit 0 over 371 deps (1 unmaintained
  warning, no vulnerabilities).
- Both live TCP smokes PASS (anonymous Phase 1, authenticated
  Phase 1.5).
- No real vendor CLI, gateway, or model API was contacted; no
  existing database was touched (in-memory/temp SQLite, port-0
  and loopback stubs only).
