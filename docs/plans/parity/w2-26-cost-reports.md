# W2-26: cost breakdowns and data quality

Builder: small. Production mode. Read `docs/guides/small-model-lanes.md` first and run the steps back to back.

**Goal and size.** Four original addresses, no migration. Add user attribution, data quality and an issue subtree summary. Mount the existing finance-events handler at a second address. No wave prerequisite. The coordinator receives changed files and check evidence when the steps finish.

**Threat sketch.** Cost, identity and receipt metadata are company data. Agents and board readers outside the company must be refused, and reading an issue cannot reveal spend on private branches. Use bound SQL, authorize the company and issue before returning results, and project only the known safe receipt fields.

**Copy from** `crates/paperclip-server/src/routes_issues.rs` for the existing finance date/range conventions, routing, auth and response construction.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add report functions beside `issue_cost_summary`. Keep `Store::issue_cost_summary` for the existing direct-summary contract. |
| `crates/paperclip-server/src/routes_issues.rs` | Add the four route registrations and shared authorization/helpers. |
| `crates/paperclip-server/src/lib.rs` | Four API descriptions near their related cost, issue and finance descriptions. |
| `crates/paperclip-server/tests/routes_issues.rs` | Add report and parity tests; update `issue_cost_summary_and_exclude_root_loud` as described below. |

## Step 1. Store functions

| Add on `Store` | Returns |
|---|---|
| `costs_by_user(&self, company_id: Uuid, from: Option<&str>, to: Option<&str>) -> StoreResult<Value>` | User report below. |
| `cost_data_quality(&self, company_id: Uuid, from: Option<&str>, to: Option<&str>, as_of: OffsetDateTime, can_retry: bool) -> StoreResult<Value>` | Data quality report below. |
| `issue_cost_tree(&self, company_id: Uuid, root_id: Uuid) -> StoreResult<Vec<(Uuid, Option<Uuid>)>>` | Root and descendants with their `parent_id`, using one recursive query, company-bound on both anchor and recursive terms. Use `UNION` to terminate cycles and skip `hidden_at IS NOT NULL` rows and their branches. |
| `issue_cost_rollup(&self, company_id: Uuid, root_id: Uuid, included: &BTreeSet<Uuid>, as_of: OffsetDateTime) -> StoreResult<Value>` | One summary with both legacy and original-address fields, selected for each address in step 2. |

All new cost sums use integer `amount_sub_cents` and existing `cost_exact_cents` and `cost_spend_cents` for display. Use the ordinary input expression in `Store::issue_cost_summary` for cached legacy OpenAI rows. Count and sum explicit columns. Cast final SQL integer sums to `BIGINT` for `int` decoding on both engines. For multi-query reports open `self.pool.begin_with("BEGIN").await?`; on PostgreSQL run `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY` before reads. Use `cost_range_bounds` as in `list_finance_events` for time normalization. Parse JSON TEXT in Rust for typed flags. Keep malformed JSON from being treated as positive evidence.

### By user

Join `cost_events` to `heartbeat_runs` on `heartbeat_run_id`, `company_id` and agent ID. For `decision`, `fast_response`, `prompt_injection` take `cost_events.responsible_user_id`; for other usage kinds use the matched run's `responsible_user_id`. Join that ID to `company_memberships` in the same company with `principal_type='user'` and `principal_id <> 'local-board'`. Keep all membership statuses for attribution and count active memberships only. Join `"user"` on the member ID for `name` and `image`. Charges without that membership go into the single null group. A member missing a directory name is `Former user` on a charged row, `Unknown user` on an active zero-spend row. Sort charged rows by spend descending, ID ascending, null IDs last on ties. Append zero-spend active members by displayed name then ID.

