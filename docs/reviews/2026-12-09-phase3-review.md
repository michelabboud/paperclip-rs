# Phase 3 review — workflow run and coordinator close-out

Workflow (15 agents): 4 research lanes, architect contract
(`docs/plans/2026-12-09-phase3-contract.md`), parallel Cursor/Grok
and Kimi/Pi lanes, Hermes gateway lane, catalog lane, WebSocket
lane, integration lane, security + correctness reviews, 2 gap-fix
lanes. MCP was scoped out by the architect (`MCP_IMPLEMENT=NO`:
rmcp latest-stable unverified, upstream MCP is stdio-only) — no MCP
stub was shipped. Deferred adapters (openclaw_gateway,
hermes_local, acpx_local, ACP lanes, paperclip_runner,
cursor_cloud) are intentionally NOT registered; built-in types keep
the generic ProcessAdapter fallback, pinned by test.

## Security review — dispositions

- WS connections never revalidated the actor — **fixed in-workflow**
  (gap-fix lane): per-tick revalidation against the store (key hash,
  agent gate, board-key scope, session memberships, run-token row),
  fail-closed, with catch-proof tests.
- IPv4-mapped IPv6 SSRF evasion in both guard twins — **fixed
  in-workflow** (gap-fix lane), including bracketed-host parsing.
- Resolved-address loop skipped the blocked check when
  `allowPrivate=true`, so a hostname resolving to a cloud-metadata
  address passed — **fixed by coordinator** in both twins:
  metadata refusal is now unconditional for resolved addresses too.
- `?token=` WS credentials reached DEBUG logs via the default
  TraceLayer span — **fixed by coordinator**: the request span now
  logs the path only (no query) for live-events handshakes.

## Correctness review — dispositions

- WS activity used an in-memory DESC-200 window — **partially fixed
  by coordinator**: after the initial snapshot, ticks page forward
  with a new store `list_activity_since` cursor, so post-connect
  bursts cannot skip rows. Residual (accepted, in BACKLOG):
  pre-connect backlog beyond the newest-200 snapshot window, and
  `activity.logged` still carries `runId: null` because the
  activity list projection has no run_id/details.
- Catalog descriptors duplicated between server literals and dead
  vendor `config_fields()` copies — **fixed by coordinator**: the
  vendor copies (kimi/pi/hermes) and their pin tests were removed;
  `routes_adapters.rs` is now the single source. The contract's
  adapters-crate assembly remains a future refactor.

## Verification

- 393 workspace tests green, clippy `-D warnings` clean,
  `cargo audit` clean (337 deps; tungstenite added via axum `ws`
  in the server crate only).
- Both live TCP smokes PASS (anonymous Phase 1 flow and
  authenticated Phase 1.5 flow).
- No real vendor CLI, model API, or existing database was touched;
  tests use fake executables, 127.0.0.1:0 stub servers, in-memory
  SQLite, and port-0/oneshot HTTP.
