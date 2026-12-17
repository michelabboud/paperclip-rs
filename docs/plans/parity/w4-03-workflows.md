# W4-03 Read case workflow templates

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-36. Size: 2 routes, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** List a company's workflow templates by name and read one company's saved template. A caller can pin a
snapshot across multiple reads and receive a conflict when the template changes.

**Threat sketch.** A requester could guess a workflow id in another tenant or mistake a changed template for the
same snapshot. Scope list and detail reads to the authenticated company and derive the snapshot from the exact row
used for the answer.

**Copy from** `crates/paperclip-server/src/routes_cases.rs` for the flag, company gate and in-memory tests.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add reader methods and row types beside W4-36's workflow writer |
| `crates/paperclip-server/src/routes_workflow_reads.rs` | New GET handlers and tests |
| `crates/paperclip-server/src/lib.rs` | Add module and merge. Add GET to the two workflow description entries |

## Step 1. Store readers

W4-36 supplies `workflows(id,company_id,name,prompt,created_by_agent_id,created_by_user_id,created_at,updated_at)`.
The ids and timestamps are text. Creator fields allow null. It also registers POST/PATCH. There is no migration
in this brief. Use the following new types and public async methods. Decode UUID fields with the same store
helpers used by `get_company`. Timestamps in these types are stored wire-format strings.

```rust
pub struct WorkflowListRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub name: String,
    pub created_at: String,
    pub updated_at: String,
}
pub struct WorkflowReadRow {
    pub summary: WorkflowListRow,
    pub prompt: String,
    pub created_by_agent_id: Option<Uuid>,
    pub created_by_user_id: Option<String>,
}
```

| Function on `Store` | Read |
|---|---|
| `pub async fn list_workflow_metadata(&self, company_id: Uuid, limit: i64, offset: i64) -> StoreResult<Vec<WorkflowListRow>>` | `SELECT id,company_id,name,created_at,updated_at FROM workflows WHERE company_id = ? ORDER BY name, id LIMIT ? OFFSET ?` |
| `pub async fn workflow_company_id(&self, id: Uuid) -> StoreResult<Option<Uuid>>` | `SELECT company_id FROM workflows WHERE id = ?` |
| `pub async fn read_workflow(&self, company_id: Uuid, id: Uuid) -> StoreResult<Option<WorkflowReadRow>>` | Select those five columns plus `prompt,created_by_agent_id,created_by_user_id` where both id and company match. |

Check with `cargo check -j 8 -p paperclip-db`.

## Step 2. Routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/workflows` | 200 list of metadata, sorted by name then UUID. Empty is `[]`. |
| `GET /api/workflows/{id}` | 200 detailed template with the quoted hexadecimal SHA-256 `ETag` header. |

Metadata is `{"id":"uuid","companyId":"uuid","name":"text","createdAt":"timestamp","updatedAt":"timestamp"}`.
Detail has exactly `{"id","companyId","name","prompt","createdByAgentId","createdByUserId","createdAt","updatedAt"}`.
`prompt` is the stored string, and missing creator values are JSON null. Give the detail projection a local
serializable struct with those fields in the declared order and `#[serde(rename_all = "camelCase")]`. Serialize it
once with `serde_json::to_string`. Call `crate::auth::sha256_hex(&body)`, return the body as
`application/json` and quote that hash in `ETag`. Compare any requested snapshot against the unquoted hash.
This binds both the prompt and metadata to the tag on every response.

After the authentication middleware, call `crate::routes_cases::assert_enabled(&state)` first. For the list,
parse the company UUID and call `actor.require_company` and `Store::get_company` before parsing the query.
For detail parse id, find its company with `workflow_company_id` and call `actor.require_company` before
checking the query or reading the prompt. Return the same 404 `Workflow not found` for malformed id, unknown row
and any inaccessible detail company. An invalid, missing or inaccessible list company gives 404
`resource not found`. A disabled case flag returns 404 `cases_disabled`.

Parse the query with the existing Axum `Query` extractor, a local Serde struct with `deny_unknown_fields`, and
fields typed as optional strings. Use `Result<Query<_>, QueryRejection>` so access decides before parsing errors.
Reject duplicate keys, unknown keys and invalid values. On list, `limit` is an integer from 1 through 100 and
defaults to 50. `offset` is an integer from 0 through 100000 and defaults to 0. Failure is 400
`Invalid workflow list query`. Detail accepts optional `snapshot`, exactly 64 lowercase hexadecimal characters;
failure is 400 `Invalid workflow snapshot`. A different valid digest returns 409
`Workflow changed; restart read_workflow at offset zero without snapshot`. Store or serialization failure gives
500 `internal server error`. All errors use `ApiError`.

| Caller | Both GET routes, with cases enabled |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | Allowed |
| Agent of another company | 404 as above |
| Viewer | Allowed for their company |
| Member | Allowed for their company |
| Administrator | Allowed for accessible companies |
| Local board | Allowed for any existing local company |

In `crates/paperclip-server/src/lib.rs` add `pub mod routes_workflow_reads;` next to `routes_cases`. Merge
`routes_workflow_reads::routes()` immediately after W4-36's workflow router. Add `"get"` to the method list in
each of the existing description rows for `/api/companies/{cid}/workflows` and `/api/workflows/{id}`. Axum
merges distinct method routes at the same path.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the copy file's in-memory router and case flag fixture. Seed published rows with W4-36's writer or explicit
fixture SQL with the eight columns above. Use its POST and PATCH for the integration test.

| Test | Input | Expected |
|---|---|---|
| `workflow_list_orders_and_omits_prompt` | Three templates with two same names, limit 1 and offset 1 | Second row in name/id order. No prompt or creator keys |
| `workflow_snapshot_matches_then_expires` | GET, use returned tag without quotes as query, PATCH prompt, GET with old query | 200 and stable tag on the repeat, then 409 with the exact conflict text |
| `workflow_detail_keeps_null_creator_fields` | Fixture with no creator | 200, both creator keys are JSON null, prompt preserved |
| `workflow_reads_hide_other_companies` | Same-company and foreign agents try both addresses. Guess a random id | Own succeeds, foreign detail equals absent detail, foreign list 404 |
| `workflow_reads_follow_company_roles` | A second person who is a viewer of the same company, then the same person without membership | Same template while a member, then 404. No personal data or row written |
| `workflow_read_gate_and_errors` | Signed out. Flag off. Invalid id. Unknown query, out-of-range paging and malformed snapshot | 401, 404 flag, 404 id, then the appropriate 400. No ETag on an error |

Check with `cargo test -j 8 -p paperclip-server --lib routes_workflow_reads`, then format and clippy from the guide.

## Differences from the original

- Inaccessible companies get the port's 404. Input uses the port's error envelope and UUID parser.
- Snapshot hashes serialize and hash the same Rust wire body the endpoint sends. A tag from the original deployment
  may differ when timestamps serialize differently, so start the first read in this port without a prior tag.

Source anchors for the coordinator are `server/src/routes/workflows.ts:14–44`, `server/src/services/workflows.ts:17–65`,
`packages/shared/src/workflows.ts`, `packages/db/src/schema/workflows.ts`, and the workflow read/snapshot cases
in `server/src/services/native-runtime/native-case-tools.integration.test.ts`.