Response is `{"activeUserCount":0,"rows":[]}` when empty. Row keys: `userId`, `userName`, `userImage`, `eventCount`, `estimatedEventCount`, `unpricedEventCount`, `costCents`, `costCentsExact`, `inputTokens`, `cachedInputTokens`, `outputTokens`, `runCount`. The three user fields are null for the unattributed row and an unavailable `userImage` is null. Counts are integers. `runCount` counts distinct matched run IDs. Count `cost_status='estimated'` as estimated and `cost_status='unpriced' AND billing_type <> 'subscription_included'` as unpriced. `costCents` is a number and `costCentsExact` is a string with seven decimal places.

### Data quality

Events qualify if `billing_type='unknown'` or `cost_status='unpriced' AND billing_type <> 'subscription_included'`. Reason, in order: `unknown_billing` for unknown billing type, `missing_model` for model `unknown` or empty, otherwise `missing_price`. Use event `occurred_at`. Runs qualify if `cost_accounting_pending=1` and status is `succeeded`, `failed`, `timed_out`, `cancelled` or `interrupted`. Use `COALESCE(finished_at,created_at)` for their occurrence. Join agent names on both company and agent IDs. For run provider and model, read text from `usage_json.provider` / `usage_json.model`.

Run reason, in order: `retryable` when `cost_accounted_at` is present. Next, `retryable` if `usage_json.accountingCaptureFailed` is anything except the boolean true and either `usage_json.accountingProviderWorkStarted` or `result_json.executionRecovery.providerWorkStarted` is boolean false. Next, if `accountingCaptureFailed` is true or `usage_json.accountingReceiptReady` is false, return `waiting_for_receipt` until 15 minutes after occurrence and `receipt_unavailable` starting at 15 minutes. Otherwise `retryable`. These classifications are display-only.

Take 26 events and 26 runs ordered by occurrence descending then ID ascending, within the inclusive range. Independently truncate each to 25 after setting its `hasMore` flag. JSON: `{"canRetry":true,"events":[],"runs":[],"hasMoreEvents":false,"hasMoreRuns":false}` with the runtime `canRetry` value. Each item has `id`, `runId`, `agentId`, `agentName`, `agentAppearance`, `occurredAt`, `provider`, `model`, `reason`. `agentAppearance` came with P31, absent associations or provider/model are null, and a run item's `id` equals its `runId`. Exclude raw errors and the rest of the receipt.

### Issue rollup

Select charges by company and the authorized included issue IDs. Count `included.len()` even with no charges. Read runs separately to avoid event fan-out. Include a run of this company with `started_at` if its `issue_id` is included, its parsed `context_snapshot.issueId` is included, or there is an `activity_log` row with the same company and `run_id`, `entity_type='issue'` and included `entity_id`. Count each run ID once. Sum nonnegative milliseconds between `started_at` and `finished_at` or `as_of` for an unfinished run. Missing all included issues gives zero counts, money, tokens and duration. Keep the root ID even if it was excluded.

Original-address JSON: `{"issueId":"…","issueCount":0,"includeDescendants":true,"costCents":0,"costCentsExact":"0.0000000","inputTokens":0,"cachedInputTokens":0,"outputTokens":0,"runCount":0,"runtimeMs":0}`. The rollup also computes `eventCount`, `amountSubCents`, `spendCentsExact`, `spendCents` for the legacy adapter. All money and counters have the same types as in the existing legacy response. Use `BTreeSet<Uuid>` from `std::collections`. If batching included IDs for queries, use up to 500 placeholders per batch and deduplicate run IDs across batches.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 2. Routes and rights

| Route | Handler and 200 answer |
|---|---|
| `GET /api/companies/{cid}/costs/by-user` | New `costs_by_user_route`; user report. |
| `GET /api/companies/{cid}/costs/data-quality` | New `cost_data_quality_route`; quality report. `canRetry` is false for company viewers and true otherwise. |
| `GET /api/companies/{cid}/costs/finance-events` | Mount `get(list_finance_events_route)` directly. Existing `/api/companies/{cid}/finance-events` GET/POST registration stays in place. |
| `GET /api/issues/{id}/cost-summary` | New `issue_tree_cost_summary_route`; original-address JSON. Use a UUID or trim and uppercase an issue identifier before `Store::get_issue_by_ref`. |

