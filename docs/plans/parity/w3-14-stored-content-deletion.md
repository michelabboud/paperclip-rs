# W3-14 — Stored content deletion for tool connections

Status: ready. Size: 1 migration, store job ops, worker ticker,
3 routes. Builder: small (muse-ember-1.1), production mode.
First: W3-06 (built). Next free migration: **0078**.

## Goal

Land the deletion-job substrate and board-only stored-content
routes: `tool_connection_content_deletions` table, idempotent
request/restart semantics, inventory + status reads, and an
async worker that walks the phase machine to completion. The
per-source scrub SQL is deferred loudly: this port has no
`tool_invocations` / `tool_action_requests` /
`tool_mcp_app_views` / `tool_call_events` /
`tool_access_audit_events` tables and no connection linkage on
`heartbeat_runs`, so inventory counts are honest zeros and the
worker phases are no-ops over the absent substrate (never
fabricated counts, never a faked scrub).

Deferred loud: invocation-family tables + writers; per-phase
scrub (summary masking, event/audit scrubbing, run forgetting,
run-log store removal, saved-result asset deletion);
`stored_object_deletions` outbox and
`issue_connection_content_deletions`; the waiting/recheck loop
for non-`requested` reasons (open-work substrate absent —
Phase A jobs never wait); Google auto-triggers
(`connection_removed` etc. creators); `DELETE
?deleteStoredContent=true` wiring on connection delete; the
faithful `connections:configure` guard incl. creator/manager
check (house masked board gate below).

## Threat model

- Destructive surface is gated board-only behind the masked
  company gate; cross-company answers the same 404
  `Tool connection not found` as missing (no oracle).
- Single-pending is enforced by the partial unique index, so
  concurrent POSTs cannot spawn duplicate jobs; dedupe/restart
  is transactional (TS-exact below).
- The worker only mutates its own job rows in Phase A (no
  content tables are touched); CAS on `updated_at` prevents
  lost updates between ticker passes.

## Copy-from

- Store: `crates/paperclip-db/src/lib.rs` — `begin_write`,
  `fmt_time`/`parse_time`, decoders, `log_activity` signature.
- Routes: `crates/paperclip-server/src/routes_tool_connections.rs`
  — `load_connection`, `require_company_board_masked`,
  `log_connection_activity` best-effort shape; near-dupes in
  `routes_tool_catalog.rs` (helper duplication is house style).
- Worker: `crates/paperclip-server/src/services/skill_source_worker.rs`
  `spawn_ticker` (:1711) + `main.rs` wiring (:179-211:
  spawn after AppState, abort on shutdown).
- TS: schema `packages/db/src/schema/tool_connection_content_deletions.ts:7-34`;
  types `packages/shared/src/types/tool-access.ts:474-515`;
  request logic `services/tool-access/connections/content-deletion-request.ts:49-129`;
  routes `routes/tool-access.ts:2714-2756`; lifecycle
  `connections/content-deletion.ts:205-970` (worker semantics);
  tests `__tests__/tool-connection-content-deletion.test.ts`.

