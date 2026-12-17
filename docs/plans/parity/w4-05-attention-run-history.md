# W4-05 Attention run history

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W2-42. Size: 1 route, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** A board user can page through recent failed runs and provider-limit waits on tasks they may read.
Fixed labels explain how the task or recovery progressed.

**Threat sketch.** A board member might probe a private task through a run title, error dump, or page count.
Apply the existing board task/project filter before filling the page. Project fixed labels instead of persisted
diagnostics. Use the existing board actor and company gates and keep the per-person rate bucket tenant-scoped.

**Copy from** `crates/paperclip-server/src/routes_chat.rs` for the in-memory rate limiter and its monotonic tests.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add one store method by `runs_for_issue` |
| `crates/paperclip-server/src/routes_attention_run_history.rs` | New GET, rate limiter and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and one description entry |

## Step 1. Store

Add
`pub async fn list_attention_run_history(&self, company_id: Uuid, actor: &tree_control::TreeControlActor, before: Option<(OffsetDateTime, Uuid)>) -> StoreResult<Vec<Value>>`
on `Store`. Use the `TreeControlActor` in `paperclip_db::tree_control` and its already-implemented
`Store::readable_tree_issues(company_id, actor, &ids)`. Do not make a new user-to-issue access rule.

- Scan candidates by `r.created_at DESC, r.id DESC` in batches of 200, filtering by company and
  `r.status IN ('failed','timed_out') OR r.error_code = 'provider_limit_wait'`. Join `agents a` on
  `a.id = r.agent_id AND a.company_id = r.company_id`. Select `r.id,r.agent_id,a.name,r.issue_id,r.scope_kind,r.context_snapshot,r.created_at,r.error_code`.
  Filter subsequent batches with `r.created_at < ? OR (r.created_at = ? AND r.id < ?)` using the last scanned
  candidate. The initial cursor uses the same condition and `fmt_time(at)`. For an initial cursor with
  submillisecond precision, the timestamp comparison is `r.created_at <= ?` at the truncated millisecond,
  regardless of id. All stored run timestamps use the port's fixed-width UTC format.
- Use the typed `issue_id` first. For a legacy issue-scoped row with no typed id, try only the UUID in
  `context_snapshot.issueId` then `context_snapshot.taskId`, in that order, as in `tree_control.rs`'s
  `run_issue_id` and `json_issue_id`. Treat missing, corrupt or non-UUID references as absent. A present typed
  id that is missing or inaccessible never falls back. Batch-load `issues(id,identifier,title,status)` by
  company and those ids. Require `hidden_at IS NULL AND scope <> 'chat' AND conversation_agent_id IS NULL`.
  Generate placeholders from the batch length as `tree_issue_ids_on` does, and bind every id.
- Pass the eligible task ids to `readable_tree_issues`. Append only candidates whose selected task exists in
  that batch's allowed set. Take the first 100 visible candidates across batches. Stop at 100 or when the
  database has no more candidates. A batch of inaccessible rows is no reason to stop paging early. Only
  query outcome evidence for the returned runs.
- A cause is `Provider usage limit` for `native_provider_usage_limit` or `provider_limit_wait` as error
  code, and `Failed run` otherwise. Outcome priority is `Task completed` for task status `done`, then
  `Task cancelled` for `cancelled`, then `Work resumed` if a later `running` or `succeeded` heartbeat row
  explicitly binds the same task in the same company through `issue_id` and has strictly greater
  `created_at`. Next is `Recovery resolved` if a W2-42 recovery row matches the company, source issue,
  `cause = 'native_provider_usage_limit'`, `status = 'resolved'`, and UUID `evidence.runId` equals this run.
  Otherwise use `Run recorded`. W2-42's `issue_recovery_actions` owns those columns and JSON evidence;
  use an explicit `SELECT evidence` on that key and parse the JSON in Rust. A duplicate matching resolution
  produces one result row, and malformed evidence never means resolved. A scheduled or queued retry alone is
  insufficient evidence of resumed work.
- The HTTP projection below is the returned store value. Keep the stored millisecond `created_at` as
  `recordedAt`. Store failures other than the explicitly skipped malformed legacy evidence use
  `StoreError`. No write, log or worker call.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 2. Route

`GET /api/companies/{cid}/attention/run-history` returns 200 and an array of
`{"runId":"uuid","agentId":"uuid","agentName":"text","taskId":"uuid","taskTitle":"text","identifier":null,"recordedAt":"timestamp","reason":"Failed run","outcome":"Run recorded"}`
with actual labels and values, and `identifier` a string if present. Empty is `[]`.

