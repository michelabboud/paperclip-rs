# W3-39 — Plugin jobs, webhooks, logs, and dashboard

Wave-3 plan. Research: workflow lanes 1–6 (TS `paperclip`,
Rust post-W3-37 `@f3e3426`). Depends on W3-36/W3-37.
Next migration: **0084**.

## Scope

Build: migration 0084 (`plugin_jobs`, `plugin_job_runs`,
`plugin_webhook_deliveries`, `plugin_logs`), job/run/delivery/log
store ops, declaration sync, hand-ported cron + poll-tick
scheduler dispatching live `runJob` over the existing generic
call substrate, log-RPC persistence, and the 5 routes
(GET logs, GET runs, POST trigger, POST webhooks, GET
dashboard) at TS parameter/gate/response parity.

**Deferred loudly:** GET `/jobs` route (W3-41 per
`wave-3-split.md:481`; the `list_jobs` store op ships now),
deadline-work wakeups + `plugin-schedules` outbox
(`plugin-job-work-notifications.ts:6-11`), settlement retry
across restart (orphaned queued/running rows are not
replayed), unregister cancel sweep
(`plugin-job-scheduler.ts:223-242`), idle-schedule projection
(`plugin-job-idle-schedule.ts:51-57`), `retry` trigger (no TS
caller), hourly log-retention ticker (TS unwired, see Q11),
coordinator/lifecycle-bus sync (no Rust bus consumers yet,
cf. W3-36 Q5).

## Frozen decisions (synthesis Q1–Q14)

1. **Q1** Migration 0084 = the 4 tables, TEXT house style, no
   CHECKs (W3-36 Q1 precedent). Columns/indexes per TS:
   `plugin_jobs` (`packages/db/src/schema/plugin_jobs.ts:31-57`,
   UNIQUE(plugin_id,job_key), plugin + next_run indexes),
   `plugin_job_runs` (`plugin_jobs.ts:72-106`, company_id
   nullable, indexes job/plugin/company/status),
   `plugin_webhook_deliveries` (`plugin_webhooks.ts:35-69`),
   `plugin_logs` (`plugin_logs.ts:25-47`). FKs cascade to
   `plugins.id` (0082) and `companies.id`. No webhook
   definition table — endpoints live in `manifest_json`
   (`plugin_webhooks.ts:22-23`).
2. **Q2** Status vocabularies = strings TS code *writes*, not
   schema comments: job `active|paused|failed` (route filter
   `server/src/routes/plugins.ts:2649-2650`; schema comment
   `error` at `plugin_jobs.ts:24-27` is stale), run
   `pending|queued|running|succeeded|failed|cancelled`,
   delivery `pending|success|failed` (route writes `success`
   at `plugins.ts:2894-2897`; schema comment `succeeded` at
   `plugin_webhooks.ts:27-31` is stale). Trigger domain value
   is `schedule`, not the schema comment `scheduled`
   (`plugin_jobs.ts:67` vs `plugin-job-scheduler.ts:13`).
3. **Q3** `pluginId` resolution reuses the store resolver
   beside the registry block (`crates/paperclip-db/src/lib.rs:7912`,
   UUID→id else key), miss → `404 {error:"Plugin not found"}`
   (`server/src/routes/plugins.ts:382-396`).
4. **Q4** Gate order per route (first check → …). Logs, runs,
   dashboard, jobs: board-org gate → plugin 404 → validation
   (`plugins.ts:2256`, `:2681`, `:3086`, `:2635`). Trigger:
   instance-admin gate → plugin 404 → job 404 → dispatch
   (`plugins.ts:2733`). Webhook: **no gate**; 404 plugin → 400
   not `ready` → 400 manifest missing → 400 no
   `webhooks.receive` → 404 undeclared endpointKey
   (`plugins.ts:2800-2835`). No 501s ship: TS prod always wires
   job/webhook deps (`server/src/app.ts:1138-1139`); the TS
   501s (`plugins.ts:2636-2639`, `:2790-2793`) fire only in
   unwired test harnesses. Rust gates reuse
   `Actor::require_board_org_access`
   (`crates/paperclip-server/src/auth.rs:174-185`) and
   `require_instance_admin` (`auth.rs:159-172`) as-is.
5. **Q5** Company scoping mirrors
   `pluginOperationalReadCompanyIds` (`plugins.ts:721-729`)
   onto `Actor::Board` fields (`auth.rs:84-106`): local-implicit
   or instance-admin → instance-wide (`None`); other board →
   own memberships; applied to logs/runs/dashboard, never to
   the jobs list (plugin-wide, `plugins.ts:2658-2662`).
   Store filters: scoped-empty → `[]` (`plugins.ts:2270-2273`,
   `plugin-job-store.ts:450-462`).
