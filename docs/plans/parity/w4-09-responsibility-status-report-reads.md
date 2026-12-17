# W4-09 Read responsibility status reports

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-27 and its W4-30 prerequisite.
Size: 2 routes, 0 tables, 1 new file. Start the next ready plan after checks and acceptance.
Read `docs/guides/small-model-lanes.md` first.

**Goal.** A person can read the latest status of their active responsibilities and see the last ten reports
for one responsibility, the chosen reporter, and whether a report was requested.

**Threat sketch.** A company caller could request another person's dashboard or infer private work from a reporter
selection. Use only the prerequisite's directed-owner authorization and the scoped projection shared with the
write/request routes. Read reports from the authorized company and ownership scope.

**Copy from** `crates/paperclip-server/src/routes_responsibility.rs` for the enabled check and fixtures.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add the overview id selector beside `list_responsibilities` |
| `crates/paperclip-server/src/routes_responsibility_report_reads.rs` | New GETs and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge, company description, and GET added to the report detail description |

## Step 1. Prerequisite projections and store read

W4-30 installs the shared guard in `routes_responsibility.rs`:
`pub(crate) async fn authorize_responsibility_read(state: &AppState, actor: &Actor, raw_id: &str) -> Result<(Uuid, Uuid, String), ApiError>`
returns company, responsibility id and owner. The companion company guard
`pub(crate) async fn authorize_responsibility_owner(state: &AppState, actor: &Actor, company_id: Uuid, requested: Option<&str>) -> Result<String, ApiError>`
returns the trusted board person or directed run person. These helpers check `enableResponsibilities`, the
company/trust fence and the requested owner. The local board resolves to the existing local responsibility owner id.

W4-27 supplies both read projections in its report service/module, `routes_responsibility_status_reports.rs`:

```rust
// Already used to answer a successful report write or request.
pub(crate) async fn status_report_state(
    state: &AppState, actor: &Actor, company_id: Uuid, responsibility_id: Uuid, at: OffsetDateTime,
) -> Result<Value, ApiError>;
// Shares the same reporter selection, latest-report formatting and request lookup.
// Returns one public summary per id in input order, using batched reads.
pub(crate) async fn status_report_summaries(
    state: &AppState, actor: &Actor, company_id: Uuid, responsibility_ids: &[Uuid], at: OffsetDateTime,
) -> Result<Vec<Value>, ApiError>;
```

The prerequisite owns `responsibility_status_reports`, current/history sort, reporter selection and private
request-task write rules. Report history orders `created_at DESC, id DESC`. The reporter is chosen from agents
able to take work, first by relevant work, then the top reporting agent, then the first usable agent. The
shared projection makes the same choice the writer/request path sees. A request is pending if the latest open
status-update task is newer than the latest report or there is no report. The task's body/id is never returned here.

Add
`pub async fn list_active_responsibility_report_ids(&self, company_id: Uuid, owner_user_id: &str) -> StoreResult<Vec<Uuid>>`
to `Store`. Use explicit, bound SQL:
`SELECT id FROM responsibilities WHERE company_id = ? AND owner_user_id = ? AND status = 'active' ORDER BY sort_order, created_at, id`.
It returns all active IDs in order without a second per-id lookup. No migration or writes in this brief.
Check with `cargo check -j 8 -p paperclip-db`.

## Step 2. Routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/responsibilities/status-reports` | 200 `{"ownerUserId":"text","freshDays":7,"reports":[]}`, with a summary per active id. |
| `GET /api/responsibilities/{id}/status-report` | 200 state for the authorized responsibility. |

Summary is
`{"responsibilityId":"uuid","current":null,"reporterAgentId":null,"reporterBasis":null,"updateRequested":false}`.
Use actual values when present. `reporterBasis` is `works_under`, `top_agent`, `first_agent` or null.
Detail is `{"current":null,"reporterAgentId":null,"updateRequested":false,"history":[]}` when there
are no reports, no eligible reporter and no request. Each history entry is
`{"status":"on_track","message":"text","agentId":null,"userId":null,"writtenAt":"timestamp"}`. Actual author
id is supplied in the appropriate field. The other is null. Status is `behind`, `at_risk`, `on_track` or
`unknown`. A non-null `current` is the newest history entry plus `detail` (string or null) and
`outOfDate` (true only when older than seven full days). The shared projection supplies those exact fields.

