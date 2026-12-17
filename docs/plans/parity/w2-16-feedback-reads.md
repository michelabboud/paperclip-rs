# W2-16: feedback vote and trace reads

Builder: small. Production mode. Read `docs/guides/small-model-lanes.md` first and run the steps back to back.

**Goal and size.** Three GET routes. Return a person's votes on an issue and let its board readers inspect the stored feedback trace records. No migration. Wait for W2-15 to land `feedback_votes` and `feedback_exports` with the columns below. The coordinator checks that schema before assigning this lane and receives the file list and check output at handback.

**Threat sketch.** A signed-in agent, foreign company member, or reader of a different private issue can request an issue or trace by ID. Gate reads by board access, company and issue readability, and scope votes to the signed-in author. Return only the saved, scrubbed W2-15 trace snapshot and apply the existing structured redactor at presentation.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for `ApiError`, `private, no-store` and the in-memory test setup.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add four reads in `impl Store` after `get_issue_by_ref`. |
| `crates/paperclip-server/src/routes_feedback_reads.rs` | New routes and inline tests. |
| `crates/paperclip-server/src/lib.rs` | Module, merge and three API descriptions as specified in step 2. |

## Step 1. Store reads

Use explicit projections and bound parameters. The W2-15 contract uses text IDs and timestamps, INTEGER `shared_with_labs` and `attempt_count`, and JSON text columns `payload_snapshot`, `target_summary`, `redaction_summary`.

| Add on `Store` | Behavior |
|---|---|
| `list_issue_feedback_votes(&self, company_id: Uuid, issue_id: Uuid, author_user_id: &str) -> StoreResult<Vec<Value>>` | `feedback_votes`, exact match on `company_id`, `issue_id`, `author_user_id`. Sort by `created_at DESC, id DESC`. |
| `feedback_trace_issue(&self, trace_id: Uuid) -> StoreResult<Option<(Uuid, Uuid)>>` | Select company and issue IDs from `feedback_exports` by `id`, joining `issues` by both `issue_id` and `company_id`. |
| `list_issue_feedback_traces(&self, company_id: Uuid, issue_id: Uuid, filters: &FeedbackReadFilters) -> StoreResult<Vec<Value>>` | Same company-and-issue join. Exact optional `target_type`, `vote`, `status`; inclusive `created_at` bounds; `shared_only` excludes `local_only` and includes `pending`, `sent`, `failed`. Sort by `created_at DESC, id DESC`. |
| `get_issue_feedback_trace(&self, company_id: Uuid, issue_id: Uuid, trace_id: Uuid, include_payload: bool) -> StoreResult<Option<Value>>` | Same join; match all three IDs. |

Add `pub struct FeedbackReadFilters` by `NewIssue`, with public `target_type`, `vote`, `status`, `from`, `to` of type `Option<String>` and `shared_only`, `include_payload` of type `bool`. Normalize `from` and `to` in the store via existing `fmt_time` on parsed times. Bind optional predicates, for example `(? IS NULL OR fe.status = ?)` with a bound value at each `?` and `CAST(? AS TEXT)` on the null test where needed. For payload use `CASE WHEN ? = 1 THEN fe.payload_snapshot ELSE NULL END AS payload_snapshot`.

**Vote JSON.** Select and map `id`, `companyId`, `issueId`, `targetType`, `targetId`, `authorUserId`, `vote`, `reason`, `sharedWithLabs`, `sharedAt`, `consentVersion`, `redactionSummary`, `createdAt`, `updatedAt` from the correspondingly named snake_case columns. `sharedWithLabs` is a boolean. `reason`, `sharedAt`, `consentVersion` and `redactionSummary` are nullable.

**Trace JSON.** Select and map `id`, `companyId`, `feedbackVoteId`, `issueId`, `projectId`, `issueIdentifier`, `issueTitle`, `authorUserId`, `targetType`, `targetId`, `vote`, `status`, `destination`, `exportId`, `consentVersion`, `schemaVersion`, `bundleVersion`, `payloadVersion`, `payloadDigest`, `payloadSnapshot`, `targetSummary`, `redactionSummary`, `attemptCount`, `lastAttemptedAt`, `exportedAt`, `failureReason`, `createdAt`, `updatedAt`. Read `issueIdentifier` and `issueTitle` from `issues.identifier` and `issues.title`. `attemptCount` is an integer. `projectId`, `destination`, `exportId`, `consentVersion`, `payloadDigest`, `payloadSnapshot`, `redactionSummary`, `lastAttemptedAt`, `exportedAt`, `failureReason` are nullable. JSON object fields that are absent, malformed or not objects become null. For `targetSummary` use this fallback and fill missing keys with their fallback values even when the stored object is valid:

```json
{"label":"<targetType>","excerpt":null,"authorAgentId":null,"authorUserId":null,"createdAt":null,"documentKey":null,"documentTitle":null,"revisionNumber":null}
```

Apply `paperclip_domain::redaction::redact_value` to JSON objects and `redact_text` to vote `reason` and trace `failureReason`. A response that omits the snapshot still has `"payloadSnapshot":null`.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 2. Routes and rights

