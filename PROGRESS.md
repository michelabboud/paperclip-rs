# Progress

- 2026-12-09 — Research complete: 8 parallel lanes over upstream
  (`d3d3628`, v0.3.1) covering API (~1,222 routes), schema (354 tables),
  adapters/heartbeat, UI (89 pages), CLI, security/governance, plugins/MCP,
  config/deployment. Workflow diagram written (docs/workflow-diagram.md).
- 2026-12-09 — Design chosen: axum/tokio/sqlx stack at latest stable
  (live-verified), Postgres prod + embedded SQLite dev, React SPA kept,
  process/http adapters first. Vetting report + ADR 0001 written.
- 2026-12-09 — `paperclip-domain` crate real: upstream status vocabularies,
  entities, checkout/budget invariants; 7 tests green.
- Next: independent design review (step 4), then db/adapters/server/cli.
