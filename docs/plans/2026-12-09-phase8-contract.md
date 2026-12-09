# Phase 8 Contract

Status: normative for implementation lanes. Date: 2026-12-09.
Base: Rust HEAD `eacf353` on `checkpoint/0.1.8` (Phase 7 merged,
`VERSION=0.1.8`, 576 tests green per coordinator record).
Upstream reference (READ-ONLY, never edit, never run its server/DB):
`/home/michel/projects/paperclip`.
Contracts inherited: `docs/plans/2026-12-09-phase7-contract.md`
(section 5.2 documents/interactions CORE, section 5.3
heartbeat-context DEFER with re-entry terms, section 6 store swap,
section 10 deferred rows), `docs/plans/2026-12-09-phase6-contract.md`
(section 6.2 `http.fetch` design-only, section 7.3 environments
deferrals).
BACKLOG Phase 8 line (`BACKLOG.md:27`) is the scope source; this
contract narrows it to slices S1–S7 below. Everything in that line
not named here stays deferred (section 10). Handoff section 8
(`docs/handoffs/2026-12-09-handoff-phase7.md:238`) is the queue
summary; where handoff and research bodies disagree, inspected
bodies win and the divergence is recorded in the slice text.

Global constraints (every lane, non-negotiable owner rules):
(1) NEVER run destructive commands — no `rm`/`rm -rf`/truncate/
purge/`git reset`/`clean`/history rewrites at all; if something
blocks you, stop and name it unresolved. (2) Ports: tests bind
`127.0.0.1:0` ONLY; never use 3100/10000 (troll-claimed for
paperclip-rs); never lease ports. (3) DB: in-memory/temp SQLite
created by the test itself ONLY; never touch any existing
Postgres/Redis/SQLite instance; never use `DATABASE_URL`.
Tests never execute real vendor CLIs and never call real
model/cloud APIs: fake executable scripts + loopback stubs bound
to port 0 only. No real `grok` runs in lanes (coordinator-only
protocol, not this phase). `CARGO_HOME=/tmp/pl-cargo-home` for
every cargo command. Do NOT commit, do NOT `git add` anything.
Never touch untracked `.claude`/`.envrc`/`.gemini`/`.mcp.json`.
Bypass/permission gates default OFF/DENY; no fake/stub success
paths — deferred items stay loud error envelopes.
Zero new dependencies (section 2.4); default is NONE.

## 0. Decisions (normative tokens — exactly one per slice)

- S1 MCP tranche 5 to 44 tools (section 3): `MCP5_44=YES`
  (exactly 7 new tools: E1 `paperclipGetHeartbeatContext`,
  F1 `paperclipListSkills`, G3
  `paperclipGetIssueWorkspaceRuntime` +
  `paperclipWaitForIssueWorkspaceService` read-only +
  `paperclipControlIssueWorkspaceServices` loud-error-only,
  H2 `connections_search` + `connection_request`
  loud-error-only; 37 → 44, matching upstream)
- S2 interaction resolve/wake (section 4):
  `RESOLVE_WAKE=YES-GATED` (`sourceRunId` tightening FIRST,
  server resolver evaluator, terminal-once claim + post-commit
  wake enqueue; verdicts / suggest-tasks effects / governed
  branches deferred loud, section 4.5)
- S3 document follow-ups (section 5):
  `DOC_FOLLOWUPS=BOUNDED-2` (DELETE + agent locked-redirect
  IN; annotations / reference-sync / sourceTrust resolver
  OUT deferred, never stubbed)
- S4 plugin (section 6): `PLUGIN_FETCH_BIND=YES`
  (`http.fetch` strict seam IN, spawn-per-company incarnation
  binding IN, `set_plugin_config` race fix IN, lifecycle
  read/ack with migration 0018 IN; `db.*` / `secrets.resolve`
  / tools / jobs / webhooks OUT deferred)
- S5 environments hardening (section 7):
  `ENV_HARDEN=YES` (items 1–9 IN per section 7 order;
  leases sub-item of blast-radius DEFERRED, section 7.6)
- S6 grok HOME env fix (section 8): `GROK_HOME=YES`
  (heartbeat-lane `ensure_home_env`; config HOME wins; no
  invention when server HOME unset/empty)
- S7 R6 residuals (section 9): `RESIDUALS_FIT=YES`
  (webhook HMAC fire, egress read redaction,
  secret-shaped `adapter_config`, WS `runId`, OpenClaw
  `Debug` IN; PG advisory lock FIT-CONDITIONAL on owner PG
  proof; MCP `--api-key` + cron timezone LATER;
  `engine=acp` claude/codex CLOSED already-done)

## 1. Authority and evidence base

Research lanes R1–R6 (prior workflow results 1–6) plus
coordinator handoff (`docs/handoffs/2026-12-09-handoff-phase7.md`)
are the evidence base. Every load-bearing Rust claim below was
re-inspected in this contract lane at base `eacf353`; upstream
claims rest on R1/R2/R3 opened upstream bodies (file:line cited
per slice). Known research gaps carried forward explicitly:
upstream E1/F1/G3/H2 exact shapes, resolver evaluator, and
document follow-up bodies were opened by R1/R2 but not re-opened
here; the heartbeat-run route owner named in handoff section 4
(`routes_heartbeat.rs`/`routes_plugins_ui.rs`) does not exist in
the tree (`ls crates/paperclip-server/src/` — 12 `routes_*.rs`
files, none so named); this contract therefore creates
`routes_heartbeat.rs` as a NEW file (section 3.2) and records
the handoff naming as stale. Test pass claim (576) rests on
coordinator record
(`docs/handoffs/2026-12-09-handoff-phase7.md:29`:
`cargo test --workspace`: 576 passed, 0 failed; clippy clean at
`:30`), not a fresh run in this lane.

Counts at base (re-derive, do not trust prose):

| Count | Method | Observed |
|---|---|---|
| Rust MCP tools | named `#[tool(name=paperclip...)]` in `crates/paperclip-cli/src/mcp.rs` (header `:37`–`:45` confirms 37 total) | 37 |
| Upstream MCP tools | `makeTool` in `createToolDefinitions` `/home/michel/projects/paperclip/packages/mcp-server/src/tools.ts:270` | 44 |
| Server route modules | `ls crates/paperclip-server/src/routes_*.rs` | 12 files |
| Migrations | `ls crates/paperclip-db/migrations/`; `MIGRATIONS` const `crates/paperclip-db/src/lib.rs:33` | 13 (`0001`–`0013`) |
| DB store `pub async fn` | `grep -c "pub async fn" crates/paperclip-db/src/lib.rs` (incl. `connect` `:208` / `connect_memory` `:222` / `migrate` `:231`) | 130 |
| Route catalog | `ROUTE_CATALOG` `crates/paperclip-server/src/lib.rs:371`; merges `:94`–`:105` | 95 paths / 130 method-ops (research count) |
| Tests | coordinator record (above) | 576 |

Rust substrate (inspected at `eacf353`):

- MCP: 37 tools (`crates/paperclip-cli/src/mcp.rs:37` header;
  router impl `:393`, first `paperclipMe`, last
  `paperclipApiRequest` `:1027`). No heartbeat-context, skills,
  workspace-runtime, or connection-intent tools exist.
- Server wiring: `pub mod` + `app()` merges
  `crates/paperclip-server/src/lib.rs:94`–`:105` (12 route
  files); `ROUTE_CATALOG` at `:371`; `AppState` at `:44`
  (store + config + plugins + ready).
- DB: single-file `Store`
  (`crates/paperclip-db/src/lib.rs`, 130 ops);
  `MIGRATIONS` const `:33`–`:80` registers `0001`–`0013`;
  next free number is `0014`.
- Interactions: create/list only
  (`crates/paperclip-server/src/routes_mcp4.rs:70` registers
  `GET`+`POST /api/issues/{id}/interactions`; header `:24`
  states no resolve / no DELETE / no wake). Four kinds only
  (`CORE_KINDS` `routes_mcp4.rs:1170`).
