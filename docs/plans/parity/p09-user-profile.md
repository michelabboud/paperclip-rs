# P09: A person's profile page

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 1 route, no table, 1 new file.

**Goal.** Show one company member's profile: identity, 7-day / 30-day / all-time stats, 14-day daily activity and spend,
up to 8 recent tasks, up to 12 recent user actions, and top 5 agents and providers by task-linked spend. Nobody sees tasks
they may not read.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (module layout, errors, test setup) and
`get_workspace_preference` in `crates/paperclip-db/src/lib.rs` (store reads). Reuse `readable_ids` from P02/P08.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | make `cost_spend_cents` `pub`; add step 1 row types next to `WorkspacePreferenceRow`; add step 1 `Store` methods at the end of the `impl Store` block holding `set_workspace_preference` |
| `crates/paperclip-server/src/routes_user_profiles.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | `pub mod`, `.merge(…)`, 1 entry in the API description list |

No migration and no new table: everything reads existing tables.

## Step 1: store functions (`crates/paperclip-db/src/lib.rs`)

Change `fn cost_spend_cents(amount_sub_cents: i64) -> f64` to `pub fn cost_spend_cents`. Add next to
`WorkspacePreferenceRow`, using existing helpers (`text`, `opt_text`, `int`, `parse_uuid`, `opt_uuid`, `parse_time`,
`opt_time`, `opt_json`, `paperclip_domain::redaction::redact_value`):

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanyUserMembershipRow {
    pub id: String, pub principal_id: String, pub status: String, pub membership_role: Option<String>,
    pub created_at: String, pub user_id: Option<String>, pub name: Option<String>,
    pub email: Option<String>, pub image: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserProfileIssueRow {
    pub id: Uuid, pub identifier: Option<String>, pub title: String, pub status: String, pub priority: String,
    pub assignee_agent_id: Option<Uuid>, pub assignee_user_id: Option<String>, pub created_by_user_id: Option<String>,
    pub created_at: OffsetDateTime, pub updated_at: OffsetDateTime, pub completed_at: Option<OffsetDateTime>,
    pub updated_at_text: String, pub completed_at_text: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserProfileCommentRow { pub issue_id: Uuid, pub created_at: OffsetDateTime }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserProfileCostRow {
    pub issue_id: Uuid, pub agent_id: Option<String>, pub agent_name: Option<String>,
    pub provider: String, pub biller: String, pub model: String,
    pub input_tokens: i64, pub cached_input_tokens: i64, pub output_tokens: i64,
    pub amount_sub_cents: i64, pub occurred_at: OffsetDateTime,
}
#[derive(Debug, Clone, PartialEq)]
pub struct UserProfileActivityRow {
    pub id: String, pub action: String, pub entity_type: String, pub entity_id: String,
    pub details: Option<Value>, pub created_at: String,
}
```

