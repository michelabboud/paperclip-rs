# Detailed modular + phases plan — Paperclip → Rust

Date: 2026-12-09 · Plan status: running (owner-directed migration)
Source baseline: `~/projects/paperclip` @ `d3d3628`, upstream `0.3.1`
Companion docs: [workflow diagram](../workflow-diagram.md) ·
[ARCHITECTURE.md](../../ARCHITECTURE.md) ·
[ADR 0001](../adr/0001-rust-stack.md) ·
[vetting report](../reports/2026-12-09-dependency-vetting.md) ·
[phase sketch](2026-12-09-rust-migration.md)

Dev mode: `mvp`. Review ladder at mvp (rule 14.2): automated checks per
task, mechanical + deep per batch, high-deep at milestone (pipelined) and
at release (gate). Security floor every phase: no secret in code/logs, no
injection on reachable input, nothing beyond loopback without auth, no
data-loss path, dependencies vetted (rule 1.5).

## 1. Governing rules for every module

1. Company tenancy is structural: every row and query carries
   `company_id`; cross-tenant reads answer 404, never 403.
2. One actor extractor (`board | agent | none`, source-tagged) feeds thin
   guards (`assert_board`, `assert_company_access`). No handler reads auth
   headers itself.
3. Atomic checkout is one conditional UPDATE. No read-then-write anywhere
   a lock is claimed. Money is integer 10⁻⁷-cent units — floats forbidden.
4. Wire vocabulary is a contract: status strings, `/api` paths, camelCase
   fields, `PAP-12` identifiers. Changes need a domain test first.
5. Vertical slices only (rule 1.1): a module exists when its code, tests,
   and docs are real together. No placeholder crates, no fake endpoints.
6. Upstream divergences are recorded in the module doc + BACKLOG, never
   silent. Deferred scope is backlog, never a stub returning fake success.

## 2. Module map (workspace crates → internal modules)

### 2.1 `paperclip-domain` — vocabulary and invariants (no I/O)

| Module | Contents | Upstream source | Tests |
| --- | --- | --- | --- |
| `statuses` (in lib.rs) | Company/Agent/Issue/Goal/Project/Approval/Run/Wakeup/Routine/Cost enums, `ALL`, `as_str`, `FromStr` | `packages/shared/src/constants.ts` | wire-string round-trip, unknown rejected |
| `entities` | Company, Agent, Goal, Project, Issue, HeartbeatRun, Approval, CostEvent (+ Routine, Comment, Wakeup DTOs in Phase 1) | `packages/db/src/schema/*.ts` core files | serde camelCase shape |
| `invariants` | `Issue::may_checkout_by`, `budget_exceeded`, identifier parse/format, budget constants | services/issues, budgets | predicate tables incl. failure paths |

Exit: builds standalone, 0 deps beyond serde/uuid/time/thiserror. **Done.**

### 2.2 `paperclip-db` — store (sqlx AnyPool, portable SQL)

| Module | Contents | Key operations | Invariants owned |
| --- | --- | --- | --- |
| `connect/migrate` | pool connect (sqlite/postgres), embedded migration ledger | `connect`, `connect_memory`, `migrate` | refuse stale schema unless auto-apply |
| `companies` | tenancy root | create (prefix unique→Conflict), get/list, `allocate_issue_number` (UPDATE…RETURNING, self-correcting), spend rollup | global prefix uniqueness |
| `agents` | org chart rows | create (pending_approval variant), get/list, status, spend | — |
| `goals`, `projects` | planning rows | CRUD create/get/list (+update in server task) | company scoping in every WHERE |
| `issues` | tasks + checkout | create w/ allocated identifier, get by id *or* identifier, list+filters, CAS checkout/release, claim lease fields | single-assignee CHECK, checkout CAS |
| `comments` | thread | create (client-request idempotency uniques), list, soft-delete | — |
| `wakeups_runs` | heartbeat intake + runs + events | enqueue wakeup (partial-unique idempotency), claim queued run (CAS), settle run, append event w/ seq | run↔issue scope CHECK |
| `approvals` | governance gates | create, get/list, CAS decide (pending/revision→approved/rejected) | decide is board-only at route layer |
| `costs_budgets` | money ledger | insert cost event (idempotent), summaries (total/by-agent/by-project), policy upsert, incident open (partial unique), pause scope | append-only corrections |
| `routines` | schedules | routine CRUD rows, triggers CRUD, runs insert, due-trigger scan | public_id unique (nulls exempt) |
| `activity_keys` | audit + credentials | activity insert/list, agent/board key insert/lookup-hash/revoke | key hashes only, never plaintext |

