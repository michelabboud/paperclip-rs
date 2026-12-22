# W4-06 Read a setup checklist

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-24. Size: 1 route, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** The person setting up a connection can see the checklist update and completion status using their board
session. The same safe projection is available to the trusted local board and an effective instance administrator.

**Threat sketch.** A signed-in person could guess another person's checklist UUID, or a response could expose its
write credential. Check company and the prerequisite's checklist owner boundary, and select public columns only.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for board extraction, JSON responses
and in-memory fixtures.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add a public read method near W4-24's checklist writer |
| `crates/paperclip-server/src/routes_setup_progress_read.rs` | New GET and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and the GET description |

## Step 1. Store

W4-24 creates the `agent_setup_progress` table and supplies the checklist owner and approved public-text fields.
No migration is part of this brief. Add:

```rust
pub struct SetupProgressReadRow {
    pub company_id: Uuid,
    pub created_by_user_id: Option<String>,
    pub progress: Value,
}

// Add to impl Store:
// pub async fn get_setup_progress_for_read(&self, id: Uuid)
//     -> StoreResult<Option<SetupProgressReadRow>>
```

Select explicit columns from `agent_setup_progress WHERE id = ?`:
`id,company_id,purpose,subject_id,status,items,summary,expires_at,created_by_user_id,created_at,updated_at`.
Keep `created_by_user_id` only for the gate. Build the public object below from the other columns. Use the
existing UUID/text/JSON store helpers. Decode `items` from JSON text with exactly `key,title,status,detail` per
item, preserving array order. Invalid stored shape is `StoreError::InvalidJson` or `StoreError::InvalidData`.
Project null detail explicitly and do not forward an unknown item field. Fresh progress has an empty list.
Use the texts W4-24 has made safe to show. Existing expired progress is readable until the writer's retention
policy removes it. GET never sweeps. No credential, digest, update counter or handoff URLs enter the projection.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 2. Route

`GET /api/agent-setup-progress/{id}` answers 200
`{"id":"uuid","companyId":"uuid","purpose":"aws_connection","subjectId":null,"status":"waiting","items":[],"summary":null,"expiresAt":"timestamp","createdAt":"timestamp","updatedAt":"timestamp"}`.
Use actual stored values. Subject and summary may be strings or null. Checklist status is
`waiting`, `in_progress`, `done` or `failed`. Each item is
`{"key":"text","title":"text","status":"pending","detail":null}` with item status
`pending`, `in_progress`, `done` or `failed`, and string detail when present.
Use `Cache-Control: no-store` on the successful response.

Run `actor.require_board()`. Parse the id as a UUID. Find the row with `get_setup_progress_for_read`,
then check `actor.can_access_company(row.company_id)`. Check owner using the rule established by W4-24:
allow the same board id from `crate::routes_issues::board_user_id` or an actor for which
`actor.require_instance_admin().is_ok()`. A null creator matches nobody. The two privileged paths still
require the company check. Failure at any visibility step, malformed id and a missing row all answer
404 `Setup progress not found`. Unexpected store errors give 500 `internal server error`.

| Caller | Result |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 403 `board access required` |
| Agent of another company | 403 `board access required` |
| Viewer | 200 for their own row, 404 for another person's row |
| Member | 200 for their own row, 404 for another person's row |
| Administrator | Company administrator follows the same owner rule. Effective instance admin may read an accessible company |
| Local board | 200 in an accessible company |

Register `pub mod routes_setup_progress_read;` beside W4-24's setup module, merge
`routes_setup_progress_read::routes()` after its router and add the description row
`("/api/agent-setup-progress/{id}", &["get"], "Read a setup checklist")` beside the setup checklist updates.
Keep the route under the regular API authentication layer, without a token exemption. Ignore the query string.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the in-memory router, its board and agent fixtures and the W4-24 checklist writer. Use its fixture SQL to
set an expired timestamp, null creator and item detail when needed. Include an item plus a sentinel in the writer's
token-hash field, and assert the complete response shape.

| Test | Input | Expected |
|---|---|---|
| `setup_progress_read_returns_public_shape` | Owned waiting checklist, then updated item and summary | Correct 200 projections and no-store. No token, hash, creator or other fields |
| `setup_progress_read_hides_other_person_and_company` | Different person in same company, different company, malformed and missing id | Same 404 error body on all four |
| `setup_progress_read_reuses_board_authority` | Owner viewer, non-owner company administrator, effective instance admin and local board | 200, 404, 200, 200 within company scope |
| `setup_progress_read_refuses_agents_and_anonymous` | Both company agents and signed-out caller | 403 and 401 respectively |
| `setup_progress_get_does_not_write_or_sweep` | Read expired known row twice | Same 200 data, unchanged storage and audit count |

Check with `cargo test -j 8 -p paperclip-server --lib routes_setup_progress_read`, then format and clippy from the guide.

## Differences from the original

- The successful polling response is explicitly non-cacheable because it is private to the board caller.
- The Rust board authentication layer decides the error envelope and missing-company behavior. A local board reader
  uses the port's standard local identity and effective instance-admin check.

Source anchors for the coordinator are `server/src/routes/agent-setup-progress.ts:99–112`,
`server/src/services/agent-setup-progress.ts:30–43,175–180`, `packages/shared/src/agent-setup-progress.ts:30–48`,
and `server/src/__tests__/agent-setup-progress.test.ts`.

## Build record

Step 1: `get_setup_progress_for_read` + `SetupProgressReadRow`
(public projection, strict item decode); `cargo check -p
paperclip-db` green. Step 2: `routes_setup_progress_read`
(board gate, masked 404s, owner/instance-admin rule, no-store);
`cargo check -p paperclip-server` green. Step 3 tests + CI lane
`routes_setup_progress_read` wired; fmt/clippy at close-out.
