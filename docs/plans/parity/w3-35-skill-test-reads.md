# W3-35 · Skill test templates, inputs, runs and run detail

Dev mode: production. Size: 4 routes, no migration, 1 new Rust file.

**Goal.** Skills Studio can browse saved fixtures, shared templates and completed or in-progress test data.

**Threat sketch.** Test snapshots and hidden harness documents can contain private work. Check company, skill, and harness project access before emitting records. Return stored output and safe agent descriptors. GET requests perform no test execution, expiry cleanup, or artifact retrieval.

**Copy from** `crates/paperclip-server/src/routes_skills.rs` for company and skill admission, version lookup and JSON tests.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add the reads beside `Store::get_skill_version` |
| `crates/paperclip-server/src/routes_skill_test_reads.rs` | Add the four GET handlers, the built-in template and in-memory tests |
| `crates/paperclip-server/src/lib.rs` | Add the module, merge after `routes_skills::routes()`, add four GETs to `ROUTE_CATALOG` alongside company skill routes |

The builder waits for accepted W3-33 and W3-34, then runs the steps and reports the check output. The coordinator admits the next ready task at close-out. If a prerequisite already registers a shared address for another HTTP method, extend the method slice of that `ROUTE_CATALOG` entry and register only the GET method for this lane.

## Step 1 · Prerequisite data and store reads

These tables belong to W3-33 and W3-34. Send this read contract to those owners through the coordinator. This lane adds no migration. All UUIDs, dates, and JSON records use the port's text storage types. UUID and date fields marked optional below have SQL `NULL` as their absent value.

| Owner and table | Read columns |
|---|---|
| W3-33 `company_skill_test_inputs` | `id, company_id, skill_id, name, content, created_by, deleted_at, created_at, updated_at`. `created_by` and `deleted_at` nullable. |
| W3-33 `company_skill_test_run_templates` | `id, company_id, name, description, body, created_by_agent_id, created_by_user_id, updated_by_agent_id, updated_by_user_id, deleted_at, created_at, updated_at`. Description, creator/updater fields, and `deleted_at` nullable. The built-in template is synthetic. |
| W3-34 `company_skill_test_runs` | `id, company_id, skill_id, input_id, input_snapshot, skill_version_id, agent_id, agent_config_snapshot, issue_id, template_id, template_name, template_body, rendered_template_body, harness_issue_description, status, output_document_key, output_snapshot, error, deleted_at, superseded_at, harness_issue_expires_at, harness_issue_deleted_at, created_at, updated_at`. `input_id`, template fields, error and lifecycle timestamps other than creation/update are nullable. `template_id` is text and accepts the built-in ID. |
| W3-34 project scope | Pin nullable `harness_project_id` when creating the run. It matches the private harness issue's project at creation and survives issue or project deletion. Null means the run was created without a project. This feeds the existing project read check for historical snapshots. |

Add `pub struct SkillTestRunReadRow { pub issue_id: Uuid, pub skill_version_id: Uuid, pub harness_project_id: Option<Uuid>, pub value: Value }` beside the other skill row types. The `value` carries the exact run fields from Step 3 except `cost` and `taskExpired`, which the handler adds. Use existing DB `text`, `opt_text` and `parse_uuid` helpers. Parse `agent_config_snapshot` explicitly with `serde_json::from_str::<Value>` so malformed legacy data takes the empty fallback. Project nullable fields as JSON `null` and preserve stored RFC 3339 timestamps.

