# Backlog

Dated one-liners; an item leaves only by being done or by the owner's word.

- 2026-12-09 · Phase 1.5 · Browser sessions, board claim, first-admin claim, CSRF/hostname guards, local_encrypted secrets, run JWTs. Source: security lane + ARCHITECTURE. Status: done 2026-12-09 (checkpoint/0.1.1).
- 2026-12-09 · Phase 2 · Vendor CLI adapters claude/codex/gemini/opencode landed 2026-12-09 (checkpoint/0.1.3); kimi/grok/cursor/pi/hermes moved to Phase 3 line below. Still planned here: company WebSocket live events; budget breakdown routes; service/install/update upstream file formats; TOML config compat. Status: partial.
- 2026-12-09 · Phase 3 · rmcp MCP (stdio+HTTP), plugin subprocess JSON-RPC subset, tool gateway-lite, connectors, ACP/gateway/cloud adapters. Status: planned.
- 2026-12-09 · Phase 4 · UI long-tail parity, teams/skills catalogs, company import/export, decisions/responsibilities/cases suites, native-runner protocol. Status: planned.
- 2026-12-09 · Decision due Phase 1.5 · SQLite dev mode stays, or Postgres mandatory (docker)? ARCHITECTURE §Database. Revisit after Phase-1 dual-dialect cost is measured. Status: open.
- 2026-12-09 · Decision due Phase 2 · CLI home dir `~/.paperclip-rs` vs upstream `~/.paperclip` byte-compat for context/auth stores. Status: open.
- 2026-12-09 · Upstream defect noted · single-assignee has no DB CHECK upstream (service-only); Rust adds the CHECK (see ARCHITECTURE). Status: handled in port, upstream issue not filed.
- 2026-12-09 · Not copying upstream · silent port bump (`detectPort`) stays dev-only; production profiles fail fast on a busy port. Source: config lane. Status: noted.
- 2026-12-09 · Phase 1.5 · Public routine webhook fire with HMAC/bearer verification (moved out of Phase 1 by design review B5; unauthenticated fire would let anyone spend company budget). Status: planned.
- 2026-12-09 · Phase 1.5 · General egress redaction walker (events/logs/comments/activity), default-deny like upstream `redaction.ts`. Adapter-output redaction landed Phase 1; domain walker + audit/activity write-side redaction landed Phase 1.5 — read-side egress sweep across events/comments responses remains. Status: partial.
- 2026-12-09 · Phase 1.5 · Forbid secret-shaped values in adapter_config until secrets land (F19: plaintext in SQLite file). Status: planned.
- 2026-12-09 · Phase 1 · Cron timezone: trigger `timezone` stored, Phase-1 scheduling is UTC-only (translator + ticker). Status: noted.
- 2026-12-09 · Phase 1.5 · sqlx native-roots TLS variant for private-CA Postgres (`tls-rustls-ring-native-roots`); verify PG migration batch + `CAST(? AS TEXT)` filters on a real Postgres the owner authorizes. Status: planned.
- 2026-12-09 · Standing rule · Ports via troll only (3100 server claimed, 10000 UI dev; tests bind 0). Databases: never use an existing PG/Redis without owner consent. Status: in force.
- 2026-12-09 · Phase 1.5 residuals · Postgres advisory lock around migrate() for concurrent first boot; persistent per-account sign-in counters; construct secrets provider in AppState instead of global OnceLock. Source: phase15 review. Status: planned.
- 2026-12-09 · Phase 3 · Remaining vendor/special adapters: cursor, cursor_cloud, grok_local, kimi_local, pi_local, hermes_local/gateway, openclaw_gateway, acpx_local, ACP engine lanes, paperclip_runner; adapter catalog/config-schema routes (/api/adapters) and full UI parity. Source: Phase 2 workflow research. Status: planned.
- 2026-12-09 · Phase 2 residuals · Gemini prompt rides argv (--prompt, upstream parity; value redacted from tails but visible in process table for the run — never fold secrets into prompts); OpenCode runtime-config symlink check is TOCTOU-bounded (planted-symlink case refused); descendant sweep is Linux-only via /proc (other unix falls back to process-group kill). Source: Phase 2 security review. Status: open.