Schema: `migrations/0001_phase1.sql` — 24 tables (23-lane subset +
`budget_incidents`), documented deviations in-file.

### 2.3 `paperclip-adapters` — execution substrate

| Module | Contents | Upstream source |
| --- | --- | --- |
| `trait_` | `Adapter { type_id, probe, execute, cancel }`, `ExecCtx`, `AdapterEvent` (Log/Meta/Usage/Spawn/Dispatched), `ExecResult` | `adapter-utils/types.ts` ServerAdapterModule |
| `process` | `ProcessAdapter{command,args,cwd,env,timeout,grace}`: spawn, pipe streaming, pgid SIGTERM→grace→SIGKILL, Spawn event before meta | `server/src/adapters/process` |
| `http` | `HttpAdapter{url,method,headers,body_template,timeout}`: Dispatched before send, abort on cancel, SSRF guard (public default; private origins only via allowlist env) | `server/src/adapters/http` |
| `registry` | type-string → `Arc<dyn Adapter>` map; unknown type falls back to `process` with warning (upstream registry behavior) | `server/src/adapters/registry.ts` |
| `cli_spec` (Phase 2) | one config per vendor CLI + stdout parser fn | `packages/adapters/*-local` |

Cancellation: `tokio_util::sync::CancellationToken` per run, owned by the
heartbeat service, observed by adapters. Secrets in ctx are `SecretString`
and never logged (redaction at log sink, Phase 1.5 hardening).

### 2.4 `paperclip-server` — axum binary (the control plane)

| Module | Contents | Phase-1 endpoints |
| --- | --- | --- |
| `config` | env+dotenvy resolution, bind/mode validation, fail-fast startup refusals | — (env table in ARCHITECTURE) |
| `auth` | actor extractor (local-trusted board on loopback, agent API keys via SHA-256 hash lookup, `none`), company guards, 404-not-403 helper | middleware for all `/api` |
| `error` | `ApiError` → HTTP mapping (401/403/404/409/422/500), no SQL echo | all routes |
| `routes/health` | liveness (no auth/SQL), ready (Retry-After), health diag | `GET\|HEAD /api/liveness`, `/api/ready`, `GET /api/health` |
| `routes/companies` | CRUD + archive | `/api/companies`, `/api/companies/:id` |
| `routes/agents` | CRUD, `me`, keys, lifecycle (pause/resume/approve/terminate), wake | `/api/companies/:cid/agents`, `/api/agents/:id/wakeup`, `…/heartbeat/invoke` |
| `routes/goals_projects` | CRUD | companies-scoped lists + by-id |
| `routes/issues` | CRUD, checkout/release, comments, children | `/api/companies/:cid/issues`, `/api/issues/:id/(checkout\|release\|comments)` |
| `routes/approvals` | list/create/get, approve/reject/request-revision/cancel/resubmit | `/api/approvals/:id/approve` etc. |
| `routes/costs` | summary (+by-agent/by-project), budget PATCH, cost-event POST | `/api/companies/:cid/costs/summary` |
| `routes/routines` | CRUD, manual run 202, trigger CRUD, public fire | `/api/routines/:id/run`, `/api/routine-triggers/public/:publicId/fire` |
| `routes/activity_dashboard` | activity list/create, dashboard summary | `/api/companies/:cid/(activity\|dashboard)` |
| `services/heartbeat` | enqueue→claim→checkout→execute→settle→release/promote; budget admission + hard-stop (incident+approval+pause+cancel); watchdog-lite (timeout) | internal |
| `services/routines` | 30s ticker: due cron triggers (cron crate, timezone field reserved), manual/API/webhook dispatch into heartbeat queue | internal |
| `services/live` (Phase 2) | company WebSocket events (upstream `/events/ws` shape) | Phase 2 |
| `static_ui` | tower-http ServeDir: hashed assets immutable, index no-cache, SPA fallback, missing `/assets/*` 404; disabled by `SERVE_UI=false` | `GET /*` non-api |
| `openapi` | utoipa document | `GET /api/openapi.json` |