| Method to add on `Store` | Behavior |
|---|---|
| `pub async fn list_skill_test_inputs(&self, cid: Uuid, sid: Uuid) -> StoreResult<Vec<Value>>` | Select exactly the input columns `WHERE company_id = ? AND skill_id = ? AND deleted_at IS NULL ORDER BY name, created_at, id`. |
| `pub async fn list_skill_test_run_templates(&self, cid: Uuid) -> StoreResult<Vec<Value>>` | Select exactly the template columns `WHERE company_id = ? AND deleted_at IS NULL ORDER BY name, created_at, id`. Stored rows project `builtIn:false`. |
| `pub async fn list_skill_test_runs(&self, cid: Uuid, sid: Uuid, input_id: Option<Uuid>) -> StoreResult<Vec<SkillTestRunReadRow>>` | Explicit run columns including the pinned project. Fence by `company_id`, `skill_id`, `deleted_at IS NULL`. If given, bind `input_id = ?` as an additional predicate. Sort `created_at DESC, id DESC`. |
| `pub async fn get_skill_test_run(&self, cid: Uuid, sid: Uuid, id: Uuid) -> StoreResult<Option<SkillTestRunReadRow>>` | Same columns and fences with `id = ?`. Keep the same row decoder for list and detail. |
| `pub async fn skill_test_run_costs(&self, cid: Uuid, issue_ids: &[Uuid]) -> StoreResult<std::collections::HashMap<Uuid, Value>>` | Use `cost_events` verified in `0001_phase1.sql`. In chunks of 500 issue IDs, bind company and IDs and group by `issue_id`. Sum `amount_sub_cents`, `input_tokens`, `cached_input_tokens`, `output_tokens` with zero coalescing and `CAST(... AS BIGINT)` for portable integer decoding. Divide the amount by `paperclip_domain::SUB_CENTS_PER_CENT` as `f64` for numeric `costCents`. Empty input returns an empty map without querying. |
| `pub async fn get_skill_test_harness_issue(&self, cid: Uuid, iid: Uuid, project: Option<Uuid>) -> StoreResult<Option<Value>>` | Query `issues` by `company_id = ?`, `id = ?`, `work_mode = ?` with `skill_test`. Require `project_id = ?` for a pinned project or `project_id IS NULL AND visibility <> 'private'` for a projectless run. Project `id`, `identifier`, `title`, `status`, `hidden_at` as the harness issue object below. |
| `pub async fn list_skill_test_harness_documents(&self, cid: Uuid, iid: Uuid) -> StoreResult<Vec<Value>>` | Join `issue_documents` to `documents` on `document_id = id`, fence both sides by company and links by the authorized harness issue, order by key. Select only the document fields below, as verified in `0010_issue_documents.sql`. |
| `pub async fn list_skill_test_harness_interactions(&self, cid: Uuid, iid: Uuid) -> StoreResult<Vec<Value>>` | Select `id, kind, status, title, created_at, updated_at` from `issue_thread_interactions` scoped to company and harness issue, ordered `created_at DESC, id DESC`. Use `kind` when title is null, as upstream does. The table is in `0011_issue_thread_interactions.sql`. |

Check `cargo check -j 8 -p paperclip-db`.

## Step 2 · Routes, rights and response bodies

For all routes parse `companyId` as a UUID, call `actor.require_company(cid)?`, then `state.store.get_company(cid)` to verify existence. Use `Store::get_company_skill(cid, sid)` for the three skill routes, with `skillId` as a UUID, and call `services::skill_access::assert_skill_visible(&state.store, Some(&actor), cid, &skill).await?` before any run or input lookup. Mask skill absence as 404 `Skill not found`.

For run reads, pass distinct non-null `harness_project_id` values to the existing `services::skill_access::readable_project_ids(&state.store, &actor, cid, &ids).await?`. Omit denied runs from the list. For a denied detail return the same 404 as a missing run. Check this project even after harness expiry. Projectless runs belong to the visible skill's company. The detail reader only uses the stored run's issue and version IDs.

Errors use `{"error":"<text>"}`. Malformed, missing or inaccessible company gives 404 `resource not found`. Malformed, missing or invisible skill gives 404 `Skill not found`. Malformed, missing, deleted or wrong-skill run gives 404 `Test run not found`. An authorized run with no matching version gives 404 `Skill version not found`. Unexpected DB or timestamp decode errors give 500 `internal server error`. Ignore request bodies and unrelated query keys.

**Rights**

| Caller | Result |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | Allowed for visible skill/project and company templates |
| Agent of another company | 404 `resource not found` |
| Viewer | Allowed for visible skill/project in own company and company templates |
| Member | Allowed for visible skill/project in own company and company templates |
| Administrator | Allowed in reachable companies, with the existing skill and project read evaluator |
| Local board | Allowed on the existing loopback-only path, using the existing visibility evaluator |

### GET /api/companies/{companyId}/skill-test-run-templates

200 bare array. Prepend this built-in entry, then the nondeleted custom rows. Custom rows use exactly the same fields, with their stored values, `builtIn:false` and nullable fields as `null`. The built-in date is `2026-01-01T00:00:00.000Z` for both timestamps.

```json
{"id":"built-in:default-test-template","companyId":"<uuid>","name":"Default test template","description":"Paperclip's read-only default harness instructions for Skills Studio runs.","body":"<literal below>","builtIn":true,"createdByAgentId":null,"createdByUserId":null,"updatedByAgentId":null,"updatedByUserId":null,"deletedAt":null,"createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z"}
```

Store this literal template body in `routes_skill_test_reads.rs`, with no trailing newline. Return the placeholder text verbatim.

```text
You are running a Skills Studio test for `{{skillName}}` (`{{skillKey}}`), skill version v{{skillVersion}}.

Invoke and use the selected skill under test: `{{skillInvocation}}`. Use the pinned skill revision supplied by Paperclip as the source of truth, regardless of any other runtime skills.

This is a test run. Do not make durable changes outside this test task. Do not mutate unrelated issues, push, publish, send external messages, or affect real work.

If the skill would create documents, images, videos, files, or other assets, create test versions in an obviously test-scoped location when applicable, then post the results back to this task as issue documents, attachments, or work products.

Write the final result to issue document `{{outputDocumentKey}}`, then mark this test task done.
```

