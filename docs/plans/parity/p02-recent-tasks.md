# P02: recent tasks in the sidebar

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 4 routes, 1 table, 2 new files.

**Goal.** The sidebar's "Recents" list is kept on the server, so every browser and phone of one person shows the same
tasks in the same order. It is personal: nobody sees or changes another person's list, and the list never holds, shows
or confirms a task the person may not read.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (handlers, errors, test setup) and
`get_workspace_preference` / `set_workspace_preference` in `crates/paperclip-db/src/lib.rs` (store functions).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_recent_tasks.sql` | new. The coordinator tells you the number NNNN |
| `crates/paperclip-db/src/lib.rs` | one migration entry; the row type next to `WorkspacePreferenceRow`; the functions of step 2 at the end of the `impl Store` block that holds `set_workspace_preference` |
| `crates/paperclip-server/src/routes_recent_tasks.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, 3 entries in the API description list |
| `crates/paperclip-db/tests/phase13_store.rs` | one line for your migration at the end of the ordered list, and the length one higher |

## Step 1: migration

```sql
-- Personal sidebar Recents: the tasks one person opened, newest first.
CREATE TABLE IF NOT EXISTS user_recent_tasks (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  recorded_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, issue_id)
);
CREATE INDEX IF NOT EXISTS user_recent_tasks_company_user_recorded_idx
  ON user_recent_tasks (company_id, user_id, recorded_at);
CREATE INDEX IF NOT EXISTS user_recent_tasks_issue_idx
  ON user_recent_tasks (issue_id);
```

Check: `cargo test -j 8 -p paperclip-db` passes.

## Step 2: store functions

`user_id` is text, from `board_user_id` (step 3). Times are written with `fmt_time(...)` and read back with
`parse_time(...)`; both are private helpers near the top of `lib.rs`, as are `text(...)`, `parse_uuid(...)`, `now()` and
`new_id()`. Add next to `WorkspacePreferenceRow`:

```rust
/// Most tasks one person keeps in Recents for one company.
pub const RECENT_TASKS_MAX_ENTRIES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentTaskRow { pub issue_id: Uuid, pub recorded_at: String }
```

| Function on `Store` | Does |
|---|---|
| `list_recent_tasks(&self, company_id: Uuid, user_id: &str) -> StoreResult<Vec<RecentTaskRow>>` | `SELECT issue_id, recorded_at FROM user_recent_tasks WHERE company_id = ? AND user_id = ? ORDER BY recorded_at DESC, id DESC LIMIT 200` |
| `record_recent_task(&self, company_id: Uuid, user_id: &str, issue_id: Uuid, touch: bool, activity_at: OffsetDateTime) -> StoreResult<Option<RecentTaskRow>>` | see below |
| `import_recent_tasks(&self, company_id: Uuid, user_id: &str, entries: &[(Uuid, OffsetDateTime)]) -> StoreResult<usize>` | see below |
| `remove_recent_task(&self, company_id: Uuid, user_id: &str, issue_id: Uuid) -> StoreResult<bool>` | deletes the one row; `true` when a row was removed |

Every write uses one `begin_write` transaction, ends with the trim below, and commits.

**Record.** Let `stamp = now()`. Look for the row of (company, user, issue).
- `touch` is true: if the row exists, set `recorded_at` and `updated_at` to `stamp`; else insert a new row (`new_id()`)
  with `recorded_at`, `created_at` and `updated_at` all `stamp`. Return the row.
- `touch` is false and the row exists: change nothing and return `None`.
- `touch` is false and there is no row: the task goes where its own last change puts it, not at the top. If
  `activity_at > OffsetDateTime::UNIX_EPOCH`, `recorded_at` is the earlier of `stamp` and `activity_at`. Otherwise read
  `SELECT MIN(recorded_at)` for (company, user): with a value, `recorded_at` is the earlier of `stamp` and that time
  minus one millisecond (`time::Duration::milliseconds(1)`); with none, `stamp`. Insert and return the row.

**Import.** A browser kept Recents itself before the server did; this takes that list once. First fold `entries` into a
`BTreeMap<Uuid, OffsetDateTime>` that keeps the later time for a repeated id, and replace any time later than
`now()` by `now()`. Then for each id, inside one transaction:
- `SELECT id FROM issues WHERE company_id = ? AND id = ?`. No row: skip it (it is unknown or in another company).
- Row of (company, user, issue) exists: set `recorded_at` to the later of the stored time and the imported time, and
  `updated_at` to now. An import never moves a task down.
- No row: insert one with the imported time as `recorded_at`.

Return how many ids were not skipped.

