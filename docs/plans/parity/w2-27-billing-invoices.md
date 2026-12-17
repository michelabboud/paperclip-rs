# W2-27: billing invoices and reconciliation

Builder: strong. The POST imports provider-supplied bills from the request and appends financial ledger rows atomically. Production mode. Read `docs/guides/small-model-lanes.md` first and run the steps back to back.

**Goal and size.** Three routes, two invoice tables, one migration. Read and reconcile an invoice against recorded costs, or record a supplied invoice once. W2-27 owns `cost_events.provider_request_id` for invoice matching; its default null allows all existing cost writers to keep working. No wave prerequisite. Hand back checks to the coordinator; W2-29 depends on these invoice records.

**Threat sketch.** A foreign company user can try to read a bill or attach its run or event ID to a bill. A caller can retry during a disconnect or submit conflicting line identities. Enforce company scope and the board write gate, and serialize validated imports with an invoice identity and associated finance records committed together. Use local ledger data and supplied JSON only.

**Copy from** `crates/paperclip-server/src/routes_issues.rs` (`create_finance_event` and `list_finance_events_route`) for the finance route and error pattern.

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_billing_invoices.sql` | New, migration number from the coordinator. |
| `crates/paperclip-db/tests/phase13_store.rs` | Append the version assertion after the last ordered migration assertion and increment the length. |
| `crates/paperclip-db/src/lib.rs` | Append migration to `MIGRATIONS`. Add invoice methods beside `record_finance_event` and reuse the transaction-aware finance/activity code below. |
| `crates/paperclip-server/src/routes_billing_invoices.rs` | New routes and inline tests. |
| `crates/paperclip-server/src/lib.rs` | Module, merge, and two API descriptions as in step 3. |

## Step 1. Migration

```sql
ALTER TABLE cost_events ADD COLUMN provider_request_id TEXT;
CREATE INDEX IF NOT EXISTS cost_events_invoice_request_idx
  ON cost_events (company_id, biller, provider_request_id);

CREATE TABLE IF NOT EXISTS billing_invoices (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  biller TEXT NOT NULL,
  external_id TEXT NOT NULL,
  currency TEXT NOT NULL,
  receipt_hash TEXT NOT NULL,
  imported_by TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (company_id, biller, external_id),
  UNIQUE (company_id, id)
);
CREATE INDEX IF NOT EXISTS billing_invoices_company_created_idx
  ON billing_invoices (company_id, created_at, id);

CREATE TABLE IF NOT EXISTS billing_invoice_lines (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  invoice_id TEXT NOT NULL,
  external_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('inference', 'fee', 'credit')),
  amount_sub_cents BIGINT NOT NULL CHECK (amount_sub_cents >= 0),
  occurred_at TEXT NOT NULL,
  cost_event_id TEXT REFERENCES cost_events (id) ON DELETE SET NULL,
  run_id TEXT,
  provider_request_id TEXT,
  model TEXT,
  pricing_json TEXT NOT NULL DEFAULT '{}',
  FOREIGN KEY (company_id, invoice_id) REFERENCES billing_invoices (company_id, id) ON DELETE CASCADE,
  UNIQUE (invoice_id, external_id)
);
CREATE INDEX IF NOT EXISTS billing_invoice_lines_company_invoice_idx
  ON billing_invoice_lines (company_id, invoice_id);