### GET /api/companies/{companyId}/skills/{skillId}/test-inputs

200 bare array of `{"id":"<uuid>","companyId":"<uuid>","skillId":"<uuid>","name":"<text>","content":"<stored text>","createdBy":null,"deletedAt":null,"createdAt":"<time>","updatedAt":"<time>"}`. No live inputs gives `[]`.

### GET /api/companies/{companyId}/skills/{skillId}/test-runs

200 bare array, `[]` when there are no matching visible runs. Accept the first `inputId` query value as an optional valid UUID, as upstream does. Use `Result<Query<Vec<(String, String)>>, QueryRejection>` and map decode failure or invalid UUID to 400 `inputId must be a UUID`. A valid ID with no matching run yields `[]`. Runs whose `input_id` is null appear only in the unfiltered list. Keep superseded rows subject to the normal filter and deletion rules.

```json
{
  "id":"<uuid>","companyId":"<uuid>","skillId":"<uuid>","inputId":null,"inputSnapshot":"<stored text>",
  "skillVersionId":"<uuid>","agentId":"<uuid>","agentConfigSnapshot":{},"issueId":"<uuid>",
  "templateId":null,"templateName":null,"templateBody":null,"renderedTemplateBody":null,"harnessIssueDescription":"<stored text>",
  "status":"queued","outputDocumentKey":"output","outputSnapshot":"","error":null,"deletedAt":null,
  "supersededAt":null,"harnessIssueExpiresAt":null,"harnessIssueDeletedAt":null,"createdAt":"<time>","updatedAt":"<time>",
  "cost":{"costCents":0,"inputTokens":0,"cachedInputTokens":0,"outputTokens":0},"taskExpired":false
}
```

Use stored values with these fallbacks. Empty harness description uses `inputSnapshot`. Empty output-document key uses `output`. Missing legacy output snapshot uses `""`. Keep `queued`, `running`, `succeeded`, `failed`, and `cancelled`; normalize any other status to `queued`. `taskExpired` is whether `harnessIssueDeletedAt` is non-null. Add the company-scoped issue cost after authorization, defaulting to the zero object shown. For `agentConfigSnapshot` return `{}` for absent, invalid, or non-object data. For an object project exactly `agentId`, `name`, `role`, `adapterType`, `model` as strings or null, and `adapterConfig`, `runtimeConfig`, `assignedSkills`, `instructionsRef` as null. Use `paperclip_domain::redaction::redact_value` on this projection. `harness_project_id` is internal.

### GET /api/companies/{companyId}/skills/{skillId}/test-runs/{runId}

200 is the run object plus these exact top-level fields. Use `Store::get_skill_version(cid, sid, skill_version_id)` and select only the version keys below. Its `packageFileMap`, when a valid array, takes precedence over `fileInventory`; keep only entries with string `path` and `kind` and return just those two keys. Use the stored inventory or `[]` if the map is unavailable. This read never opens package files.

| Extra key | JSON value |
|---|---|
| `skillVersion` | `{"id":"<uuid>","companyId":"<uuid>","companySkillId":"<uuid>","repositorySnapshotId":null,"repositorySkillPath":null,"revisionNumber":1,"label":null,"releaseId":null,"releaseName":null,"releasedAt":null,"fileInventory":[{"path":"SKILL.md","kind":"skill"}],"authorAgentId":null,"authorUserId":null,"createdAt":"<time>"}` shape with stored values |
| `outputBody` | The run's stored `outputSnapshot` |
| `harnessIssue` | `{"id":"<uuid>","identifier":null,"title":"<text>","status":"<status>","hiddenAt":null}` from the authorized live issue, otherwise `null` |
| `harnessContent` | `{"available":true,"unavailableReason":null,"documents":[],"attachments":[],"workProducts":[]}` with documents filled below when available |
| `documents` | Array of `{"key":"<key>","title":null,"updatedAt":"<time>","body":"<stored text>"}` derived from `harnessContent.documents` in the same order |
| `interactions` | Array of `{"id":"<uuid>","kind":"<kind>","status":"<status>","title":"<text>","createdAt":"<time>","updatedAt":"<time>"}` from the interaction reader |
| `artifacts` | `[]` on this substrate |

Each `harnessContent.documents` element has these exact keys, using stored values:

