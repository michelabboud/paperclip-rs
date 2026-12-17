# P33: recovery observability overview

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 1 route, no table, 1 new file.

**Goal.** Show a company's weekly recovery rate against a threshold, group recovery actions by cause and error code, track
whether manager takeovers hand work back to specialists, and summarize historical recovery backfill counts.

**Waits for:** wave 2 recovery actions (the `issue_recovery_actions` table). Before starting, check that
`issue_recovery_actions` exists in `crates/paperclip-db/migrations/`. If it does not exist yet, stop and write
`ESCALATE: issue_recovery_actions migration from wave 2 is missing`.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (module layout, test setup), `dashboard` and
`path_uuid` in `crates/paperclip-server/src/routes_issues.rs` (company read gate), and `cost_summary` in
`crates/paperclip-db/src/lib.rs` (read-only analytics queries).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | the types and 3 read functions of step 1 at the end of the `impl Store` block that holds `set_workspace_preference` |
| `crates/paperclip-server/src/routes_recovery_observability.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, 1 entry in the API description list |

No migration and no `phase13_store.rs` change.

## Step 1: store functions

Add next to `WorkspacePreferenceRow` in `crates/paperclip-db/src/lib.rs`, using the private helpers `fmt_time`, `text`,
`opt_text`, `json_text`, and `parse_time` already in that file:

```rust
#[derive(Debug, Clone)]
pub struct RecoveryActionFactRow {
    pub cause: String,
    pub status: String,
    pub outcome: Option<String>,
    pub owner_type: String,
    pub owner_agent_id: Option<String>,
    pub return_owner_agent_id: Option<String>,
    pub evidence: Value,
    pub created_at: OffsetDateTime,
    pub final_assignee_agent_id: Option<String>,
    pub final_issue_status: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoricalRecoveryCounts {
    pub classified: i64,
    pub repaired: i64,
    pub waiting_input_delivered: i64,
    pub awaiting_retry: i64,
    pub unresolved_sources: i64,
}
```

Add these three read-only functions on `Store` (all SQL binds with `?`, explicit column lists, no Postgres-only casts or
JSON operators):

| Function on `Store` | Query and behavior |
|---|---|
| `list_heartbeat_run_times_since(&self, company_id: Uuid, since: OffsetDateTime) -> StoreResult<Vec<OffsetDateTime>>` | `SELECT created_at FROM heartbeat_runs WHERE company_id = ? AND created_at >= ?` with `fmt_time(since)`; parse each with `parse_time("created_at", ...)` |
| `list_recovery_action_facts_since(&self, company_id: Uuid, since: OffsetDateTime) -> StoreResult<Vec<RecoveryActionFactRow>>` | `SELECT a.cause, a.status, a.outcome, a.owner_type, a.owner_agent_id, a.return_owner_agent_id, a.evidence, a.created_at, i.assignee_agent_id AS final_assignee_agent_id, i.status AS final_issue_status FROM issue_recovery_actions a LEFT JOIN issues i ON i.id = a.source_issue_id WHERE a.company_id = ? AND a.created_at >= ?`; parse `evidence` with `json_text` |
| `historical_recovery_counts(&self, company_id: Uuid) -> StoreResult<HistoricalRecoveryCounts>` | see below |

**`historical_recovery_counts`.**
1. `SELECT source_issue_id, evidence FROM issue_recovery_actions WHERE company_id = ?`. Parse `evidence` with
   `json_text`. Keep rows where `evidence["systemRecovery"]["policyVersion"]` is `"1"` or integer `1`. If none match,
   return `HistoricalRecoveryCounts::default()`.
2. `classified` is the count of matching rows.
3. Read `SELECT id, status, execution_run_id FROM issues WHERE company_id = ?` into a map `id -> (status, execution_run_id)`.
4. Read `SELECT run_id, status, requested_by_actor_type, payload FROM agent_wakeup_requests WHERE company_id = ? AND status IN ('coalesced', 'completed', 'deferred_issue_execution')`.
   Collect `delivered_run_ids` (`status` in `coalesced`/`completed`, `requested_by_actor_type` = `"user"`, `run_id` present)
   and `deferred_issue_ids` (`status` = `"deferred_issue_execution"`, `payload` parsed as JSON has string `issueId`).
5. For each kept `(source_issue_id, evidence)` row:
   - `state_val = evidence.get("systemRecovery").and_then(|s| s.get("state"))`; `is_complete` = `state_val.and_then(Value::as_str) == Some("complete")`.
   - `repaired`: count when `is_complete`.
   - `unresolved_sources`: count when `state_val` is present, non-null, and not `"complete"`.
   - `cont_run_id`: `evidence["explicitUserContinuation"]["runId"]` as string if string, or `to_string()` if non-null scalar, else `None`.
   - `waiting_input_delivered`: count when `cont_run_id` is in `delivered_run_ids`.
   - `awaiting_retry`: count when `is_complete`, `cont_run_id` is `None`, the source issue in the map has `status` not in
     `("done", "cancelled")` and `execution_run_id` `None`, and `source_issue_id` is not in `deferred_issue_ids`.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 2: pure helpers and route

In `crates/paperclip-server/src/routes_recovery_observability.rs`:

```rust
pub const DEFAULT_RECOVERY_RATE_THRESHOLD_PERCENT: f64 = 2.0;
pub const DEFAULT_WINDOW_WEEKS: usize = 8;
pub const MAX_WINDOW_WEEKS: usize = 104;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeeklyRecoveryRate {
    pub week_start: String,
    pub runs: i64,
    pub recovery_actions: i64,
    pub rate_percent: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryRateAlert {
    pub threshold_percent: f64,
    pub breached: bool,
    pub breached_weeks: Vec<WeeklyRecoveryRate>,
    pub latest_week: Option<WeeklyRecoveryRate>,
    pub latest_week_breached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffClass {
    SelfRecovery, HandedBack, OwnerCompleted, BoardOwned, SystemOwned, Active, Other,
}
```

**Pure functions** (tested directly in step 3):
- `round2(value: f64) -> f64`: `(value * 100.0).round() / 100.0`.
- `utc_week_monday(dt: OffsetDateTime) -> time::Date`: convert `dt` to `UtcOffset::UTC`, take `date()`, subtract
  `time::Duration::days(i64::from(date.weekday().number_days_from_monday()))`. Format as `YYYY-MM-DD`.
- `evaluate_recovery_rate_alert(weekly: &[WeeklyRecoveryRate], threshold_percent: f64) -> RecoveryRateAlert`:
  `breached_weeks` keeps entries with `rate_percent > threshold_percent` in order; `breached = !breached_weeks.is_empty()`;
  `latest_week = weekly.last().cloned()`; `latest_week_breached = latest_week.as_ref().is_some_and(|w| w.rate_percent > threshold_percent)`.
- `classify_recovery_handoff(owner_type: &str, status: &str, owner_agent_id: Option<&str>, return_owner_agent_id: Option<&str>, final_assignee_agent_id: Option<&str>, final_issue_status: Option<&str>) -> HandoffClass`:
  1. `owner_type == "system"` -> `SystemOwned`
  2. `status == "active" || status == "escalated"` -> `Active`
  3. `owner_agent_id.is_none()` -> `BoardOwned`
  4. `owner_agent_id == return_owner_agent_id` -> `SelfRecovery`
  5. `final_assignee_agent_id.is_some() && final_assignee_agent_id != owner_agent_id` -> `HandedBack`
  6. `final_assignee_agent_id == owner_agent_id && final_issue_status == Some("done")` -> `OwnerCompleted`
  7. else -> `Other`

**Building the report** (`build_recovery_observability_report`):
- `weeks`: `raw_weeks.floor().clamp(1.0, MAX_WINDOW_WEEKS as f64) as usize`.
- `this_monday = utc_week_monday(now_dt)`; `since_monday = this_monday - time::Duration::days(7 * ((weeks - 1) as i64))`;
  `since = since_monday.midnight().assume_utc()`.
- `weekly`: `weeks` buckets from `since_monday` to `this_monday` (oldest first). Count runs and recovery actions whose
  `utc_week_monday(created_at)` matches each bucket; `rate_percent` is `round2((recovery_actions as f64 / runs as f64) * 100.0)`
  when `runs > 0`, else `0.0`.
- `byCause`: group all recovery action rows by `(cause, latest_run_error_code)` where `latest_run_error_code` is
  `evidence["latestRunErrorCode"]` (string verbatim, non-null scalar `.to_string()`, missing/null `"(none)"`). Count
  `count`, `activeCount` (`status` in `active`/`escalated`), `resolvedCount` (`resolved`), `cancelledCount` (`cancelled`).
  Sort by `count DESC, cause ASC, latest_run_error_code ASC`.
- `handoff` and `perCauseRouting`: iterate only recovery action rows where `final_issue_status.is_some()`. For each row,
  increment `routing.total`. If `klass == Active`, increment `routing.active`, `routing.escalated` (when `status == "escalated"`),
  and either `handoff.board_owned` (when `owner_agent_id.is_none()`) or `handoff.active_takeovers` (when `owner_agent_id != return_owner_agent_id`), then `continue`.
  Otherwise: increment `routing.escalated` if `status == "escalated"`, `routing.false_positive` if `outcome == Some("false_positive")`,
  `routing.cancelled` if `status == "cancelled" && outcome != Some("false_positive")`; then match `klass`:
  `SystemOwned` -> `handoff.system_owned += 1` (and `routing.active += 1` if `status` is `active`/`escalated`);
  `SelfRecovery` -> `handoff.self_recovery += 1` (and `routing.retried_by_original_succeeded += 1` if `status == "resolved"`);
  `HandedBack` -> `handoff.handed_back += 1`, `handoff.resolved_takeovers += 1`, `routing.handed_back += 1`;
  `OwnerCompleted` -> `handoff.owner_completed += 1`, `handoff.resolved_takeovers += 1`, `routing.owner_completed += 1`;
  `BoardOwned` -> `handoff.board_owned += 1`;
  `Other` -> if `owner_agent_id.is_some() && owner_agent_id != return_owner_agent_id` { `handoff.other_takeover += 1`; }.
- `decided = handoff.handed_back + handoff.owner_completed`. If `decided > 0`, set `handedBackRatio` = `Some(round2(handed_back / decided * 100.0))`
  and `ownerCompletedRatio` = `Some(round2(owner_completed / decided * 100.0))`; else both `null`.
- Sort `perCauseRouting` by `total DESC, cause ASC`.

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/recovery-observability` | 200 JSON report below |

Query parameters (`Query<HashMap<String, String>>`):
- `weeks`: optional string. Trim; if missing, empty, non-finite, or `<= 0.0`, use `8.0`; else `parsed.min(104.0)`.
- `threshold`: optional string. Trim; if missing, empty, non-finite, or `<= 0.0`, use `2.0`; else `parsed`.

Handler order:
1. Parse `{cid}` as UUID -> on failure, 404 via `ApiError::resource_not_found()`.
2. `actor.require_company(cid)?`.
3. `state.store.get_company(cid).await?`.
4. Read the three store methods with `since` and `now = paperclip_domain::now()`, build report, answer 200.

**Rights:**

| Caller | Answer |
|---|---|
| nobody signed in | 401 (`authentication required`) |
| agent of this company | 200 |
| agent of another company | 404 |
| viewer, member, administrator, local board | 200 |
| `{cid}` not a UUID, unknown, or not reachable | 404 |

**Exact 200 JSON shape:**
```json
{
  "companyId": "<uuid>",
  "generatedAt": "2026-07-15T12:00:00.000Z",
  "window": { "weeks": 8, "since": "2026-05-25" },
  "thresholdPercent": 2.0,
  "weekly": [{ "weekStart": "2026-05-25", "runs": 0, "recoveryActions": 0, "ratePercent": 0.0 }],
  "alert": {
    "thresholdPercent": 2.0, "breached": false, "breachedWeeks": [],
    "latestWeek": { "weekStart": "2026-07-13", "runs": 0, "recoveryActions": 0, "ratePercent": 0.0 },
    "latestWeekBreached": false
  },
  "byCause": [{ "cause": "...", "latestRunErrorCode": "...", "count": 1, "activeCount": 0, "resolvedCount": 1, "cancelledCount": 0 }],
  "handoff": {
    "resolvedTakeovers": 0, "handedBack": 0, "ownerCompleted": 0, "otherTakeover": 0,
    "selfRecovery": 0, "boardOwned": 0, "systemOwned": 0, "activeTakeovers": 0,
    "handedBackRatio": null, "ownerCompletedRatio": null
  },
  "perCauseRouting": [{
    "cause": "...", "total": 1, "active": 0, "retriedByOriginalSucceeded": 0,
    "handedBack": 0, "ownerCompleted": 0, "escalated": 0, "falsePositive": 0, "cancelled": 0
  }],
  "historicalRecovery": { "classified": 0, "repaired": 0, "waitingInputDelivered": 0, "awaitingRetry": 0, "unresolvedSources": 0 }
}
```

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_recovery_observability;` next to the other
`routes_…` modules, `.merge(routes_recovery_observability::routes())` after `routes_workspace_preferences`, and
`("/api/companies/{cid}/recovery-observability", &["get"], "Company recovery observability report")` right after the
`"/api/companies/{cid}/dashboard"` entry.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3: tests

In `routes_recovery_observability.rs`, copy the test helpers from `routes_workspace_preferences.rs` (`local_router`,
`board_request`, `agent_request`, `anonymous_request`, `send`, `create_company`, `agent_key`, `session_board`). Create
issues with `state.store.create_issue(company_id, paperclip_db::NewIssue { ... })`, and seed rows in `heartbeat_runs`,
`issue_recovery_actions`, and `agent_wakeup_requests` via `sqlx::query` on `state.store.pool()`. For a viewer, call the
handler directly with `session_board(user_id, vec![company_id])` (viewers have no `read_only_companies` on GET).

| Test | Expect |
|---|---|
| `evaluate_recovery_rate_alert_checks_threshold` | crosses `2.0%` fires `breached`, `breachedWeeks` holds only `2026-07-06`, `latestWeekBreached` flips true when latest week crosses |
| `classify_recovery_handoff_covers_all_classes` | covers `owner_completed`, `other` (`in_review`), `handed_back` (original + specialist), `self_recovery`, `active`, `board_owned`, `system_owned` |
| `empty_company_returns_zeroed_window` | 200: 8 zero weeks, `breached` false, empty `byCause`/`perCauseRouting`, `null` handoff ratios, zero `historicalRecovery` |
| `threshold_alert_and_weekly_rates_are_computed` | 3 actions / 100 runs vs 1 / 100 runs with `?weeks=8&threshold=2`: `breached` true, `breachedWeeks` length 1, `latestWeekBreached` false |
| `handoff_ratios_by_cause_and_routing_are_aggregated` | 2 `owner_completed`, 2 `handed_back`, 1 `self_recovery`, 1 `escalated`, 1 `false_positive` cancelled, 1 `system_owned`: `50.0` ratios, `(none)` error code group, exact routing counts |
| `active_board_action_does_not_count_as_active_takeover` | active row with `owner_agent_id` null: `boardOwned` 1, `activeTakeovers` 0, `perCauseRouting` `active` 1 |
| `historical_recovery_counts_track_policy_v1_states` | policyVersion 1 rows cover `classified`, `repaired`, `waitingInputDelivered`, `awaitingRetry`, deferred wakeup exclusion, and `unresolvedSources`; non-v1 ignored |
| `query_params_cap_weeks_and_fall_back_on_bad_input` | `?weeks=100000` caps at `104`; `?weeks=-5&threshold=bad` and `?weeks=0&threshold=-1` fall back to `8` and `2.0` (200); `?weeks=2.9` floors to `2` |
| `other_companies_and_other_persons_are_isolated_and_refused` | company B data excluded from company A; non-member `session_board`, unknown UUID, and `not-a-uuid` all return 404 |
| `rights_matrix_allows_company_readers_and_refuses_others` | signed-out 401; other-company agent 404; own-company agent, viewer, member, instance admin, and local board all 200 |
| `repeated_calls_return_identical_metrics` | two GETs with unchanged DB return 200 and identical `window`, `weekly`, `alert`, `byCause`, `handoff`, `perCauseRouting`, `historicalRecovery` |

Check: `cargo test -j 8 -p paperclip-server --lib routes_recovery_observability`, then `cargo fmt --all` and clippy from
the guide.

## Differences from the original

- 404 instead of 403 for a company the caller cannot reach or a malformed UUID, matching `require_company` in this port.
- A suspended member gets 404, not 403: `auth.rs` loads active memberships only.
- Weekly UTC Monday bucketing, JSON evidence extraction, and historical recovery counts run in Rust over portable
  `?`-bound SQL instead of Postgres-only `date_trunc`, casts, and JSONB operators, so SQLite and Postgres match.
- Ties in `byCause` (`cause ASC, latestRunErrorCode ASC`) and `perCauseRouting` (`cause ASC`) are deterministic; the
  original leaves ties in database order.
- Depends on wave 2 recovery actions for `issue_recovery_actions`; adds no migration of its own.

For the coordinator's check: `server/src/routes/dashboard.ts`, `server/src/services/recovery-observability.ts`,
`server/src/services/workspace-recovery-backfill.ts`, and `server/src/__tests__/recovery-observability.test.ts`.