Startup order (mirrors upstream §6 of config lane): tracing init → config
load/validate → DB connect + migration gate → local principal seed
(local_trusted) → router build → bind listener → spawn ticker/workers →
readiness. Shutdown: `CancellationToken` broadcast → graceful HTTP drain
(30s) → stop ticker → drain runs (bounded) → pool close → exit 0.

### 2.5 `paperclip-cli` — clap binary (`paperclipai`, `pc` alias)

| Module | Commands | Notes |
| --- | --- | --- |
| `main/global` | `-c/--config`, `-d/--data-dir`, client flags (`--api-base/--api-key/--run-id/--json/-C`), argv0 `pc` persona | pre-pass loads `.env`, resolves data dir |
| `run` | foreground server launcher: exec sibling `paperclip-server` (`PAPERCLIP_SERVER_BIN` override), doctor-gate, `runtime-info.json`, signal forwarding | Rust cannot import itself in-process like TS |
| `onboard` | `-y` quickstart defaults identical to upstream (loopback:3100, local_trusted, embedded DB), writes config+secrets | interactive wizard Phase 2 |
| `doctor`, `env` | port/config/DB checks; effective env with source | checks ported 1:1 where applicable |
| `client` | reqwest client (Bearer + `x-paperclip-run-id`, one 401-recovery retry) | one client module, used by all verbs |
| `verbs/core` | context, company, agent, issue (core), goal, project, approval, activity, dashboard, token | `--json` machine output everywhere |
| `verbs/extended` (Phase 2) | cost/finance/budget, skills/teams, secrets, plugin, adapter, workspace, access/admin | gated on server surface |
| `service/install/update` (Phase 2) | systemd-user/launchd units, managed-store layout byte-compatible | file formats are contracts |

## 3. Phases with tasks, dependencies, exit criteria

### Phase 0 — Design (complete except review)

- P0.1 Research lanes (8) → workflow diagram. ✔
- P0.2 Stack vetting (live index) + ADR 0001. ✔
- P0.3 `paperclip-domain` + tests. ✔ (7 green)
- P0.4 **Independent review of choices** (2 reviewers vs design commit
  `8fcdc61`): blockers amend ADR/Cargo before build-out. ◉ running
- Exit: review findings ruled; blockers fixed in a follow-up commit.

### Phase 1 — Core parity slice (running)

Batch A (foundation, sequential — shared files):
- P1.1 `paperclip-db` migrations + connect/migrate + companies/agents/
  goals/projects store ops. Tests: temp SQLite create/allocate/get/list,
  prefix-conflict failure path. ◉ in progress (uncommitted draft)
- P1.2 db issues/comments/wakeups/runs/approvals/costs/routines/activity/
  keys store ops. Tests: checkout CAS race (two claims, one wins),
  idempotent cost replay, decide-CAS, identifier allocation sequence.
- P1.3 `paperclip-adapters`: trait + process + http + registry.
  Tests: echo-command subprocess streams + exit code; timeout kill;
  cancel kill; local HTTP stub ack; private-origin refusal w/o allowlist.

Batch B (server, depends A):
- P1.4 config + error + auth extractor + health/liveness/ready.
  Tests: loopback implicit board; agent-key auth; bad key 401; cross-tenant 404.
