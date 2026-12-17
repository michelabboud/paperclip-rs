# W4-08 Recent runs under a responsibility

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-30. Size: 1 route, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** The responsibility page can show recent agent runs for the work that belongs under it, including tasks made
by its routines. A task must be visible to the reader for its run to appear.

**Threat sketch.** A participant could use a responsibility id to enumerate another person's task names or run
associations. Reuse W4-30's directed-owner guard and scoped work selector. Query only their authorized task set and
return fixed run metadata from the same company.

**Copy from** `crates/paperclip-server/src/routes_responsibility.rs` for flag, error and test patterns.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add the narrowed read method beside `runs_for_issue` |
| `crates/paperclip-server/src/routes_responsibility_runs.rs` | New GET and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and one API description entry |

## Step 1. Use the W4-30 contracts

W4-30 supplies these crate-visible helpers in `routes_responsibility.rs`:

```rust
// Resolves id and company, authorizes the directed owner, and checks the feature flag.
// Returns (company_id, responsibility_id, owner_id).
pub(crate) async fn authorize_responsibility_read(
    state: &AppState, actor: &Actor, raw_id: &str,
) -> Result<(Uuid, Uuid, String), ApiError>;
// Every key is a readable task. The value is its filed routine when applicable.
pub(crate) async fn readable_responsibility_run_tasks(
    state: &AppState, actor: &Actor, company_id: Uuid, responsibility_id: Uuid,
) -> Result<std::collections::BTreeMap<Uuid, Option<Uuid>>, ApiError>;
```

The second helper returns the union of direct issue links, issues in linked projects, and non-hidden issues
linked by a `routine_runs.linked_issue_id` belonging to a filed routine. A routine qualifies by direct filing or
through its linked project. Use `responsibility_links`, `routines`, `routine_runs` and `issues` in the same
company. Where more than one qualifying routine points to an issue, the newest `routine_runs.triggered_at` then
greatest run id wins. Apply the caller's task and project visibility to the result before returning ids. A task
qualifying through multiple paths still appears once. W4-30 owns this query and the authorization decisions.

## Step 2. Store reader

Add
`pub async fn list_responsibility_runs(&self, company_id: Uuid, readable_tasks: &std::collections::BTreeMap<Uuid, Option<Uuid>>, limit: i64) -> StoreResult<Vec<Value>>`.
For an empty map return an empty vector. For each at-most-200-id chunk use this explicit query, generating only
the placeholder count from the chunk length. Use `sqlx::AssertSqlSafe` as `tree_issue_ids_on` in
`crates/paperclip-db/src/tree_control.rs` does, and bind the company, each id and the limit:

```sql
SELECT r.id, r.agent_id, r.status, r.created_at, r.started_at, r.finished_at,
       i.id AS issue_id, i.identifier, i.title
FROM heartbeat_runs r
JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id
WHERE r.company_id = ? AND i.hidden_at IS NULL AND i.id IN (?)
ORDER BY r.created_at DESC, r.id DESC
LIMIT ?
```

Project only the selected fields and the corresponding map value (`routineId`). Union the chunk results,
keep newest by stored `created_at` then UUID descending, and truncate to the same limit. Maintain a bounded
accumulator by sorting/truncating after each chunk. The method reads existing heartbeat rows of any status.
Use the typed task binding only, as the original does here. Do not read prompt, error, token, logs or usage
columns. Unavailable task rows are naturally absent under the join. Use the existing row decoding helpers.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 3. Route

`GET /api/responsibilities/{id}/runs` returns 200
`{"responsibilityId":"uuid","runs":[],"limit":8}` by default. Each run is
`{"id":"uuid","agentId":"uuid","status":"text","createdAt":"timestamp","startedAt":null,"finishedAt":null,"issue":{"id":"uuid","identifier":null,"title":"text"},"routineId":null}`.
All optional values appear as null or their actual string values. No extra keys.

