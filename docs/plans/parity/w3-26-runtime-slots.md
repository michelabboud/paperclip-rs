# W3-26 — Tool runtime slots and runtime health

Parity slice from `wave-3-split.md:326-335` (builder: strong).
Prerequisites landed: W3-22 (migration 0088), W3-25 (migration 0096).

## Scope (7 routes)

Company surface (TS `server/src/routes/tool-access.ts:3080-3103`, all 200 on
success, no body schema):

- R1 `GET /api/companies/{company_id}/tools/runtime-slots` → `{runtimeSlots: [ToolRuntimeSlot]}`
  (32-field view, all rows for company, `updatedAt` desc, no status filter).
- R2 `POST /api/companies/{company_id}/tools/runtime-slots/{id}/stop` → bare ToolRuntimeSlot.
- R3 `POST /api/companies/{company_id}/tools/runtime-slots/{id}/restart` → bare ToolRuntimeSlot.
- R4 `GET /api/companies/{company_id}/tools/runtime-health` → bare ToolRuntimeHealthSummary
  (TS `services/tool-access/runtime/health.ts:197-425`).

Gateway surface (TS `server/src/routes/tool-gateway.ts:758-830`, distinct slim view):

- R5 `GET /api/tool-gateway/runtime-slots` → bare array of ToolRuntimeSlotView
  (10 fields: id, companyId, connectionKey=slotKey, providerType=`mcp_stdio_fixture`,
  status, startedAt, lastUsedAt, stoppedAt, useCount=metadata.useCount, metadata).
  Active only (starting/running/idle), after lazy idle reap. `companyId` query-only;
  missing → 400 `{error}`.
- R6 `POST /api/tool-gateway/runtime-slots/{slotId}/stop` → single slotView.
  `companyId` body-then-query; missing → 400.
- R7 `POST /api/tool-gateway/runtime-slots/{slotId}/restart` → single slotView. Same rules.

Lifecycle wiring (D20 unblock): slot ensure + slot-health mirror writes on the
health/publication paths; replace hardcoded `runtimeSlot: null` with the slot
projection where the key already exists (catalog health_check, onboarding
health_failure details, onboarding reconnect success); real
`runtimeSlotsStopped` count on connection removal. TS materializes slots only
for `local_stdio` (never cognee-cloud); ai/mcp_remote/voice/rest stay null.

## Decisions

- D1 Stop/restart are DB-only and INERT w.r.t. OS processes, exactly as TS
  (`tool-runtime-supervisor.ts:768-885`): pure `tool_runtime_slots` row
  transitions + audit/activity rows + restart backoff/storm metadata.
  `processId` written null on start, untouched on stop;
  `metadata.process={simulated:true, supervisorPid, spawnedPid:null}`.
  No AppState process registry. Live per-call spawn/kill stays W3-22b (D26).
- D2 Restart metadata guards ported faithfully: `assertRestartAllowed`
  (supervisor `:307-327`) → 429 `runtime_restart_backoff` /
  `runtime_restart_suppressed`; `restartMetadata` (`:329-349`, 60s window,
  suppress when count > 3) storm branch (`:374-403`) sets
  status=failed/health error/lastError=`restart_storm_suppressed` + 429.
  Copy exact metadata keys from TS bodies at S1; never invent.
- D3 Public-mode gate: restart only (stop works in public mode). TS
  `assertLocalStdioAvailable` (`:154-163`): `deploymentMode=authenticated &&
  deploymentExposure=public && !trustedRuntimeHost` → 403
  `local_stdio_unavailable_in_public_mode`. Rust reads the same from
  `config.rs` deployment fields + env
  `PAPERCLIP_TRUSTED_LOCAL_STDIO_RUNTIME_HOST` (inspect exact TS env name at S1).
- D4 hostId = trusted-host env ?? `HOSTNAME` env ?? `local-host`
  (supervisor `:140`). `providerRef=local-stdio:<hostId>:<uuid>` with a fresh
  uuid per start (`:405`). AppState field computed in `AppState::new`
  (test-overridable), no trait slot.
- D5 Guards (pinned divergence from TS agent admission): board-only house
  guard `require_tools_runtime` = `board_membership` + `permission_held`
  (`tools:manage_runtime`), else 403 `Missing permission: tools:manage_runtime`.
  Agent actors fail `require_board` (403) — Rust has no management-context
  substrate; every prior management lane (W3-20, W3-25) pinned the same.
  Applies to ALL 7 routes, including R4 — this is the wave-3-split finding-2
  fix (`wave-3-split.md:87`): TS runtime-health omits the check (any board
  member incl. viewer may read); Rust enforces `tools:manage_runtime`
  (deliberate divergence, pinned).