- P1.5 routes: companies, agents (+wake/keys/lifecycle), goals, projects.
- P1.6 routes: issues (+checkout/release/comments/children), approvals.
- P1.7 routes: costs summary/budgets, routines (+run/trigger/fire),
  activity, dashboard, openapi.json. Static UI serving.
- P1.8 heartbeat service: enqueue→execute(process adapter)→settle→
  budget hard-stop path. Test: end-to-end HTTP — create company/agent/
  issue → wake → run settles succeeded → cost recorded → issue released.
- P1.9 routines ticker (cron due-scan → enqueue). Test: 1s-cron fixture
  route produces a routine run + linked issue (test-only cadence env).

Batch C (CLI, depends B):
- P1.10 `run` launcher + `onboard -y` + `doctor` + `env`.
- P1.11 client + core verbs. Test: CLI against test server (list/create/get).

Milestone demo (P1 exit): `paperclipai run` on loopback:3100; create
company + process-adapter agent + issue via API; wake agent; echo-adapter
run succeeds; costs summary shows the charge; approvals gate a hire;
routine fires once. `cargo test --workspace`, clippy `-D warnings`,
`cargo audit` clean (or advisories recorded). Version → checkpoint tag.

### Phase 1.5 — Authenticated mode + secrets

- P15.1 Browser sessions: argon2 users, session rows, sign-up toggle,
  `GET /api/auth/get-session|profile` parity. Board claim + first-admin
  claim as locked one-shot transitions.
- P15.2 Guards: CSRF origin check (browser mutations), hostname allowlist
  (static error text), rate limit on auth endpoints.
- P15.3 Agent run JWTs: hand HS256, per-instance+company derived keys,
  run-bound recheck per request, `X-Paperclip-Run-Id` match audit.
- P15.4 Secrets: `local_encrypted` provider (aes-gcm, 0600 master key,
  HKDF purposes), company/user scopes, resolution-bound consumers,
  strict mode default in authenticated deploys. Redaction walker at all
  egress (events/logs/comments), default-deny.
- Exit: authenticated deployment on non-loopback passes floor checks:
  anon 401, cross-tenant 404, agent without responsible user 403,
  pending agent rejected, secret never in logs (grep test).

### Phase 2 — Breadth (parallelizable lanes after 1.5 seam)

- L-A Adapters: `cli_spec` configs for claude/codex/gemini/kimi/grok/
  cursor/opencode/pi/hermes-local (+resume guards, stdout usage parsers).
- L-B Live events: company WebSocket (`/api/companies/{id}/events/ws`)
  + run-event streaming endpoint; UI `LiveUpdatesProvider` compatible.
- L-C Money/admin: cost breakdowns, finance events, budget incidents UI
  surface, subscriptions lite.
- L-D CLI lifecycle: `service *`, `install/uninstall/update` (upstream
  managed-store files), TOML config compat, interactive onboard/configure.
- L-E Attachments/storage: local-disk storage provider, issue attachments.
- Exit: each lane ships behind its own tests; milestone demo = vendor CLI
  agent (any installed binary) completes a real issue end-to-end.

### Phase 3 — Extensibility

- P3.1 MCP server via `rmcp`: stdio + streamable HTTP, `paperclip_*` tools
  over the service layer (mirrors `packages/mcp-server/tools.ts`).
- P3.2 Tool gateway-lite: connections/grants/catalog minimal tables,
  profile-bound gateway endpoint with bearer tokens.
- P3.3 Plugin subprocess: NDJSON JSON-RPC host (initialize/health/shutdown/
  validateConfig/runJob/handleWebhook/executeTool), capability checker
  ported first, backoff respawn, 10s drain. Webhook deliveries graduate
  from Phase-1 rows to RPC.
- P3.4 Connectors: GitHub (remote MCP/OAuth), Slack native; REST-registry
  pattern for cheap adds. ACP adapter (acpx) + hermes/openclaw gateways.