- Documents: list/get/PUT/revisions/restore/lock/unlock
  (`routes_mcp4.rs:48`–`:69`); `sourceTrust` column-only,
  always NULL (header `:24`); locked PUT always conflicts
  (`:841`–`:843`).
- Plugin: production worker reader hardcodes `company_id:
  None` (`crates/paperclip-server/src/plugin_worker.rs:1262`);
  workers keyed by plugin id only (`:340`); `initialize`
  carries no company (`:594`); `http.fetch` mapped to
  `http.outbound` but unimplemented (`-32004`,
  `crates/paperclip-server/src/plugin_host.rs:44`, `:277`).
- Environments: board-only verbatim CRUD
  (`crates/paperclip-server/src/routes_environments.rs:1`
  header; `environment_to_json` `:71` always verbatim;
  `require_board_company` `:110`).
- Heartbeat env: `ctx.env = config_env(...)`
  (`crates/paperclip-server/src/services/heartbeat.rs:626`);
  `config_env` `:316` strips only `LD_*`/`DYLD_*`/
  `PAPERCLIP_RUN_TOKEN`/`PAPERCLIP_RUN_ID`.

### 1.1 Migration allocation (normative; DB lane serializes)

All new migrations land in numeric order through Lane DB only
(sole editor of `crates/paperclip-db/src/lib.rs`, including the
`MIGRATIONS` const at `:33`). No other lane creates migration
files or edits the const.

| Number | File | Slice | Tables / objects |
|---|---|---|---|
| 0014 | `0014_company_skills.sql` | S1-F1 | `company_skills` minimal catalog |
| 0015 | `0015_execution_workspaces.sql` | S1-G3 | `execution_workspaces`, `workspace_runtime_services`, `issues.execution_workspace_id` |
| 0016 | `0016_issue_question_deliveries.sql` | S2 | `issue_question_deliveries` (respond delivery rows) |
| 0017 | `0017_environments_hardening.sql` | S5 | `environments_local_driver_idx` partial unique index; `instance_settings` singleton |
| 0018 | `0018_plugin_lifecycle_inbox.sql` | S4 | `plugin_lifecycle_inbox` (lands ONLY with the section 6.5 slice; otherwise reserved and NOT landed) |

S3 needs NO migration (tables exist:
`crates/paperclip-db/migrations/0010_issue_documents.sql`).
S6/S7 need NO migration (S7 webhook reuses existing columns:
`crates/paperclip-db/migrations/0001_phase1.sql:513`).

## 2. Lane ownership and serialization

Four implementation lanes (DB, SRV, PLUG, INT). INT is an
implementation lane; it owns wiring only, never business
handlers. Exactly one lane edits
`crates/paperclip-db/src/lib.rs`: Lane DB. Only INT edits
`crates/paperclip-server/src/lib.rs`,
`crates/paperclip-adapters/src/lib.rs` (fetch-guard promotion
only, section 6.2), and
`crates/paperclip-server/src/routes_adapters.rs`.

| Lane | Owns (sole editor) | Must not edit |
|---|---|---|
| DB | `crates/paperclip-db/src/lib.rs`; `crates/paperclip-db/migrations/0014*.sql`–`0018*.sql`; read-projection redaction bodies in db `lib.rs` (S7) | any server/cli/adapters file |
| SRV | `crates/paperclip-server/src/routes_mcp4.rs` (S2+S3); NEW `crates/paperclip-server/src/routes_heartbeat.rs` (S1-E1); NEW `crates/paperclip-server/src/routes_skills.rs` (S1-F1); NEW `crates/paperclip-server/src/routes_workspaces.rs` (S1-G3 read routes); `crates/paperclip-server/src/auth.rs` (`Actor::Agent.run_id`, S2 step 1) | `lib.rs`, db `lib.rs`, `plugin_*.rs`, `routes_environments.rs`, `heartbeat.rs`, CLI |
| PLUG | `crates/paperclip-server/src/plugin_host.rs`; `crates/paperclip-server/src/plugin_worker.rs`; `crates/paperclip-server/src/routes_plugins.rs`; `crates/paperclip-server/src/routes_environments.rs` (S5); `crates/paperclip-server/src/services/heartbeat.rs` (S6 only `ensure_home_env` + call site); `crates/paperclip-server/src/services/routines.rs` + `crates/paperclip-server/src/routes_routines.rs` (S7 webhook); `crates/paperclip-server/src/routes_live.rs` (S7 WS runId); `crates/paperclip-server/src/routes_core.rs` write sites (S7 secret-shaped config only); `crates/paperclip-adapters/src/vendor/openclaw_gateway.rs` (S7 `Debug` only) | `lib.rs`, db `lib.rs`, `routes_mcp4.rs`, `auth.rs`, CLI |
| INT | `crates/paperclip-server/src/lib.rs` (pub mods, `app()` merges, `ROUTE_CATALOG`); `crates/paperclip-adapters/src/lib.rs` (`pub` promotion of `ip_is_blocked`/`guard_url` only); `crates/paperclip-server/src/routes_adapters.rs`; `crates/paperclip-cli/src/mcp.rs` (+ `client.rs`/`main.rs` only if a tool needs a new verb — none expected) | business handlers, db `lib.rs`, migrations |

New route files (SRV lane creates; INT wires): exactly
`routes_heartbeat.rs`, `routes_skills.rs`,
`routes_workspaces.rs`. No other new server files this phase.
`paperclip-domain` is NOT edited this phase: new store ops
return existing domain types (`Goal`, `Issue`) or `Value`;
`issues.execution_workspace_id` (0015) is read by SQL join in
the DB lane, not projected into domain `Issue`
(`crates/paperclip-domain/src/lib.rs:606` unchanged —
recorded deviation, section 3.5).

Serialization rules:

1. Per slice: DB lands migration + ops first; SRV/PLUG land
   handlers against the pinned signatures (section 3.6,
   4.4, 5.2); INT wires `lib.rs`/catalog/MCP tools last.
   Lanes code in parallel against pinned signatures but
   merge in that order; a lane never edits another lane's
   file to unblock itself — it reports the gap.
2. `crates/paperclip-db/src/lib.rs` and the `MIGRATIONS`
   const are single-writer (DB). Plugin entity-list company
   filter (section 6.4) changes a DB signature AND its sole
   host caller together: DB + PLUG land that pair in one
   serialized step before INT wiring.
3. `crates/paperclip-server/src/lib.rs` merges/catalog are
   single-writer (INT). SRV/PLUG handlers compile standalone
   against `AppState` before INT merges them.
4. `routes_mcp4.rs` is single-writer (SRV) for S2+S3;
   `routes_environments.rs` single-writer (PLUG) for S5.
5. Zero new dependencies (standing rule, restated): no `Cargo.toml` edits in any lane except INT
   adding `reqwest.workspace = true` to
   `crates/paperclip-server/Cargo.toml` for the section 6.2
   production fetcher (workspace already pins
   `reqwest 0.13.5`, `Cargo.toml:31`; adapters already use
   it, `crates/paperclip-adapters/Cargo.toml:13`). That is
   a reuse edge, not a new dependency. Any other new crate
   requires live crates.io verification + coordinator
   approval before use; default answer is NO.

## 3. S1 MCP tranche 5 — YES (37 → 44 tools)

Owner: SRV (routes) + DB (ops/migrations) + INT (MCP tools,
catalog). Landing order (R1): (i) DB 0014/0015 + ops;
(ii) SRV `routes_skills.rs` + `routes_heartbeat.rs` +
`routes_workspaces.rs`; (iii) INT merges + catalog rows +
MCP forwarders. `paperclipGetHeartbeatContext` forwards only
once `routes_heartbeat.rs` has merged;
`paperclipGetIssueWorkspaceRuntime` /
`paperclipWaitForIssueWorkspaceService` read the heartbeat
route's `currentExecutionWorkspace` after G3-read lands.
`paperclipControlIssueWorkspaceServices`,
`connections_search`, `connection_request` ship
loud-error-only until their server lanes exist (below) —
never fake success.