```json
{"id":"<uuid>","companyId":"<uuid>","issueId":"<uuid>","key":"<key>","title":null,"format":"markdown","body":"<stored text>","latestRevisionId":null,"latestRevisionNumber":1,"sourceTrust":null,"createdByAgentId":null,"createdByUserId":null,"updatedByAgentId":null,"updatedByUserId":null,"lockedAt":null,"lockedByAgentId":null,"lockedByUserId":null,"createdAt":"<time>","updatedAt":"<time>"}
```

If `harnessIssueDeletedAt` exists, skip the live issue, document and interaction reads. Set `available:false` and `unavailableReason:"expired"` when `harnessIssueExpiresAt` also exists and is at or before deletion, else `"deleted"`. Compare parsed RFC 3339 instants using `time`. If the issue lookup returns no row and deletion is not marked, use `"missing"`. For all three states return `harnessIssue:null` and empty document, interaction and artifact lists. The saved run fields, cost and output remain available under the same authorization.

Check `cargo check -j 8 -p paperclip-server`.

## Step 3 · Tests

Use an in-memory store with both prerequisite migrations. Seed the rows, private project bindings, version, harness issue, documents, interaction and cost records directly. Keep the tests on GET paths.

| Test | Input | Expected |
|---|---|---|
| `templates_prepend_builtin_and_filter_deleted` | Empty company, then live, deleted and foreign templates | Exact built-in first, sorted live custom rows only, correct nulls |
| `inputs_are_scoped_to_company_and_skill` | Live, deleted, other-skill, and other-company rows | Sorted live rows for the authorized skill only |
| `runs_filter_input_and_keep_superseded` | Null, matching and foreign input references, superseded and deleted runs | Matching predicate, preserved superseded rows, no deleted rows. Invalid ID gives 400. |
| `skill_test_reads_apply_caller_rights` | Signed-out, two companies' agents, viewer, member, admins, local board | Rights above, and no foreign-company data |
| `private_project_runs_stay_private_after_expiry` | Two users share the company and skill, only one can read the pinned project | Authorized user sees run snapshots. Other user gets filtered list and 404 detail before and after expiry. |
| `run_detail_only_loads_its_stored_harness` | Valid run plus other-company issue/document rows, wrong project, other skill/version IDs | Correct stored document and interaction only for a valid harness. Wrong-skill run 404, missing version 404, unavailable harness has empty collections. |
| `test_run_detail_has_cost_and_safe_agent_descriptor` | Stored cost event for harness and another-company cost, plus config snapshot containing internal fields | Correct company cost and token counts, safe descriptor only, exact shape |
| `test_run_reads_do_not_expire_or_execute` | Read twice when a harness expiry is past but the issue exists. Repeat with explicit deletion markers. | Stable snapshots and unchanged rows, no wakeup. Deletion flags distinguish `expired`, `deleted` and `missing` as specified. |
| `skill_test_reads_bad_ids_are_masked` | Malformed company, skill and run paths, and malformed `inputId` | Exact 404 messages and query 400 |

Check `cargo test -j 8 -p paperclip-server --lib routes_skill_test_reads`, then format and run clippy from the guide.

## Differences from the original

- The Rust read gate checks both skill visibility and the run's pinned harness project. It applies even to saved outputs after the harness issue is removed.
- Agent snapshots expose stable identity and model descriptors. Raw configuration and instructions references do not travel through these read views.
- The port reads version inventory from existing database metadata and returns stored documents and interactions. Rust has no `issue_attachments` or `issue_work_products` substrate in this lane, so the corresponding arrays and the derived `artifacts` array are empty.
- The Rust API masks foreign companies as 404 and emits the fixed bad-query error. List ties include the row ID for stable ordering.

Coordinator reference `server/src/routes/company-skills.ts:582,670,754,764,800`, `server/src/services/company-skills.ts:2014,2053,2119,6676,6756,6923,7104,7125`, `packages/db/src/schema/company_skills.ts:243`, `packages/shared/src/validators/company-skill.ts:531`, and `server/src/__tests__/company-skill-test-runs-service.test.ts:162,580`.

## Builder addendum (W3-34 decisions govern conflicts)

- **No `harness_project_id` column** (W3-34 Q9: no such column in
  TS). The read gate derives the project from the live harness
  issue row (`issues.project_id`), which survives every soft path
  (hide/prune/delete only stamp `hidden_at`). Missing issue ⇒
  treated as projectless.
- **Reuse W3-33 typed store reads** (`list_skill_test_inputs`,
  `list_skill_test_run_templates` already return typed rows);
  only the runs/cost/harness reads in Step 1 are new.
- **Cost scale fixed**: `skill_test_run_costs` divides
  `amount_sub_cents` by `paperclip_domain::SUB_CENTS_PER_CENT`;
  W3-34's single-run `costCents` mapping corrected to match.
- Stored-inventory `kind` fallback: entry `kind` when a string,
  else `skill` for `SKILL.md`, else `file`.
