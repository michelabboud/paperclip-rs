# Architecture — paperclip-rs

Rust port of Paperclip (`~/projects/paperclip`, `master` `d3d3628`, upstream
version `0.3.1`): a control plane for companies of AI agents. Same external
behavior and `/api` vocabulary; internal functions need not match upstream.
Workflow diagrams: [docs/workflow-diagram.md](docs/workflow-diagram.md).
Dependency vetting: [docs/reports/2026-12-09-dependency-vetting.md](docs/reports/2026-12-09-dependency-vetting.md).
Decision record: [docs/adr/0001-rust-stack.md](docs/adr/0001-rust-stack.md).

Dev mode: `mvp` (no mode line exists yet; the owner changes it, rule 14.1).
Threat sketch: assets are company/agent data, run identities, secret values,
sessions/keys, and the money ledger. Actors are board humans, agents (incl.
compromised agent processes and prompt injection), and network clients.
Boundaries: bind/hostname exposure, browser origin checks, company tenancy
(cross-tenant collapses to 404), responsible-user ceiling for agents,
run-bound tokens, host-process trust in `local_trusted`, ciphertext-at-rest
secrets, and budget admission before provider work. Floor controls for all
of these are Phase-1 requirements, not hardening later.

## Upstream shape in one paragraph

Express server (`server/src`, ~141 route files, ~1,222 route registrations),
React SPA (`ui/`, 89 top-level pages, 230 page files, served static), `paperclipai` CLI (`cli/`),
Drizzle/Postgres with **~350 tables** in 206 schema files and 521 migrations,
shared contracts (`packages/shared`), 15 built-in adapter types, a native
runner that is already Rust upstream (`packages/paperclip-runner`), plugins
as forked JSON-RPC subprocesses, and MCP in four surfaces. Execution core:
wakeup request → heartbeat run → atomic issue checkout → adapter execute →
settle cost/status → release. Tenancy: every domain row carries
`company_id`; statuses are free-text vocabularies in `constants.ts`.

## Workspace

| Crate | Role | Status |
| --- | --- | --- |
| `crates/paperclip-domain` | Statuses, entities, invariants (checkout predicate, identifier grammar, budget arithmetic), wire strings identical to upstream | Real, tested |
| `crates/paperclip-db` | sqlx store + embedded migrations (24-table Phase-1 subset incl. budget_incidents) | Real, tested |
| `crates/paperclip-adapters` | `Adapter` trait; `ProcessAdapter`, `HttpAdapter` concrete | Real, tested |
| `crates/paperclip-server` | axum binary: actor extractor, routes, heartbeat queue + settle, routines ticker, static UI | Real, tested |
| `crates/paperclip-cli` | clap binary `paperclipai` (`pc` alias): lifecycle + core client commands | Real, tested |

Crates join the workspace only when real (rule 1.1: no placeholder crates).

## Stack choices (latest stable, verified live 2026-12-09)

Versions below were read from `index.crates.io` on 2026-12-09. Full
vetting, alternatives, and MSRV: the vetting report.