The 7 new tools (upstream
`/home/michel/projects/paperclip/packages/mcp-server/src/tools.ts:270`
`createToolDefinitions`, 44 total; Rust has 37; diff is
exactly these 7, no Rust extras):

| # | Tool | Slice | Behavior this phase |
|---|---|---|---|
| 1 | `connections_search` | H2 | MCP-side loud error only (section 3.5) |
| 2 | `connection_request` | H2 | MCP-side loud error only (section 3.5) |
| 3 | `paperclipListSkills` | F1 | `GET /api/companies/{cid}/skills` (section 3.3) |
| 4 | `paperclipGetHeartbeatContext` | E1 | `GET /api/issues/{id}/heartbeat-context` (section 3.2) |
| 5 | `paperclipGetIssueWorkspaceRuntime` | G3 | read `currentExecutionWorkspace` (section 3.4) |
| 6 | `paperclipControlIssueWorkspaceServices` | G3 | loud error only (section 3.4) |
| 7 | `paperclipWaitForIssueWorkspaceService` | G3 | read-only poll, honest timeout shape (section 3.4) |

MCP forwarding reuses existing helpers
(`forward_get`/`forward_post` `mcp.rs:116`,
tool-error envelope `mcp.rs:282`); INT owns `mcp.rs`.
Parameter names mirror upstream zod schemas (R1 evidence);
server validates (existing CLI convention, `mcp.rs:49`).

### 3.2 E1 heartbeat-context bounded read-model (SRV)

NEW file `crates/paperclip-server/src/routes_heartbeat.rs`,
pinned `pub fn routes() -> axum::Router<AppState>`, route
`GET /api/issues/{id}/heartbeat-context`, handler
`get_heartbeat_context(State, Actor, Path<String>,
Query<HeartbeatContextQuery>)` with `wakeCommentId`
optional query. Gates mirror issues siblings: load issue
first (`load_issue` pattern
`crates/paperclip-server/src/routes_issues.rs:111` family;
malformed UUID → 404; `Actor::None` → 401; cross-company →
404 via `require_company`). This discharges Phase 7 section
5.3 re-entry: SRV owns the new file (approved new-file split,
not `routes_issues.rs` annexation) and DB owns the ops.

Tier-1 sub-reads (all read-only, existing tables):

- issue subset from domain `Issue` (`id`/`identifier`/
  `title`/`description`/`status`/`priority`/`projectId`/
  `goalId`/`parentId`/`assigneeAgentId`/`assigneeUserId`/
  `updatedAt`); ancestors via new recursive-CTE op
  (`parent_id` exists); project + goal via existing
  `get_project` (`crates/paperclip-db/src/lib.rs:711`) /
  `get_goal` (`:668`) with default-goal fallback (pinned
  deviation, section 3.6 note); comment cursor via new op;
  wake comment via new single-comment op with issue-match
  guard (mismatched `wakeCommentId` → omitted, never leaked);
- `continuationSummary` via new by-key op, key pinned to
  Rust `SYSTEM_KEYS[0]` = `"continuation-summary"`
  (`crates/paperclip-server/src/routes_mcp4.rs:292`);
  `currentExecutionWorkspace`: `null` until G3-read (0015)
  lands in the same slice, then the real compact value;
  relations `blockedBy`/`blocks` tier-1b via new op over
  `issue_relations`
  (`crates/paperclip-db/migrations/0001_phase1.sql:218`)
  with cross-company nodes suppressed (404-equivalent
  omission, no existence leak — R6 attack path (a)).