- D6 Guard order on R2/R3/R6/R7 (TS-shaped): board auth (401/403) → company
  visibility → slot UUID parse + slot existence/company fence (404 masked) →
  permission 403 → service semantics (restart public-mode 403, 404, 422, 429).
  Malformed slot UUID: pin from TS `uuid()` body at S1 (guard `:147`); default
  to TS 400 if that is what the code does. Split-brain note: TS guard binds
  company from the slot row while the gateway service looks up by
  body-company → service 404; Rust derives company from the request and
  fences the lookup — same 404 outcome, pinned.
- D7 Creation triggers implemented in W3-26: (a) health check — TS order
  replicated exactly: slot health UPDATE by connectionId BEFORE
  `ensureRuntimeSlot` (health.ts `:173-182` then `:312` ok / `:337` failure),
  including the first-creation asymmetry (a brand-new slot stays
  `unchecked`/no message/no lastHealthCheckAt until the next
  check/publication); (b) publication — ensure-then-stamp
  `ok`/`Approved stdio template is ready.`/lastHealthCheckAt (publication.ts
  `:355-366`); (c) connection create + update (TS tool-access.ts `:5052`/`:5161`
  analogs in `routes_tool_connections.rs`); (d) onboarding finalize/example
  connect are covered by (a)/(b) through the existing health+publish calls.
  Gateway execution `getOrCreateSlot` (supervisor `:462-517`, different
  defaults) is W3-22b with live dispatch — NOT here.
- D8 `ensureRuntimeSlot` semantics (slots.ts `:50-84`): null unless
  transport=`local_stdio` and templateId != `paperclip.cognee-cloud`;
  slotKey=`mcp:<companyId>:<connection.id>`; existing row returned UNCHANGED
  (no field sync); insert sets company/application/connection/slotKey,
  ownerScopeType=`connection`, ownerScopeId=connection.id,
  runtimeKind=`local_stdio`, status=`stopped`, provider=`paperclip`,
  providerRef=`template:<templateId>`, commandTemplateKey=templateId,
  healthStatus=`unchecked`, metadata=`{templateId}`.
- D9 `tool_call_events.runtime_slot_id` stays None at every writer (TS never
  stamps it; projection-only, activity/projection.ts:86). The FK is schema
  parity only (w3-22 Q1/U2 pick: W3-26 adds it).
- D10 Runtime-health is a full port of health.ts `:197-425`: 28 metrics,
  9 alerts verbatim (threshold/observed/description/firstResponderAction
  copied from `:19-173` at S1), recommendations=all 9, alerts=firing subset,
  status critical>degraded>ok, 1h window, 5min stuck. supportMatrix:
  remoteHttp always supported; localStdio.supported =
  deploymentMode==`local_trusted` || trusted host env set (health.ts
  `:400-420`). Unknown company → empty aggregates, no 404 (after guards).
- D11 Audit/activity emission matrix copied from inspected TS bodies at S1
  (supervisor `writeAudit :165-191`; stop `:810-827`; start `:440-459`;
  storm `:392-402`; prestop `:873-882`; company service activity
  operator_stopped/operator_restarted slots.ts `:132-148`; gateway service
  activity tool_runtime.stopped/restarted tool-gateway.ts `:15088`/`:15118`).
  Health aggregation reads `tool_access_audit_events` actions
  runtime_started (reason != lazy_start), runtime_restart_suppressed,
  runtime_stopped+idle_ttl_expired, runtime_deferred, plus
  `tool_runtime_metric_counters` for audit-write failures. Emission is part
  of parity: a DB-row-only port would zero the metrics.
- D12 Metric counters table lands in 0097 (TS tool_access.ts `:1216-1232`).
  Health reads the counter sum (bucket_start_at >= window) + legacy audit
  rows. Increment wiring: at Rust audit-write failure points found at S1
  (best-effort, mirrors TS audit.ts:30 / tool-gateway.ts:2585 /
  tool-access-policy.ts:1917 intent); if no clean site exists, pin the
  undercount loudly in the module header rather than inventing sites.

## Migration 0097 (`crates/paperclip-db/migrations/0097_tool_runtime_slots.sql`)