6. **Q6** Declaration sync mirrors `syncJobDeclarations`
   semantics (`server/src/services/plugin-job-store.ts:145-209`):
   assert plugin exists, upsert by (plugin_id,job_key), new →
   `active` + `nextRunAt=null`, changed schedule clears
   `nextRunAt`, re-declared paused → `active`, undeclared →
   `paused` (never deleted). Call sites in Rust: disk-start
   path, enable handler (reads `manifestJson`, no worker
   needed), boot seed (`crates/paperclip-server/src/main.rs:198-210`).
   Manifest jobs parse typed `{jobKey,displayName,description?,schedule?}`
   (`packages/shared/src/types/plugin.ts:78-88`) from the
   verbatim `Vec<Value>` (`plugin_host.rs:282-285`),
   superseding the dead `manifest_declared_job_keys`
   (`plugin_host.rs:1742-1749`).
7. **Q7** Scheduler = hand-ported 5-field UTC cron (no new
   dependency): `parseCron`/`validateCron`/`nextCronTick`
   (`server/src/services/cron.ts:204`, `:233`, `:253`;
   day-of-month AND day-of-week both match, `:279-285`;
   search ≤4y). Tick via the `spawn_ticker` pattern
   (`main.rs:164-167`, 30s = TS `tickIntervalMs`,
   `plugin-job-scheduler.ts:49-50`). Each tick mirrors the
   `refresh()` subset (`plugin-job-scheduler.ts:146-182`):
   retry in-memory pending settlements first, load active
   jobs of `ready` plugins, keep worker-running + valid
   non-empty cron + no outstanding
   `pending|queued|running` run, compute+persist missing
   `nextRunAt`, dispatch due jobs under an in-memory
   10-slot cap (TS `maxConcurrentJobs`). Dispatch re-checks
   inside a transaction then `createRun` (queued); execute
   marks running, calls `runJob`
   `{job:{jobKey,runId,trigger,scheduledAt}}` with 5min
   timeout (`plugin-job-scheduler.ts:85-88`) over
   `PluginManager::call` (`plugin_worker.rs:1309-1320`, lane
   6), settles `succeeded|failed`+duration, and advances
   `lastRunAt`/`nextRunAt` **only** for `schedule` triggers
   with unchanged schedule/nextRunAt snapshot
   (`plugin-job-scheduler.ts:94-107`). No job retry/backoff:
   a failed scheduled run simply advances to the next tick
   (`plugin-job-scheduler.ts:13` area; lane 5 §2).