| Concern | Choice | Version | Rejected alternative and why |
| --- | --- | --- | --- |
| Runtime | tokio | 1.54.1 | async-std (maintenance mode) |
| HTTP server | axum on tower/hyper | 0.8.9 | actix-web 4: separate runtime model, second ecosystem to learn for one binary; warp/poem: smaller adoption |
| Static/compression | tower-http | 0.7.1 | hand-rolled file serving |
| DB | sqlx (Postgres prod, SQLite embedded dev) | 0.9.1 | sea-orm 2.0.4 (ORM hides SQL the checkout/budget paths need explicit; extra macro layer), diesel 2.4.1 (sync-first, no sqlite+postgres one-pool story) |
| Serialize | serde / serde_json | 1.0.230 / 1.0.157 | — |
| CLI | clap derive | 4.6.10 | commander-equivalent hand parsing |
| HTTP client | reqwest (rustls) | 0.13.5 | ureq (blocking) |
| IDs | uuid v7 | 1.29.3 | v4: random inserts scatter B-tree pages; v7 stays a plain UUID string |
| Time | time (RFC3339) | 0.3.55 | chrono 0.4.45: fine, but time is stricter and tokio-native; either works, one must be picked |
| Errors | thiserror (libs) + anyhow (bins) | 2.0.21 / 1.0.105 | Box<dyn Error> everywhere |
| Logging | tracing + tracing-subscriber | 0.1.44 / 0.3.23 | env_logger |
| OpenAPI | static document Phase 1; utoipa when generated | — | utoipa 6.0.0 vetted but unused in Phase 1 (removed until the generated-catalog spike lands Phase 2) |
| Validation | garde derive | 0.23.0 | validator 0.21.0: close second; garde rules compose on the DTOs we already derive |
| Secrets in memory | secrecy | 0.10.3 | plain String tokens |
| Passwords | argon2 | 0.6.0 | bcrypt crates (argon2 won upstream PHC guidance) |
| Tokens | hand-rolled HS256 (hmac + sha2 + base64 + subtle) | 0.13.0 / 0.11.3 / 0.23.1 / 2.6.1 | jsonwebtoken 12: alg-confusion surface for a single fixed algorithm we control |
| Local secret encryption | aes-gcm (Phase 1.5, with secrets) | 0.11.1 | openssl bindings |
| Config | env + dotenvy, TOML file Phase 2 | 0.15.7 | figment 0.10.19 / config 0.15.27: deferred until file config is real code, then vetted in use |
| Cron | hand-rolled matcher + upstream→cron-shape translator | — | cron crate 0.17.0 vetted then removed: 5-field upstream semantics need translation anyway and the crate pulls chrono (unmaintained warning) |
| Cancel | tokio-util CancellationToken | 0.7.20 | ad-hoc atomics per run |
| Process-group kill | nix | 0.31.x | libc-only hand syscalls (nix is the typed wrapper) |
| Randomness | rand + getrandom | 0.10.4 / 0.4.4 | — |
| Async streams | futures | 0.3.34 | tokio-stream alone |
| Dyn trait objects | async-trait | 0.1.92 | native AFIT (dyn-unfriendly in this shape) |
| Home dir | dirs | 7.0.0 | deprecated std home_dir |
| MCP | rmcp (Phase 3, not yet a dependency) | 3.12.1 | hand-rolled JSON-RPC until Phase 3 |

## Database decision

Postgres is the production target (upstream parity: partial-unique
idempotency indexes, expression indexes, `FOR UPDATE` semantics all live
there). Phase 1 ships one portable migration subset (23 tables: `user`,
`companies`, `company_memberships`, `agents`, `goals`, `projects`,
`project_goals`, `project_workspaces`, `issues`, `issue_relations`,
`issue_comments`, `heartbeat_runs`, `heartbeat_run_events`,
`agent_wakeup_requests`, `approvals`, `activity_log`, `cost_events`,
`budget_policies`, `routines`, `routine_triggers`, `routine_runs`,
`agent_api_keys`, `board_api_keys`) written in the SQL subset both engines
accept, because zero-config dev needs an embedded store and Rust has no
mature embedded-Postgres crate. SQLite (WAL, `BEGIN IMMEDIATE`) is the dev
default file; `DATABASE_URL=postgres://…` selects Postgres. This dual-dialect
cost is deliberate and bounded: app-generated UUID v7 TEXT ids, RFC3339 UTC
TEXT timestamps, JSON as TEXT validated in app code (no dialect-only CHECKs), money as INTEGER
10⁻⁷-cent units (exact on both engines, no float anywhere), and checkout as
one conditional `UPDATE … WHERE checkout_run_id IS NULL` — never
read-then-write. Deviations upstream must gain: a real
`CHECK (assignee_agent_id IS NULL OR assignee_user_id IS NULL)` (upstream
enforces single-assignee only in service code), and sub-cent integer money
instead of `numeric(24,7)` float-routed-by-JS. Claim-lease columns
(`claim_epoch`, token hash, holder, expiry) are kept from day one.

Migration behavior (Phase 1, documented deviation): embedded dev stores
auto-apply the idempotent migration set on connect (upstream first-run
behavior). The `PAPERCLIP_MIGRATION_AUTO_APPLY` refusal gate for external
Postgres lands in Phase 1.5 (BACKLOG).

## API and auth (Phase 1)

Mount `/api` exactly as upstream. One actor extractor produces
`Board | Agent | None` (source-tagged: session, board key, local implicit,
agent key, run JWT slot reserved), then thin guards do company access.
Cross-tenant and missing both answer 404 — no existence oracle. Instance
admin alone grants no company access. Agent API keys: SHA-256 hashed at
rest, revocable/expiring, responsible user mandatory; `pending_approval`,
`setup`-held, and `terminated` agents never authenticate. `local_trusted`
mode (loopback bind + private exposure enforced at startup) grants implicit
board only on loopback; authenticated mode (browser sessions, board claim,
first-admin claim) follows in Phase 1.5 with argon2 + origin/CSRF guard +
hostname allowlist. Approvals decide via `POST /api/approvals/:id/approve`
and `…/reject` (board only). Live updates: upstream uses one WebSocket per company (`/api/companies/{id}/events/ws`); Phase 1 ships REST polling
compatibility and Phase 2 adds the socket.

