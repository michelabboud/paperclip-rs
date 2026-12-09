# Changelog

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