- Exit: a demo plugin + a demo MCP client both work against the Rust host.

### Phase 4 — Long tail parity

- UI page groups beyond core (apps/tools/skills/plugins admin, cases,
  decisions, responsibilities), teams/skills catalogs, company
  import/export with secret scrubbing, environments/execution workspaces,
  native-runner protocol parity, cloud tenancy headers.
- Exit: parity checklist (feature map vs upstream `maps/`) with every gap
  either implemented or BACKLOG'd with owner decision.

## 4. Dependency graph (build order)

```text
domain ──► db ──► adapters ──┐
  └──────► db ───────────────┴─► server ──► cli (client verbs)
config/error/auth (server P1.4) before all routes
heartbeat service needs db wakeups/runs + adapters + costs_budgets
routines ticker needs db routines + heartbeat queue
static UI independent (parallel with B, joins at P1.7)
Phase 1.5 guards wrap the same extractor — extractor source enum is
designed in P1.4 so 1.5 adds variants, never rewrites handlers.
```

Parallel lanes allowed only where files are disjoint (rule 8.1): Phase-2
L-A…L-E are the fan-out points; Phase-1 batches A→B→C stay sequential
(single-writer crates, shared Cargo.toml).

## 5. Test strategy per module (rule 2.1: happy + failure paths)

| Layer | Kind | Examples |
| --- | --- | --- |
| domain | unit | status rejection, identifier grammar, budget boundary, checkout predicate truth table |
| db | integration (temp SQLite; Postgres when `PAPERCLIP_TEST_PG_URL` set) | CAS race, idempotent replay, prefix conflict, FK/check enforcement, allocation monotonicity |
| adapters | integration | real subprocess echo/fail/timeout/cancel; real HTTP stub; SSRF refusal |
| server | HTTP integration (tower oneshot + temp store) | auth matrix (anon/board/agent/cross-tenant), checkout 409 path, budget hard-stop pauses + incident, approval hire gate |
| cli | subprocess vs test server | `run` readiness probe, verb JSON shapes, bad-url failure message |

Not tested, consciously: React UI internals (upstream Vitest suite stays
with the SPA), performance claims (none made without measurement, rule 2.3).

## 6. Risks and decisions owed

| Risk / decision | Due | Mitigation now |
| --- | --- | --- |
| Dual-dialect SQL drift (SQLite vs Postgres) | Phase 1.5 review | portable subset only; PG integration test in CI when available |
| sqlx 0.9 feature/API surprises (`Any`, `install_default_drivers`) | P1.1 compile | reviewers verifying features live; compile is the check |
| utoipa 6 macro churn | P1.7 | openapi.json regenerated + diffed in test |
| Cron timezone semantics (upstream stores tz per trigger) | P1.9 | Phase-1 UTC only, tz field stored, BACKLOG'd |
| WebSocket absence breaks stock UI live updates | Phase 2 L-B | REST polling works; UI degrades to refetch, documented |
| Prompt-injection classifier fail-open vs fail-closed (upstream returns `unavailable`) | Phase 3 | explicit owner decision recorded in ADR amendment, never inherited silently |

## 7. Close-out per phase (rules 6.1–6.3)

Automated checks → docs updated → VERSION bump (task: patch; phase:
minor) → one logical commit per task → `checkpoint/<VERSION>` →
`v<VERSION>` + `gh release` at phase end after `cargo audit`.
Review gates per §3 ladder; blockers stop the line (rule 3.3).


## 8. Archive note (2026-12-09, Phase 1 landed)

Phases: 0 done, 1 done (130 tests, clippy/audit clean, TCP smoke PASS;
see docs/reviews/2026-12-09-phase1-review.md). 1.5 next.
Rollback: Phase 1 is additive in a new repository — rollback is
`git revert` of the Phase-1 commits or deleting `~/.paperclip-rs`
dev data; upstream Paperclip at ~/projects/paperclip is untouched.
No production data has been migrated yet, so no data rollback exists.