| Method on `Store` | Query (bind with `?`, explicit columns) |
|---|---|
| `list_company_user_memberships(&self, company_id: Uuid) -> StoreResult<Vec<CompanyUserMembershipRow>>` | `SELECT m.id, m.principal_id, m.status, m.membership_role, m.created_at, u.id AS user_id, u.name, u.email, u.image FROM company_memberships m LEFT JOIN "user" u ON u.id = m.principal_id WHERE m.company_id = ? AND m.principal_type = 'user' ORDER BY m.updated_at DESC, m.id DESC` |
| `list_user_profile_issues(&self, company_id: Uuid, user_id: &str) -> StoreResult<Vec<UserProfileIssueRow>>` | `SELECT i.id, i.identifier, i.title, i.status, i.priority, i.assignee_agent_id, i.assignee_user_id, i.created_by_user_id, i.created_at, i.updated_at, i.completed_at FROM issues i WHERE i.company_id = ? AND i.hidden_at IS NULL AND (i.created_by_user_id = ? OR i.assignee_user_id = ? OR EXISTS (SELECT 1 FROM issue_comments c WHERE c.company_id = ? AND c.issue_id = i.id AND c.author_user_id = ? AND c.deleted_at IS NULL)) ORDER BY i.updated_at DESC, i.id DESC` |
| `list_user_profile_comments(&self, company_id: Uuid, user_id: &str) -> StoreResult<Vec<UserProfileCommentRow>>` | `SELECT c.issue_id, c.created_at FROM issue_comments c JOIN issues i ON i.id = c.issue_id AND i.company_id = c.company_id WHERE c.company_id = ? AND c.author_user_id = ? AND c.deleted_at IS NULL AND i.hidden_at IS NULL` |
| `list_user_profile_costs(&self, company_id: Uuid, user_id: &str) -> StoreResult<Vec<UserProfileCostRow>>` | `SELECT ce.issue_id, ce.agent_id, a.name AS agent_name, ce.provider, ce.biller, ce.model, ce.input_tokens, ce.cached_input_tokens, ce.output_tokens, ce.amount_sub_cents, ce.occurred_at FROM cost_events ce JOIN issues i ON i.id = ce.issue_id AND i.company_id = ce.company_id LEFT JOIN agents a ON a.id = ce.agent_id WHERE ce.company_id = ? AND i.hidden_at IS NULL AND (i.created_by_user_id = ? OR i.assignee_user_id = ? OR EXISTS (SELECT 1 FROM issue_comments c WHERE c.company_id = ? AND c.issue_id = i.id AND c.author_user_id = ? AND c.deleted_at IS NULL))` |
| `list_user_profile_activity_times(&self, company_id: Uuid, user_id: &str) -> StoreResult<Vec<OffsetDateTime>>` | `SELECT created_at FROM activity_log WHERE company_id = ? AND actor_type = 'user' AND actor_id = ?` |
| `list_user_profile_recent_activity(&self, company_id: Uuid, user_id: &str, limit: i64) -> StoreResult<Vec<UserProfileActivityRow>>` | `SELECT id, action, entity_type, entity_id, details, created_at FROM activity_log WHERE company_id = ? AND actor_type = 'user' AND actor_id = ? ORDER BY created_at DESC, id DESC LIMIT ?` (map `details` with `opt_json(row, "details")?.map(|v| redact_value(&v))`) |

Check: `cargo check -j 8 -p paperclip-db`.

## Step 2: route (`crates/paperclip-server/src/routes_user_profiles.rs`)

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/users/{userSlug}/profile` | 200 profile JSON; 404 `User not found` when slug does not resolve |

Handler order:
1. Parse `{cid}` as UUID (`ApiError::not_found("company not found")` on failure).
2. `actor.require_company(company_id)?` (401 unauthenticated; 404 unreachable company; allows `GET` for viewers and company agents).
3. `state.store.get_company(company_id).await?` (404 unknown company).
4. Load `list_company_user_memberships(company_id)` and run `resolve_company_user(&members, &user_slug)`; `None` returns `ApiError::not_found("User not found")`.

**Rights:**

| Caller | Answer |
|---|---|
| nobody signed in | 401, from `require_company` |
| agent of this company | 200 (`readable_ids` returns empty, so `recentIssues` is `[]` and task/comment/cost counts are `0`) |
| agent of another company | 404, from `require_company` |
| viewer | 200 (sees tasks allowed by `readable_ids`) |
| member | 200 (sees tasks allowed by `readable_ids`) |
| administrator | 200 (sees all non-hidden tasks of the company) |
| local board | 200 (sees all non-hidden tasks of the company) |
| `{cid}` not a UUID, unknown, or unreachable | 404 |
| `{userSlug}` blank, punctuation-only, or not a user member of `{cid}` | 404 `User not found` |

**Slug rules.**
- `slugify_user_part(value: &str) -> Option<String>`: trim, lowercase (`to_lowercase()`), drop `'` and `"`, collapse runs of non-ASCII-alphanumeric chars to `-`, trim leading/trailing `-`; `None` if empty.
- `user_slug_candidates(row)`: distinct `Some` results of `slugify_user_part` over `[row.name, row.email before '@', row.email, row.principal_id]` in that order. Canonical `user.slug` is the first candidate, or `row.principal_id` if none.
- `resolve_company_user(members, raw_slug)` (`members` is already `updated_at DESC, id DESC`): if `slugify_user_part(raw_slug)` is `None`, return `None`. Pass 1: first row with `principal_id == raw_slug`, else first with `principal_id == slug`. Pass 2: first row where any candidate equals `slug`. Set `user_id = row.user_id.as_deref().unwrap_or(&row.principal_id)`.

