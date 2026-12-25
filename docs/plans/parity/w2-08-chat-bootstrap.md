# W2-08: task chat bootstrap

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 2 GET routes, 0 tables, 1 new file.
Production mode. One response combines task text, documents, deliverables, comments and runtime data. Authorize the task before reading any section, carry the same company and issue scope into each query, preserve the existing trust masking, and always prevent caching.

**Goal.** Open task chat with one request. The single and batch routes return the same item for the same normalized reference.

**Dependencies.** W2-05 supplies the authorized stored work-product list. W2-07 is the dependency for real attachments and is a strong-builder disk lane. **Until W2-07 exists, every successful item contains exactly `"attachments": []`.** This includes single and batch responses, even when a work product contains attachment-looking metadata. The key is always present. Resume attachment integration when W2-07's read interface is available. The early route uses no attachment queries or filesystem access.

**Copy from** `crates/paperclip-server/src/routes_issues.rs` for helper extraction, tests, the error type and the existing recent read projections.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_chat_bootstrap.rs` | New routes, ref/query parser, projections and tests. |
| `crates/paperclip-server/src/routes_issues.rs` | Extract read helpers from `recent_comments` and `issue_activity`, preserving their existing responses. |
| `crates/paperclip-server/src/routes_mcp4.rs` | Extract the document list helper. Use the interaction helper from W2-04 when present; implement that same extraction here if the coordinator lands W2-08 first. |
| `crates/paperclip-db/src/lib.rs` | Add the read-only run-presence method in the `impl Store` with `runs_for_issue`. |
| `crates/paperclip-server/src/lib.rs` | Add `pub mod routes_chat_bootstrap;` after `routes_issues`, merge after `routes_issues::routes()` in `app` and add two GET entries to `ROUTE_CATALOG` after the issue recent-comments entry. |

Keep edits to shared helpers in one lane at a time. The coordinator integrates accepted prerequisites and starts the next authorized step once its inputs are available.

## Step 1 — reuse read projections

| Signature to expose or add | Behavior |
|---|---|
| `pub(crate) async fn read_issue_recent_comments(state: &AppState, issue: &Issue, exposure: Exposure) -> Result<Value, ApiError>` in `routes_issues.rs` | Extract the two existing branches after the participant and exposure checks. Existing `recent_comments` still performs those checks and wraps this value unchanged. For a conversation read newest 21 live comments, return 20 newest-first. For a task take the earliest human comment when description is blank, latest human comment, then newest four of the latest seven comments. Dedupe in that order. Keep the existing cursor/has-more calculation and comment masking. |
| `pub(crate) async fn read_issue_comment_input_facts(state: &AppState, issue: &Issue, ids: &[Uuid]) -> Result<Vec<Value>, ApiError>` in `routes_issues.rs` | Move the existing `issue_activity` comment-inputs selection into this helper. Call `input_facts_for_issue` for nonempty IDs. Keep the earliest activity per `(commentId,action)` for `issue.queued_comment_steered` and `issue.comment_added`, skipping duplicate flags. Sort by commentId, action, createdAt, id, all ascending. Empty IDs return `[]`. Existing activity route keeps its current validation and error surface. |
| `pub(crate) async fn read_issue_recent_activity(state: &AppState, actor: &Actor, issue: &Issue, limit: i64) -> Result<Vec<Value>, ApiError>` in `routes_issues.rs` | Extract the final branch of `issue_activity`: `list_issue_activity`, tree-reference filtering and `p13_with_actor_names`. Existing route still passes 50 for recent and 1000 for default. |
| `pub(crate) async fn read_issue_documents(state: &AppState, issue: &Issue, exposure: Exposure, include_system: bool) -> Result<Vec<Value>, ApiError>` in `routes_mcp4.rs` | Extract the scoped `DOCUMENT_SELECT`, ordering and trust redaction from `list_documents` after its authorization. Existing handler uses the helper unchanged. Bootstrap calls with `include_system = false`, so `continuation-summary` and `pipeline-case-body` stay excluded. |
| `pub(crate) async fn read_issue_interactions(state: &AppState, issue: &Issue) -> Result<Vec<Value>, ApiError>` in `routes_mcp4.rs` | W2-04 helper. If absent, extract `list_interactions` after the issue load using the same `INTERACTION_SELECT`, company/issue binds, createdAt/id ascending and `to_value(issue.status.is_terminal())`. The existing route keeps its checks and response. |
| `list_issue_live_runs(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<Vec<Value>>` on `Store` | New. Select `r.id,r.issue_id,r.agent_id,a.name AS agent_name,a.adapter_type,r.status,r.invocation_source,r.trigger_detail,r.wakeup_request_id,r.started_at,r.finished_at,r.created_at` from `heartbeat_runs` joined to `agents` by agent ID and company. Bind company and issue, filter queued/running, order `r.created_at DESC, r.id DESC`. Map to the live DTO below. |

Read recent runs with existing `runs_for_issue(company_id, issue.id, 2, &[])`. That function includes run references from issue activity. For bootstrap, filter out any returned run whose non-null issue ID differs from the requested issue, and any unattributed run whose issue ID is null. If filtering discarded a row, rerun with limit 200, filter and take the first two. No liveness backfill. Normalize any DB/parse error outside authorization to 500 `internal server error` through `ApiError`.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 2 — routes and rights

| Route | Success |
|---|---|
| `GET /api/companies/{cid}/issues/chat-bootstrap?ids=…` | 200 `{"items":[<item>, …]}`. Omit missing, foreign or unreadable refs. Empty visible set returns `{"items":[]}`. |
| `GET /api/issues/{ref}/chat-bootstrap` | 200 one item. Ignore query parameters. Invalid, missing, foreign and unreadable refs are all 404 `Issue not found`. |

Batch checks sign-in and company before query parsing. Require a UUID, company access via `can_access_company` and a company row from `get_company`. Return 404 `resource not found` if any company check fails. Use `Actor` for authentication. Current Rust auth supports sessions, board keys, agent API keys and verified run JWTs. It has no task bridge actor. An unsupported opaque bearer gets the extractor's 401 `invalid key`. An invalid JWT gets 401 `invalid run token` from the existing extractor. The upstream batch rule for a recognized task bridge actor is 403 `Task bridge keys cannot use company-wide issue list APIs`. Leave that behavior for the lane that introduces that actor.

Batch accepts exactly one query key `ids` and exactly one value. Take `OriginalUri(uri)` and after the company gate call `Query::<BootstrapQuery>::try_from_uri(&uri)`. Add `BootstrapQuery` with required `ids: String` and derive `Deserialize` with `deny_unknown_fields`. Serde rejects unknown or repeated keys. Split on commas, trim and drop blank parts, normalize each and drop repeated normalized refs keeping first. After dedupe require 1–10. A bad parameter or invalid member is 400 `ids must be the only query parameter and contain one to ten comma-separated task UUIDs or identifiers`. Normalization accepts the hyphenated 8-4-4-4-12 hexadecimal UUID form and outputs lowercase. Else uppercase ASCII and require one ASCII letter followed by zero or more ASCII letters/digits, a dash, then one or more ASCII digits. Single follows the same normalization and returns a literal normalized ref. Unauthorized single access is 401 before validating the ref.

Resolve via `get_issue_by_ref`. For batch retain only rows from the requested company before any further query. Apply `work_product_read_exposure` from W2-05 for both routes, so task and project visibility, private conversation ownership and trust follow one rule. A resource or trust denial omits that batch item and maps to the single route's 404. Store and internal faults propagate. Authorize once per UUID within the request. Build one payload per UUID and return it under each requested alias, in normalized request order. At most two task readers may be in flight, including in the resolution stage. A sequential implementation satisfies this bound.

| Caller | Batch | Single |
|---|---|---|
| Nobody signed in | 401 `authentication required` | Same |
| Agent of this company | Readable tasks and permitted chats, with trust masking | Readable task only |
| Agent of another company | 404 for company outside their access | 404 |
| Viewer | Readable tasks including own chat | Readable task only |
| Member | Readable tasks including own chat | Readable task only |
| Administrator | Readable tasks within key scope; own chats only | Readable task only |
| Local board | Readable tasks; chats owned by `local-board` | Readable task only |

Successful responses set `Cache-Control: private, no-store`. No ETag, no conditional 304, and no writes, event publication, liveness backfill or activity on success or failure.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 3 — item payload

Add `async fn read_chat_bootstrap_item(state: &AppState, actor: &Actor, issue: &Issue, exposure: Exposure, reference: &str) -> Result<Value, ApiError>` in the new module. Return all of the following keys. Nullable scalars and objects stay explicit null; empty collections are arrays. Fetch sections only for an authorized issue.

| Key | Exact value |
|---|---|
| `ref` | Normalized reference supplied by the caller. |
| `issue` | Serialize the Rust issue fields `id, companyId, projectId, goalId, parentId, title, description, status, priority, assigneeAgentId, assigneeUserId, checkoutRunId, executionRunId, identifier, issueNumber, startedAt, completedAt, cancelledAt, sourceTrust, conversationAgentId, conversationUserId, conversationState, conversationBoundaryCommentId, conversationSessionGeneration, createdAt, updatedAt`. Restore any omitted optional field as null. Add `planDocument, documentSummaries, legacyPlanDocument, workProducts, channelPath` as below. Claim hashes, tokens and raw execution config are outside the DTO. |
| `recentComments` | `{comments:[…],latestCommentId,oldestCommentId,hasMore}` from step 1. Chat returns its oldest included comment's ID or null. For an ordinary task set `oldestCommentId:null`. Comment fields are `id, companyId, issueId, authorAgentId, authorUserId, body, sourceTrust, authorType, createdByRunId, conversationSessionGeneration, onBehalfOfUserId, createdAt` plus `presentation:null, metadata:null` when the reused reader has no value. |
| `commentInputFacts` | Array from `read_issue_comment_input_facts` with sorted distinct IDs from returned recent comments; row keys below. |
| `recentActivity` | Latest 50 issue events from `read_issue_recent_activity`; row keys below. |
| `recentRuns` | Up to two scoped run summaries `{id,agentId,status,invocationSource,issueId,createdAt,startedAt,finishedAt,error}`. |
| `interactions` | Array of the MCP4 public interaction JSON below, in helper order with the exposure rule below. |
| `attachments` | Exactly `[]` on every successful item before W2-07. After integration, use the authorized list metadata described below. |
| `liveRuns` | Array of the live DTO below, same company and issue, queued/running only. |
| `activeRun` | One live DTO or null. Prefer the row with `id == issue.executionRunId`. Otherwise, only on an `in_progress` issue with an agent assignee, take that agent's newest row from the scoped live array. |

For `issue`, obtain document rows from `read_issue_documents`. `planDocument` is the full document DTO for key `plan`, or null. `documentSummaries` is the same ordered array with `body:null` on each row. Document DTO keys are `id, companyId, issueId, key, title, format, body, latestRevisionId, latestRevisionNumber, createdByAgentId, createdByUserId, updatedByAgentId, updatedByUserId, lockedAt, lockedByAgentId, lockedByUserId, sourceTrust, createdAt, updatedAt`. When there is no plan document and the visible issue description contains the first case-insensitive nonempty `<plan>…</plan>` pair, `legacyPlanDocument` is `{"key":"plan","body":<trimmed inner text>,"source":"issue_description"}`; otherwise null. `workProducts` is W2-05 `read_work_products`, stored-only with runtime reconciliation, including explicit nulls. `channelPath:null` until a task channel path can be resolved with the caller's visibility. External chat binding URLs are a different resource.

Activity and fact rows have `id, companyId, actorType, actorId, actorName, action, entityType, entityId, agentId, runId, details, createdAt`. Facts supply the scoped company ID and `actorName:null` when the reused facts reader lacks it. Use `paperclip_domain::redaction::redact_value` on activity, facts and run values. For a reader with `Exposure::Redact`, null the two activity sections' row `details` and every recent run's `error`; keep the scoped row identities. If the issue itself is quarantined, also null its title and description and never derive a legacy plan from it. Comments and documents keep the existing trust-restricted placeholders. Products keep W2-05's masking.

Interactions use `id, companyId, issueId, kind, status, continuationPolicy, resolverPolicy, requestedResolverPolicy, effectiveResolverPolicy, resolverPolicyProvenance, effectiveResolverPolicySource, idempotencyKey, originCommentIds, sourceCommentId, sourceRunId, title, summary, createdByAgentId, addresseeAgentId, addresseeUserId, createdByUserId, resolvedByAgentId, resolvedByRunId, resolvedByUserId, payload, result, resolvedAt, dismissedAt, dismissedByUserId, createdAt, updatedAt`. Use the issue access decision for the full interaction list, including address fields. Apply credential redaction, and return `interactions:[]` for `Exposure::Redact` because interaction payloads carry no reliable source-trust stamp.

Live DTO is `{id,issueId,agentId,agentName,adapterType,status,invocationSource,triggerDetail,wakeupRequestId,startedAt,finishedAt,createdAt,runtimeMode,agentAppearance,avatarUrl,logBytes,livenessState,livenessReason,continuationAttempt,lastUsefulActionAt,nextAction,lastOutputAt,lastOutputSeq,lastOutputStream,lastOutputBytes,processStartedAt,queuedCommentSourceWakeIds,contextCommentId,contextWakeCommentId,execution,outputSilence}`. Use selected scoped columns through createdAt, with absent values null. All fields after createdAt are null in this slice (`agentAppearance` and `avatarUrl` came with P31). For redacted exposure also set triggerDetail and wakeupRequestId to null. Never copy context snapshot, run logs or result JSON to fill these fields.

Add `async fn read_bootstrap_attachments(state: &AppState, actor: &Actor, issue: &Issue, exposure: Exposure) -> Result<Vec<Value>, ApiError>` at the W2-07 integration step. Before W2-07 use the literal empty array directly in the item. After W2-07 use the same already-authorized issue-scoped projection as its GET attachments handler. Only expose rows allowed by its guard and current trust. If no trustworthy attribution can be established for a redacted reader, return `[]`. Keep the existing list order and exact casing. The attachment DTO keys are `id, companyId, issueId, issueCommentId, originatingRunId, assetId, provider, objectKey, contentType, byteSize, sha256, originalFilename, createdByAgentId, createdByUserId, createdAt, updatedAt, contentPath, openPath, downloadPath`. Do not put an internal object location into bootstrap; set `objectKey:null`. The three paths come from W2-07's public list, where contentPath/openPath are `/api/attachments/<id>/content` and downloadPath adds `?download=1`. Missing optional values stay null. Files are served only through W2-07's content route.

## Step 4 — tests

In `routes_chat_bootstrap.rs`, seed state as in the pattern file. Use direct handler calls to cover alternate board roles and the real application router to verify the routes, cache headers and authentication.

| Test | Input | Expected |
|---|---|---|
| `batch_normalizes_order_and_aliases` | Mixed case, blank entries, repeated refs, UUID + identifier alias, ten unique refs | Normalized stable order, aliases have identical bodies apart from ref, one projection per UUID. |
| `bootstrap_query_rejects_invalid_input` | Absent/empty ids, 11 unique, duplicate key, extra key, malformed ref, invalid single ref | Exact batch 400 and single 404. |
| `bootstrap_respects_company_roles_and_private_chat_owner` | Anonymous, same/foreign company agents, viewer, member, admin and local board; someone else's chat | Exact rights matrix. No item for hidden refs, no oracle on single. |
| `bootstrap_auth_rejects_unrecognized_bearer` | Unsupported opaque bearer token on both URLs | 401 `invalid key`, no company listing. |
| `bootstrap_matches_existing_recent_projections` | Ordinary task, chat with 21 comments, input fact duplicate, 51 activity events, three completed runs, docs and work products | Exact item keys, 20 chat comments and hasMore, ordinary oldest null, 50 events, two scoped runs, docs and products. |
| `bootstrap_live_presence_ignores_foreign_or_old_runs` | In-progress assignee, run on other issue, stale execution pointer, queued then running current rows | Scoped live list and correct active fallback, null when absent. |
| `bootstrap_preserves_reader_trust_boundaries` | Quarantined output, foreign activity reference, unstamped interaction payload | No forbidden payload, run logs or foreign reference. |
| `bootstrap_emits_empty_attachments_before_w2_07` | Persist a work product with attachment-looking metadata; call single and batch twice | Exact `"attachments":[]` in every item, no synthetic attachment, stable results and no writes. |
| `bootstrap_attachment_list_matches_w2_07` | After W2-07, same-task and foreign-task attachments; fake in-memory reader | Same allowed metadata, safe paths, null objectKey, no byte or disk access from bootstrap. |
| `bootstrap_no_store_never_returns_304` | Repeat both routes with `If-None-Match` | 200, private/no-store, no ETag and no change to activities, interactions, runs or read state. |

Check with `cargo test -j 8 -p paperclip-server --lib routes_chat_bootstrap`, then format and clippy from the guide.

## Differences from the original

- Missing or unreadable single issues are indistinguishable, and unrecognized task bridge credentials use the current extractor. The original supports an explicit recognized task bridge actor and rejects it on batch.
- The task base and run projections use the bounded Rust DTOs; unsupported runtime extras and channel paths are null. Recent runs require a direct same-task binding because activity alone is insufficient proof for this combined response.
- The comment-input facts use Rust's existing bounded activity scan. Document summaries and ordinary-task oldestCommentId emit explicit nulls. Antigravity markers and provider liveness enrichment need data Rust does not record here.
- Until W2-07, attachments is always an empty array. Once integrated, return authorized metadata with objectKey null to keep internal storage locations behind the attachment service.
- Interactions and activity follow the same trust boundary as documents and work products. Unstamped interaction payloads are unavailable to redacted readers.

Coordinator sources: TypeScript `server/src/routes/issues.ts:8731–8840,18397`, `services/issue-chat-bootstrap.ts`, `services/issue-run-presence.ts`, `services/documents.ts`, shared validator `validators/issue.ts:134`, and `issue-chat-bootstrap-routes` and validator tests.
