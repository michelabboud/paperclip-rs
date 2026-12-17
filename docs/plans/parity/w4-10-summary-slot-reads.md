# W4-10 Read summary slots and revisions

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-28. Size: 2 routes, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** The workspace or project header can display the saved summary, its generation state and its newest
twenty saved revisions.

**Threat sketch.** A user might guess a workspace id or see a summary derived from a task outside their readable
scope. The prerequisite checks the target, each stored revision's source visibility, and generation task
visibility using the current actor before returning a public projection. Keep both reads behind that same check.

**Copy from** `crates/paperclip-server/src/routes_cases.rs` for the company scope and in-memory document tests.

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_summary_slot_reads.rs` | New GETs and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and descriptions |

## Step 1. Shared read contract from W4-28

W4-28 supplies the flag `experimental.enableSummaries`, the scope-specific selector, and
`summary_slots` keyed by company, scope kind, scope id and slot key. It uses the existing `documents` and
`document_revisions` for content. Use the following crate-visible helper in its
`crates/paperclip-server/src/routes_summary_slots.rs`. W4-28 adds it alongside the write-back response
projection. No migration or extra query into generation internals belongs to this brief.

```rust
pub(crate) async fn assert_summary_slots_enabled(state: &AppState) -> Result<(), ApiError>;
pub(crate) async fn read_summary_slot(
    state: &AppState, actor: &Actor, company_id: Uuid, scope_kind: &str,
    scope_id: Option<Uuid>, slot_key: &str, revisions: bool,
) -> Result<Value, ApiError>;
```

The store selectors used by that helper are
`pub async fn get_summary_slot(&self, company_id: Uuid, scope_kind: &str, scope_id: Option<Uuid>, slot_key: &str) -> StoreResult<Option<Value>>`
and
`pub async fn list_summary_slot_document_revisions(&self, company_id: Uuid, document_id: Uuid, limit: i64) -> StoreResult<Vec<Value>>`,
owned by W4-28. Keep source filtering ahead of any user-facing limit. The helper loads targets under this
company by id in `projects`, `project_workspaces` or `execution_workspaces`. The overview needs no
scope id. The writer tracks private-source provenance for each persisted revision. The helper applies target
visibility, filters revisions before the twenty-row cap, and attaches only same-company content matching the slot.
It returns 404 `Summary target not found` if the target cannot be seen. A previously saved document derived
from inaccessible sources is null for a caller with target visibility. Inaccessible revisions are excluded.
The helper also nulls `generatingIssueId` and `generatingIssue` when the generation task cannot be read.
Keep the projection tied to the particular revision/issue checked by W4-28. Reuse it as a complete result,
without doing a second document or task lookup in either handler.

## Step 2. Routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/summary-slots/{scopeKind}/{slotKey}` | 200 `{"slot":null,"document":null,"generatingIssue":null}` before generation, otherwise the authorized objects. |
| `GET /api/companies/{cid}/summary-slots/{scopeKind}/{slotKey}/revisions` | 200 `{"slot":null,"revisions":[]}` before generation. Existing slot and at most 20 revisions newest first. |

The shared projection must use these exact fields. All nullable fields are JSON null when they are missing:

| Object | Fields |
|---|---|
| Slot | `id,companyId,scopeKind,scopeId,slotKey,documentId,status,failureReason,generatingIssueId,lastGeneratedAt,lastGeneratedByAgentId,lastModel,createdAt,updatedAt` |
| Document | `id,companyId,title,format,body,latestRevisionId,latestRevisionNumber,createdByAgentId,createdByUserId,updatedByAgentId,updatedByUserId,createdAt,updatedAt` |
| Generation task | `id,identifier,title,status,assigneeAgentId` |
| Revision | `id,companyId,documentId,revisionNumber,title,format,body,changeSummary,createdByAgentId,createdByUserId,createdByRunId,createdAt` |