For the finance alias the exact response is the existing array from `list_finance_events`/`finance_event_from`: `id`, `companyId`, `agentId`, `issueId`, `projectId`, `goalId`, `heartbeatRunId`, `costEventId`, `idempotencyKey`, `receiptHash`, `billingCode`, `description`, `eventKind`, `direction`, `biller`, `provider`, `executionAdapterType`, `pricingTier`, `region`, `model`, `quantity`, `unit`, `amountSubCents`, `amountCentsExact`, `amountCents`, `currency`, `estimated`, `externalInvoiceId`, `metadataJson`, `occurredAt`, `createdAt`. The existing optional fields serialize as null. Keep existing occurrence/creation/ID descending order and range/limit behavior. `limit` defaults to 100 and accepts 1–500. `finance_range`/`parse_cost_range` keep the alias's date/period validation and all-time default. Bad limit or range: 422 `invalid 'limit' value`, `invalid 'period'`, `invalid 'from' date`, `invalid 'to' date`, `all-time period cannot have date bounds`, `from must not be after to`.

Add `parse_cost_report_range(query: &HashMap<String, String>, as_of: OffsetDateTime) -> Result<(Option<String>, Option<String>), ApiError>` beside `parse_cost_range` for by-user and data-quality. These two default to UTC month start through `as_of` inclusive. `period=all` means no bounds and forbids supplying `from`/`to` even if empty. `period=month` or an omitted period accepts explicit bounds; an absent explicit side is unbounded. Each supplied date must be `YYYY-MM-DD` (midnight UTC on either side) or RFC 3339 with offset. Reject reversed bounds. Use the same error texts as the finance alias with 400 via `ApiError::bad_request`. Use one `as_of` per request. Use `fmt_cost_ts` for normalized bounds and `ApiError` 400 `Invalid cost query` if query decoding fails on either new report or the issue route.

For the issue route the root and descendants must be readable. Require board access before lookup. Use `routes_tree_control::tree_board_actor` and `Store::readable_tree_issues` with the candidate IDs including the root. Check `actor.can_access_company` first, and treat `BoardSource::LocalImplicit` as an instance admin for the issue visibility check. Traverse only readable edges reachable from the root, pruning unreadable branches and tracking visited IDs. Finally drop the root from the included set when `excludeRoot=true` or `1`; every other value includes it. An empty candidate set or an unreadable root gives 404 `issue not found`. Add `async fn readable_cost_issue_ids(state: &AppState, actor: &Actor, company_id: Uuid, root_id: Uuid, exclude_root: bool) -> Result<BTreeSet<Uuid>, ApiError>` to do the traversal and visibility check for both addresses.

In the existing `issue_cost_summary` handler keep its board/company gate and legacy JSON keys. Accept identifier references after that gate and ensure the resolved issue belongs to the path company. For no `excludeRoot` (or any value other than `true`/`1`), check root readability then call the existing `Store::issue_cost_summary` for the direct response. For `true`/`1` share the new rollup, with `includeDescendants:true` and `issueCount`, `eventCount`, `inputTokens`, `cachedInputTokens`, `outputTokens`, `amountSubCents`, `spendCentsExact`, `spendCents`, `issueId` as the legacy shape.

| Caller | By user / data quality | Finance alias | New issue address |
|---|---|---|---|
| Nobody signed in | 401 `authentication required` | same | same |
| Agent of this company | 403 `board access required` | same | same |
| Agent of another company | 403 `board access required` before lookup | same | same |
| Viewer of this company | 200, `canRetry:false` | 403 `Viewer access is read-only` from existing handler | 200 for a readable issue |
| Member of this company | 200 | 200 | 200 for a readable issue |
| Administrator | 200 with company access | same | 200 for a readable issue |
| Local board | 200 | 200 | 200 |
| Board without company or issue access | 404 `resource not found` | 404 `resource not found` | 404 `issue not found` |