One file, three parts (house TEXT style, header `-- W3-26` comment like 0096):

1. `tool_runtime_slots` — 32 columns mirroring TS tool_access.ts `:633-675`:
   id TEXT PK; company_id TEXT NN FK companies CASCADE; application_id TEXT FK
   tool_applications SET NULL; connection_id TEXT FK tool_connections CASCADE
   (nullable); project_workspace_id FK project_workspaces SET NULL;
   execution_workspace_id FK execution_workspaces SET NULL; issue_id FK issues
   SET NULL; owner_scope_type TEXT NN DEFAULT 'connection'; owner_scope_id TEXT;
   runtime_kind TEXT NN DEFAULT 'local_stdio'; slot_key TEXT NN; status TEXT NN
   DEFAULT 'stopped'; reuse_key TEXT; workspace_scope TEXT;
   credential_scope_hash TEXT; provider TEXT; provider_ref TEXT; process_id
   INTEGER; command_template_key TEXT; health_status TEXT NN DEFAULT
   'unchecked'; health_message TEXT; last_health_check_at, last_started_at,
   started_at, stopped_at, last_used_at, idle_expires_at, idle_deadline_at TEXT
   (nullable, app-supplied RFC3339); last_error TEXT; metadata TEXT NN DEFAULT
   '{}'; created_at/updated_at TEXT NN (no DB default, app stamps).
   NO CHECKs (TS has none; vocabularies are TS constants).
   Indexes: `tool_runtime_slots_company_idx`(company_id),
   `tool_runtime_slots_connection_idx`(connection_id),
   `tool_runtime_slots_execution_workspace_idx`(company_id,
   execution_workspace_id), UNIQUE `tool_runtime_slots_slot_key_uq`
   (company_id, slot_key).
2. `tool_runtime_metric_counters` — id TEXT PK; company_id NN FK companies
   CASCADE; metric TEXT NN; bucket_start_at TEXT NN; count INTEGER NN DEFAULT 0
   CHECK(count>=0); created_at/updated_at TEXT NN. Index
   `tool_runtime_metric_counters_company_metric_idx`(company_id, metric,
   bucket_start_at); UNIQUE `tool_runtime_metric_counters_bucket_uq` (same).
3. `tool_call_events` FK rebuild (0087 precedent): rename, recreate with
   `runtime_slot_id TEXT REFERENCES tool_runtime_slots(id) ON DELETE SET NULL`
   (all other columns/indexes byte-identical to 0088, indexes from
   0088 `:215-226`), copy, drop old.

Registration: `crates/paperclip-db/src/lib.rs` MIGRATIONS tuple after 0096
(before `];` :449); `phase13_store.rs` versions.len 96→97 + `versions[96]`.
No other ledger file is touched (coordinator owns those; ESCALATE if red).

## Store ops (`crates/paperclip-db/src/lib.rs`, stdio-template recipe)

- `ToolRuntimeSlotRow` / `TOOL_RUNTIME_SLOT_COLUMNS` / `tool_runtime_slot_from`
  (process_id via int-opt; metadata verbatim TEXT).
- `list_runtime_slots(company_id)` — company-fenced, `updated_at DESC, id DESC`
  (TS orderBy updatedAt desc; id tiebreak is house).
- `get_runtime_slot(company_id, id) -> Option<Row>` (None absent/cross-company).
- `get_runtime_slot_by_key(company_id, slot_key) -> Option<Row>`.
- `create_runtime_slot(company_id, &NewToolRuntimeSlot) -> Row` — store stamps
  id/created/updated; defaults applied by caller-provided fields (D8 shape).
- `ensure_runtime_slot(company_id, &NewToolRuntimeSlot) -> Row` —
  SELECT by (company, slot_key); existing returned unchanged; else INSERT.
- `update_runtime_slot_health_by_connection(company_id?, connection_id, ...)`.
  TS keys only on connectionId (health.ts:182) — Rust fences by company too
  (connection ids are globally unique uuids; company fence is the house rule
  and cannot diverge observably). Caller stamps.
- `apply_runtime_slot_transition(company_id, id, &fields) -> Option<Row>` —
  caller-stamped UPDATE + re-GET (disable-template pattern) for stop/prestop/
  start/storm/reap writes. Field set passed explicitly per transition.