With the authenticated API layer, parse company UUID, call `actor.require_company`, then `actor.require_board()`
and `get_company`. Use
`crate::routes_tree_control::tree_board_actor(&actor)` for the reader, with the matching local board id mapping.
On nonexistent, malformed or inaccessible company return 404 `resource not found`. Other storage failures
return 500 `internal server error`. The only query forms are empty and `?at=<UTC RFC3339>&id=<uuid>`. Check
both fields and reject duplicates, unknown keys, offsets other than the UTC `Z` spelling and parse failures.
Use a Serde struct with `deny_unknown_fields` and `Result<Query<_>, QueryRejection>` to postpone errors until
after access. The text is 400 `Invalid run history cursor`. The client pages with the last row's
`recordedAt` and `runId`. The boundary is exclusive and stable even when timestamps tie.

| Caller | Result |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 403 `board access required` |
| Agent of another company | 404 `resource not found` |
| Viewer | 200 with only their readable tasks |
| Member | 200 with only their readable tasks |
| Administrator | 200 with the existing administrator task visibility in this accessible company |
| Local board | 200 under the same local board visibility rule |

After cursor and rights checks consume a rate slot. Use one limiter per router using an Axum
`Extension<Arc<Mutex<RunHistoryLimiter>>>`. Add
`fn consume(&mut self, company_id: Uuid, user_id: &str, at: Instant) -> (bool, u32, u64)` on the new
`RunHistoryLimiter`. Adapt the pattern's key and locking to a `VecDeque<Instant>` per company/user and
a rolling 60-second window. Drop hits at least 60 seconds old, allow 60 hits in the current window,
and periodically sweep empty keys every 60 seconds. Test using injected `Instant` values, with no waits.
Release the mutex before any store call. With admitted or limited results include
`X-RateLimit-Limit: 60` and `X-RateLimit-Remaining` as decimal integers. When limited return 429,
`Retry-After` as the positive ceiling of seconds until the oldest hit expires, and body
`{"error":"Run history rate limit exceeded","retryAfterSeconds":n}`. Make the handler return
`Result<Response, ApiError>` so this explicit rate response can carry the extra key and header.

In `crates/paperclip-server/src/lib.rs` add `pub mod routes_attention_run_history;` next to `routes_issues`,
merge `routes_attention_run_history::routes()` immediately after `routes_issues::routes()`, and add the
company run-history address with `&["get"]` beside the company issue descriptions.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use `routes_chat.rs`'s limiter test pattern and the authenticated company/actor fixtures in
`crates/paperclip-server/tests/phase44_tree_control.rs`. Seed heartbeat and task rows with the explicit columns in step 1, and seed recovery
through the W2-42 fixture for the resolved case.

| Test | Input | Expected |
|---|---|---|
| `run_history_labels_failure_limit_and_recovery` | Failed, timed out, limit wait, resolved hold, later running and later queued fixtures | Only relevant rows. Fixed reason/outcome order. Queued does not count as resumed |
| `run_history_only_includes_visible_work` | Two board people, each with one private task. A private project. A chat and a hidden task | Each sees their permitted rows only. Page fills after hidden candidates. No diagnostic text |
| `run_history_gate_and_cross_company` | Anonymous, both agents, board in another company | 401/403/404 as table, with no body content from hidden tasks |
| `run_history_cursor_repeats_stably` | Tied timestamp across the 100-row page boundary, same cursor twice | Strict split, no duplicate id, identical repeated page |
| `run_history_cursor_refuses_bad_query` | Only id, bad time, bad UUID, duplicate key or extra key | 400 and exact text, before rate spending |
| `run_history_rate_buckets_are_personal` | 60 accepted, repeat at same time, same id in another company, second person, time advanced 60s | 61st is 429 with all fields. Other buckets and later hit succeed |

Check with `cargo test -j 8 -p paperclip-server --lib routes_attention_run_history`, then format and clippy from the guide.

## Differences from the original

- The Rust database binds native and normal runs by `issue_id`, with legacy snapshot fallback for old candidates.
  For the stronger statement that work resumed, require a later typed task binding. The port omits its existing hidden
  and conversation rows, and uses the board visibility check from tree control. It has no separate upstream harness
  or idle Slack view filter at this checkpoint.
- Stored times use canonical milliseconds and the endpoint collapses duplicate recovery evidence to one run row.
  Cross-company access follows the port's 404 convention.

Source anchors for the coordinator are `server/src/routes/attention.ts:95–111`, `server/src/services/attention-provider-limits.ts:179–202`,
`server/src/services/issue-visibility.ts:80–86,181–190`, `server/src/services/company-search-rate-limit.ts`,
`packages/db/src/schema/issue_recovery_actions.ts`, and `server/src/services/attention-provider-limits.test.ts`.