Pinned tier-1 shape (omission vs null, normative):
Domain-absent keys `titleNeedsGeneration`/`workMode`/`channelId`/
`channelPath`/`kvLabels`/`resultSchemaRef`/`schemaBlocks`
OMITTED (no domain columns); `blockerAttention`/
`reviewAttention`/`scheduledRetry` OMITTED (optional
upstream keys); `activeRecoveryAction: null`,
`attachments: []`, `planReviewContext: null`,
`documentReviewContext: null`,
`taskQuestionContext` empty-shape `{}`,
`continuationSummary` object-or-null,
`currentExecutionWorkspace` object-or-null (Phase 7 section
5.3 deferred-field list accepted verbatim, plus tier-1b
relations). Explicitly DEFERRED (loud, not fake-null beyond
the pinned shape): low-trust sanitize +
`runRedactions.redactForIssue` final pass (prompt-injection
MUST-gate D from R6 — handler MUST NOT feed relations/
comments into any prompt path this phase; read-model only),
recovery-action revalidation, plan/document/task-question
contexts. Authz MUST-gates (R6): every sub-read
(company-bound; ancestors/relations re-checked per node;
cursor `(issue, company)`-bound; agent non-assignee gets
the same load gates as siblings.

### 3.3 F1 skills catalog (DB 0014 + SRV)

Migration `0014_company_skills.sql`: `company_skills`
(`id`, `company_id` FK cascade, `key`, `slug`, `name`,
`description`, `markdown`, `categories_json` (TEXT JSON),
`sharing_scope`, `created_at`, `updated_at`,
`UNIQUE(company_id, key)`). Route in NEW
`routes_skills.rs`: `GET /api/companies/{cid}/skills`
(company gate `require_company`; non-UUID `cid` → 400 per
environments precedent). MCP `paperclipListSkills`
(`{companyId?}`) forwards here. Explicitly OUT: detail/
categories/catalog/sources/versions/fork/test-inputs
routes and the 7652-line upstream service port; no
ingest/reconcile in this phase (rows arrive via
`insert_company_skill` op for tests/seeding only through the
store, never a public POST route this phase).

### 3.4 G3 workspace-runtime read tier (DB 0015 + SRV)

Migration `0015_execution_workspaces.sql`:
`execution_workspaces` minimal compact-mirror columns,
`workspace_runtime_services` minimal columns, plus
`ALTER TABLE issues ADD COLUMN execution_workspace_id TEXT`
(nullable). NEW `routes_workspaces.rs` read routes only:
`GET /api/execution-workspaces/{id}` (company-bound via
workspace `company_id`; cross-company → 404) and list under
company if trivially shared with get — pin: get-one ONLY
this phase (list deferred, recorded). Heartbeat
`currentExecutionWorkspace` wires to
`get_execution_workspace_for_issue` once 0015 lands.
MCP tier-1: `paperclipGetIssueWorkspaceRuntime` (extract
`runtimeServices`) + `paperclipWaitForIssueWorkspaceService`
read-only 1s poll of heartbeat-context with upstream
timeout shape `{timedOut: true, ...}` (honest, no fake
ready). DEFERRED execution semantics:
`paperclipControlIssueWorkspaceServices` (start/stop/
restart spawns real commands upstream) returns the MCP
loud-error envelope this phase; no runtime-command routes,
no argv/cwd runner, no fake success. Re-entry needs a
command-runner contract (argv/cwd/timeout/audit/budget).

### 3.5 H2 connection-intents MCP-side only (INT)

NO server routes, NO tables, NO new ops this phase.
INT adds `connections_search` / `connection_request` MCP
tools mirroring upstream outside-heartbeat behavior
exactly: when env endpoint/token
(`PAPERCLIP_RUNTIME_TOOLS_CONNECTIONS_SEARCH_URL` /
`..._CONNECTION_REQUEST_URL` + token) is absent, return
loud error `available only inside an active Paperclip
heartbeat run` (upstream `tools.ts:64`); when present,
this phase STILL returns the same loud error (no runtime
host slice) — recorded as deferred-behind-env, never a
substituted control-plane key and never fake success.
Schemas pinned from R1 (`query` max 4000 default `''`;
`service` 1..120, `toolNames` 1..20 unique). Re-entry
anchor exists: `set_run_token`
(`crates/paperclip-db/src/lib.rs:3336`) +
`get_run_token_row` (`:3362`) for a later
claims-validation slice. Full intent service (1801 lines
upstream) explicitly OUT.

### 3.6 S1 pinned store ops (DB lane; signatures normative)

All in `crates/paperclip-db/src/lib.rs` `Store` impl,
sqlx `Any` style of `get_issue` (`:794`). Existing ops
reused unchanged: `get_issue:794`, `get_project:711`,
`get_goal:668`, `list_comments:995`.

```rust
pub async fn list_issue_ancestors(&self, issue_id: Uuid)
    -> StoreResult<Vec<Value>>; // recursive CTE, root-first {id,identifier,title,status,priority}
pub async fn get_comment_cursor(&self, issue_id: Uuid)
    -> StoreResult<Value>; // {totalComments, latestCommentId, latestCommentAt}; deleted_at IS NULL
pub async fn get_default_company_goal(&self, company_id: Uuid)
    -> StoreResult<Option<Goal>>;
pub async fn get_issue_comment(&self, comment_id: Uuid)
    -> StoreResult<Option<Value>>; // single row; SRV applies issue-match guard
pub async fn get_issue_relation_summaries(&self, issue_id: Uuid)
    -> StoreResult<Value>; // {blockedBy: [], blocks: []}; cross-company suppressed in SQL
pub async fn get_issue_document_by_key(&self, issue_id: Uuid, key: &str)
    -> StoreResult<Option<Value>>; // {key,title,body,latestRevisionId,latestRevisionNumber,updatedAt}
pub async fn list_company_skills(&self, company_id: Uuid, q: Option<&str>)
    -> StoreResult<Vec<Value>>;
pub async fn insert_company_skill(&self, company_id: Uuid, key: &str, name: &str, markdown: &str)
    -> StoreResult<Uuid>;
pub async fn get_company_skill(&self, company_id: Uuid, skill_id: Uuid)
    -> StoreResult<Value>;
pub async fn get_execution_workspace(&self, id: Uuid, include_runtime_services: bool)
    -> StoreResult<Option<Value>>;
pub async fn list_execution_workspaces(&self, company_id: Uuid)
    -> StoreResult<Vec<Value>>; // store completeness; no list ROUTE this phase (3.4)
pub async fn get_execution_workspace_for_issue(&self, issue_id: Uuid)
    -> StoreResult<Option<Value>>; // via issues.execution_workspace_id (0015)
```

Pinned deviation: `get_default_company_goal` = earliest
goal in company (`ORDER BY created_at ASC, id ASC LIMIT 1`,
`None` if none) — upstream `getDefaultCompanyGoal` body was
not opened (R1 unresolved); DB lane implements this Rust
definition and records it; if upstream parity is later
required, the op body changes, signature does not.

## 4. S2 interaction resolve/wake — YES-GATED

Owner: SRV (`routes_mcp4.rs` resolve handlers + `auth.rs`
run-id) + DB (claim ops + 0016) + INT (catalog rows only;
no new MCP tools this slice). Order is normative:
`sourceRunId` tightening FIRST (step 1), then evaluator +
claim + wake (step 2). Wake→enqueue→queued run→vendor
spend is a budget-spend path (R6): no wake ships before
step 1 tests pass.

### 4.1 Step 1 — sourceRunId tightening (SRV; no migration)

Root cause (inspected): `Actor::Agent` has no run id
(`crates/paperclip-server/src/auth.rs:102`); `run_token_actor`
verifies the run (`:410` status queued|running|
scheduled_retry, header mismatch `:431`) then discards
`run_id` via `agent_actor` (`:455`). Body-supplied
`sourceRunId` today: parse
`crates/paperclip-server/src/routes_mcp4.rs:1960`;
company check `:2125`; agent-match ONLY
`ask_user_questions` + agent `:2128`.

Pinned change:

- `Actor::Agent` gains `run_id: Option<Uuid>` (SRV edits
  `auth.rs`; `agent_actor` sets `None`, run-token path sets
  `Some(run_id)` — Some ONLY via the run-token path).
  All `Actor::Agent` constructions/matches updated by SRV
  in the same slice (matches use `..` where run is
  irrelevant; compiler finds the rest).
- Create enforcement (after authorship,
  `routes_mcp4.rs:2076` site): if `run_id == Some(run)`:
  body `sourceRunId` must be absent-or-equal else 422;
  stored value is the actor run. If `run_id == None`
  (API-key agent): the existing agent-match check extends
  to ALL kinds (body run's `agent_id` must equal actor
  agent, company match still required). Board-created rows
  keep the body value (upstream parity).
- Resolve enforcement (section 4.2): agent resolve
  requires `Some(run_id)` else 422
  `interaction_run_attribution_required` (upstream
  evaluator parity, R2). API-key-only agents therefore
  cannot resolve; board can. This is the pinned owner
  decision (R2 option 1); MCP create forwarding unchanged,
  resolve has no MCP tool this phase so no CLI break.
- `resolved_by_run_id` stamps the actor run (column exists
  `crates/paperclip-db/migrations/0011_issue_thread_interactions.sql:24`;
  status/result cols `:12`,`:26` — no migration for step 1).

### 4.2 Step 2 — resolve endpoints + evaluator (SRV + DB)

New routes in `routes_mcp4.rs` (SRV sole editor), all
`POST /api/issues/{id}/interactions/{interactionId}/<verb>`:
`accept`, `reject`, `respond`, `withdraw`, `dismiss`,
`skip`, `cancel`. Handler order pinned (R2): `load_issue`
(`routes_mcp4.rs:166`) → scoped interaction fetch →
resolver evaluator → tx guarded claim → post-commit wake
→ `log_activity_best_effort` (`:130` family). Upstream wire
anchors (R2, opened): accept `issues.ts:19084`, reject
`:19429`, respond `:19548`, withdraw `:19744`, dismiss
`:19783`, skip `:19809`, cancel `:19889`; schemas
`validators/issue.ts:2362` (accept), `:2425` (reject),
`:2453` (respond), `:2432` (skip/cancel/withdraw).

Pure evaluator port (SRV, in `routes_mcp4.rs` or a private
sibling fn — no new file): `evaluate_resolver_audience`
porting upstream
`issue-thread-interaction-resolution.ts:208` (system allow;
user addressee-mismatch 403 `interaction_addressee_mismatch`;
creator-excluded; agent missing-run 422; governed-action
403; `human_only` + relayed-human exception
`:169`; addressee/agent mismatch; creator-or-sourceRun
excluded; review restriction). Denial codes per upstream
`:9`. Server-evaluated effective policy ONLY — client
`continuationPolicy` never trusted for wake (R6 gate (c));
stored `effective_resolver_policy` columns
(`0011...sql:15`) are the input, recomputed server-side
where upstream `resolveInteractionPolicy` forces
`human_only` for governed actions.

Kind coverage this phase (pinned):

| Verb | Kinds IN | Result / status |
|---|---|---|
| accept | `request_confirmation`, `request_checkbox_confirmation` | `{version:1,outcome:"accepted",selectedOptionIds?}` → `accepted` |
| reject | same two | `{version:1,outcome:"rejected",reason}` → `rejected` (`reason` required when payload `rejectRequiresReason`) |
| respond | `ask_user_questions` | `{version:1,answers,summaryMarkdown}` → `answered` + delivery row (0016) |
| withdraw | any (creator/assignee/board gate) | administrative outcome → `cancelled` |
| dismiss | any, board-only | `dismissedAt` only (status stays pending upstream semantics — pin: set `dismissed_at`+`dismissed_by_user_id`, no status change, no wake) |
| skip | app-question cards (`ask_user_questions`) | skipped outcome → `cancelled` |
| cancel | `ask_user_questions` only | → `cancelled` |

Deferred verbs/kinds (loud 422 `unprocessable`, never
stub success): `verdicts` endpoint entirely (kind
`request_item_verdicts` absent from `CORE_KINDS`
`routes_mcp4.rs:1170`); accept on `suggest_tasks`
(task-creation-in-tx effects deferred — claim-without-effects
would be fake success, so 422); governed
`toolAction`/`secretProposal` accept/reject branches (no
Rust tables → 422). `flip_stale_targets` verdict-target
residual follows the verdicts deferral (section 5).

### 4.3 Wake enqueue (SRV; post-commit only)

After a successful claim commit ONLY, SRV calls existing
`enqueue_wakeup` (`crates/paperclip-db/src/lib.rs:1312`)
for the assignee with payload `{issueId, interactionId,
interactionKind, interactionStatus, sourceCommentId,
sourceRunId, mutation: "interaction"}` and idempotency key
`interaction:{id}:{status}` (upstream
`queueResolvedInteractionContinuationWakeup` R2;
Rust precedent `routes_core.rs` agent wakeup). Gates
(all MUST hold, else no wake — silent no-wake is correct,
never an error to the resolver): issue open + assignee
present; server-evaluated policy allows (`wake_assignee`,
or `wake_assignee_on_accept` + accepted/answered);
terminal-once CAS already ensured by the claim op;
`enqueue_wakeup_inner` assignee check kept (db `:1384`
family). Per-verb wake applicability mirrors upstream
call sites (R2): accept/reject wake; respond does NOT wake
via this path (delivery row instead); skip wakes only
app-question cards; verdicts N/A this phase. Wake failure
after commit is logged, never rolls back the resolution
(resolution is durable; replay via idempotency key is
safe). Budget note: queued runs still spend up to cap
(R6) — gates (a)–(d) above are the authz bound; the
100-queue cap is backstop, not authz.

### 4.4 S2 pinned store ops + migration (DB lane)

Migration `0016_issue_question_deliveries.sql`:
`issue_question_deliveries` (`id`, `company_id`, `issue_id`,
`interaction_id`, `answered_by_agent_id`, `answered_by_user_id`,
`result_json`, `created_at`; FKs cascade). Respond inserts
one row in the claim tx. Delivery CONSUMER (forwarding into
a live run prompt) DEFERRED explicitly — row persistence is
the bounded slice; no fake delivery claim in responses.

```rust
pub async fn get_interaction(&self, company_id: Uuid, issue_id: Uuid, interaction_id: Uuid)
    -> StoreResult<Option<Value>>; // scoped fetch; SRV evaluator consumes columns incl. policies/addressees/source_run_id
pub async fn claim_interaction_resolution(&self, company_id: Uuid, issue_id: Uuid, interaction_id: Uuid,
    new_status: &str, result_json: &str,
    resolved_by_agent_id: Option<Uuid>, resolved_by_run_id: Option<Uuid>, resolved_by_user_id: Option<String>,
    stamp: &str) -> StoreResult<Option<Value>>; // UPDATE ... WHERE status='pending'; None = already resolved (409)
pub async fn insert_question_delivery(&self, company_id: Uuid, issue_id: Uuid, interaction_id: Uuid,
    answered_by_agent_id: Option<Uuid>, answered_by_user_id: Option<String>, result_json: &str)
    -> StoreResult<Uuid>;
```

Dismiss uses a separate pinned op (no status claim):
`pub async fn dismiss_interaction(&self, company_id: Uuid,
issue_id: Uuid, interaction_id: Uuid, dismissed_by_user_id: String,
stamp: &str) -> StoreResult<Option<Value>>;`
(`UPDATE ... SET dismissed_at/dismissed_by_user_id WHERE
dismissed_at IS NULL`; concurrent double-dismiss → second
409). Claim tx composition (respond): claim + delivery
insert in ONE tx via pool in SRV handler using
`claim_interaction_resolution` executor variant — pin: DB
provides `claim_interaction_resolution_tx` taking
`&mut sqlx::AnyConnection` executor with identical params;
SRV composes claim+delivery atomically. (DB lane picks
exact executor generic shape; params/statuses above are
normative.)

### 4.5 S2 tests (SRV)

In-module `routes_mcp4` tests (in-memory SQLite, loopback
board peer; agent-resolve tests construct run-token actors
in-process — Bearer API-key resolve must 422 per 4.1):
create tightening (Some-run mismatch 422, absent stores
actor run, None-run foreign-agent 422 all kinds, board body
kept); evaluator matrix (addressee mismatch, creator,
missing-run, human_only relayed exception); claim-once
(concurrent double-resolve → one 200, one 409, one wake);
wake gating (policy off → no run; on → one queued run with
pinned payload/idempotency; replay → still one);
per-verb happy paths + deferred-kind 422s (verdicts route
absent → 404, suggest_tasks accept 422, governed 422);
dismiss board-only; cross-company 404 everywhere.

## 5. S3 document follow-ups — BOUNDED-2

Owner: SRV (`routes_mcp4.rs` only). NO migration. Handlers
keep the existing raw-pool tx pattern of the file (Phase 7
S3 store swap deliberately did not cover `routes_mcp4.rs`;
no Store-op pinning for documents this phase beyond 3.6
by-key read).

IN (5.1) DELETE document: `DELETE
/api/issues/{id}/documents/{key}` board-only (agent → 403,
anonymous → 401; board gate before load per upstream
parity R2). Missing key → 404 `{ok:true}`? NO — pin Rust
shape: missing → 404 (existing crate convention; upstream
404 `{ok:true}` divergence recorded). Locked → 409.
Success: one tx deletes `issue_documents` + `documents`
(+ revisions cascade) and calls `flip_stale_targets`
(`routes_mcp4.rs:532`) with null revision id (upstream
expire semantics R2); respond `{ok:true}` 200. Cross-
company → 404 (load-first). No wake, no reference-sync.

IN (5.2) Agent locked-redirect: in `upsert_document`
(`routes_mcp4.rs:751`), when existing doc is locked AND
actor is Agent AND `baseRevisionId` absent: create a NEW
document under the next free key (pinned algorithm: try
`key`, then `key-2`, `key-3`, … in same issue+company
until free; bounded retries 3 then 409) with the submitted
title/body as rev 1; respond 201 with
`redirectedFromLockedDocument: <original key>` added to
the normal document shape; `flip_stale_targets` runs for
the NEW key. Board locked → 409 unchanged. Agent locked
WITH `baseRevisionId` → 409 locked (explicit, no redirect).
Upstream `nextAvailableDocumentKey` body not opened (R2
call-site only) — algorithm above is the pinned Rust
definition; signature/response pin is normative, internal
naming is not.

OUT-DEFERRED explicit (section 10 register; NO stubs, NO
routes registered): annotations wholesale (upstream
1472-line service + tables + anchor remap; remap hook
deliberately absent from PUT/restore); reference-sync
(`issue_references` table + parser + PUT/restore/DELETE/
annotation call sites — needs own migration next phase);
`sourceTrust` resolver (column stays always NULL,
`routes_mcp4.rs:318` family; resolver depends on low-trust
quarantine substrate); verdict-target stale-flip (follows
verdicts kind deferral, 4.2). Already-shipped not
follow-ups: list/get/revisions/restore/lock/unlock,
stale-flip on PUT for confirmation kinds.

## 6. S4 plugin — FETCH-BIND-YES

Owner: PLUG (`plugin_host.rs`, `plugin_worker.rs`,
`routes_plugins.rs`) + DB (`set_plugin_config` body,
entity-list filter, 0018) + INT (`reqwest` edge, guard
promotion). Upstream truth (R3): upstream workers are
spawned once per plugin, NOT per company; spawn-per-company
here is the OWNER-SET divergence collapsing upstream
single-company invocation scope to a process binding. This
contract implements the owner divergence, never claims
upstream parity for it.

### 6.1 http.fetch strict seam (PLUG + INT)

Seam on `PluginHost` (beside store, `plugin_host.rs:157`
family): `fetcher: Option<Arc<dyn HttpFetcher>>`. New
`http.fetch` dispatch arm BEFORE the catch-all
(`:277` `-32004`): capability gate FIRST (`http.outbound`,
mapped `:985`; precedent `handle_state` capability-first),
then `None` seam → loud `METHOD_NOT_IMPLEMENTED -32004`,
`Some` seam → fetch. Wire shape upstream-tested:
params `{url, init?}`, result `{status, statusText,
headers, body}`. INT promotes adapters SSRF guard to
`pub` (`ip_is_blocked` `crates/paperclip-adapters/src/lib.rs:1006`,
`guard_url` `:1046` — currently crate-private; single-source
promotion preferred over local copies, drift recorded R3).

Production fetcher (owner-strictest, R3/R6 MUST-gates):
http/https only; reject-any-non-public (adapters
`guard_url` semantics — STRICTER than upstream
filter-to-safe; divergence named in code); pin first
resolved IP via reqwest `resolve` (no DNS TOCTOU);
`Policy::none` redirects + proxy env stripped (`no_proxy`);
30s total timeout; 1MiB body cap STREAMED (exceed → loud
error, NO truncation, NEVER upstream 200MB); metadata IP
unconditional; `allow_private` hard-false (no plugin
opt-in); URL userinfo REJECTED (stricter than upstream,
named divergence). Tests: injected loopback stub fetcher
(`127.0.0.1:0`) for seam happy-path ONLY; guard unit tests
on literals incl. `::ffff:127.0.0.1` blocked /
`::ffff:8.8.8.8` allowed (precedent adapters `:1454`);
prod fetcher against loopback must REFUSE (assert refusal,
never success). Explicit non-claim: worker egress otherwise
unsandboxed — fetch gate ≠ network isolation (R6).

### 6.2 Spawn-per-company binding (PLUG)

Design (R3): key workers by `(plugin_id,
Option<company_id>)` keeping one `None` instance/global
incarnation (today `HashMap<String, WorkerRecord>`
`plugin_worker.rs:340`); `initialize` gains `companyId` +
that company's config (`:594` site; `{}` bootstrap when no
row); production reader ctx (`:1262` `company_id: None`)
becomes `Some(bound company)` for per-company incarnations
so existing ctx checks go live; `call_api` routes by
existing `company_id` plumbing (`plugin_worker.rs:122`,
`routes_plugins.rs:298` family) to the matching
incarnation. Host→worker `PluginApiRequest.company_id`
never conflated with worker→host binding (existing comment
`:1255` preserved).