- `list_runtime_slots_expiring(company_id, now)` for the gateway lazy reap
  (status IN starting/running/idle AND (idle_deadline_at ?? idle_expires_at)
  <= now) — or one `reap_expired_runtime_slots(company_id, now, stamp, meta)`
  tx op returning count. Decide at S0 by test needs; keep SQL simple.
- `increment_runtime_metric(company_id, metric, bucket_start_at, at)` —
  INSERT ... ON CONFLICT(company_id, metric, bucket_start_at) DO UPDATE
  count=count+1, updated_at=at.
- `sum_runtime_metric(company_id, metric, since) -> i64`.
- Company-window reads for health (S0 adds only if missing):
  `list_tool_access_audit_events_since(company_id, since_rfc3339)` (check
  existing `list_audit_events :7216` shape first) and
  `list_tool_call_events_since(company_id, since_rfc3339)`.

## Routes

New module `crates/paperclip-server/src/routes_tool_runtime_slots.rs`
(registers R1-R7; both lib.rs `pub mod` and `.merge(...)` in the tools cluster).
Helpers: `require_tools_runtime` (D5), `parse_company` (gallery, 404 masked),
`to_runtime_slot_json` (32-field, slots.ts `:10-47` order/names, metadata
parsed-or-null per `:43`, timestamps verbatim strings),
`slot_view_json` (10-field gateway view), stop/restart service fns mirroring
supervisor field sets exactly (inspect at S1), `runtime_health_summary`
(D10/D11), lazy reap on R5 only (supervisor `:217-260` semantics).

Error envelopes: company surface `{error, code?, details}` house ApiError
mapping (404 `runtime_slot_not_found`, 422 `runtime_control_unsupported`,
403 `local_stdio_unavailable_in_public_mode`, 429 `runtime_restart_backoff` /
`runtime_restart_suppressed`); gateway surface `{error, reasonCode, ...details}`
for handler-originated errors (sendGatewayError shape). Audit via existing
helpers (`audit_tool_event`, `log_activity` / store equivalents) per D11.

## Steps + checks

- S0 DB lane: migration 0097 + lib.rs registration + phase13 bump + store ops.
  Tests `crates/paperclip-db/tests/tool_runtime_slots_store.rs` (mirror stdio
  test shapes: create/list-order/get-fenced, duplicate slot_key UNIQUE,
  ensure-unchanged-existing, health-update-by-connection, stop transition
  stamp, counters increment/sum, FK rebuild sanity via phase13 + a
  runtime_slot_id set/delete-null insert probe).
  Check: `cargo test -p paperclip-db --test tool_runtime_slots_store --test phase13_store`.
- S1 Company routes (R1-R4) + health summary + audit/activity emission.
  Check: `cargo test -p paperclip-server --lib routes_tool_runtime_slots`
  (guards 403→200 with grant, viewer 403 on R4 (finding-2), stop/restart
  field sets, 422 non-local, 429 storm second restart, restart works from
  stopped, health critical-case + draft-ok case subsets).
- S2 Gateway routes (R5-R7): active-only list, lazy reap on list, companyId
  query/body rules + 400s, slim view shape, stop/restart flows.
  Check: same lane (gateway tests in module).
- S3 Lifecycle wiring (D7/D8): onboarding `check_health` slot update+ensure
  (ok and failure paths, TS order), catalog `health_check` + `publish_catalog`
  ensure-then-stamp, connection create/update ensures, `runtimeSlot`
  projection replacing nulls (envelope conventions unchanged per file),
  removal counter real count.
  Check: onboarding + catalog + connections lanes green incl. new
  local_stdio slot-object tests; mcp_remote/ai null regressions stay green.
- S4 Close-out: ROUTE_CATALOG entries (4 company paths + 2 gateway paths, in
  sibling clusters), CI lanes (`--test tool_runtime_slots_store`, server
  `routes_tool_runtime_slots`), clippy db+server `-D warnings`, `cargo fmt
  --check`, regressions (onboarding, catalog, connections, gallery,
  gateway_execution, phase13), commit, push `lane/w2-42-recovery-actions`,
  dispatch CI, confirm terminal.

Constants to copy from TS at build time (inspect, never guess): restart
metadata keys (supervisor `:329-349`), startSlot success field set
(`:406-439`), storm field set (`:374-403`), idle reap field set (`:217-260`),
alert texts (health.ts `:19-173`), writeAudit shape (`:165-191`), `uuid()`
400 text (connection-management-authz.ts `:147`), trusted-host env name
(supervisor `:140` vicinity), supervisorPid = current pid.