**Trim**, after every insert or update, so a person keeps at most 200 rows per company:

```sql
DELETE FROM user_recent_tasks WHERE company_id = ? AND user_id = ? AND id NOT IN (
  SELECT id FROM user_recent_tasks WHERE company_id = ? AND user_id = ?
  ORDER BY recorded_at DESC, id DESC LIMIT 200)
```

Check: `cargo check -j 8 -p paperclip-db`.

## Step 3: routes

User id: use `crate::routes_issues::board_user_id(&actor)` after `actor.require_board()?`. It returns `local-board` for
the local board.

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/recent-tasks/me` | 200 list |
| `POST /api/companies/{cid}/recent-tasks/me` | 200 `{"entry": item}` or `{"entry": null}` when nothing changed; activity only when not null |
| `POST /api/companies/{cid}/recent-tasks/me/import` | 200 list, as GET returns it after the import; activity only when the count is above 0 |
| `DELETE /api/companies/{cid}/recent-tasks/me/{issueId}` | 204 with no body, also when the task was not in the list; activity only when a row was removed |

Item: `{"issueId": "…", "recordedAt": "…"}`. List: `{"entries": [item, …]}`, newest first. Every 200 answer carries the
header `Cache-Control: private, no-store`, as `pref_response` in the pattern file does.

**Who may read which task.** Write one helper in the route file:

```rust
async fn readable_ids(state: &AppState, actor: &Actor, company_id: Uuid, ids: BTreeSet<Uuid>)
    -> Result<BTreeSet<Uuid>, ApiError>