New live checks (all MUST, R3/R6): `state.*` scope check
(bound-company incarnation may only use
`scopeKind=company`+own `scopeId`; today self-asserted,
`plugin_host.rs:358` no ctx param — add bound check);
`events.subscribe` filter `companyId` =
`requestedCompanyScope` check (today unchecked,
`:638` family; wildcard never granted); `events.emit`
companyId fill-if-absent / deny-if-disagrees (today
required self-asserted `:727` family); `config.get`
global fallback only for `None` incarnation (existing pin
`plugin_host.rs:1651` family: None never falls to params).
Crash/stop isolation per incarnation (A crash leaves B
Running; budgets independent). `configChanged` delivery:
after persist in `set_plugin_config` route
(`routes_plugins.rs:130` family), PLUG sends
`configChanged` to affected incarnations; on
`METHOD_NOT_IMPLEMENTED` restart that incarnation
(upstream parity R3). Regression (R3): fake worker echoes
init `companyId`; A/B coexistence; cross-company params →
`-32099`; `state(scopeId=B)` from A denied; `emit(B)` from
A denied; `call_api(A)` reaches A only; `None` behavior
unchanged.

### 6.3 set_plugin_config race fix (DB; signature unchanged)

Confirmed race (`crates/paperclip-db/src/lib.rs:3609`:
SELECT `:3620` then UPDATE/INSERT in tx; PK
`crates/paperclip-db/migrations/0013_plugin_configs.sql:12`):
concurrent first-writes both INSERT, loser surfaces 500.
Fix: single atomic `INSERT ... ON CONFLICT(plugin_id,
company_id) DO UPDATE SET config_json=excluded.config_json,
updated_at=excluded.updated_at` (`created_at` insert-only),
drop tx. Signature
`set_plugin_config(&self, plugin_id: &str, company_id: Uuid,
config: &Value) -> StoreResult<()>` UNCHANGED. Test:
concurrent join two first-writes → both Ok, one row;
sequential upsert regression stays green. (SQLite/PG
`ON CONFLICT` syntax identical for this shape; DB lane
confirms single-engine target in-body — R3 unresolved.)