For the two new company reports use `actor.require_board()`, parse `cid` to UUID, then check `actor.can_access_company(cid)` and `Store::get_company(cid)` before query validation. Other missing or malformed IDs use the 404 for that address. Preserve the existing finance handler's extractor rejections. Unhandled storage errors become 500 `internal server error`. All planned application errors use `{"error":"…"}`.

In `src/lib.rs` add `&["get"]` entries after company cost summary (by-user and data-quality), after the direct issue cost summary (new issue path), and after the `/finance-events` entry (alias). Existing module and merge already serve these paths.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Add to `crates/paperclip-server/tests/routes_issues.rs` using its in-memory router. Add session-based viewer/member fixtures using the `Actor` shape verified in `src/routes_workspace_preferences.rs`, or scoped board keys via the test router where suitable.

| Test | Input | Expected |
|---|---|---|
| `by_user_counts_zero_former_and_unattributed_users` | Two humans, a former member, a foreign run and a `local-board` charge, plus one tool charge with its own responsible ID | Same-company attribution only, foreign/synthetic amounts under null, zero row for the second human, exact sum equals seed spend. |
| `cost_data_quality_bounds_and_redacts_each_list` | 26 priced gaps and 26 pending terminal runs; active run and normally priced subscription excluded; seed waiting before/at 15 minutes and a raw secret-shaped error | 25 of each, both `hasMore` true, correct reasons, safe projected fields. |
| `finance_events_alias_uses_existing_contract` | GET both addresses with bounds/limit and again with invalid limit | Same bodies and statuses. POST old address still works. |
| `issue_rollup_accepts_ids_and_excludes_only_root` | Lowercase identifier and UUID, grandchild, sibling, other company and one run with two charges | Same response by both refs, subtree only, run counted once, `excludeRoot=1` drops root alone. Hidden branches absent. |
| `issue_rollup_respects_another_persons_private_branch` | Two company board users, one with access to private child and one without | Only the authorized reader counts the child and its descendants, events and runs. |
| `issue_cost_summary_and_exclude_root_loud` | Existing test of legacy route with no flag and with `excludeRoot=true` | Preserve direct assertions; replace prior expected 422 with 200 and an empty legacy rollup for the root-only fixture. |
| `cost_reports_refuse_bad_inputs_and_callers` | Invalid date/period/limit, missing ID, anonymous, two agents, foreign board, viewer | Exact matrix statuses and errors; two new company reports authorize before validating query values. |
| `cost_reads_repeat_without_writes` | Repeat all reads with only completed runs and a fixed date range | Same JSON, no new events, no change to run accounting flags. |

Check: `cargo test -j 8 -p paperclip-server --test routes_issues`, then format and clippy from the guide.

## Differences from the original

- The finance alias keeps the existing Rust wire shape, board gate and date/limit rules. Company and issue reads use the port's tenant and private-resource 404 conventions. The legacy issue route retains direct totals by default for existing consumers.
- The original joins `agents.appearance` and native finalization evidence for data quality, and filters harness issues in the tree. The Rust schema lacks those fields and finalization table. The appearance came with [P31](p31-agent-avatars.md). Use verified receipt flags, and use `issues.hidden_at` and existing issue readability for the tree.
- Include the port's direct `heartbeat_runs.issue_id` association alongside the original context/activity associations because the Rust writer records it. Exact money follows the port's integer storage scale.

Coordinator sources: wave split W2-26; route-gap section 2, `routes/costs.ts` lines 100, 233, 243 and 314; original `services/costs.ts`, `cost-date-range.ts`, `cost-data-quality.ts` and `finance.ts`, `__tests__/costs-service.test.ts`, `cost-data-quality.test.ts` and `cost-data-quality-routes.test.ts`.
