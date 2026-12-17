# W2-28: accounting health, inspection and audit

Builder: small. Repair checks the inspection fingerprint and appends one activity record. The ledger, budgets and run projections are read-only in this lane. Production mode. Read `docs/guides/small-model-lanes.md` first and run the steps back to back.

**Goal and size.** Three routes and one additive migration with two tables and six columns. Show pending accounting work and integrity findings, and let an operator record a reviewed inspection with a reason. W2-29 and W2-30 use this foundation. The coordinator receives the file list and check output and handles dependent lanes.

**Threat sketch.** A foreign company reader can request company-wide receipt evidence, and a board user can submit a stale fingerprint or place sensitive text in the audit reason. Gate reads by company and board, gate audit writes by the existing viewer restriction, redact error/reason text, and compare the fingerprint using the same snapshot as the activity insert.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for board/company checks, response/error handling and in-memory tests.

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_accounting_health.sql` | New, migration number from the coordinator. |
| `crates/paperclip-db/tests/phase13_store.rs` | Append the version assertion after the last ordered migration assertion and increment the length. |
| `crates/paperclip-db/src/lib.rs` | Append migration to `MIGRATIONS`; add health, inspection and audit methods beside `issue_cost_summary`. |
| `crates/paperclip-server/src/routes_accounting_health.rs` | New routes and inline tests. |
| `crates/paperclip-server/src/lib.rs` | Module, merge and three API descriptions as in step 3. |

## Step 1. Migration

```sql
ALTER TABLE heartbeat_runs ADD COLUMN accounting_projection_version TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN accounting_last_attempt_at TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN accounting_last_error TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN accounting_attempt_count INTEGER NOT NULL DEFAULT 0
  CHECK (accounting_attempt_count >= 0);
ALTER TABLE budget_policies ADD COLUMN enforcement_delivered_version INTEGER NOT NULL DEFAULT 0
  CHECK (enforcement_delivered_version >= 0);
ALTER TABLE cost_events ADD COLUMN reported_amount_sub_cents BIGINT
  CHECK (reported_amount_sub_cents >= 0);