```

Check: `cargo test -j 8 -p paperclip-db`.

## Step 2. Store and transaction

| Add or adapt | Contract |
|---|---|
| `Store::list_billing_invoices(&self, company_id: Uuid) -> StoreResult<Vec<Value>>` | Company-scoped header list, `created_at DESC, id DESC LIMIT 100`. |
| `Store::reconcile_billing_invoice(&self, company_id: Uuid, invoice_id: Uuid) -> StoreResult<Option<Value>>` | Same-company header, lines in `external_id ASC` order and the reconciliation below, using one read snapshot. |
| `Store::import_billing_invoice(&self, company_id: Uuid, input: &Value, actor_id: &str) -> StoreResult<Value>` | Validates the input schema in step 3, normalizes it, and writes one invoice transaction. |
| `lock_invoice_company_on(&self, conn: &mut sqlx::AnyConnection, company_id: Uuid) -> StoreResult<()>` | Company existence check; on PostgreSQL use `SELECT id FROM companies WHERE id = ? FOR NO KEY UPDATE`, on SQLite the same query without the lock clause inside `begin_write`. |
| `record_finance_event_on(&self, conn: &mut sqlx::AnyConnection, company_id: Uuid, input: &Value) -> StoreResult<Value>` | Extract the body of the existing public `record_finance_event`, including its validation, canonical receipt hash, lookup, insert, read-back and `finance_event.reported` activity. |
| `invoice_cost_candidates_on(conn: &mut sqlx::AnyConnection, company_id: Uuid, biller: &str, line: &Value) -> StoreResult<Vec<(Uuid, i64, String)>>` | Match by the rule below. Return up to two candidate IDs, sub-cent values and `cost_status`. |

Make the existing public `record_finance_event` a wrapper that calls `self.begin_write().await?`, locks the company with `lock_invoice_company_on`, calls `record_finance_event_on` and commits. Pass `conn` to the existing private `finance_event_by_key` and `finance_belongs_to_company` and execute every related query on that connection. Replace error-driven unique recovery after insert with `ON CONFLICT (company_id, idempotency_key) DO NOTHING`, then inspect `rows_affected()` and recheck the saved hash if skipped. Same key and hash returns the row; different hash keeps the existing error. An absent idempotency key has the same behavior as before.

Extract the INSERT body of `Store::log_activity` to a new private `async fn log_activity_on(conn: &mut sqlx::AnyConnection, company_id: Uuid, actor_type: &str, actor_id: &str, action: &str, entity_type: &str, entity_id: &str, agent_id: Option<Uuid>, run_id: Option<Uuid>, details: &Value) -> StoreResult<()>`, using the same `new_id`, `fmt_time(now())` and `paperclip_domain::redaction::redact_value`. Keep the public `log_activity` API as a wrapper on a pool-acquired connection. Use the helper for finance activity and invoice activity inside the invoice transaction so either every row commits or none does.

**Import order.** Validate and normalize before locking. Reuse `p10_parse_sub_cents`, `cost_exact_cents`, `p10_canonical`, `p10_sha256_hex` and `parse_time`/`fmt_time`. Normalize biller/external IDs, currency, UUIDs, exact decimal strings, timestamp and optional values. Sort lines by external ID. Hash the normalized object containing `biller`, `externalId`, `currency`, `lines` with `p10_sha256_hex(&p10_canonical(&value))`; leave the actor and server-generated IDs/times outside the hash.

1. Open `self.begin_write().await?` and lock the company. If a header exists for `(company_id, biller, external_id)`, return its original JSON on equal hash, or 409 `Invoice identifier already has different contents`. A replay does not repeat activity or charges.
2. Verify each supplied explicit `costEventId` and `runId` in the invoice company, including on non-USD and non-inference lines. A miss gives the specific 404 below. Insert the header and all lines with explicit columns and `new_id()`. If a header insert conflicts, re-read by identity and apply the same hash rule before inserting any lines.
3. For each inference line find cost candidates. Require at least one of `costEventId`, `runId`, `providerRequestId`. Bind company and biller plus every supplied reference (`id`, `heartbeat_run_id`, `provider_request_id`, `model`, respectively). A model alone proves nothing. Sort candidates by ID and take two. Count how many lines uniquely match each event. Keep ambiguous lines in the invoice, but skip the charge if a line has two candidates or shares its sole candidate with another line.
4. Inference chooses the explicit `costEventId` if supplied, otherwise its unique candidate. Other line kinds use only the explicit ID. For chosen inference IDs, suppress the charge if a finance row already matches company, biller, currency, cost event, `event_kind='inference_charge'`, `direction='debit'`, and has a `metadata_json.source` other than `provider_cost_report` (null also qualifies). Use parsed metadata, without SQL JSON dialect assumptions. Include rows inserted earlier in this transaction in this check.
5. For each remaining line use `record_finance_event_on`. Set `idempotencyKey` to `invoice:<invoice UUID>:<SHA-256 of JSON string external line ID using the existing canonicalizer>`, `biller`, `externalInvoiceId`, `amountCents`, `currency`, `occurredAt`, optional `costEventId` and `heartbeatRunId`, and `description` to `Invoice <externalId> · <externalLineId>` truncated at a UTF-8 boundary at 500 bytes. `eventKind` is `inference_charge`, `platform_fee`, or `credit_refund` for inference, fee, or credit. Direction is `credit` for credit and `debit` otherwise. Set `metadataJson` to `{ "source":"provider_invoice", "invoiceId":"…", "externalLineId":"…" }`.
6. Log user activity `accounting.invoice_imported`, entity type `billing_invoice`, entity ID the invoice ID, details `{ "biller", "externalId", "currency", "lineCount", "receiptHash" }` with real values, null agent/run. Commit and return the saved header. Repairs, provider credentials and provider calls belong outside this lane.

**Reconciliation.** Start a read transaction with `self.pool.begin_with("BEGIN").await?` and on PostgreSQL run `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY` before reading the header, lines and candidates. For non-USD, return `unsupported_currency` per line. For USD fee or credit, `non_inference`. For USD inference with two candidates, `ambiguous`; with zero, `unmatched`; with one, set `matchedEventId`, `recordedCents` and `differenceCents` (invoice minus recorded). A zero difference against a priced row is `matched`; otherwise `difference`. For a unique match reused across lines, set each such line's status to `ambiguous` and keep the evidence fields. Without one unique candidate the three evidence fields are null. Read and preserve line position by external ID. Read routes never create finance records.

Check: `cargo check -j 8 -p paperclip-db` and `cargo test -j 8 -p paperclip-db --test phase10_store`.

## Step 3. Routes, JSON and validation

| Route | Success |
|---|---|
| `GET /api/companies/{cid}/accounting/invoices` | 200 array of headers, `[]` when empty. |
| `POST /api/companies/{cid}/accounting/invoices` | 201 header on initial import and replay. |
| `GET /api/companies/{cid}/accounting/invoices/{invoiceId}` | 200 `{"invoice":<header>,"lines":[<line>,…]}`. |

Header keys `id`, `companyId`, `biller`, `externalId`, `currency`, `receiptHash`, `importedBy`, `createdAt` are strings. Line keys `id`, `companyId`, `invoiceId`, `externalId`, `kind`, `amountCents`, `occurredAt`, `costEventId`, `runId`, `providerRequestId`, `model`, `pricing`, `status`, `matchedEventId`, `recordedCents`, `differenceCents`. Amounts in line and reconciliation JSON are strings with seven fractional digits, including signed differences. Association/evidence fields are null when absent. `pricing` is `{}` when absent. A nonempty pricing object has the keys below, with missing fields null and redacted `evidence`.

**POST body.** JSON object with `biller` (trimmed 1–150 characters), `externalId` (trimmed 1–200), `currency` (exactly three ASCII letters, stored uppercase), `lines` (1–2000 objects). Each line has required `externalId` (trimmed 1–200), `amountCents` (nonnegative decimal string up to 160 characters or JSON number, representable as i64 sub-cents through the existing parser), `occurredAt` (RFC 3339 with offset); optional `kind` (`inference` default, `fee`, `credit`), `costEventId` and `runId` (UUID strings), `providerRequestId` and `model` (strings of 1–250 characters) and `pricing` (object). `pricing` accepts `source` (`provider_reported`, `provider_invoice`, `operator`, `rate_card`, `unknown` default), `version` (up to 100 characters), `evidence` (up to 1000), `serviceTier` (up to 50), `contextTier` (`short` or `long`), `inputCentsPerMillion`, `cachedInputCentsPerMillion`, `outputCentsPerMillion`, `cacheWriteCentsPerMillion` (money grammar as above). Ignore unknown keys. Treat null optional fields as absent and sanitize pricing evidence with `paperclip_domain::redaction::redact_text` before persistence. Canonical JSON for an absent price object is `{}`. Use `routes_issues::board_user_id` for the importer.

| Caller | GET list/detail | POST |
|---|---|---|
| Nobody signed in | 401 `authentication required` | same |
| Agent of this company | 403 `board access required` | same |
| Agent of another company | 403 `board access required` before lookup | same |
| Viewer of this company | 200 | 403 `Viewer access is read-only` |
| Member of this company | 200 | 201 |
| Administrator with company access | 200 | 201 |
| Local board | 200 | 201 |
| Board without company access | 404 `resource not found` | same |

Use `actor.require_board()`, parse the company UUID, `actor.can_access_company`, and `Store::get_company` before interpreting body or invoice ID. Call `actor.require_company` only on POST for the write restriction. Company absent or malformed is 404 `resource not found`. Detail with absent, malformed or cross-company invoice is 404 `Invoice not found`. Missing or foreign references give 404 `Invoice cost event not found` or `Invoice run not found`. For canonical identity mismatch use the 409 in step 2. Use `Result<Json<Value>, JsonRejection>` to authorize before interpreting extraction errors. Malformed JSON or shape, invalid fields and decimal overflow are 400 `Invalid invoice <field>` using the first invalid field (`body` for the object/extractor, `lines` for its array, `lines.<key>` and `lines.pricing.<key>` for nested fields). Duplicate trimmed line IDs give 400 `Invoice line identifiers must be unique`. Cap body size at 8 MiB using `DefaultBodyLimit` on the invoice collection and translate body-size rejection to 413 JSON `Invoice body is too large` via `StatusCode::PAYLOAD_TOO_LARGE` and `Json`. Unhandled storage errors are 500 `internal server error`. All planned errors use `{"error":"…"}`.

In `src/lib.rs` add `pub mod routes_billing_invoices;` beside `routes_issues`, `.merge(routes_billing_invoices::routes())` after `routes_issues::routes()`, and the two collection (`&["get", "post"]`) and detail (`&["get"]`) API description entries after the existing finance-events entry.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4. Tests

Use in-memory SQLite and the same handler setup as the finance routes; copy session and viewer actor construction from `src/routes_workspace_preferences.rs`. Seed cost candidates and provider requests with explicit SQL in fixtures.

| Test | Input | Expected |
|---|---|---|
| `invoice_import_posts_atomic_ledger_and_audit` | Inference, fee and credit | 201; three lines with exact amounts; debit, debit, credit with correct kinds; one invoice activity. |
| `invoice_replay_ignores_line_order_and_keeps_original_importer` | Two members send equivalent normalized payloads concurrently, then repeat from the other member | Same header and original importer on every 201; once-only lines, finance events and activities. |
| `invoice_rejects_changed_receipt_and_rolls_back_invalid_reference` | Same identity with changed money, then a new invoice with one foreign run/event | 409 then exact 404s; no rows added on either failure. |
| `invoice_rejects_bad_body_and_duplicate_lines` | Bad timestamp, currency, negative/overflow money, missing lines, duplicate trimmed ID | Exact 400 errors before any write. |
| `invoice_reconciliation_reports_all_match_states` | USD unique equal, difference, unpriced equal, empty, two candidates, repeated target and fee; non-USD | Correct statuses, decimals, evidence nulls and stable line order on repeated GET. |
| `invoice_does_not_duplicate_verified_debit` | Existing charge and one candidate shared by two lines, then a provider report-only debit for a separate event | No new debit on the first two cases. A `provider_cost_report` alone does not suppress the invoice debit. |
| `invoice_reads_and_writes_enforce_caller_scope` | Anonymous, own/foreign agents, viewer, member, other company board | Rights table; a foreign invoice ID under one's own company path gives the same 404 as a miss. |

Check: `cargo test -j 8 -p paperclip-server --lib routes_billing_invoices`, then format and clippy from the guide.

## Differences from the original

- Use the port's bounded i64 sub-cent representation and normalized JSON with explicit nulls. Preserve invoice lines if a referenced event disappears by clearing the link. The original deletes such lines by foreign-key cascade.
- Use the Rust tenant 404 and viewer write gate. Null optional input fields are accepted for clients that round-trip nulls. The Rust finance helper retains its existing system activity and writes it in the same transaction.
- Provider request IDs on pre-existing events are null and become matchable only when supplied by the ledger writer. UUID and validation errors use the fixed Rust JSON errors. Pricing evidence uses the existing text redaction.

Coordinator sources: wave split W2-27; route-gap section 2, `routes/costs.ts` lines 473, 474 and 476; original `services/billing-reconciliation.ts`, `accounting-transaction.ts`, `receipt-fingerprint.ts`, `packages/shared/src/accounting.ts`, `packages/db/src/schema/accounting.ts`, and correction callers in `__tests__/decision-models.test.ts` and `fast-responses.test.ts`.