Removed workspace entry: `jsonwebtoken` (see Tokens row). Added:
`tokio-util` for `CancellationToken`.

## Execution (adapters + heartbeat)

One `async-trait Adapter { probe, execute, cancel }` mirroring upstream
`ServerAdapterModule` optionality (probe mandatory; skills/session-codec
later sub-traits). Phase 1 concrete adapters are pure config:
`ProcessAdapter` (tokio process, piped stdout/stderr → log events,
process-group SIGTERM→grace→SIGKILL) and `HttpAdapter` (single reqwest
request, SSRF guard: public origins by default, private only via allowlist
env). Every vendor CLI (claude/codex/gemini/kimi/grok/cursor/opencode/pi/
hermes-local) is a Phase-2 `CliAdapter` config (command, resume/session
flags, stdout parser) over the same substrate — upstream's dual CLI/ACP
engines, gateways, cloud SDKs, and native runner are Phase 3+. Heartbeat:
`enqueue_wakeup` (budget admission → coalesce or insert wakeup + run) →
dispatcher claims → atomic checkout → prepare context (goal ancestry,
instructions, env) → execute with `CancellationToken` → settle
(status, usage, cost events, budget pause at hard stop with incident +
`budget_override_required` approval) → release + promote next.
The server holds a 60-second lease on each running execution; see
[ADR 0002](docs/adr/0002-execution-lease.md).

## UI and CLI strategy

UI: keep the React SPA (89 pages, ~824 components, Tailwind token system,
`LiveUpdatesProvider` WebSocket). A Leptos/Yew/Dioxus rewrite cannot
reach parity in Phase 1 and is rejected; server templates rejected too.
The Rust server serves the Vite build exactly like upstream Express static
(hashed assets immutable 1y, `index.html` no-cache, SPA fallback, missing
`/assets/*` 404). CLI: one clap binary, `pc` argv0 alias, shared
context/auth stores (`~/.paperclip-rs/context.json` Phase 1; upstream
`config.json` byte-compat is a Phase-2 decision, recorded in BACKLOG).
Phase-1 commands: `run` (exec sibling server binary — Rust cannot import
itself in-process like TS), `onboard -y` quickstart, `doctor`, `env`,
core client verbs (company/agent/issue/goal/project/approval/wake/context). `service`, `install`, `update` follow upstream
file formats in Phase 2.

## Config and data dirs

Env-first, mirroring upstream names where the names are the contract:
`PORT` (3100), `HOST`/`PAPERCLIP_BIND`, `DATABASE_URL`,
`DATABASE_MIGRATION_URL`, `PAPERCLIP_HOME` (default `~/.paperclip-rs` —
deliberately distinct from upstream `~/.paperclip` so both installs can
coexist), `PAPERCLIP_CONFIG`, `PAPERCLIP_INSTANCE_ID`,
`PAPERCLIP_DEPLOYMENT_MODE/EXPOSURE`, `PAPERCLIP_AUTH_DISABLE_SIGN_UP`,
`PAPERCLIP_ALLOWED_HOSTNAMES`, `SERVE_UI`, `PAPERCLIP_SIGNING_SECRET`
(our name for upstream's JWT/tool signing secrets). Instance layout:
`instances/<id>/{config, .env, db, logs/, secrets/master.key, data/}`.
Precedence: real env > config file > default; `.env` loaded with
no-override semantics. Startup refuses invalid cross-field combos
(`local_trusted` off-loopback, public without base URL/external DB).

## Phases

| Phase | Deliverable |
| --- | --- |
| 1 | This task: domain, 23-table DB (SQLite dev + Postgres), axum core API (Phase-1 checklist in workflow doc), process/http adapters, heartbeat settle + budget hard-stop, routines schedule/manual (public webhook fire deferred to 1.5, HMAC-signed), clap lifecycle+core client, tests green |
| 1.5 | Authenticated mode: browser sessions, board claim, CSRF/hostname guards, secrets (`local_encrypted` AES-GCM), run JWTs |
| 2 | Vendor CLI adapters by config, company WebSocket live events, budgets breakdowns, `service`/`install`/`update`, TOML config compat, skills list/sync |
| 3 | rmcp MCP server (stdio + streamable HTTP), plugin subprocess JSON-RPC, tool gateway-lite, connectors, ACP/gateway adapters |
| 4 | Full UI long tail parity, teams/skills catalogs, company import/export, native-runner protocol parity |

Known divergences and deferred scope live in `BACKLOG.md`.