| Route | 200 answer |
|---|---|
| `GET /api/issues/{id}/feedback-votes` | Array of votes for `routes_issues::board_user_id(&actor)`. Empty is `[]`. |
| `GET /api/issues/{id}/feedback-traces` | Array of traces on this issue. Empty is `[]`. `includePayload` defaults to false. |
| `GET /api/feedback-traces/{traceId}` | One trace. `includePayload` defaults to true. |

Require `actor.require_board()` first. Parse `{id}` and `{traceId}` as UUIDs. For an issue address use `Store::get_issue`; for a trace address resolve company and issue with `feedback_trace_issue`. Check `actor.can_access_company(company_id)` and call `Store::readable_tree_issues(company_id, &tree_actor, &BTreeSet::from([issue_id]))` with `routes_tree_control::tree_board_actor(&actor)`. Treat the local implicit board as an instance admin for this check, following `routes_environments::is_full_reader` by matching `BoardSource::LocalImplicit`. Check access before reading any payload or testing query values. Add `Cache-Control: private, no-store` to successes.

| Caller | Issue lists | Trace detail |
|---|---|---|
| Nobody signed in | 401 `authentication required` | same |
| Agent of this company | 403 `board access required` | same |
| Agent of another company | 403 `board access required` before lookup | same |
| Viewer of this company | 200 for a readable issue | 200 for a readable issue |
| Member of this company | 200 for a readable issue | same |
| Administrator | 200 for a readable issue, instance-admin bypass as in the tree check | same |
| Local board | 200 | 200 |
| Board without company or issue access | 404 `Issue not found` | 404 `Feedback trace not found` |

Malformed and missing path IDs use the same 404 text as inaccessible rows. Real store failures become 500 `internal server error`. Errors use `{"error":"…"}`.

For the issue trace list, accept `targetType` (`issue_comment`, `issue_document_revision`), `vote` (`up`, `down`), `status` (`local_only`, `pending`, `sent`, `failed`), `from`, `to`, `sharedOnly`, `includePayload`. Ignore unknown keys. Empty enum or date values are absent. Other invalid enum values return 400 `Invalid <field> query value`. Accept a calendar date at UTC midnight or an RFC 3339 timestamp with offset. Invalid dates and reversed ranges return 400 `Invalid from query value`, `Invalid to query value`, or `from must not be after to`. `true` and `1` mean true. All other supplied boolean values mean false. Use the same rule for the detail route's only recognized key, `includePayload`. Parse the query with `Query<HashMap<String, String>>` and map its decoding rejection to 400 `Invalid feedback query`.

In `src/lib.rs` add `pub mod routes_feedback_reads;` by `routes_issues`, `.merge(routes_feedback_reads::routes())` after `routes_issues::routes()`, and three `&["get"]` entries after the issue cost-summary description. Use the registered `/api` paths in the table.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use `Store::connect_memory`, the real routes, and the pattern file's board fixtures. Seed through explicit SQL on the migrated tables. Use valid issue rows and two company memberships. For a private issue use the existing `issues.visibility` and distinct creator and reader IDs.

| Test | Input | Expected |
|---|---|---|
| `feedback_votes_are_author_scoped` | Two people vote on the same issue, same target; include a vote elsewhere | Each person sees only their vote; a third sees `[]`; local board sees its own `local-board` vote. |
| `trace_lists_filter_and_default_to_metadata` | Rows across target, vote, status, issue and date boundaries | Only matching rows; include exactly the endpoints of the interval; `sharedOnly=1` omits `local_only`; snapshot null by default and redacted when requested. |
| `trace_detail_returns_snapshot_by_default` | Same-company second board member on a readable issue; omit toggle, then send `0` | 200 with redacted object, then 200 with null; separate vote list stays author-only. |
| `feedback_reads_require_board_and_issue_access` | Anonymous, own agent, foreign agent, foreign board, private issue reader lacking access and in-company viewer | 401, 403, 403, 404, 404 and 200 respectively on all three reads. |
| `feedback_rejects_bad_filters_and_ids` | Invalid enum/date, reversed interval, malformed/unknown IDs | Exact 400 and 404 texts; bad booleans are false. |
| `feedback_reads_repeat_without_side_effects` | Repeat all three GETs on unchanged rows | Same JSON and `private, no-store`; vote/export counts and timestamps unchanged. |

Check: `cargo test -j 8 -p paperclip-server --lib routes_feedback_reads`, then format and clippy from the guide.

## Differences from the original

- Company and issue gates return the port's 404 for inaccessible resources, including direct trace detail for private issues. The extra issue check prevents disclosure by trace ID.
- Date grammar is explicit so both SQL backends compare the same UTC values. UUID and query errors use the port's JSON error shape. Equal timestamps use ID tie-breaks for stable reads.
- A second structured redaction pass covers legacy stored credential-shaped values. W2-15 owns collection and scrubbing of the stored snapshot.

Coordinator sources: wave split W2-16; route-gap section 2, `routes/issues.ts` lines 20248, 20271 and 20317; original `services/feedback.ts`, `packages/shared/src/validators/feedback.ts`, `packages/db/src/schema/feedback_votes.ts`, `feedback_exports.ts`, and `server/src/__tests__/issue-feedback-routes.test.ts`.