```

It returns `ids` unchanged when empty. Otherwise it takes `crate::routes_tree_control::tree_board_actor(actor)` (an
`Option<paperclip_db::tree_control::TreeControlActor>`); with `None` it returns an empty set, with `Some(reader)` it
returns `state.store.readable_tree_issues(company_id, &reader, &ids).await?`. That store function already applies this
port's rule for private tasks and private projects, and lets administrators and the local board read everything. It
does not check that an id exists, so the routes below check that first.

- GET: read `list_recent_tasks`, pass its ids to `readable_ids`, and keep only the rows whose id came back, in order.
  A row whose task became unreadable stays in the table but is not shown.
- POST: `state.store.get_issue(issue_id)`. Not found, or its `company_id` is not `{cid}`, or `readable_ids` does not
  return it: 404 `{"error": "Issue not found"}` through `ApiError::not_found("Issue not found")`. All three answers
  must be the same, so nobody learns that a hidden task exists. Match `Err(paperclip_db::StoreError::NotFound(_))`
  from `get_issue` to that error yourself; any other error goes through `?`. Then call `record_recent_task` with the issue's
  `updated_at` as `activity_at`.
- Import: pass the distinct ids of the body to `readable_ids`, drop the entries not returned, call
  `import_recent_tasks`, then answer like GET.
- DELETE: no issue lookup; removing a task that is not in the list changes nothing.

**Rights**, in this order, before the body is checked:

| Caller | Answer |
|---|---|
| nobody signed in | 401, from `require_board` |
| agent of this company or of another | 403 `board access required`, from `require_board`: agents have no Recents |
| `{cid}` not a UUID, unknown company, or no access to it | 404 |
| viewer of the company | allowed: this is their own list |
| member, administrator, local board | allowed |

For the company use the three checks of `set_preference` in the pattern file: parse, `can_access_company`,
`get_company`. Do not use `require_company`, which refuses viewers on writes.

**Body checks.** Any failure is 400 `{"error": "…"}` through `ApiError::bad_request`. Unknown keys are ignored. The body
must be a JSON object: `request body must be a JSON object`.

- POST `issueId`: required string that `Uuid::parse_str` accepts. Text: `issueId must be a UUID`.
- POST `touch`: optional boolean, `true` when missing. Text: `touch must be a boolean`. `null` counts as missing.
- Import `entries`: required list of at most `RECENT_TASKS_MAX_ENTRIES` objects. Text:
  `entries must be a list of at most 200 items`. In each object, `issueId` as above, and `recordedAt` a string that
  `time::OffsetDateTime::parse(text, &Rfc3339)` accepts (`use time::format_description::well_known::Rfc3339;`). Text:
  `recordedAt must be an ISO timestamp`. One bad entry refuses the whole request and writes nothing.
- DELETE `{issueId}` not a UUID: 400 `issueId must be a UUID`, after the rights checks.

**Activity**, written after the change as `set_preference` does (a failed write is logged with `tracing::warn!` and the
answer still goes out): actor type `user`, actor id the user id, entity type `company`, entity id the company id. The
details never name the task, so the company's activity feed cannot show which task someone opened.

| Change | Action | Details |
|---|---|---|
| recorded | `recent_tasks.recorded` | `userId` |
| imported | `recent_tasks.imported` | `userId`, `count` |
| removed | `recent_tasks.removed` | `userId` |

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_recent_tasks;` next to the other `routes_…` modules,
`.merge(routes_recent_tasks::routes())` after `routes_workspace_preferences`, and three description entries after the
`workspace-preferences` ones (after P01's if it has landed), in the same form: the list route with `&["get", "post"]`,
the import route with `&["post"]`, the delete route with `&["delete"]`.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4: tests

In `routes_recent_tasks.rs`, with the helpers copied from the pattern file. Make tasks with
`state.store.create_issue(company_id, paperclip_db::NewIssue { … })`, filling the fields as
`issue_visibility_tests` in `routes_issues.rs` does (priority `paperclip_domain::IssuePriority::Medium`). Move a task's last change with
`UPDATE issues SET updated_at = ? WHERE id = ?` and a fixed text such as `2020-01-01T00:00:00.000Z`. For a second
person, a viewer or a member who is not an administrator, call the handler functions directly with an `Actor`, as
`put_status` does with `session_board`. A viewer is the same actor with the company in both `memberships` and
`read_only_companies`. Make a task private for such a member with
`UPDATE issues SET visibility = 'private', created_by_user_id = 'someone-else', responsible_user_id = 'someone-else' WHERE id = ?`.

| Test | Expect |
|---|---|
| `list_is_empty_at_first` | `{"entries": []}`, the cache header, no row in the table |
| `touching_moves_a_task_to_the_top` | record A then B: list B, A. Record A again: list A, B |
| `a_passive_task_is_placed_by_its_last_change` | touch A and B; set C's `updated_at` between their two times; record C with `touch: false`: list B, C, A. Record A with `touch: false`: `{"entry": null}` and the order is unchanged |
| `a_passive_task_older_than_the_list_goes_last` | C's `updated_at` set to `1970-01-01T00:00:01.000Z`, recorded passively after A: list A, C |
| `lists_are_personal_and_per_company` | a second person reads an empty list; a task of another company answers 404 |
| `hidden_and_missing_tasks_get_the_same_404` | a member records a private task and an unknown id: both 404 with the same body, no row written |
| `a_task_that_becomes_hidden_leaves_the_list` | a member records A, then A is made private: the list is empty and the row is still in the table |
| `import_keeps_later_times_and_skips_unknown_tasks` | A recorded now, then imported with an old time plus B old and an unknown id: list A, B; activity `count` 2 |
| `import_never_holds_more_than_200` | A recorded now, B imported at `1970-01-01T00:00:02.000Z`; then import 200 new tasks at `1970-01-01T00:00:10.000Z` plus one second each: 200 rows, A kept, B gone |
| `import_skips_hidden_tasks` | for a member, a private task in the import is not stored |
| `bad_bodies_are_refused` | no `issueId`, `"x"`, `touch: "yes"`, 201 entries, a bad `recordedAt`, a list as body: 400 and nothing written |
| `removing_is_quiet_and_repeatable` | 204 twice, empty list, exactly one `recent_tasks.removed`; `not-a-uuid` answers 400 |
| `activity_never_names_the_task` | after record, import and remove: no `activity_log.details` text contains the task id |
| `viewers_keep_their_own_list` | viewer: POST 200, GET shows the task |
| `agents_and_signed_out_callers_are_refused` | 403 and 401 on all four routes |
| `other_companies_are_not_found` | 404 on all four routes for an unknown company and a company the caller cannot reach, nothing written |

Check: `cargo test -j 8 -p paperclip-server --lib routes_recent_tasks`, then `cargo fmt --all` and clippy from the
guide.

## Differences from the original

- 404 instead of 403 for a company the caller cannot reach, as everywhere in this port.
- A suspended member is refused with 404, not 403: this port's actor lists active memberships only.
- Body errors are short texts, not the original's validation detail list.
- The original also hides personal dashboard conversations that belong to someone else. This port does not create such
  tasks yet; the plan that adds them must extend `readable_ids`.
- The original sends the live "list changed" event only to the owner's browsers. Here the activity row reaches the
  company's live feed like every other row; it carries the person's id and no task.
- The original's list is unordered among rows with the same time; here the newer row id wins.

For the coordinator's check: `server/src/routes/recent-tasks.ts`, `services/recent-tasks.ts`,
`packages/shared/src/validators/recent-tasks.ts` (limit 200 in `types/recent-tasks.ts`) and
`__tests__/recent-tasks-routes.test.ts`.
