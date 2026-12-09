# Progress

- 2026-12-09 — Research complete: 8 parallel lanes over upstream
  (`d3d3628`, v0.3.1) covering API (~1,222 routes), schema (354 tables),
  adapters/heartbeat, UI (89 pages), CLI, security/governance, plugins/MCP,
  config/deployment. Workflow diagram written (docs/workflow-diagram.md).
- 2026-12-09 — Design chosen: axum/tokio/sqlx stack at latest stable
  (live-verified), Postgres prod + embedded SQLite dev, React SPA kept,
  process/http adapters first. Vetting report + ADR 0001 written.
- 2026-12-09 — `paperclip-domain` crate real: upstream status vocabularies,
  entities, checkout/budget invariants.
- 2026-12-09 — Design review (2 reviewers + schema): blockers fixed
  (RFC3339 wire format, spent-cents conversion, checkout predicate,
  CSRF/host/shutdown rulings). See docs/reviews/2026-12-09-design-review.md.
- 2026-12-09 — Phase 1 built: paperclip-db (24-table portable schema,
  atomic checkout), paperclip-adapters (process/http), paperclip-server
  (core /api routes, heartbeat dispatcher, routines ticker, static UI),
  paperclip-cli (run/onboard/doctor/env + core verbs). 105 workspace
  tests green, clippy clean, cargo audit 1 allowed warning (transitive
  chrono via cron crate), live TCP smoke PASS (company→issue PAP-1→wake→
  succeeded run). Final security+correctness reviews ran; all Highs fixed
  (see docs/reviews/2026-12-09-phase1-review.md). 130 tests green.
- Ports: troll claims PORT_SERVER=3100, PORT_UI=10000. Databases: never
  an existing PG/Redis without owner consent (embedded SQLite default).
- 2026-12-09 — Phase 1.5 built: migrations 0002–0004 (users/sessions/
  board claims, secrets, run tokens) + store ops; browser-session and
  board-key auth in the actor extractor with run-JWT branch (run-row
  binding, constant-time hash compare, `X-Paperclip-Run-Id` check);
  auth routes (sign-up/sign-in/sign-out/get-session/profile/board-claim)
  with per-IP rate limiting and first-admin claim; hand-rolled HS256
  run tokens minted in heartbeat, injected as `PAPERCLIP_RUN_TOKEN`
  after config env, hash stored per run; `local_encrypted` secret
  provider (HKDF-SHA256 + AES-256-GCM) and secrets routes
  (CRUD/resolve, reveal board-only, audited); domain redaction walker
  applied to audit/activity writes. 173 workspace tests green, clippy
  `-D warnings` clean, `cargo audit` clean (319 deps), live TCP smokes
  PASS (anonymous Phase 1 flow + authenticated sign-up → secret →
  wake → run-token API access → tamper rejected). Review pending at
  commit time; see docs/reviews/ for the Phase 1.5 review file.
- 2026-12-09 — Phase 1.5 reviews (security + correctness) against
  `9309ebe`: crypto paths sound; authorization defects found (open
  sign-up = board for every registrant, strict mode not gating
  resolve, board-claim redemption race, email/first-admin Postgres
  races, migration atomicity). All Critical/High fixed same day
  (membership-enforced board actors, claim CAS + attempt caps,
  unique indexes, strict resolve + audit, AAD-bound secrets,
  read-only board-key enforcement, config validation), residuals
  documented in docs/reviews/2026-12-09-phase15-review.md. 197
  workspace tests green, clippy/audit clean, both live smokes PASS.
- 2026-12-09 — Phase 2 built via Workflow fan-out (4 research lanes,
  architect contract, shared core, Claude/Codex and Gemini/OpenCode
  lanes, integration tests, security+correctness reviews): typed
  vendor CLI adapters for claude_local/codex_local/gemini_local/
  opencode_local on a shared argv-only runner (env_clear, redaction
  hold-back, process-group timeout/cancel, descendant sweep incl.
  setsid grandchildren), streamed-output parsers with session/usage/
  cost mapping, bypass gates default OFF. Coordinator fixed the
  security review's remaining blockers before commit: Gemini
  cross-list --approval-mode yolo denylist evasion, Codex
  danger-full-access sandbox requiring the gate, OpenCode runtime
  config symlink refusal, --prompt value redaction. Contract:
  docs/plans/2026-12-09-phase2-vendor-adapter-contract.md. 298
  workspace tests green, clippy/audit clean, both live smokes PASS.
  No real vendor CLIs were invoked (fake executables only); no
  existing database touched.
- 2026-12-09 — Phase 3 built via Workflow max fan-out (15 agents):
  typed adapters cursor/grok_local/kimi_local/pi_local on the Phase 2
  cli_common substrate, hermes_gateway REST+SSE adapter (SSRF-guarded,
  poll-authoritative, stub-tested), adapter catalog routes with
  scalar-only config descriptors, and WebSocket live events with
  pre-upgrade auth plus per-tick revalidation. Security review fixes
  landed in-workflow (revalidation, mapped-IPv6 SSRF) and by the
  coordinator (unconditional metadata refusal for DNS-resolved hosts,
  ?token= URI log redaction, list_activity_since cursor, dead vendor
  catalog copies removed). MCP deferred (rmcp unverified, upstream
  stdio-only); deferred protocols stay unregistered by design. 393
  workspace tests green, clippy/audit clean, both live smokes PASS.
  See docs/reviews/2026-12-09-phase3-review.md.
- 2026-12-09 — Phase 4 built via Workflow max fan-out (15 agents):
  MCP stdio server in the CLI (rmcp 3.12.1, 14 tranche-1 tools),
  bounded plugin host in the server (argv-only NDJSON workers,
  capability gate, crash caps), hermes_local CLI adapter,
  openclaw_gateway WS adapter (Ed25519 device auth, stub-verified),
  acpx_local tombstone parity. ACP/cursor_cloud/paperclip_runner
  remain contract NO-GOs (no Rust-callable wire). Security blockers
  fixed in-workflow with mutation-proven tests (plugin proxy
  credential stripping, hermes -q prompt redaction); coordinator
  fixed one clippy lint. 459 workspace tests green, clippy clean,
  audit exit 0 over 371 deps (1 unmaintained warning: chrono via
  rmcp; zero vulnerabilities), both live smokes PASS. See
  docs/reviews/2026-12-09-phase4-review.md.
- 2026-12-09 — Phase 5 built via Workflow max fan-out (15 agents):
  MCP tranche 2 (7 tools → 21 total, additive patch_json; no server
  edits needed), hand-rolled ACP engine (claude/codex/gemini/kimi,
  DENY-all permissions, mcpServers=[], fake-agent proven),
  cursor_cloud via runner-driver HTTP/SSE API (loopback-stub proven),
  plugin completion (migrations 0006/0007 state+entities with
  capability gates, board-gated canonical-contained UI serving,
  node_modules discovery-only). paperclip_runner stays NO-GO
  (coordinator/PRP-only). Two security-review BLOCKERs fixed
  in-workflow with mutation-proven tests (gemini --version probe
  env_clear; plugin worker path canonical containment). Zero new
  dependencies. 503 workspace tests green, clippy `-D warnings`
  clean, cargo audit 0 vulnerabilities (1 unmaintained warning:
  chrono via rmcp), both live smokes PASS. See
  docs/reviews/2026-12-09-phase5-review.md.
