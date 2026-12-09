# Backlog

Dated one-liners; an item leaves only by being done or by the owner's word.

- 2026-12-09 · Phase 1.5 · Browser sessions, board claim, first-admin claim, CSRF/hostname guards, local_encrypted secrets, run JWTs. Source: security lane + ARCHITECTURE. Status: planned.
- 2026-12-09 · Phase 2 · Vendor CLI adapters (claude/codex/gemini/kimi/grok/cursor/opencode/pi/hermes) as CliAdapter configs; company WebSocket live events; budget breakdown routes; service/install/update upstream file formats; TOML config compat. Status: planned.
- 2026-12-09 · Phase 3 · rmcp MCP (stdio+HTTP), plugin subprocess JSON-RPC subset, tool gateway-lite, connectors, ACP/gateway/cloud adapters. Status: planned.
- 2026-12-09 · Phase 4 · UI long-tail parity, teams/skills catalogs, company import/export, decisions/responsibilities/cases suites, native-runner protocol. Status: planned.
- 2026-12-09 · Decision due Phase 1.5 · SQLite dev mode stays, or Postgres mandatory (docker)? ARCHITECTURE §Database. Revisit after Phase-1 dual-dialect cost is measured. Status: open.
- 2026-12-09 · Decision due Phase 2 · CLI home dir `~/.paperclip-rs` vs upstream `~/.paperclip` byte-compat for context/auth stores. Status: open.
- 2026-12-09 · Upstream defect noted · single-assignee has no DB CHECK upstream (service-only); Rust adds the CHECK (see ARCHITECTURE). Status: handled in port, upstream issue not filed.
- 2026-12-09 · Not copying upstream · silent port bump (`detectPort`) stays dev-only; production profiles fail fast on a busy port. Source: config lane. Status: noted.