On the company route, parse company UUID and accept only optional `ownerUserId`. One nonblank value with
at most 200 characters. Reject malformed or duplicate query fields or extra keys with 400
`Invalid responsibility status report query`. Use `Result<Query<_>, QueryRejection>` so the shared company
owner gate can first run with no requested owner on malformed input. With valid input call
`authorize_responsibility_owner` with the requested owner and pass its result into the store read. Pass all
result ids and one `paperclip_domain::now()` into `status_report_summaries`. Return its ordered vector.

On detail, call `authorize_responsibility_read` and use its company and responsibility ids for
`status_report_state`, with one `now()` for the freshness comparison. Ignore query fields on detail.
Keep `ApiError` for all errors. Authenticated flag off returns 404 `Responsibilities are not enabled`.
Malformed or inaccessible company on the company path gives 404 `resource not found`. Unknown, malformed or
cross-company responsibility gives 404 `Responsibility not found`. A mismatched owner gets
404 `Dashboard item not found`. Same-company agents outside the trust rule receive 403
`Responsibilities are outside this agent's authorization boundary`. No verified directed user gives
403 `A personal dashboard requires a user or a run directed by that user`. A mismatched authorizing user
gives 403 `Dashboard access requires the authorizing user`. Unexpected storage failures give
500 `internal server error`.

| Caller | Both GET routes, with flag enabled |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | Allowed only for verified directed owner in the existing trust scope. Otherwise 403 or owner-mismatch 404 |
| Agent of another company | 404 |
| Viewer | Own reports only |
| Member | Own reports only |
| Administrator | Own report scope. No override of GET ownership |
| Local board | Existing local responsibility owner scope |

Register `pub mod routes_responsibility_report_reads;` and merge its `routes()` next to W4-27's router.
Add a description for `/api/companies/{cid}/responsibilities/status-reports` with `&["get"]` and add
`"get"` to the existing `/api/responsibilities/{id}/status-report` methods in `crates/paperclip-server/src/lib.rs`.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the copy file's setup and agent fixtures. Create active and inactive responsibilities. W4-27's fixtures
supply reports with known timestamps and an open status-request task. For deterministic freshness test the
shared projection with a fixed `OffsetDateTime` passed explicitly.

| Test | Input | Expected |
|---|---|---|
| `report_overview_only_returns_active_owned_rows` | Two active, one proposed, a different person's active row | Active owned rows sorted by sort/time/id only |
| `report_detail_shows_current_and_ten_entries` | Handled response and 12 reports with both author types | Current is newest, ten newest in order, explicit nulls, no details in history |
| `report_freshness_and_pending_are_derived` | Seven-day boundary and report one second older. Open request with no report, equal-time and newer report | Stale only past boundary, pending only before answered |
| `report_reads_gate_directed_agents_and_other_people` | Same-company verified owner run, unrelated key and second user, foreign agent | 200, 403, 404 and 404 respectively |
| `report_reads_flag_auth_and_bad_query` | Anonymous, flag off, foreign company, malformed responsibility id, second owner and malformed query | 401, flag 404, scoped 404, id 404, owner 404 and query 400 |
| `report_reads_repeat_without_mutation` | GET both routes twice before any report | Empty current, same reporter and pending state for same fixtures, no seeded reports or audit writes |

Check with `cargo test -j 8 -p paperclip-server --lib routes_responsibility_report_reads`, then format and clippy from the guide.

## Differences from the original

- The port keeps the standard 404 for inaccessible companies. It reuses the same verified directed owner and
  scoped reporter projection for the two reads and the writer's response. The company query has an explicit length
  limit and reports use the port's fixed millisecond timestamp format.

Source anchors for the coordinator are `server/src/routes/responsibility-status-reports.ts:41–93`,
`server/src/services/responsibility-status-reports.ts:28–138`,
`server/src/services/responsibility-status-reporter.ts:29–229`, `packages/shared/src/responsibility-status-reports.ts`,
and `server/src/__tests__/responsibility-status-reports.test.ts`.
