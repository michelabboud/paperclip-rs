# W4-13 Attention badge and task index

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-17. Size: 2 routes, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** Give the board UI one personal badge count and an index of the tasks in its Needs attention view
without downloading the full attention cards.

**Threat sketch.** A reader could infer another person's hidden work from a total or a task id. Use the same
scoped view as the main feed, with private-source filtering before counting and that person's own archive/snooze
state. These two calls run without event production, mutation or external requests.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for board identity and testing.

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_attention_compact.rs` | New GETs and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and two descriptions |

## Step 1. Shared compact read contract

W4-17 supplies the following crate-visible helper and types in
`crates/paperclip-server/src/routes_attention.rs`. Add no store functions or migrations in this brief.

```rust
pub(crate) enum AttentionCompactMode { CountsOnly, TaskIndex }
pub(crate) struct AttentionCompactRead {
    pub(crate) summary: Value,
    pub(crate) task_ids: Vec<Uuid>,
}
pub(crate) async fn read_attention_compact(
    state: &AppState, actor: &Actor, company_id: Uuid, user_id: &str, mode: AttentionCompactMode,
) -> Result<AttentionCompactRead, ApiError>;
```

The helper reuses the scoped source set, obligation grouping and audience rules from the feed, in the `all`
view and with no paging, search, queue, date, or activity filters. In both modes apply the snapshot criteria once
with the same current time. These modes skip queue and retention materialization. They use the already saved
archive and snooze state and never create rows. Drop company-archived and active triage-snoozed cards,
the requesting person's currently hidden items, and automatic provider waits from the visible items.
Use the lead's visibility for its evidence. In `viewCounts`, count one per obligation lead, in its matching
views. `mine` is always the badge. The personal `archived` count includes personal dismissal and snooze.
`waitingCount` counts obligations snoozed by this reader or in automatic provider wait for this reader.
`nextSnoozeAt` is the earliest active personal snooze used by the view-count pass, or null.

Return the visible item count and source-kind counts using the complete visible item set, including evidence
that the lead allows. The task-index mode derives ids from visible items in the feed's order, using
`relatedIssue.id` first, else the subject id for an issue subject. These are already filtered through the
scoped issue read rule. The handler does not look up or add issue references. Do not infer ids from free text.

## Step 2. Routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/attention/summary` | 200 shared summary, using `CountsOnly`. |
| `GET /api/companies/{cid}/attention/tasks` | 200 shared summary plus `taskIds`, using `TaskIndex`. Preserve order and deduplicate stringified UUIDs with a seen set. |

Exact summary JSON, shown with no qualifying items:

```json
{
  "companyId": "uuid",
  "generatedAt": "timestamp",
  "totalCount": 0,
  "deskBadgeCount": 0,
  "waitingCount": 0,
  "nextSnoozeAt": null,
  "viewCounts": {"mine": 0, "unassigned": 0, "company": 0, "archived": 0, "all": 0},
  "countsBySourceKind": {
    "approval": 0, "decision": 0, "issue_thread_interaction": 0, "join_request": 0,
    "recovery_action": 0, "productivity_review": 0, "blocker_attention": 0, "review": 0,
    "failed_run": 0, "budget_alert": 0, "agent_error_alert": 0
  }
}
```

Use actual counts and the shared computation's UTC time. `productivity_review` is a legacy key and remains
zero for current cards. `taskIds` is an array of UUID strings and is `[]` when there are none. These views
carry no card array, cursors, private receipts, or unapproved task metadata.

In the two handlers parse the company UUID, call `actor.require_company(cid)?`, check the row with
`state.store.get_company(cid)`, then call `actor.require_board()?`. A bad, missing or inaccessible company
gives 404 `resource not found`. Derive the board user with `crate::routes_issues::board_user_id`. The implicit
local board uses `local-board`. The handlers ignore query fields and do not accept request body fields.
Use `Result<Response, ApiError>`. For the successful response set `Server-Timing` with metric `attention`
and `dur=` in decimal milliseconds measured with `std::time::Instant` from just before the compact helper
call. Build the header from the measured number and map any unexpected conversion failure to
`ApiError::internal`. Store faults also give 500 `internal server error`.

| Caller | Both GET routes |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 403 `board access required` |
| Agent of another company | 404 `resource not found` |
| Viewer | Own scoped snapshot in the company |
| Member | Own scoped snapshot in the company |
| Administrator | Own scoped snapshot in accessible company, with W4-17's existing board read scope |
| Local board | Own local board snapshot |

Register `pub mod routes_attention_compact;` and merge `routes_attention_compact::routes()` immediately
after W4-17's attention router. Add both company addresses, with `&["get"]`, near the attention feed
entry in `crates/paperclip-server/src/lib.rs`. Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the copy file's setup and W4-17's scoped feed fixtures. Call the actual GET handlers through the
router and capture the same company's feed counts for a fixture with stable snooze times. Seed one private
task and one company task, an obligation with multiple evidence items, and one provider wait.

| Test | Input | Expected |
|---|---|---|
| `attention_compact_empty_shapes` | Both routes in a company with no sources | Exact zeros/nulls, empty task ids only on tasks, timing header on both |
| `attention_compact_counts_agree_with_scoped_feed` | Overlapping approval, blocker and run evidence and one provider wait | Badge equals mine. One view count per obligation. Same visible item totals as whole scoped feed |
| `attention_compact_task_ids_are_unique_and_unpaged` | More eligible tasks than one feed page, multiple references to one task | All readable task ids once, in first-feed order |
| `attention_compact_respects_personal_dismissal_and_privacy` | Two people, one with personal snooze, other without, with different access to private issue | Own count and task index per person, private issue never contributes for denied reader |
| `attention_compact_denies_wrong_company_and_agents` | Anonymous, same/foreign agents, nonmember board, invalid company, viewer | 401/403/404 as above. Viewer receives scoped snapshot |
| `attention_compact_repeats_without_materializing` | Repeat each read with stable source state | Same counts and ids. Timestamps may differ. No new queue, triage, retention or audit entries |

Check with `cargo test -j 8 -p paperclip-server --lib routes_attention_compact`, then format and clippy from the guide.

## Differences from the original

- Zero waiting count and absent snooze time always appear as `0` and `null`. The server exposes one
  aggregate timing metric for these views. Inaccessible companies return the port's standard 404.

Source anchors for the coordinator are `server/src/routes/attention.ts:73–93`, `server/src/services/attention.ts:2412–2510,2742–2754`,
`packages/shared/src/types/attention.ts:9–22,283–300,684–718`, and
`server/src/__tests__/attention-audience-service.test.ts:344–416`.
