# P08: company overview — stats, malformed path guard, and work timeline

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 3 routes, 0 tables, 1 new file.

**Goal.** Give the board cross-company agent/task counts (`GET /api/companies/stats`), keep the malformed-path guard (`GET /api/companies/issues`), and serve the company work timeline (`GET /api/companies/{cid}/timeline`) filtered by task readability.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (handlers, errors, test helpers `local_router`, `board_request`, `agent_request`, `anonymous_request`, `send`, `session_board`) and `crates/paperclip-server/src/routes_tree_control.rs` (`tree_board_actor`).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | add the structs of step 1 next to `WorkspacePreferenceRow`, and the four read functions of step 1 at the end of the `impl Store` block that holds `set_workspace_preference` |
| `crates/paperclip-server/src/routes_company_overview.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, and 3 entries in `ROUTE_CATALOG` |

## Step 1: store functions

No migration is needed; every table already exists. In `crates/paperclip-db/src/lib.rs`, use `std::collections::BTreeSet` and `std::collections::BTreeMap` (explicit column lists, `?` binds, `fmt_time` / `parse_time` / `opt_time` / `text` / `opt_text` / `opt_uuid` / `opt_json` / `parse_uuid`). Add next to `WorkspacePreferenceRow`:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanyOverviewStats {
    pub agent_counts: BTreeMap<Uuid, i64>,
    pub issue_ids_by_company: BTreeMap<Uuid, Vec<Uuid>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineIssueRow {
    pub id: Uuid, pub company_id: Uuid, pub project_id: Option<Uuid>, pub goal_id: Option<Uuid>,
    pub parent_id: Option<Uuid>, pub identifier: Option<String>, pub title: String,
    pub created_by_agent_id: Option<Uuid>, pub created_by_user_id: Option<String>,
    pub assignee_agent_id: Option<Uuid>, pub assignee_user_id: Option<String>,
    pub status: String, pub created_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimelineRunRow {
    pub id: Uuid, pub agent_id: Uuid, pub issue_id: Option<Uuid>, pub context_snapshot: Option<Value>,
    pub status: String, pub started_at: Option<String>, pub finished_at: Option<String>,
    pub created_at: String, pub retry_of_run_id: Option<Uuid>,
    pub invocation_source: String, pub usage_json: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineCommentRow {
    pub issue_id: Uuid, pub author_agent_id: Option<Uuid>,
    pub author_user_id: Option<String>, pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineApprovalRow {
    pub issue_id: Uuid, pub decided_by_user_id: Option<String>, pub decided_at: Option<String>,
    pub requested_by_agent_id: Option<Uuid>, pub requested_by_user_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineInteractionRow {
    pub issue_id: Uuid, pub resolved_by_agent_id: Option<Uuid>, pub resolved_by_user_id: Option<String>,
    pub resolved_at: Option<String>, pub created_by_agent_id: Option<Uuid>,
    pub created_by_user_id: Option<String>, pub created_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimelineActivityRow {
    pub id: Uuid, pub issue_id: Uuid, pub actor_type: String, pub actor_id: String,
    pub action: String, pub details: Option<Value>, pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineUserRow { pub id: String, pub name: String, pub image: Option<String> }

#[derive(Debug, Clone, PartialEq)]
pub struct TimelineDetails {
    pub runs_by_context: Vec<TimelineRunRow>,
    pub runs_by_activity: Vec<(Uuid, TimelineRunRow)>,
    pub comments: Vec<TimelineCommentRow>,
    pub approvals: Vec<TimelineApprovalRow>,
    pub interactions: Vec<TimelineInteractionRow>,
    pub activities: Vec<TimelineActivityRow>,
    pub company_agents: Vec<(Uuid, String)>,
    pub active_users: Vec<TimelineUserRow>,
}
```

Add four read-only functions on `Store` (chunking `IN (...)` binds at 500 ids, returning empty results when an id slice is empty):