**Task readability.** Reuse P02's `readable_ids(&state, &actor, company_id, ids)`: empty `ids` returns empty; otherwise `crate::routes_tree_control::tree_board_actor(actor)` gives `None` -> empty set or `Some(reader)` -> `state.store.readable_tree_issues(company_id, &reader, &ids).await?`. Collect all `issue_id`s from `issues`, `comments`, and `costs`, call `readable_ids` once, and drop rows whose `issue_id` is not in the result.

**Response JSON** (camelCase, explicit `null` for missing optional fields):
- `user`: `{"id": user_id, "slug": canonical_slug, "name": …, "email": …, "image": …, "membershipRole": …, "membershipStatus": row.status, "joinedAt": row.created_at}`.
- `stats`: 3 objects in order `("last7", "Last 7 days", Some(now - 7d))`, `("last30", "Last 30 days", Some(now - 30d))`, `("all", "All time", None)`. Each has `key`, `label`, `touchedIssues` (readable issues with `from.is_none_or(|f| updated_at >= f)`), `createdIssues` (`created_by_user_id == Some(user_id)` and `created_at >= f`), `completedIssues` (`status == "done"` and `from.is_none_or(|f| completed_at.is_some_and(|c| c >= f))`), `assignedOpenIssues` (`assignee_user_id == Some(user_id)` and `status` in `["backlog", "todo", "in_progress", "in_review", "blocked"]`, no `from` filter), `commentCount`, `activityCount`, `costCents` (`paperclip_db::cost_spend_cents(sum_sub_cents)`), `inputTokens`, `cachedInputTokens`, `outputTokens`, `costEventCount`.
- `daily`: 14 objects for UTC dates `today - 13 days ..= today` (chronological, zero-filled), each with `date` (`YYYY-MM-DD`), `activityCount`, `completedIssues` (by UTC date of `completed_at`), `costCents`, `inputTokens`, `cachedInputTokens`, `outputTokens` (by UTC date of `occurred_at`).
- `recentIssues`: first 8 readable issues (already `updated_at DESC, id DESC`), each `{"id", "identifier", "title", "status", "displayStatus": status, "priority", "assigneeAgentId", "assigneeUserId", "updatedAt": updated_at_text, "completedAt": completed_at_text}`.
- `recentActivity`: `list_user_profile_recent_activity(..., 12)`, each `{"id", "action", "entityType", "entityId", "createdAt"}`, of what the caller may read. TS also gives `details`, which its page does not use: they can name what the caller may not see.
- `topAgents`: group readable costs by `(agent_id, agent_name)`, sort by `amount_sub_cents DESC` then `agent_id` (`Some` ascending before `None`), take 5, each `{"agentId", "agentName", "costCents", "inputTokens", "cachedInputTokens", "outputTokens"}`.
- `topProviders`: group readable costs by `(provider, biller, model)`, sort by `amount_sub_cents DESC` then `(provider, biller, model)` ascending, take 5, each `{"provider", "biller", "model", "costCents", "inputTokens", "cachedInputTokens", "outputTokens"}`.

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_user_profiles;` after `routes_workspace_preferences`, `.merge(routes_user_profiles::routes())` after `routes_workspace_preferences::routes()`, and `("/api/companies/{cid}/users/{userSlug}/profile", &["get"], "User profile summary in a company")` in the API description list after the `workspace-preferences` entries.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3: tests

In `routes_user_profiles.rs`, copying `local_router`, `board_request`, `agent_request`, `anonymous_request`, and `session_board` from `routes_workspace_preferences.rs`, and creating issues via `state.store.create_issue` as `issue_visibility_tests` in `routes_issues.rs` does (`IssuePriority::Medium`).

| Test | Expect |
|---|---|
| `resolves_user_by_name_email_and_principal_id` | `"Jane O'Connor"` (`jane.doe@example.com`) and `"local-board"` resolve by `jane-oconnor`, `jane-doe`, `jane-doe-example-com`, UUID, and `local-board`; canonical `slug` is `jane-oconnor` / `local-board` |
| `exact_principal_id_wins_and_suspended_members_still_resolve` | user named `"alex"` vs suspended member with `principal_id = "alex"`: GET `alex` returns the exact `principal_id` row with `membershipStatus: "suspended"` |
| `missing_and_punctuation_only_slugs_answer_404` | `"nobody"`, `"!!!"`, and `"'\"'"` return 404 `{"error": "User not found"}` |
| `aggregates_window_stats_daily_recent_and_top_usage` | seeded open/done (2d, 20d, 40d ago)/cancelled issues, comments, activity, and costs (including `agent_id = None`): `stats` windows, 14 `daily` UTC buckets, `recentIssues` (max 8, `displayStatus` == `status`), `recentActivity` (max 12, redacted), `topAgents` (max 5), and `topProviders` (max 5) match |
| `other_person_data_is_isolated` | second user's tasks, comments, activity, and costs do not count in the first user's profile |
| `hidden_and_private_tasks_are_excluded_for_non_admins` | hidden task, private task, and private-project task: member/viewer see none of the three; instance admin and local board see the private task and private-project task, while hidden stays excluded |
| `agent_of_company_reads_profile_without_task_details` | company agent key gets 200 with `user` and `recentActivity`, `recentIssues: []`, and zero task/comment/cost counts |
| `viewers_and_repeated_calls_succeed_read_only` | viewer gets 200; calling GET twice returns identical JSON and writes no rows |
| `other_company_and_unauthorized_callers_are_refused` | signed out 401; other-company agent, non-member board user, unknown company, `not-a-uuid`, and member of another company looked up here all return 404 |

Check: `cargo test -j 8 -p paperclip-server --lib routes_user_profiles`, then `cargo fmt --all` and clippy from the guide.

## Differences from the original

- 404 instead of 403 for a company the caller cannot reach or an invalid company UUID, as everywhere in this port.
- `displayStatus` on `recentIssues` equals `status` because `issue_recovery_actions` and monitor-hold projections do not exist in this port yet.
- `issues` has no `harness_kind` column here; `hidden_at IS NULL` plus `readable_ids` filters visibility instead.
- `readable_ids` filters `recentIssues`, issue counts, `commentCount` (with `deleted_at IS NULL`), and issue-linked `cost_events`. Because `tree_board_actor` returns `None` for agents, same-company agent callers receive 200 with empty `recentIssues` and zero task/comment/cost totals.
- `costCents` converts integer `amount_sub_cents` (`10^-7` cents) via `cost_spend_cents`.
- Slug matching and window/UTC-day aggregation run in Rust over SQLite+Postgres-compatible SQL queries (instead of Postgres `regexp_replace`/`to_char`/`date_trunc`), with deterministic tie-breakers (`updated_at DESC, id DESC`, `created_at DESC, id DESC`, `amount_sub_cents DESC` then ids/names ascending).

For the coordinator's check: `server/src/routes/user-profiles.ts`, `packages/shared/src/types/user-profile.ts`, `server/src/__tests__/user-profile-routes.test.ts`.
