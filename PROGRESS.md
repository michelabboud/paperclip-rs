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