## Files

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/0078_tool_connection_content_deletions.sql` | job table + 3 indexes |
| `crates/paperclip-db/src/lib.rs` | MIGRATIONS; row type; request/latest/claim/save/finish/fail/counts-stub methods |
| `crates/paperclip-db/tests/phase13_store.rs` | ledger 77→78, `versions[77]` |
| `crates/paperclip-db/tests/tool_content_deletion_store.rs` | new store tests |
| `crates/paperclip-server/src/routes_tool_content_deletion.rs` | 3 routes + tests |
| `crates/paperclip-server/src/services/content_deletion_worker.rs` | process_pending + ticker |
| `crates/paperclip-server/src/services/mod.rs` | pub mod |
| `crates/paperclip-server/src/main.rs` | spawn ticker (5s) + abort on shutdown |
| `crates/paperclip-server/src/lib.rs` | routes pub mod + merge + 3 ROUTE_CATALOG rows |

## Pinned contracts

### Migration 0078

`tool_connection_content_deletions`: `id TEXT PK`, `company_id
TEXT NOT NULL REFERENCES companies(id) ON DELETE CASCADE`,
`connection_id TEXT NOT NULL REFERENCES tool_connections(id)
ON DELETE CASCADE`, `status TEXT NOT NULL DEFAULT 'pending'`,
`reason TEXT NOT NULL DEFAULT 'requested'`,
`requested_by_actor_type TEXT NOT NULL`, `requested_by_actor_id
TEXT`, `requested_at TEXT NOT NULL`, `progress TEXT NOT NULL
DEFAULT '{}'`, `attempts INTEGER NOT NULL DEFAULT 0`,
`last_error TEXT`, `not_before TEXT`, `completed_at TEXT`,
`created_at TEXT NOT NULL`, `updated_at TEXT NOT NULL`.
Indexes: `(company_id, connection_id, created_at)`;
UNIQUE `(company_id, connection_id) WHERE status='pending'`
(name `tool_connection_content_deletions_pending_uq`);
`(requested_at) WHERE status='pending'`. No CHECKs (TS parity;
the route/store own the literals).

### Store API

```rust
pub struct ToolConnectionContentDeletionRow { /* 15 fields */ }
request_connection_content_deletion(company_id, connection_id,
    actor_type: &str, actor_id: Option<&str>, reason: &str, at: &str)
    -> StoreResult<(Row, bool)>   // bool = created
latest_connection_content_deletion(company_id, connection_id)
    -> StoreResult<Option<Row>>   // created_at DESC, id DESC
claim_due_content_deletions(limit: i64, now: &str) -> StoreResult<Vec<Row>>
    // status='pending' AND (not_before IS NULL OR not_before <= now) ORDER BY updated_at ASC
save_content_deletion_progress(id, expected_updated_at: &str, progress_json: &str, at: &str)
    -> StoreResult<bool>          // CAS on updated_at + status='pending'
complete_content_deletion(id, expected_updated_at: &str, at: &str) -> StoreResult<bool>
    // CAS: status='completed', completed_at=at, last_error=NULL
fail_content_deletion(id, expected_updated_at: &str, error: &str, at: &str)
    -> StoreResult<bool>
    // attempts+=1, last_error=truncate(error,500), not_before=at+30s, updated_at CAS
connection_stored_content_counts(company_id, connection_id)
    -> StoreResult<StoredContentCounts>  // {tool_calls, approvals, app_views, runs, runs_in_progress}
    // Phase A body: all zeros, documented substrate absence.
