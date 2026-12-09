# Changelog

## 0.1.8 — 2026-12-09

- Grok ACP enabled for `grok_local` (`grok agent stdio`, deny-all
  permissions): fake-harness spike plus a consented real-handshake
  check at close-out; catalog `supportsAcp` true. Live stream-json
  capture widened the parser additively (`cacheReadTokens`,
  `request_id`).
- MCP tranche 4 (9 tools, 37 total): issue documents (revisions,
  board locks; migration 0010) and thread interactions create/list
  core (migration 0011).
- Lane D store-op swap: 11 pinned `paperclip-db` ops replace the
  pool-SQL helpers in the approvals/environments handlers;
  approval-link gate tightened to upstream parity (board/CEO/
  canCreateAgents).
- Plugin per-company `config.get` (minimal invocation context,
  migration 0013, board-gated write route); workspace preferences
  API slice (migration 0012).

## 0.1.0 — 2026-12-09

- Initial repository: Rust migration design (workflow diagram, architecture,
  crate vetting, ADR 0001, phased plan) from upstream Paperclip v0.3.1.
- `paperclip-domain` crate: upstream status vocabularies and core entities
  with checkout/identifier/budget invariants, tested.
- Phase 1 core parity: `paperclip-db` (24-table portable schema, atomic
  checkout, Postgres prod + embedded SQLite dev), `paperclip-adapters`
  (process/http execution), `paperclip-server` (axum control plane:
  companies, agents, goals, projects, issues, approvals, costs, routines,
  activity, dashboard; heartbeat dispatcher with budget hard-stop; static
  SPA serving), `paperclip-cli` (`paperclipai`/`pc`: run, onboard, doctor,
  env, core client verbs). 130 workspace tests, clippy clean, audit clean.
- Ports claimed in troll (server 3100, UI dev 10000). No existing database
  is used without owner consent; dev default is embedded SQLite.