Slot status is `idle`, `generating`, or `failed`. Document format is `markdown`. Body is text and revision
numbers are integers. A slot without a readable document has a null document id. A revision response with no
readable revisions has an empty array. The revision order is `revision_number DESC`. Do not expose provenance
lists, trust metadata or a worker's raw provider error as `failureReason`. W4-28 projects its safe failure label.

For both routes authenticate first, parse the company UUID and run `actor.require_company(cid)?` and
`Store::get_company`. Missing, inaccessible or invalid company is 404 `resource not found`.
Call `assert_summary_slots_enabled` after the company gate. It returns 404 `Summaries are not enabled` if
the flag is off. Accept only slot key `header` and scope kind `project`, `workspaces_overview`,
`project_workspace` or `execution_workspace`. Overview requires no scope id. The other three need a valid
UUID in `?scopeId=`. Treat empty or whitespace-only value as absent. Ignore other query keys. Repeated
`scopeId` is invalid. Any invalid selector gives 422 `Invalid summary slot selector`. Use
`Result<Query<_>, QueryRejection>` so access and flag checks precede validation errors. Pass the resolved
selector and a literal `false` (current) or `true` (revisions) to the helper. Every unexpected storage
failure maps to 500 `internal server error` through `ApiError`.

| Caller | Both GET routes with flag enabled |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 200 for visible scope/content in its existing trust boundary. Inaccessible target is 404 |
| Agent of another company | 404 `resource not found` |
| Viewer | 200 for visible scope/content. Inaccessible target is 404 |
| Member | Same |
| Administrator | Same, with the prerequisite's existing administrator scope |
| Local board | Same, with the prerequisite's trusted local scope |

Add `pub mod routes_summary_slot_reads;` next to W4-28's module, merge its `routes()` immediately
after W4-28's router, add GET to the existing summary-slot address's description and add one new
`&["get"]` description for its `/revisions` address in `crates/paperclip-server/src/lib.rs`.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the copy file's in-memory document fixtures and W4-28's fixtures for all four scope kinds and for its
summary documents with both open and private provenance. Use existing actor test fixtures for denied agents
and two different people.

| Test | Input | Expected |
|---|---|---|
| `summary_slot_reads_are_empty_before_generation` | All four valid selectors, each twice | Exact null/empty shape, no slot, revision, activity or generation task created |
| `summary_slot_reads_show_saved_body_and_revisions` | Two own workspaces and 22 saved revisions in one | Current body in its workspace only, newest 20 in its history, missing fields null |
| `summary_slot_reads_preserve_version_privacy` | A formerly private revision followed by a public revision, two readers with different task access | Public current for both, private revision visible only to its authorized reader, no raw task reference in either hidden field |
| `summary_slot_reads_gate_target_and_company` | Foreign company, same-company selector with foreign workspace uuid and private project without access | Company 404 and matching target 404s, with no other tenant metadata |
| `summary_slot_reads_refuse_bad_selector` | Unknown scope/key, missing scope id, bad UUID, or scope id attached to overview | 422 exact error on both endpoints |
| `summary_slot_reads_require_auth_and_flag` | Signed out. Reachable company flag off. Same and foreign agents with flag on | 401, 404 flag, only scoped reads by the same-company agent and 404 foreign |

Check with `cargo test -j 8 -p paperclip-server --lib routes_summary_slot_reads`, then format and clippy from the guide.

## Differences from the original

- Company denials use the port's 404. W4-28's shared scope and saved-revision filtering protects content derived
  from restricted tasks or workspaces. Both GETs use it. The port returns nullable keys consistently.

Source anchors for the coordinator are `server/src/routes/summary-slots.ts:12–15,33–39,76–99`,
`server/src/services/summary-slots.ts:62–124,143–278`, `packages/shared/src/validators/summary-slot.ts`,
`packages/shared/src/constants.ts:244–254`, and `server/src/__tests__/summary-slots.test.ts:160–207,457–534`.