```

Request semantics (TS-exact, one tx):
- pending row exists && incoming reason `requested` && existing
  reason `requested` → return `(existing, false)` unchanged.
- no pending → insert (status pending, progress
  `{"phase":"invocations","waiting":false,"cursor":null,"runCursor":null,"currentRun":null,"pendingRuns":[],"counts":{...7 zeros}}`,
  requested_at=created_at=updated_at=`at`); partial-unique race
  → re-read pending; if incoming `requested` && raced reason
  `requested` → `(existing, false)`; else fall through to restart.
- restart in place: `reason = incoming=="requested" ?
  existing.reason : incoming`; `requested_at=now`,
  `not_before=NULL`, `last_error=NULL`, `updated_at=now`;
  progress = initial shape with counts preserved except
  `itemsInProgress=0, runsInProgress=0`; actor fields NOT
  updated. Returns `(row, false)`.

Progress JSON is stored verbatim; readers parse leniently
(invalid phase → `invocations`, missing counts → zeros) —
route-layer projection helper mirrors TS `readProgress`.

### Worker (services/content_deletion_worker.rs)

`process_pending(store) -> StoreResult<()>`:
- claim up to 10 due jobs (`claim_due_content_deletions(10, now)`).
- per job `run_job`: read progress; walk phases
  `invocations → events → auditEvents → appViews →
  deliveredResults → runs → done`, saving each next phase via
  CAS (`save_content_deletion_progress`); a CAS miss is a
  silent no-op for that job (TS ProgressConflict parity).
  Phase bodies are no-ops in Phase A (substrate absent —
  documented in code; Phase B fills scrub steps here).
- at `done`: `requested` reason never waits (all reasons
  complete immediately in Phase A — waiting loop deferred);
  `complete_content_deletion` CAS; on success log activity
  `tool_connection.content_deleted` (entity `tool_connection`,
  entity_id = connection_id, actor from job row
  `requested_by_*`, fallback `("system",
  "tool-connection-content-deletion")`, details = full counts
  object) best-effort.
- job error → `fail_content_deletion` (attempts++, truncated
  error, `not_before = at+30s` — TS queue retryMs parity
  pinned at job level); remember first error, continue with
  remaining jobs, return it after the pass.
`spawn_ticker(store, interval)` mirrors skill_source_worker
(log-and-continue on error). `main.rs`: spawn after AppState
with 5s interval, abort alongside the other tickers.

### Routes (routes_tool_content_deletion.rs)

Gates: load-first masked board gate (house divergence from
TS's four-step `connections:configure` chain — documented in
module header; 401 `authentication required`, 403
`board access required`, masked 404 `Tool connection not found`
pass through as in `routes_tool_catalog`).

| Route | Behaviour |
|---|---|
| `GET /api/tool-connections/{id}/stored-content` | 200 unwrapped `{"stored":{toolCalls,approvals,appViews,runs,runsInProgress},"deletion":<projection|null>}` (latest job) |
| `POST /api/tool-connections/{id}/stored-content/deletion` | 202 `{"deletion":<projection>}`; reason always `requested`, actor from the board actor (`"user"`, user id or `board` fallback); activity `tool_connection.content_deletion_requested` details `{...stored}` ONLY when created |
| `GET /api/tool-connections/{id}/stored-content/deletion` | 200 `{"deletion":<projection|null>}` |

Projection: `{id,status,reason,requestedAt,completedAt
(string|null),retrying,counts{toolCalls,approvals,
auditEvents,appViews,runs,runsInProgress,itemsInProgress}}`;
`retrying = status=="pending" && last_error IS NOT NULL`.

ROUTE_CATALOG rows beside the catalog rows.

## Steps

1. Migration 0078 + MIGRATIONS entry + phase13 bump (77→78,
   versions[77]). Check: `cargo test -j 8 -p paperclip-db --test phase13_store`
   (other ledger files coordinator-owned; ESCALATE).
2. Store row + methods. Check: `cargo check -j 8 -p paperclip-db`,
   then `cargo test -j 8 -p paperclip-db --test tool_content_deletion_store`.
3. Worker + main.rs ticker wiring. Check: `cargo check -j 8 -p paperclip-server`.
4. Routes + lib wiring + catalog rows. Check: `cargo check -j 8 -p paperclip-server`.
5. Tests (store in step 2; route + worker in-module). Check:
   `cargo test -j 8 -p paperclip-server --lib routes_tool_content_deletion`,
   scoped rustfmt + clippy `-D warnings`.

## Tests

Store: first request creates (`created=true`, pending,
initial progress, reason requested); second `requested`
request returns identical row (`created=false`, same
requested_at); incoming system reason upgrades a requested
job (reason replaced, requested_at refreshed, counts preserved
except in-progress zeroed — seed progress counts first);
incoming `requested` over a system-reason pending restarts in
place keeping the system reason + refreshing requested_at;
partial-unique: direct second pending insert fails, allowed
again after completion; latest picks newest by created_at;
claim_due respects not_before (future excluded, null included,
order by updated_at); save_progress CAS mismatch → false;
complete CAS → completed + completed_at + last_error cleared;
fail → attempts 1, last_error truncated to 500, not_before =
at+30s; counts stub returns zeros.

Worker: create job via store → `process_pending` → row
completed (status completed, completed_at set, phase done in
progress), completion activity logged once with counts
details; empty DB pass is Ok; `requested` job never waits
(completes in one pass).

Routes: GET stored-content before any POST → zeros +
`deletion:null`; POST → 202 pending projection (`retrying`
false), activity requested logged once; second POST → 202
same id, no second activity row; GET deletion → same
projection; after `process_pending` drain → GET deletion
shows completed + completed_at; gates: anon 401, same-company
agent 403, foreign board/missing/malformed id → identical 404
`Tool connection not found`.
