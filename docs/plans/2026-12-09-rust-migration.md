# Plan — Paperclip to Rust migration

Written: 2026-12-09 · Status: running · Dev mode: mvp (default; owner changes it)
Source: `~/projects/paperclip` master `d3d3628`, upstream `0.3.1`.

Threat sketch: assets are company/agent data, run identities, secret values,
sessions/keys, and the money ledger. Actors: board humans, agents (incl.
compromised processes, prompt injection), network clients. Boundaries:
bind/hostname exposure, browser origin checks, company tenancy (404, never
403, cross-tenant), responsible-user ceiling for agents, run-bound tokens,
loopback-only implicit board, ciphertext-at-rest secrets, budget admission
before provider work. Every boundary is a Phase-1/1.5 control, not backlog.

## Phases and tasks

### Phase 1 — core parity slice (this task)

1. Research (8 parallel lanes: API, schema, adapters, UI, CLI, security,
   plugins/MCP, config) + workflow diagram. Done.
2. Rust design + crate vetting + ADR. Done, pending independent review.
3. Independent review of choices against the design commit; fix blockers.
4. `paperclip-domain`: vocabularies, entities, invariants. Done (7 tests).
5. `paperclip-db`: 23-table migrations (SQLite dev + Postgres), store with
   atomic checkout, wakeup enqueue, budget counters. Tests vs temp DB.
6. `paperclip-adapters`: trait + process + http. Tests: real subprocess
   (`printf`-style echo command), real local HTTP stub server.
7. `paperclip-server`: axum, actor extractor (local-trusted board +
   agent keys), Phase-1 endpoints (companies, agents+wake, goals, projects,
   issues+checkout/release+comments, approvals decide, costs summary,
   routines CRUD/run/trigger/webhook-lite, activity, dashboard, health/
   liveness/ready, openapi.json), heartbeat settle + budget hard-stop,
   routines ticker, static UI serving. Integration tests over HTTP.
8. `paperclip-cli`: `run`, `onboard -y`, `doctor`, `env`, core client verbs.
9. Verify: `cargo test`, `cargo clippy -D warnings`, `cargo audit`,
   doc links; close-out commit + `checkpoint/0.1.0`… per WORKFLOW allocation
   (initial VERSION 0.1.0, first task checkpoint tags it).

### Phase 1.5 — authenticated mode

Browser sessions (argon2), board claim + first-admin claim, CSRF origin
guard, hostname allowlist, `local_encrypted` secrets (aes-gcm), run JWTs
(hand HS256), strict secret mode default in authenticated deploys.

### Phase 2 — breadth

Vendor CLI adapters by config, company WebSocket events, budget breakdowns,
`service`/`install`/`update` with upstream file formats, TOML config,
skills sync, attachments.

### Phase 3 — extensibility

rmcp MCP server (stdio + HTTP), plugin subprocess JSON-RPC subset, tool
gateway-lite, connectors (GitHub remote MCP/OAuth, Slack native), ACP and
gateway adapters.

### Phase 4 — long tail

Full UI page parity beyond Phase-1 groups, teams/skills catalogs, company
import/export, decisions/responsibilities/cases, native-runner protocol.

## Non-goals for Phase 1

No plugin code loading, no provider cloud SDKs, no multi-instance cloud
tenancy headers, no email verification/OAuth providers beyond local
passwords (1.5). Each is BACKLOG, not a silent gap.