### 6.4 entities.list company filter (DB+PLUG serialized)

Current `list_plugin_entities` (`db lib.rs:3942`) has NO
company param (upsert does, `:3861`). Pinned new signature
(DB lane; PLUG caller `handle_entities` updated same step,
section 2 rule 2):

```rust
pub async fn list_plugin_entities(&self, plugin_id: &str, company_id: Option<Uuid>,
    scope_kind: Option<&str>, scope_id: Option<&str>, entity_type: Option<&str>,
    external_id: Option<&str>, limit: i64, offset: i64)
    -> StoreResult<Vec<PluginEntityRow>>; // company_id filter added; None = instance rows only (coalesce '' precedent in upsert)
```

Bound incarnation passes `Some(bound)`; `None` incarnation
passes `None` (never another company's rows).

### 6.5 Lifecycle read/ack slice IN; rest OUT

IN (bounded): migration `0018_plugin_lifecycle_inbox.sql`
(`plugin_lifecycle_inbox`: `id`, `plugin_id`, `company_id`,
`kind`, `payload_json`, `acked_at`, `created_at`; DB lane)
+ store ops `list_plugin_lifecycle(&self, plugin_id: &str,
company_id: Uuid) -> StoreResult<Vec<Value>>` and
`acknowledge_plugin_lifecycle(&self, plugin_id: &str,
company_id: Uuid, inbox_id: Uuid) -> StoreResult<bool>`
(false = unknown → loud error envelope, never fake ack) +
host methods `events.listLifecycle` /
`events.acknowledgeLifecycle` behind bound-company ctx,
capability `events.subscribe` (today `-32004`
`plugin_host.rs:1583` family). Producer (core-domain
publication) DEFERRED — inbox rows in tests seeded via
store ops; empty inbox honestly returns `[]`.

OUT-DEFERRED (stay `-32004` loud behind caps): `db.*`
(no per-plugin PG namespaces; `manifest.js` execution is
owner NO-GO discovery-only — no honest bounded slice);
`secrets.resolve` (design-ready per R3 — bound-company +
`secrets.read-ref` + binding lookup — but Rust
`secret_ref` binding audit unproven; impl deferred until
DB/PLUG audit names bound rows; stays `-32004`);
tools (host→worker `executeTool` direction; manifest has
no `tools` field `plugin_host.rs:112` — not a worker→host
method); jobs (host→worker `runJob`; manifest has no
`jobs` field/store); webhooks (NO worker→host surface
exists upstream — nothing to implement); npm install +
`manifest.js` exec (supply-chain decision pending;
discovery-only parse stays).

## 7. S5 environments hardening — YES

Owner: PLUG (`routes_environments.rs` handlers) + DB
(store sigs, 0017). Baseline errors today (inspected):
verbatim reads (`environment_to_json`
`routes_environments.rs:71`), `require_board` only
(`:110`), no enums, rename rejected (`:279` family per R4),
unconditional DELETE (`:325` family). Implement in R4
priority order: (1) items 1+2 together, (2) item 4 enums,
(3) items 5+9 store+handler, (4) item 7 index (0017),
(5) item 6 blast split, (6) item 8 cloud floor last.
Local-implicit board MUST remain verbatim full reader or
`crud_happy_path` breaks (R4 guard).

1. Restricted-view redaction (handler-only):
   `present_for_read(actor, row)` — full iff Board
   `LocalImplicit` OR `instance_admin` (fields
   `crates/paperclip-server/src/auth.rs:62`); else
   `config:{}`, `envVars:{}`, `metadata:null` (+
   `pluginDriver` derived from config, strip
   sandbox-probe metadata key). Stored row never mutated.
2. Instance-admin writes (handler-only):
   `require_instance_admin` (Board + LocalImplicit|
   instance_admin else 403) on POST/PATCH/DELETE
   (replaces bare `require_board` there; reads keep item 3).
3. Read org-access gate (with item 1): GET list/get =
   full OR memberships non-empty OR `company_scope.is_some()`
   else 403 (today any board reads verbatim).
4. Enums + strict (handler-only): driver ∈
   {local,ssh,sandbox,plugin} REQUIRED on create;
   status ∈ {active,archived} default active (archived
   allowed on create; `paused` → 422); unknown top-level
   keys → 422 (today ignored).
5. Rename (DB+handler, NO migration beyond 0017):
   `update_environment` gains `name: Option<&str>` first
   param (pinned new signature below); duplicate-name
   (exclude self) → Conflict 409; handler validates via
   existing `required_name` rules.
6. Blast-radius DELETE (split): (a) NOW handler+store:
   `driver=local` → 409 blocked (GET blast-radius route
   `GET /api/environments/{id}/blast-radius` IN with
   `{canDelete, deleteBlockedReasons}` in handler-local
   JSON — `ApiError` emits `{error}` only
   (`crates/paperclip-server/src/error.rs:90` family), so
   DELETE-blocked 409 body is handler-local
   `{error, deleteBlockedReasons:[...]}`; no error.rs edit);
   successful DELETE keeps `{ok:true}` (recorded divergence
   vs upstream removed-row — owner call deferred, R4).
   (b) After 0017: `instance_default` reason when
   `instance_settings.default_environment_id` = this id.
   (c) DEFERRED: `pending_sandbox_cleanup` /
   `reusable_sandbox_lease` reasons (no leases table;
   omitted from reasons, recorded — never fake-zero-count
   claims in docs).
7. Single-local backstop (0017): `CREATE UNIQUE INDEX
   environments_local_driver_idx ON environments(driver)
   WHERE driver='local';` + map violation to existing
   Conflict message in create/update (today check-then-
   insert only, `db lib.rs:3420` family; unique-map at
   `:3448` would mislabel — fix both paths).
8. Platform floor (handler-only + config signal): cloud
   signal = `PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN` or
   `PAPERCLIP_MANAGED_CONFIG` present via `AppState.config`
   (`lib.rs:46`); secret-like config keys stripped on read
   for ALL readers on platform rows (recursive key pattern
   per R4); `metadata.managedByPaperclip=true` create →
   422 (cloud); sandbox-probe key → 422 always; patch
   platform row (non-marker-clear) → 403. Non-cloud behavior
   unchanged.
9. Null-clearing patch (DB+handler): distinguish absent vs
   null (`Option<Option<T>>` at handler → DB clear flags);
   `description:null` clears to NULL; `metadata:null`
   clears to `'{}'` stored (presentation redaction shows
   null per item 1; stored `{}` vs upstream null recorded).
10. Managed-sandbox-only hiding: WITH 0017
    `instance_settings.experimental_json` flag; list hides
    `local`, get → 404 when on. Lands only with 0017;
    writes unaffected.

0017 `instance_settings`: (`id` singleton PK=1,
`singleton_key UNIQUE`, `default_environment_id` nullable,
`general_json` TEXT `'{}'`, `experimental_json` TEXT
`'{}'`). Pinned DB signature changes (DB lane):

```rust
pub async fn create_environment(&self, name: &str, description: Option<&str>,
    driver: &str, status: Option<&str>, // NEW: None=>active; validated by handler enum
    config: &Value, env_vars: &Value, metadata: &Value)
    -> StoreResult<EnvironmentRow>;
pub async fn update_environment(&self, id: Uuid, name: Option<&str>,
    description: Option<Option<&str>>, driver: Option<&str>, status: Option<&str>,
    config: Option<&Value>, env_vars: Option<&Value>, metadata: Option<Option<&Value>>)
    -> StoreResult<EnvironmentRow>; // outer None=keep; inner None w/ clear semantics per handler (DB distinguishes via separate clear_* bools if simpler — params normative, encoding DB's choice recorded in body)
pub async fn get_instance_settings(&self) -> StoreResult<Value>;
pub async fn set_instance_default_environment(&self, environment_id: Option<Uuid>)
    -> StoreResult<()>; // 0017 singleton upsert; handler gate = instance-admin (item 2)
```

Callers updated same-step: `routes_environments.rs` (PLUG)
all create/update sites; compiler finds test callers.
Item 10 flag read via `get_instance_settings`.

## 8. S6 grok HOME env fix — YES (heartbeat lane)

Owner: PLUG (`crates/paperclip-server/src/services/heartbeat.rs`
only). Problem chain (inspected): `ctx.env =
config_env(...)` at `heartbeat.rs:626`; `config_env` `:316`
passes `HOME` only if agent config sets it. Every spawn path
`env_clear()`s then applies PATH + `ctx.env` verbatim (CLI/ACP/
process lanes, R5) — server `HOME` never reaches grok unless
config sets it; handoff caveat
(`docs/handoffs/2026-12-09-handoff-phase7.md:224`: 4.4B driver
manually injected HOME for `~/.grok/auth.json`). Failure stays
loud settle error, fail-closed — keep that when HOME absent.

Pinned fix: pure helper `ensure_home_env(env: &mut
BTreeMap<String,String>, adapter_type_ok: bool, server_home:
Option<String>)` (exact name/shape PLUG's choice within these
semantics) called immediately after `heartbeat.rs:626`, before
token insert (`:627`): if `adapter_type == grok_local` AND
`HOME` absent AND server `HOME` non-empty → insert
`std::env::var("HOME")`. Config HOME wins; no invention when
server HOME unset/empty; `LD_*`/`DYLD_*` stripping in
`config_env` untouched. Covers all grok spawn sites via
`ctx.env` (rejected alternative: grok `vendor_env` — no ctx
param, misses ACP path, R5). Residual accepted: direct
`Adapter::execute` callers outside heartbeat remain unfixed
(recorded follow-up, not this slice).

Tests (fake only, never real grok — R5 plan normative):
(1) unit beside `config_env` tests (`heartbeat.rs:907`
family): absent inserts, present kept, empty/None server HOME
no insert, `LD_PRELOAD` still stripped. (2) heartbeat
integration: fake executable script (chmod +x pattern
`plugin_worker.rs:1340` family) printing `$HOME` + auth-file
presence, temp HOME with `.grok/auth.json` marker, agent
`grok_local` config `command=<fake path>` with NO `env.HOME`,
`Store::connect_memory` run; assert child saw temp HOME +
AUTH_OK. (3) negative: config `HOME=<other>` wins. Ports: none
beyond in-memory store (no bind needed).

## 9. S7 R6 residuals — FIT bundle

Owner split: DB (egress read bodies), PLUG (webhook, WS,
secret-config write sites, OpenClaw Debug), INT (none).
Classifications per R6 (bodies inspected there; Rust anchors
re-verified where cited):

- FIT webhook HMAC fire (PLUG): public route in
  `routes_routines.rs` verifying HMAC-SHA256 over raw body
  (secret via existing `secret_id` →
  `get_secret` op `db lib.rs:3265`), constant-time compare
  (`subtle` already a server dep), replay window
  (`replay_window_sec` column `0001_phase1.sql:513`);
  unknown `public_id` → 404, bad signature → 401; success →
  existing `fire_routine` (`services/routines.rs:289`).
  MUST-gate: unauthenticated fire spends budget (BACKLOG:13).
- FIT egress read redaction (DB): apply existing domain
  walker (`crates/paperclip-domain/src/redaction.rs:1`) at
  DB read projections `list_run_events` (`db lib.rs:1823`),
  `list_comments` (`:995`) return values, and activity list
  reads (`:2001`); write-side unchanged (`:1790`, `:1981`
  already redact). Plain text passes through unchanged
  (walker acts on credential-shaped keys/values only) —
  existing exact-body tests must stay green except
  secret-shaped fixtures (section 11 flips).
- FIT secret-shaped `adapter_config` (PLUG write sites in
  `routes_core.rs:419` create / `:552` PATCH): reject
  credential-keyed values at write (walker predicate
  `is_credential_key` `redaction.rs:114` — DB/PLUG lane
  makes it `pub(crate)`-usable in server without editing
  domain crate: re-export or duplicate-predicate decision
  recorded in body; domain file NOT edited — server-local
  predicate copy with drift note, or INT-owned tiny
  re-export in domain is OUT (domain frozen, section 2)).
  ALLOWLIST-GATED: PLUG must enumerate vendor-consumed
  credential config fields from adapter bodies BEFORE
  enabling reject; enumerated legit fields go in a named
  allowlist constant at the write sites; vendor config
  save tests must stay green. Agents already blanked on
  read (`routes_core.rs:155`); board plaintext read remains
  for allowed fields (recorded).
- FIT WS runId (DB+PLUG): add `run_id` (+`details` if
  already projected) to `list_activity`/`list_activity_since`
  SELECTs+projection (`db lib.rs:1988` family via
  `activity_value`), payload `runId` non-null in
  `routes_live.rs:754` (window newest-200 stays documented,
  BACKLOG:23 — no replay change).
- FIT OpenClaw Debug (PLUG single file): manual redacting
  `Debug` for config struct (`openclaw_gateway.rs:196`
  `#[derive(Debug)]` over PEM/token/password fields);
  ~15 lines, no other file.
- FIT-CONDITIONAL PG advisory lock (DB): `migrate()`
  (`db lib.rs:231`) ledger check-then-insert races on
  concurrent first boot; PG-only branch via `Store.sqlite`
  (`:185`). Land ONLY riding owner-authorized PG live proof
  for 0006–0013 (BACKLOG:27); if proof not authorized this
  phase, item stays DEFERRED with code unwritten (never
  code-only unverifiable landing, R6). Proof itself is
  coordinator/owner scope, never a lane with existing DBs.
- LATER (documented, no slot): MCP `--api-key` /proc
  visibility (compat decision; env-preferred help stays;
  BACKLOG:28); cron timezone (new tz dep + DST contract
  required; zero-dep rule blocks; BACKLOG:16).
- CLOSED stale: `engine=acp` on claude/codex already
  implemented Phase 5 (R6 bodies: `claude.rs:250`/`:283`,
  `codex.rs:410`/`:443`, loud parse `acp_engine.rs:71`) —
  close BACKLOG:28 sub-item without phase slot.

## 10. Deferred register (explicit; never stubbed)

Nothing here gets a route, tool, table, or success path
this phase. Each stays absent or loud-error exactly as
pinned in its section.

- S1: heartbeat low-trust sanitize + relation-edge/full
  redaction pass, recovery revalidation, plan/document/
  task-question contexts, blocker/review/scheduled-retry
  sub-reads, attachments; skills detail/catalog/fork/
  versions/test-inputs + ingest; workspace list route +
  all runtime COMMAND execution (`paperclipControl...`
  loud-error, `routes_workspaces.rs` read-only); H2
  runtime-tools host slice (MCP loud-error only).
- S2: `verdicts` endpoint + kind; suggest-tasks accept
  effects; governed toolAction/secretProposal branches;
  respond delivery CONSUMER (0016 rows persist unconsumed).
- S3: document annotations (all routes/service/remap);
  reference-sync (table+parser+call sites); `sourceTrust`
  resolver; verdict-target stale-flip.
- S4: `db.*`; `secrets.resolve` (pending binding audit);
  plugin tools/jobs registration+dispatch; webhooks;
  lifecycle producer; npm install + `manifest.js` exec;
  upstream spawn parity claim (owner divergence stands).
- S5: environment leases + sandbox cleanup/lease
  blast reasons; capabilities/probe/secret-binding-sync/
  custom-image/setup-session routes (Phase 6 7.3 carries);
  upstream DELETE removed-row shape (owner call deferred).
- S7/LATER: PG advisory lock without PG proof; MCP
  `--api-key`; cron timezone. UI parity groups +
  `paperclip_runner` mega-slice (BACKLOG:27) untouched.

## 11. Acceptance gates (normative)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): `cargo test --workspace` — base
   576 passed / 0 failed
   (`docs/handoffs/2026-12-09-handoff-phase7.md:29`). Final
   count = 576 + new tests − flipped assertions (flips change
   expectations, never delete coverage). Zero failures.
   Test enumeration check: `cargo test --workspace --
   --list | grep -c ': test$'` reported alongside.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean (handoff `:30` precedent).
3. Format: `cargo fmt --check` clean (handoff `:173`
   precedent: fmt applied in close-out; lanes run check).
4. Smokes IF PRESENT (coordinator runs; lanes do not need
   them green themselves but must not break their APIs):
   `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py` (both present
   at contract time). If either smoke asserts a flipped
   behavior (section 11.1), coordinator updates expectation
   recording the flip — smoke edits are coordinator-owned,
   never lane-owned.
5. Migrations: fresh in-memory migrate applies `0001`–
   `0018` (0018 only if landed) in order on SQLite; no
   existing DB touched; no `DATABASE_URL` used anywhere.

### 11.1 Allowed test flips (exhaustive; anything else red = fail)

- MCP: `tests/mcp_stdio.rs` `tools/list` exact-set 37→44
  (adds exactly the 7 section-3 tools); per-tool stub
  method/path for 3 forwarding tools (skills, heartbeat,
  workspace-runtime read) + Wait poll shape; Control +
  H2 pair assert loud-error envelope (no stub call made).
- Environments (`tests/routes_environments.rs` +
  in-module): scoped board-key create/patch/delete
  201/200→403 (items 2); `status:"paused"` fixtures→
  `archived` (item 4; paused now 422 — test updated, not
  deleted); rename-rejection tests→rename 200 / duplicate
  409 (item 5); DELETE local 200→409 blocked (item 6a);
  redacted read shape for non-admin board (items 1/3);
  unknown-field/driver-enum 422 cases added. Local-implicit
  `crud_happy_path` verbatim expectations UNCHANGED.
- Interactions (`routes_mcp4` in-module): create with
  foreign `sourceRunId` on non-ask kinds via API-key agent
  now 422 (was 201; 4.1); agent resolve via API key now
  422 `interaction_run_attribution_required` (new tests use
  run-token actors); locked-document agent PUT 409→201
  redirect shape (5.2, only baseRevision-absent case).
- Plugin (`plugin_host.rs` in-module): `http.fetch` removed
  from deferred-methods/`-32004` sets (seam tests replace:
  None→`-32004` asserted ONLY with no fetcher injected;
  capability-denied asserted before fetch); entities.list
  company-filter cases added; sequential
  `set_plugin_config` upsert test UNCHANGED green.
- Egress redaction (S7): only fixtures embedding
  credential-shaped values in run-event/comment/activity
  reads flip to redacted form; plain-body fixtures unchanged.
- Everything else (heartbeat/grok fake suites, routines,
  live WS except runId payload, adapters guard suites)
  must stay green byte-identical. NEW tests required per
  slice: 3.2/3.3/3.4, 4.5, 5.1/5.2, 6.1/6.2/6.5, 7 items,
  8 (1)–(3), 9 per-item. A flip not listed here fails the
  gate even if the new behavior is intended — amend this
  contract first.