Call the W4-30 authorization helper before reading scoped tasks. The helper returns 404
`Responsibilities are not enabled` for flag-off after authentication, 404 `Responsibility not found`
for malformed/missing/inaccessible responsibility and 404 `Dashboard item not found` for a mismatch of
authorized vs assigned owner within the company. Missing signed-in context is 401
`authentication required`. An agent outside the company-scope trust rule is 403
`Responsibilities are outside this agent's authorization boundary`, and a same-company agent with no
verified directed person gets 403 `A personal dashboard requires a user or a run directed by that user`.
An authenticated but incompatible authorizing user gets 403 `Dashboard access requires the authorizing user`.
Use the prerequisite's existing implementation of these decisions. Other store errors give 500
`internal server error`.

`limit` defaults to 8 if missing, repeated or not a number. Match JavaScript's decimal parse: strip leading
whitespace, allow a sign, read the longest leading ASCII digit run, and saturate before clamping to 1–20.
`3.5` becomes 3 and `nope` becomes 8. Ignore other query keys. No body input.

| Caller | Result with flag enabled |
|---|---|
| Nobody signed in | 401 |
| Agent of this company | 200 only within W4-30's trust gate and the verified directed owner. Otherwise 403 or owner mismatch 404 |
| Agent of another company | 404 |
| Viewer | 200 for their own responsibility and readable tasks |
| Member | 200 for their own responsibility and readable tasks |
| Administrator | Same owner rule as a member. Company privilege alone does not choose a different dashboard owner |
| Local board | 200 for the existing local responsibility owner identity |

Register `pub mod routes_responsibility_runs;` and merge its `routes()` after `routes_responsibility`.
Place `("/api/responsibilities/{id}/runs", &["get"], "Recent runs under a responsibility")` beside the
responsibility detail descriptions in `crates/paperclip-server/src/lib.rs`.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 4. Tests

Use the copy file's `setup`, `make_issue` and agent fixtures. Use W4-30 fixtures for the directed and
scoped work cases. Write synthetic heartbeat run timestamps using the same millisecond format as storage.

| Test | Input | Expected |
|---|---|---|
| `recent_responsibility_runs_follow_member_work` | Direct issue, linked-project issue, filed routine's task, unrelated issue, duplicate path | Exactly the three eligible runs in descending order, with routine id only for the routine task |
| `recent_responsibility_runs_fence_task_visibility` | Board owner, hidden issue, unreadable private project and another company | None of the hidden, unreadable or foreign data appears |
| `recent_responsibility_runs_fence_owner_and_actor` | Anonymous, foreign agent, unbound agent, agent directed by wrong and by right person, other board person | 401, 404, 403, 404, 200, 404 respectively when flag is enabled |
| `recent_responsibility_runs_parse_limit` | Missing, no digits, 0, 500, 3.5, repeated limit | 8, 8, 1, 20, 3, 8. Response and number of rows agree |
| `recent_responsibility_runs_empty_and_repeat` | No work, then identical populated requests with equal timestamps | Empty shape first, stable UUID order on repeat, no stored changes |
| `recent_responsibility_runs_flag_and_bad_id` | Disabled flag with valid actor. Enabled flag with bad UUID | 404 with the respective exact text |

Check with `cargo test -j 8 -p paperclip-server --lib routes_responsibility_runs`, then format and clippy from the guide.

## Differences from the original

- The port uses its existing unauthorized/inaccessible-company error envelope and canonical millisecond timestamps.
- Where multiple filed routine runs refer to the same task, the newest one supplies the routine id deterministically.

Source anchors for the coordinator are `server/src/routes/responsibility-runs.ts:20–53`, `server/src/services/responsibility-runs.ts`,
`server/src/services/responsibilities.ts:1489–1502`, `packages/shared/src/responsibility-runs.ts`, and
`server/src/__tests__/responsibility-runs.test.ts`.
