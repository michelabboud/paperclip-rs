# Changelog

## 0.1.10 — 2026-12-09

- Plugin per-company production spawn: explicit start/stop/
  restart routes, boot seed for configured companies, config
  PUT auto-start only for absent records.
- Document annotations (migration 0019: threads/comments/
  reactions, anchor verify + remap on document PUT/restore)
  and reference-mention sync with related-work read (0020).
  Interaction evaluator widened (pure-fn; review-restriction
  and relayed-human branches, producers deferred).
- Environment instance settings + experimental setter routes;
  routine webhook modes bearer/github_hmac/app_webhook with
  delivery receipts and anonymous-fire auth exemption.
- Skills detail + categories; skills/teams catalog
  list/detail reads over vendored manifests.
- CLI `service` core (byte-pinned systemd/launchd units,
  dry-run, `run --instance`), JSON config compat subset,
  schemaVersion-1 runtime-info; Budget B1 cost breakdowns
  (by-agent-model/provider/biller/project, window spend,
  budget overview/policies/incident resolve).
- `paperclip_runner` adapter type now fails loud
  (coordinator required) instead of process fallback.
## 0.1.9 — 2026-12-09

- MCP tranche 5 (7 tools, 44 total): heartbeat-context tier-1
  read-model, company skills list (migration 0014),
  execution-workspace read (0015), workspace service wait;
  control + connection-intent tools loud-error outside their
  server lanes.
- Interaction resolve/wake: sourceRunId tightening (run-token
  bound actor run), resolver evaluator, accept/reject/respond/
  withdraw/dismiss/skip/cancel with terminal-once CAS and
  post-commit policy-gated wake (migration 0016).
- Document DELETE + agent locked-redirect; plugin http.fetch
  strict SSRF seam (reject-any-non-public incl. CGNAT/reserved,
  pin-first, 1MiB cap), spawn-per-company worker binding,
  lifecycle inbox (0018), atomic plugin-config upsert;
  environments hardening (restricted-view redaction,
  instance-admin writes, blast-radius DELETE, 0017);
  grok HOME heartbeat env fix.
- Residuals: public routine webhook HMAC fire (bounded),
  egress read-side redaction, credential-shaped adapter_config
  rejection at write, WS activity runId, redacting OpenClaw
  config Debug.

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
