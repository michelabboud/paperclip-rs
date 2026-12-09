# Paperclip workflow diagram

Source studied: `~/projects/paperclip` at `master` (`d3d3628`), version `0.3.1`
(`server/package.json`, `packages/db/package.json`). Paperclip is a control
plane for companies of AI agents: a Node/Express server (`server/`), a React
UI (`ui/`), a `paperclipai` CLI (`cli/`), Drizzle/Postgres data layer
(`packages/db`, ~200 tables, 522 migrations), shared contracts
(`packages/shared`), and per-provider agent adapters
(`packages/adapters/*` plus the native `packages/paperclip-runner`).

## 1. System map (upstream)

```mermaid
flowchart TB
    Board["Board human<br/>React UI (ui/)"] -->|HTTPS /api| Server
    CLI["paperclipai CLI (cli/)"] -->|HTTPS /api| Server
    Ext["External agents<br/>HTTP / gateway bots"] -->|heartbeat API| Server
    subgraph Server["Paperclip server (Express, server/src)"]
        MW["Middleware: auth actor, board-mutation guard,<br/>private-hostname guard, idle admission, compression"]
        Routes["Routes (~141 files under /api)<br/>companies · agents · issues · goals · projects<br/>approvals · costs · routines · secrets · plugins"]
        Svc["Services: heartbeat queue, lifecycle driver,<br/>budget enforcement, routines scheduler,<br/>delivery-work coordinator, live events (WebSocket)"]
        MW --> Routes --> Svc
    end
    Svc --> DB[("Postgres<br/>Drizzle schema, packages/db<br/>embedded-postgres or DATABASE_URL")]
    Svc --> Store["Storage + secrets<br/>local files / S3, encrypted secret store"]
    Svc --> Runner["Native runner (paperclip-runner)<br/>drivers/backends per provider"]
    Svc --> Adapters["Adapters: process, http,<br/>claude/codex/gemini/grok/kimi/<br/>opencode/pi/cursor local CLIs,<br/>hermes + openclaw gateways"]
    Adapters --> Agents["Agent CLIs / gateways<br/>(subprocess or HTTP)"]
    Svc -.-> Plugins["Plugins + MCP servers<br/>webhooks, jobs, gateway tools"]
```

Reading notes, each verified in source:

- API mount and middleware: `server/src/app.ts` mounts routers under `/api`
  (health at `/api/liveness`, `/api/ready`; auth at `/api/auth`).
- Domain core: companies own everything (`company_id` on agents, goals,
  projects, issues, heartbeat runs). Goals nest by `parent_id`; projects link
  to a goal; issues link to project + goal and form trees by `parent_id`.
- Execution: wakeups enqueue heartbeat runs; a run checks out one issue
  atomically (`checkout_run_id` / `execution_run_id` + claim lease fields on
  `issues`), executes through an adapter, streams log events, then settles
  cost (`cost_events`, budget policies) and status.
- Governance: approvals gate hires and governed actions; budgets hard-stop
  (auto-pause) at monthly cent limits stored on company/agent rows.
- Routines: schedules/webhooks/API create tasks on a cron-like cadence with
  run history rows.

## 2. Heartbeat execution sequence

```mermaid
sequenceDiagram
    participant B as Board / Routine / Agent
    participant S as Server services
    participant DB as Postgres
    participant A as Adapter (CLI or HTTP)
    B->>S: wake agent (assign / comment / schedule)
    S->>DB: insert wakeup_request + heartbeat_run (queued)
    S->>DB: atomic checkout: set checkout_run_id where free
    S->>S: build context (goal ancestry, project, skills, secrets)
    S->>A: execute (session resume if adapter supports it)
    A-->>S: stream stdout/events, usage, exit code
    S->>DB: settle run (succeeded/failed/timed_out), cost events
    S->>DB: budget check -> pause agent/company at limit
    S->>DB: release checkout, activity_log entry
    B->>S: poll for progress (WebSocket live events land in Phase 2)
```

## 3. Optimized Rust target (this repo)

Same external behavior and `/api` shape; different internals where Rust is
strictly better. No dynamic code loading, no JS plugin workers in-process.

```mermaid
flowchart TB
    Board2["Board human<br/>React SPA (ui/, built static)"] -->|/api + SSE| Axum
    CLI2["paperclip-rs CLI (clap)"] -->|/api| Axum
    Ext2["External agents<br/>HTTP heartbeat clients"] -->|/api| Axum
    subgraph Rust["paperclip-rs"]
        Axum["axum server<br/>auth extractor · company-scope guard · tracing"]
        Core["domain + services<br/>issues checkout · heartbeat queue<br/>budgets · approvals · routines ticker"]
        Exec["executor<br/>ProcessAdapter (tokio::process)<br/>HttpAdapter (reqwest)"]
        Axum --> Core --> Exec
    end
    Core --> DB2[("Postgres in production (sqlx)<br/>SQLite embedded for zero-config dev")]
    Exec --> Agents2["Agent CLIs / HTTP agents"]
    Core -.-> Phase3["Phase 3: rmcp MCP server,<br/>plugin subprocess protocol"]
```

Optimizations versus upstream, deliberately chosen:

1. One binary, no Node runtime, no pnpm workspace, no embedded-Postgres
   sidecar process. Dev mode uses embedded SQLite; production uses sqlx
   Postgres. Atomic checkout stays a single conditional UPDATE, so the
   invariant does not depend on the engine.
2. Heartbeat execution is `tokio` tasks supervised by the server itself.
   Process adapters stream via pipes; HTTP adapters stream via reqwest.
   No separate runner package boundary is needed for Phase 1/2.
3. Routines use an in-process ticker (30s scan; hand-rolled 5-field matcher + translator to the `cron` crate shape)
   instead of upstream's many registered background workers. Workers that
   upstream registers one-by-one (retention sweeps, deliveries) are folded
   into a small set of named loops with one shutdown signal.
4. Auth is first-party: agent API keys + optional board JWT sessions
   (`argon2` passwords, `secrecy` handling). `local_trusted` deployment
   keeps upstream's no-login loopback mode; anything beyond loopback
   requires auth (dev-mode floor).
5. OpenAPI is generated from the Rust types (`utoipa`), replacing the
   hand-maintained giant `routes/openapi.ts` schemas.

## 4. Phase map

| Phase | Scope | Status |
| --- | --- | --- |
| 1 | This migration slice: server + domain + DB + process/http adapters + CLI, core API parity | Running |
| 2 | Provider CLI adapters by config (claude/codex/gemini/... as `process` profiles), WebSocket live events, budgets hardening, UI served static | Planned |
| 3 | MCP server (`rmcp`), plugin subprocess protocol, connectors, native runner parity | Planned |
| 4 | Full UI parity pages, teams/skills catalogs, company import/export | Planned |

Unverified areas are tracked in `BACKLOG.md`, never papered over in code.