| Function on `Store` | Does |
|---|---|
| `company_overview_stats(&self, company_ids: &[Uuid]) -> StoreResult<CompanyOverviewStats>` | `SELECT company_id, COUNT(*) AS cnt FROM agents WHERE company_id IN (…) GROUP BY company_id` and `SELECT company_id, id FROM issues WHERE company_id IN (…)` |
| `collect_timeline_issues(&self, company_id: Uuid, from: OffsetDateTime, to: OffsetDateTime, goal_id: Option<Uuid>, project_id: Option<Uuid>, issue_id: Option<Uuid>) -> StoreResult<Vec<TimelineIssueRow>>` | collects up to 5000 ids per source (`issues` in `[from, to]` matching filters and `hidden_at IS NULL AND scope <> 'chat' AND conversation_agent_id IS NULL`, `heartbeat_runs` overlapping `[from, to]` via `issue_id` or `context_snapshot["issueId"]`, `activity_log` with `entity_type = 'issue'`, `issue_comments` with `deleted_at IS NULL`, `issue_thread_interactions`, `issue_approvals JOIN approvals`), adds `issue_id` if given, then loads matching `TimelineIssueRow`s with the same `hidden_at`/`scope`/`conversation_agent_id` and optional `goal_id`/`project_id`/`id` filters |
| `filter_timeline_user_issue_ids(&self, company_id: Uuid, user_id: &str, from: OffsetDateTime, to: OffsetDateTime) -> StoreResult<BTreeSet<Uuid>>` | collects `issue_id`s in `[from, to]` from `issue_comments` (`author_user_id`, `deleted_at IS NULL`), `issue_approvals JOIN approvals` (`decided_by_user_id`, `decided_at`), `issue_thread_interactions` (`resolved_by_user_id`, `resolved_at`), and `activity_log` (`actor_type = 'user' AND actor_id = ? AND entity_type = 'issue'`) |
| `load_timeline_details(&self, company_id: Uuid, issue_ids: &[Uuid], from: OffsetDateTime, to: OffsetDateTime) -> StoreResult<TimelineDetails>` | loads runs overlapping `[from, to]` (`COALESCE(started_at, created_at) <= ? AND COALESCE(finished_at, started_at, created_at) >= ?`), `activity_log` joined to `heartbeat_runs` for `entity_type = 'issue'` in `issue_ids`, non-deleted `issue_comments`, `issue_approvals JOIN approvals`, `issue_thread_interactions`, `activity_log` for `entity_type = 'issue'` in `issue_ids`, all `(id, name)` from `agents` in `company_id`, and active `company_memberships` joined to `"user"` (`id, name, image`) |

Time bounds in SQL use `fmt_time(from)` and `fmt_time(to)`. Run overlaps check `COALESCE(started_at, created_at) <= ? AND COALESCE(finished_at, started_at, created_at) >= ?` (`to`, then `from`). Skip any non-UUID string in `activity_log.entity_id` or `context_snapshot["issueId"]` instead of failing.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 2: routes

Create `crates/paperclip-server/src/routes_company_overview.rs`:

| Route | Handler | Answer |
|---|---|---|
| `GET /api/companies/stats` | `get_company_stats` | 200 `{ "<companyId>": { "agentCount": N, "issueCount": M }, … }` |
| `GET /api/companies/issues` | `get_companies_issues` | 400 `{"error": "Missing companyId in path. Use /api/companies/{companyId}/issues."}` |
| `GET /api/companies/{cid}/timeline` | `get_company_timeline` | 200 `{"actors": […], "spans": […], "events": […], "edges": […], "pagination": {…}, "window": {…}}` |

**Rights**, in order, before reading query parameters:

| Caller | `/companies/stats` | `/companies/issues` | `/companies/{cid}/timeline` |
|---|---|---|---|
| nobody signed in | 401 `require_board` | 401 `Actor::None` check | 401 `require_board` |
| agent of this company | 403 `board access required` | 400 path guard | 403 `board access required` |
| agent of another company | 403 `board access required` | 400 path guard | 403 `board access required` |
| viewer | 200 accessible companies, readable tasks | 400 path guard | 200 readable tasks |
| member | 200 accessible companies, readable tasks | 400 path guard | 200 readable tasks |
| administrator | 200 all accessible companies | 400 path guard | 200 all tasks |
| local board | 200 all companies | 400 path guard | 200 all tasks |

For `{cid}` on timeline, use `Uuid::parse_str`, `actor.can_access_company(cid)`, and `state.store.get_company(cid).await?` (404 for bad UUID, unknown company, or no access — do not use `require_company`, which blocks viewers in unit tests with `read_only_companies`).

**Task readability (`readable_ids`).** Copy P02's helper into `routes_company_overview.rs`:

```rust
async fn readable_ids(state: &AppState, actor: &Actor, company_id: Uuid, ids: BTreeSet<Uuid>)
    -> Result<BTreeSet<Uuid>, ApiError>
```

If `ids.is_empty()`, return `Ok(ids)`. Otherwise call `crate::routes_tree_control::tree_board_actor(actor)`: `None` returns empty set; `Some(reader)` returns `state.store.readable_tree_issues(company_id, &reader, &ids).await?`.