8. **Q8** Live-vs-deferred line: sync + tick + dispatch +
   manual trigger are **live** over the existing call
   substrate — but only workers actually running receive
   calls (TS parks otherwise, `plugin-job-scheduler.ts:149-150`;
   registry-only plugins have no worker, cf. W3-37 deferred
   loader activation, so their jobs park identically). A
   minimal `is_running`-style accessor is added to the
   supervisor if absent (lane 6 found no job-scheduling or
   invocation path in `plugin_worker.rs`/`plugin_host.rs`).
   Deferred loudly per Scope: deadline-work wakeups
   (`plugin-job-scheduler.ts:192-201`), outbox notification
   on writes (`plugin-job-store.ts:149`), cross-restart
   settlement replay (TS also never replays another
   process's unresolved runs), unregister cancellation,
   idle projection (`plugin-job-idle-schedule.ts:51-57`).
9. **Q9** Manual trigger: instance-admin gate, no body read,
   shared dispatch path, immediate non-blocking
   `200 {runId,jobId}` (`plugins.ts:2732-2754`, TS test pin
   `plugin-routes-authz.test.ts:1120-1139`); **any** scheduler
   failure (not active / already running / worker
   unavailable, `plugin-job-scheduler.ts:243-258`) →
   `400 {error:<message>}` (`plugins.ts:2755-2758`). The
   403-before-any-store-call pin
   (`plugin-routes-authz.test.ts:1104-1118`) must hold.
10. **Q10** Webhook ingest is synchronous, single-attempt
    (no queue/retry/dedup): insert delivery `pending`
    (company_id/external_id NULL, `startedAt=now`,
    `plugins.ts:2858-2870`), then await `handleWebhook`
    `{endpointKey,headers,rawBody,parsedBody,requestId}`
    (`plugins.ts:2874-2880`; contract
    `packages/plugins/sdk/src/protocol.ts:1455`). Resolve →
    row `success`+duration, `200 {deliveryId,status:"success"}`;
    reject → row `failed`+error, `502 {deliveryId,
    status:"failed",error}` (`plugins.ts:2894-2918`). Raw
    body bytes reach the RPC verbatim (`req.rawBody`,
    `plugins.ts:2853-2854`); stored payload passes the
    `pluginWebhookJsonbValue` sanitizer (NUL dropped,
    unpaired surrogates → U+FFFD; lane 3 pins
    `plugin-webhook-unicode.test.ts:15-24`, `:84-92`). Direct
    insert — TS bypasses the registry delivery helpers
    (`plugin-registry.ts:849-897`), and so do we.
11. **Q11** Logs persist at the existing worker→host `log`
    RPC (`crates/paperclip-server/src/plugin_host.rs:469-485`,
    today tracing-only): keep tracing, additionally insert
    `plugin_logs` via `PluginHost.store`
    (`plugin_host.rs:324`) when wired — plugin key resolved
    to row id, company from call context, message truncated
    10k / meta 50k (`plugin-host-services.ts:384-387`).
    No buffer/flush machinery (TS buffers 100/5s at
    `plugin-host-services.ts:378`, `:381` — recorded
    divergence); insert failure warns and still answers ok
    (TS flush swallows at `:481-487`). The stderr ring
    (`plugin_worker.rs:248-255`) is **not** persisted (TS
    writes `plugin_logs` only from the host logger flush,
    `plugin-host-services.ts:454-480`). Retention ships as a
    store op only — `prune_plugin_logs`, 7 days, batches of
    5000 × ≤100 (`plugin-log-retention.ts:23-52`); the hourly
    ticker is deferred loudly because TS never starts it
    (`startPluginLogRetention` has no caller,
    `plugin-log-retention.ts:69-85`).
12. **Q12** Response shapes. Logs: `200` full rows newest-first;
    `limit` clamped `min(max(parseInt||25,1),500)` never 400,
    `level` unvalidated equality, invalid `since` ignored
    (`plugins.ts:2265-2296`). Runs: `limit` default **25**
    (code at `plugins.ts:2700`, not the JSDoc 50 at `:2675`);
    NaN/<1/>500 → `400 "limit must be a number between 1 and
    500"` validated **after** the plugin-scoped job-exists
    404 (`plugins.ts:2696-2704`); `200` full run rows.
    Dashboard: `200 {pluginId,worker,recentJobRuns,
    recentWebhookDeliveries,health,checkedAt}`
    (`plugins.ts:3255-3262`), never 501 — each section
    degrades to `[]`/`null` on failure (`plugins.ts:3142`,
    `:3163-3165`, `:3211-3213`); runs = last 10 enriched with
    `jobKey` via `listJobs` (`plugins.ts:3144-3162`),
    deliveries = last 10 trimmed `{id,webhookKey,status,
    durationMs,error,startedAt,finishedAt,createdAt}`
    (`plugins.ts:3181-3210`); health reuses the existing
    Rust `get_plugin_health` shape
    (`routes_plugin_registry.rs:339`).
13. **Q13** `GET /jobs` route is W3-41 (`wave-3-split.md:481`);
    `list_jobs(pluginId,status?)` store op ships in W3-39
    (dashboard `jobKey` enrichment needs it). Its frozen
    shape for W3-41: gate → 404 → status validation
    `400 "Invalid status '<v>'. Must be one of: active,
    paused, failed"` (`plugins.ts:2649-2654`) → `200` rows.
14. **Q14** Tests are temp/in-memory SQLite only. Store tests
    new `crates/paperclip-db/tests/plugin_jobs_store.rs`
    (pattern: `plugin_registry_store.rs` from W3-36); route
    tests inline in `routes_plugin_registry.rs`. Tenant
    pins ported from
    `plugin-operational-reads-tenant-scope.test.ts:185-243`
    (single-company member sees only own rows; instance
    admin sees instance-wide newest-first incl. NULL rows).

## Open questions (lanes left UNKNOWN — builder resolves from TS/Rust bodies, records the pick)

- **U1** Dashboard `worker{}` diagnostics: lane 6 found no
  diagnostics accessor in `plugin_worker.rs`. Builder
  inspects Supervisor state for
  `status/pid/uptime/pendingRequests/consecutiveCrashes/
  totalCrashes/lastCrashAt/nextRestartAt`
  (`plugins.ts:3098-3126`); fields with no Rust source →
  `null` (UI reads status/pid/uptime/pendingRequests/crashes/
  lastCrashAt, lane 3 `PluginSettings.tsx` pins).
- **U2** Webhook stored headers: TS forwards string/array
  header values to the RPC (`plugins.ts:2841-2848`) but the
  column is typed `Record<string,string>`
  (`plugin_webhooks.ts:58`). Builder reads the insert
  (`plugins.ts:2860-2870`) for array handling before coding
  the store insert.
- **U3** `pluginWebhookJsonbValue` body beyond the test pins
  (NUL drop, unpaired surrogate → U+FFFD, clean-value
  identity; `plugin-webhook-unicode.test.ts:15-24`):
  builder ports the TS function body in `plugins.ts`.
- **U4** `jobs.schedule` capability enforcement point: the
  manifest comment says jobs require it (`plugin.ts:758`),
  but `syncJobDeclarations` itself is unconditional
  (`plugin-job-store.ts:145-209`). Builder checks
  loader/coordinator callers; default is no gate at sync.
- **U5** Dashboard health check list/order
  (`plugins.ts:3215-3253`; lane 3 names
  `registry/manifest/status/error_state`) vs Rust
  `get_plugin_health` (`routes_plugin_registry.rs:339`):
  builder diffs both, reuses the Rust shape, records any
  divergence here at close-out.
- **U6** Cron grammar beyond DOM∧DOW + ≤4y search
  (`cron.ts:204-285`): builder ports the body directly;
  whether TS cron unit tests exist is UNKNOWN to the lanes
  — pin ported cases either way.
- **U7** Axum raw-body pattern (bytes + parsed JSON +
  headers) for the webhook route: not surveyed by the
  lanes. Builder follows any existing raw-body webhook
  handling in the Rust routes, else a `Bytes` extractor.

## Steps (each with its check)

1. **Migration 0084** (`plugin_jobs`, `plugin_job_runs`,
   `plugin_webhook_deliveries`, `plugin_logs`) + register;
   `phase13_store.rs:279` count 83→84. *Check:*
   `cargo test -p paperclip-db --test phase13_store`.
2. **Store ops** beside the registry block
   (`crates/paperclip-db/src/lib.rs:7805`, `:8024`): row
   structs, `sync_job_declarations`, `list_jobs`,
   `get_job_by_id_for_plugin`, `create_run`/`mark_running`/
   `complete_run`, `list_runs_by_job`/`list_runs_by_plugin`
   (company filter, empty→`[]`), `delete_all_jobs`,
   delivery insert/update/list-recent, log insert/list,
   `prune_plugin_logs`. *Check:*
   `cargo test -p paperclip-db --test plugin_jobs_store` —
   sync semantics (new active/nextRunAt null, schedule
   change clears, paused reactivation, undeclared→paused),
   company-filtered newest-first lists, company-delete
   cascade, prune batch bound.
3. **Cron + scheduler**: hand-ported cron module, tick
   loop (Q7/Q8) as a `spawn_ticker` in `main.rs` (30s,
   aborted on shutdown like `main.rs:164-167`), sync hooks
   (disk-start, enable, boot seed), `is_running` accessor
   if absent. *Check:* `cargo test -p paperclip-server`
   cron pins (validate/next, DOM∧DOW, ≤4y) + tick tests —
   manual-only/invalid cron quiet, missing `nextRunAt`
   computed, due dispatch to fake worker settles
   `succeeded` and advances only on `schedule`, no-worker
   parks without a run row, failed scheduled run advances.
4. **Log persistence** in the `log` RPC (Q11). *Check:*
   store-backed host test — log call inserts a `plugin_logs`
   row (company from context, truncation), no-store host
   still answers ok tracing-only.
5. **Routes ×5** in `routes_plugin_registry.rs` (+ webhook
   sanitizer, operational-read helper Q5): logs, runs,
   trigger, webhooks (raw bytes), dashboard. *Check:*
   inline tests — gate-order matrix (webhook chain order,
   trigger 403 before store, runs 400 after job 404), logs
   clamp/level/since, trigger `200 {runId,jobId}` fake
   worker + `400` no-worker, webhook `200 success` row
   sanitized + `502 failed`, tenant scope (own-only vs
   instance-wide), dashboard shape with `worker:null`.
6. **Close-out**: ROUTE_CATALOG rows in the plugin block
   (`crates/paperclip-server/src/lib.rs:1816-1937`), CI
   filters, clippy `-D warnings`, fmt, regression suites
   (`plugins`, registry store, phase13). *Check:* targeted
   suites green; commit/push/CI dispatched.

## ESCALATE triggers

- Fake-worker harness cannot drive `runJob`/`handleWebhook`
  without spawning real processes → stop, name the blocker.
- TS handler bodies contradict the lane summaries on gate
  order or response shapes → stop, name the divergence.
- Existing `tests/plugins.rs` start/stop/enable flows break
  under the new sync hooks beyond test adaptation → stop,
  name the tests.