CREATE TABLE IF NOT EXISTS accounting_runtime_baselines (
  agent_id TEXT NOT NULL PRIMARY KEY REFERENCES agents (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  amount_sub_cents BIGINT NOT NULL CHECK (amount_sub_cents >= 0),
  input_tokens BIGINT NOT NULL CHECK (input_tokens >= 0),
  cached_input_tokens BIGINT NOT NULL CHECK (cached_input_tokens >= 0),
  output_tokens BIGINT NOT NULL CHECK (output_tokens >= 0),
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS accounting_runtime_baselines_company_idx
  ON accounting_runtime_baselines (company_id);

CREATE TABLE IF NOT EXISTS budget_reservations (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE CASCADE,
  prompt_injection_invocation_id TEXT,
  decision_invocation_id TEXT,
  fast_response_request_id TEXT,
  responsibility_summary_invocation_id TEXT,
  agent_id TEXT REFERENCES agents (id) ON DELETE CASCADE,
  project_id TEXT,
  amount_sub_cents BIGINT NOT NULL CHECK (amount_sub_cents >= 0),
  state TEXT NOT NULL DEFAULT 'held' CHECK (state IN ('held','settled','released')),
  provider_started_at TEXT,
  settled_at TEXT,
  created_at TEXT NOT NULL,
  CHECK ((CASE WHEN run_id IS NULL THEN 0 ELSE 1 END) +
    (CASE WHEN prompt_injection_invocation_id IS NULL THEN 0 ELSE 1 END) +
    (CASE WHEN decision_invocation_id IS NULL THEN 0 ELSE 1 END) +
    (CASE WHEN fast_response_request_id IS NULL THEN 0 ELSE 1 END) +
    (CASE WHEN responsibility_summary_invocation_id IS NULL THEN 0 ELSE 1 END) = 1),
  UNIQUE (company_id, run_id),
  UNIQUE (company_id, prompt_injection_invocation_id),
  UNIQUE (company_id, decision_invocation_id),
  UNIQUE (company_id, fast_response_request_id),
  UNIQUE (company_id, responsibility_summary_invocation_id)
);
CREATE INDEX IF NOT EXISTS budget_reservations_held_idx
  ON budget_reservations (company_id, agent_id, project_id) WHERE state = 'held';
```

Legacy runs retain a null version, so inspection does not infer they have v2 receipt evidence. Keep existing `cost_accounted_at`, `cost_accounting_pending`, and `enforcement_version`. `provider_request_id` belongs to W2-27. Readers tolerate unpopulated new rows and columns. This lane adds no writer of baseline, reservation or retry metadata.

Check: `cargo test -j 8 -p paperclip-db`.

## Step 2. Store

| Add | Contract |
|---|---|
| `Store::accounting_health(&self, company_id: Uuid) -> StoreResult<Value>` | Return health JSON from one read snapshot. |
| `Store::inspect_accounting(&self, company_id: Uuid) -> StoreResult<Value>` | Run `inspect_accounting_on` in a read snapshot. |
| `async fn inspect_accounting_on(conn: &mut sqlx::AnyConnection, company_id: Uuid) -> StoreResult<Value>` | Build findings and fingerprint using this connection, with `checkedAt` from `fmt_time(now())`. |
| `Store::audit_accounting_repair(&self, company_id: Uuid, fingerprint: &str, reason: &str, actor_id: &str) -> StoreResult<Value>` | Reinspect inside a write transaction; compare fingerprint, append activity and commit. |
| `fn receipt_usd_sub_cents(value: &Value) -> Option<i64>` | Use `p10_parse_sub_cents` on a decimal string with its exponent increased by two to convert dollars to cents before rounding. Accept JSON number or string; use checked exponent addition, map parse/range failure to `None`. |

Always bind company IDs. Use explicit columns and company IDs on each join, with one snapshot across related queries. For health and inspect use `self.pool.begin_with("BEGIN").await?` and run `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY` on PostgreSQL before the first data read. For audit, start with `self.begin_write().await?`; PostgreSQL uses `SET TRANSACTION ISOLATION LEVEL SERIALIZABLE` immediately after beginning and before the first data read. On SQLSTATE `40001` or `40P01`, retry the whole audit transaction up to three attempts, each with a fresh fingerprint check. After that return 409 `Accounting changed since inspection; inspect again before repairing`. Other storage failures use the generic 500. Cast final SQL integer sums to `BIGINT` for `int` decoding. Parse structured usage/result flags in Rust from JSON TEXT. Ignore an invalid object for flags and treat invalid required receipt numerics as an integrity mismatch.

### Health

Count pending runs with `cost_accounting_pending=1` in `succeeded`, `failed`, `timed_out`, `cancelled` or `interrupted`. `oldestPendingAt` is their minimum `COALESCE(finished_at,created_at)` or null. Count events where `cost_status='unpriced' AND billing_type <> 'subscription_included'`. Count budget policies where `enforcement_version > enforcement_delivered_version`. Sum `amount_sub_cents` for reservations in `state='held'`, using `cost_exact_cents` for the result.

```json
{"companyId":"…","pendingRunCount":0,"unpricedEventCount":0,"oldestPendingAt":null,"pendingCancellationCount":0,"heldReservationCents":"0.0000000","items":[]}
```

Concatenate the earliest 100 pending runs (since then ID ascending) and earliest 100 unpriced events (occurrence then ID ascending). Counts always cover all qualifying rows. Item keys `runId`, `costEventId`, `agentId`, `state`, `lastError`, `attempts`, `since`, `lastAttemptAt`. For runs `costEventId:null`, `since=COALESCE(finished_at,created_at)`, error/time/count come from the new run columns. Use `waiting_for_receipt` if `usage_json.accountingReceiptReady` is false and neither `usage_json.accountingProviderWorkStarted` nor `result_json.executionRecovery.providerWorkStarted` is false. Otherwise `retryable`. For events use `state:"unpriced"`, `since=occurred_at`, linked run/agent IDs or null, `attempts:0`, `lastError:null`, `lastAttemptAt:null`. Redact `lastError` with `paperclip_domain::redaction::redact_text` and cap it to 1000 characters before presentation.

### Inspection

Match receipt rows by `cost_events.company_id`, `heartbeat_run_id`, and `idempotency_key` with literal prefix `heartbeat:<run UUID>:` (use a bound LIKE pattern). Project only evidence named here. Output `{"companyId":"…","findings":[],"fingerprint":"<64 lowercase hex>","checkedAt":"…"}`. Every finding has `kind`, `entityId`, `repairable:false`, `actual` and `expected`, with string values inside both maps.

| Condition | Finding fields besides `repairable` |
|---|---|
| Distinct agent has an acknowledged (`cost_accounted_at` present) v2 run without a baseline in the same company | `legacy_runtime`, agent ID, `{"baseline":"missing"}` / `{"baseline":"reconciled"}`. |
| `usage_json.accountingLateReceiptPending` is true | `receipt_mismatch`, run ID, `{"error":"<redacted last error or late_usage_requires_reconciliation>"}` / `{"lateReceipt":"reconciled"}`. |
| Terminal pending or v2 run without acknowledgement or without a matched event, when neither provider-work flag is false | `missing_acknowledgement` if no timestamp, otherwise `missing_receipt`, run ID, `{"acknowledged":"true or false","events":"<count>"}` / `{"acknowledged":"true","events":">=1"}`. Terminal states are the same as in health. |
| Acknowledged v2 run with receipts whose evidence totals differ from usage | `receipt_mismatch`, run ID. Both maps contain `cents`, `input`, `cached`, `output`. Actual uses sum of `COALESCE(reported_amount_sub_cents,amount_sub_cents)` and raw receipt token columns. Expected uses the first non-null `usage_json.cacheAdjustedCostUsd`, `costUsdExact`, `costUsd`, then zero; `billingType='subscription_included'` forces zero cents. Use `receipt_usd_sub_cents`, then `cost_exact_cents`, or `invalid receipt` on invalid money. Expected token strings are from nonnegative `inputTokens`, `cachedInputTokens`, `outputTokens` (null/missing gives `0`, invalid gives `invalid receipt`). |

Use integer sums, stable sort by `(kind, entityId, canonical actual object)` ascending, and hash the canonical JSON object containing only `companyId` and `findings` using existing `p10_canonical` and `p10_sha256_hex`. Include every distinct applicable finding, including separate mismatches for one run. Do not round the displayed cents twice or include `checkedAt` in the hash.

### Audit mutation

Reject invalid fingerprints or reasons before opening a transaction. In the transaction recompute inspection with `inspect_accounting_on`. If the fingerprint differs, return 409 `Accounting changed since inspection; inspect again before repairing` and roll back. Otherwise append one `activity_log` record using the columns and redaction of existing `Store::log_activity`, executing its explicit INSERT on this same transaction connection. Use `new_id()` and `fmt_time(now())`. Actor type `user`, actor ID the board user's ID, action `accounting.projections_repaired`, entity type `company`, entity ID the company UUID, null `agent_id` and `run_id`. `details` is `{"fingerprint":"…","reason":"<trimmed, redacted>","repairs":[]}`. Return the inspected object after commit. Each successful authorized submission records its own activity, even with the same fingerprint. The only mutation is the activity INSERT. Users need W2-29 for cost adjustments and W2-30 for retry/settlement.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 3. Routes and rights

| Route | Success |
|---|---|
| `GET /api/companies/{cid}/accounting/health` | 200 health JSON. |
| `GET /api/companies/{cid}/accounting/inspect` | 200 inspection JSON. |
| `POST /api/companies/{cid}/accounting/repair` | 200 inspection JSON from the guarded audit transaction. |

Use `actor.require_board()`, parse the company UUID, check `actor.can_access_company(cid)` and `Store::get_company(cid)`. Use `actor.require_company(cid)` only on POST to apply the viewer gate. Use `routes_issues::board_user_id(&actor)` for activity. Send `Cache-Control: private, no-store` on responses containing accounting data.

| Caller | Health / inspect | Repair |
|---|---|---|
| Nobody signed in | 401 `authentication required` | same |
| Agent of this company | 403 `board access required` | same |
| Agent of another company | 403 `board access required` before lookup | same |
| Viewer of this company | 200 | 403 `Viewer access is read-only` |
| Member of this company | 200 | 200, one audit entry |
| Administrator with company access | 200 | 200, one audit entry |
| Local board | 200 | 200, one audit entry |
| Board without company access | 404 `resource not found` | same |

Missing/malformed company paths use 404 `resource not found`. Accept a JSON object on POST, ignoring extra keys. `fingerprint` is required, exactly 64 lowercase hex characters. `reason` is required, trimmed, 1–1000 characters. Use `Result<Json<Value>, JsonRejection>` so auth comes before body errors. Use 400 `Invalid repair body` for extraction failure or a non-object body, 400 `Invalid repair fingerprint` for an invalid or missing fingerprint, and 400 `A repair reason is required` for a missing, non-text, blank or overlong reason. Use the 409 fingerprint text in step 2. All other unexpected store failures are 500 `internal server error`. Errors use `{"error":"…"}`.

In `src/lib.rs` add `pub mod routes_accounting_health;` alongside `routes_issues`, `.merge(routes_accounting_health::routes())` after `routes_issues::routes()`, and three API description entries after existing finance descriptions (`&["get"]`, `&["get"]`, `&["post"]`).

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4. Tests

Use the pattern file's in-memory setup. Seed rows with explicit SQL and real company/agent/run relationships. Verify audit counts and the pre/post evidence from `cost_events`, `heartbeat_runs`, `budget_policies`, `budget_reservations`, and `accounting_runtime_baselines`.

| Test | Input | Expected |
|---|---|---|
| `health_counts_pending_and_unpriced_independently` | Empty then >100 of each, both waiting flags, one delivered policy, one pending policy, held and released reservations | Empty shape and null oldest first; correct full counts, earliest 100 of each, exact held sum, subscription-included rows excluded. |
| `inspect_checks_receipt_baselines_and_amounts` | Missing baseline, pending acknowledgement, acknowledged missing receipt, late receipt, mismatched tokens and corrected price with matching reported cents | Findings with exact maps and `repairable:false`; matching reported cents do not produce a mismatch. |
| `inspect_repeats_with_stable_fingerprint` | Repeated GET then another person's audit in the same company, with no evidence changes | Same fingerprint, both persons see same findings; GETs leave ledger and audit untouched. |
| `repair_uses_fingerprint_and_appends_one_audit_per_request` | Inspect, change a finding, POST old fingerprint, then submit valid refreshed fingerprint twice (two members) | 409 with zero audit entries; then two 200s with correct actor, reason and empty repairs; ledger values unchanged. |
| `accounting_rejects_bad_body_and_callers` | Missing/uppercase fingerprint, empty/overlong reason, malformed company/body, anonymous, both agents, viewer | Exact statuses and text; viewer can GET, no failed request adds activity. |
| `accounting_never_counts_foreign_evidence` | Two companies with different receipts and cross-company evidence association represented through a fixture | No foreign counts or text. Foreign board denied. Fingerprints are company-specific. |

Check: `cargo test -j 8 -p paperclip-server --lib routes_accounting_health`, then format and clippy from the guide.

## Differences from the original

- Store exact cents as integer sub-cents and treat v2 version and receipt metadata as explicit evidence. Rust's existing accounting columns remain the compatibility source for legacy data and are never rewritten here.
- Use port-standard tenant hiding and viewer write restriction. Pending run rows always include `costEventId:null`. Error text and audit reasons are redacted at presentation or persistence as appropriate.
- Independent read snapshots and the guarded activity-only repair preserve the original operational behavior. The route does not dequeue retries, settle reservations, change cost valuations or drop data.

Coordinator sources: wave split W2-28; route-gap section 2, `routes/costs.ts` lines 467–469; original `services/accounting-integrity.ts`, `accounting-transaction.ts`, `receipt-fingerprint.ts`, `run-cost-accounting.test.ts`, `packages/shared/src/accounting.ts` and the corresponding schemas under `packages/db/src/schema/`.