**Stats.** Call `state.store.list_companies().await?`, retain `actor.can_access_company(c.id)`, and call `company_overview_stats(&allowed_ids)`. For each `cid`, count `readable_ids(&state, &actor, cid, issue_set).await?.len()`. Include `cid` in the JSON object only when `agent_count > 0 || issue_count > 0`.

**Timeline query checks.** Unknown keys are ignored (`Query<HashMap<String, String>>`). Any invalid value returns 400 via `ApiError::bad_request("Invalid <field> query value")`:
- `from`, `to`: empty/absent -> `None`; else `time::OffsetDateTime::parse(raw.trim(), &Rfc3339)` (`Invalid from query value`, `Invalid to query value`).
- `userId`: absent -> `None`; empty after trim -> 400 `Invalid userId query value`; else `Some(trimmed)`.
- `goalId`, `projectId`, `issueId`: absent -> `None`; else `Uuid::parse_str(raw.trim())` (`Invalid goalId query value`, etc.).
- `limit`, `offset`: absent or empty `""` -> `None`; else parse `f64` (finite) and `floor() as i64` (`Invalid limit query value`, `Invalid offset query value`). `limit` defaults to `200` and clamps to `1..=500`; `offset` defaults to `0` and clamps `>= 0`.

**Window.** Let `now = paperclip_domain::now()`. `to = query_to.unwrap_or(now).min(now)`. `from = query_from.unwrap_or_else(|| to - Duration::days(7))`. `capped = false`. If `to - from > Duration::days(31)`, set `from = to - Duration::days(31)` and `capped = true`. If `from > to`, set `from = to - Duration::days(7)` and `capped = true`.

**User lens, pagination, and projections.** Call `collect_timeline_issues`. If `userId` is `Some(uid)`: keep rows where `created_by_user_id == Some(uid)` or `assignee_user_id == Some(uid)` or `id` is in `filter_timeline_user_issue_ids`, then repeatedly add any loaded issue whose `parent_id` is in the selected set. Filter remaining issue ids through `readable_ids`, sort descending by `created_at` (tie-break `id` descending), slice `[offset..]` up to `limit`, and keep `issue_by_id` over all sorted readable issues (for parent-delegation checks). If the page is empty, return empty arrays with `pagination: { limit, offset, totalIssues, hasMore: offset + limit < totalIssues }` and `window: { from, to, capped }`.

Otherwise call `load_timeline_details` for the paged ids and emit:
- `created` event per paged issue: `creator = agent:<createdByAgentId>` else `user:<createdByUserId>` else `system:system`.
- `spans`: deduplicated by `run_id` (`runs_by_context` resolving `issue_id` from `row.issue_id` or `context_snapshot["issueId"]`, then `runs_by_activity` where `issue_by_id.contains_key(&issue_id)`). Shape: `{"actorId": "agent:<id>", "laneHint": invocationSource, "runId", "issueId", "issueIdentifier": null-or-str, "issueTitle": str, "start": startedAt-or-createdAt, "end": finishedAt-or-null, "status", "retryOfRunId": null-or-uuid, "continuationAttempt": null, "invocationSource", "usage": null-or-{inputTokens, cachedInputTokens, outputTokens, totalTokens}}`. (`usage` checks `inputTokens`/`input_tokens`/`rawInputTokens`/`raw_input_tokens`, `cachedInputTokens`/`cached_input_tokens`/`cacheReadInputTokens`/`cache_read_input_tokens`, `outputTokens`/`output_tokens`/`rawOutputTokens`/`raw_output_tokens`, returning `null` when total is `0`.)
- `commented` events (author agent -> user -> `system:system`); `approved` events from approvals (`decided_by_user_id` -> `requested_by_agent_id` -> `requested_by_user_id` -> `system:system`, `at = decided_at.unwrap_or(created_at)`) and interactions (`resolved_by_user_id` -> `resolved_by_agent_id` -> `created_by_agent_id` -> `created_by_user_id` -> `system:system`, `at = resolved_at.unwrap_or(created_at)`).
- `activity_log` receipts: for `issue.created` or `issue.child_created` (earliest receipt per `issue_id` only; `issue.child_created` also requires `details["createdByRequest"] == true`), require both `assigneeAgentId` and `assigneeUserId` keys present as string or `null` with exactly one non-empty valid target (agent in `company_agents` or user in `active_users`), valid creator (`agent` in `company_agents` or `user` in `active_users`), and `issue.created_at` inside `[from, to]`. Emit `assignment` edge (`at: row.created_at`); if `actor_type == "agent"`, `details["parentId"]` is a UUID in `issue_by_id` distinct from `issue_id`, and `from != to`, also emit `delegation` edge and `delegated` event. For other actions: if `action.contains("assign")` or (`action == "issue.updated"` and `assigneeAgentId` or `assigneeUserId` changed under `changes.<k>.{from,to}` or `_previous.<k>`), resolve target (`changes.<k>.to`, else `details.<k>`, else `details.toAgentId`/`toUserId`) and emit `assigned` + `assignment` edge if non-empty, or `unassigned` event if explicitly cleared to `null`.
- Keep only `public_actor_ids` (`agent:<id>` in `company_agents`, `user:<id>` in `active_users`, or `system:*` / `plugin:*`). Build `actors` (`agent`: `id, type: "agent", name, avatar: null, appearance: null, avatarUrl: null`; `user`: `id, type, name, avatar: image`; `plugin`/`system`: `id, type, name: rawId-or-"System", avatar: null`). Sort `actors` by `id`, `spans` by `start`, `events` by `at`, `edges` by `at`.

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_company_overview;` next to `routes_cimd`, `.merge(routes_company_overview::routes())` after `routes_workspace_preferences::routes()`, and 3 entries in `ROUTE_CATALOG` after `/api/companies/{cid}` (`"/api/companies/stats"`, `"/api/companies/issues"`, `"/api/companies/{cid}/timeline"`, each `&["get"]`).

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3: tests

In `routes_company_overview.rs`, using helpers copied from `routes_workspace_preferences.rs` and `state.store.create_issue`:

| Test | Expect |
|---|---|
| `stats_empty_and_scopes_by_membership` | no companies/memberships -> `{}`; member sees only own companies; admin/local board sees all |
| `stats_hides_unreadable_private_issues_from_members` | private issue and private-project issue omitted from member/viewer `issueCount`, counted for admin |
| `stats_refuses_agents_and_signed_out_callers` | 403 for agent, 401 for anonymous |
| `companies_issues_returns_400_path_guard` | 400 `Missing companyId in path. Use /api/companies/{companyId}/issues.` for board and agent; 401 anonymous |
| `timeline_normalizes_window_and_validates_query` | >31d window sets `capped: true`; `from > to` resets to 7d; bad dates/UUIDs/limit/offset/empty `userId` -> 400; repeated calls idempotent |
| `timeline_aggregates_runs_comments_approvals_and_usage` | context + activity runs, token usage, comments, approvals, interactions, and `actors` map |
| `timeline_filters_unreadable_issues_and_other_companies` | member does not see private issue or private project; another company and non-member -> 404 |
| `timeline_applies_user_lens_and_expands_children` | `userId` keeps created/assigned/commented/approved/interacted issues and their children, drops unrelated |
| `timeline_projects_immutable_creation_and_reassignment_receipts` | valid creation `assignment`/`delegation` vs missing/foreign/ambiguous/unreadable-parent ignored; unchanged vs reassigned vs `null` unassigned |
| `timeline_allows_viewers_and_refuses_agents_and_anon` | viewer (`read_only_companies`) -> 200; same-company and other-company agents -> 403; anonymous -> 401 |

Check: `cargo test -j 8 -p paperclip-server --lib routes_company_overview`, `cargo fmt --all`, and `cargo clippy -j 8 --workspace --all-targets -- -D warnings`.

## Differences from the original

- `GET /api/companies/{cid}/timeline` requires board access (`403 board access required` for agents): this port has no agent-level `company_scope:read` / `issue:read` service yet, and P02's `readable_ids` applies to board actors only.
- `GET /api/companies/stats` counts only readable issues for non-admin callers (via `readable_ids`) instead of raw `COUNT(*)` across private issues; admin and local board counts match upstream.
- Non-member / bad UUID / unknown company returns 404 (not 403), matching `can_access_company` + `get_company`.
- `WorkTimelineSpan.continuationAttempt` and agent `appearance` / `avatarUrl` return `null` until continuation tracking and P31 agent avatars exist.
- `executionIssueCondition` checks `hidden_at IS NULL AND scope <> 'chat' AND conversation_agent_id IS NULL` (no `harness_kind` or Slack columns exist in this schema).
- Query `from`/`to` require RFC 3339 timestamps (`time` crate).

For the coordinator's check: `server/src/routes/companies.ts` lines 403, 418, 434, `services/companies.ts`, `services/work-timeline.ts`, `__tests__/companies-route-path-guard.test.ts`, and `__tests__/work-timeline-service.test.ts`.
