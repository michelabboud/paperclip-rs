# W2-03 · Personal inbox snapshot

Dev mode: production.
Builder: strong — the port needs a locked run projection and privacy checks for run-linked tasks.
For the builder, read `docs/guides/small-model-lanes.md` first. Size is 2 GET routes, 0 tables, 1 new file.
This lane has no prerequisite. The coordinator accepts the evidence and starts the next authorized task at close-out.

**Threat sketch.** A caller may guess company prefixes, request another person's inbox or use context rows to learn
about a private task. Use the authenticated board actor, hide inaccessible companies, authorize each task edge, and
project run state with an allowlist. This route reads the database and never writes, reads files or calls a provider.

**Goal.** Deliver the current board user's first Mine page, parent captions and latest failure context in one response.
Both the company-ID and company-prefix address return the same snapshot for the same viewer.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for handlers, errors, authentication and tests.

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_inbox_mine.rs` | New handlers, narrow store reads, snapshot assembly and inline tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and two catalog entries in step 5 |

## Step 1 · Board identity and company lookup

Use `State<AppState>`, `Actor`, `Path<String>` and `RawQuery`. Both paths call `actor.require_board()` first.
Require a nonnil board user ID unless the source is `BoardSource::LocalImplicit`. Use
`crate::routes_issues::board_user_id` only after this check. The local board ID is `local-board`. A nil non-local
board ID is 401 `A signed-in board user is required`.

For the ID address parse a UUID and call `actor.require_company(cid)` before checking the query, then check the
company exists with `Store::get_company`. For the prefix address check the query first, then trim the decoded
prefix and fold ASCII to uppercase. Reject empty or more than 32 UTF-16 units with 404 `Company not found`.
Call the new lookup below. `UPPER(issue_prefix)` covers existing mixed-case Rust prefixes, which
`routes_core::create_company` stores as supplied. Use `ORDER BY id LIMIT 2`; zero rows or case-fold collision
means no match. On the single result, gate with `actor.can_access_company(cid)`; no match or denied snapshot
returns 404 `Company not found`. Use the same company snapshot function for both addresses.
Any nonempty raw query is 400 `The Mine snapshot does not accept query parameters`, including `userId`, `limit`
and `view`. A bare trailing `?` is allowed. There is no request identity override.

| Caller | Both GETs |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 403 `board access required` |
| Agent of another company | 403 `board access required`, without company lookup |
| Viewer | 200 for own inbox in accessible company |
| Member | Same as viewer |
| Administrator | Same as member; instance admins have tree read access but keep their own inbox state |
| Local board | 200 for the `local-board` inbox |

Invalid, absent or inaccessible ID gives 404 `resource not found`. Prefix uses the uniform text above.
Authentication extractor errors keep their existing response. Main read errors give 500 `internal server error`.
Optional source errors are specified in step 4. All error responses use the `ApiError` JSON convention.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 2 · Store readers and personal issue selection

Use these new private functions in the route module. Bind all parameters, including limits and cursors, through
`sqlx` with `?`. Use `Store::pool()`, explicit columns and `sqlx::Row::try_get`. Read types and existing helpers in
`crates/paperclip-db/src/lib.rs`, `crates/paperclip-db/src/tree_control.rs`, `crates/paperclip-domain/src/lib.rs`,
`crates/paperclip-server/src/routes_issues.rs` and `crates/paperclip-server/src/routes_tree_control.rs`.
Local `MineIssue`, `MineFacts` and `MineRun` contain the selected columns and computed facts listed here.

```rust
async fn company_id_by_prefix(store: &Store, prefix: &str) -> StoreResult<Option<Uuid>>;
async fn read_mine_candidates(store: &Store, cid: Uuid, uid: &str, after_id: Option<Uuid>)
    -> StoreResult<Vec<MineIssue>>;
async fn read_mine_context(store: &Store, cid: Uuid, issue_ids: &[Uuid])
    -> StoreResult<Vec<MineIssue>>;
async fn read_mine_facts(store: &Store, cid: Uuid, uid: &str, issue_ids: &[Uuid])
    -> StoreResult<BTreeMap<Uuid, MineFacts>>;
async fn readable_mine_ids(state: &AppState, actor: &Actor, cid: Uuid, rows: &[MineIssue])
    -> Result<BTreeSet<Uuid>, ApiError>;
async fn read_mine_failure_runs(store: &Store, cid: Uuid) -> StoreResult<Vec<MineRun>>;
```

- Prefix lookup is `SELECT id FROM companies WHERE UPPER(issue_prefix) = ? ORDER BY id LIMIT 2`. Match across the
  whole company registry before access check and return no company on a collision regardless of caller.
- Both issue readers select `id,company_id,project_id,project_workspace_id,goal_id,parent_id,visibility,scope,title,
  description,status,work_mode,priority,assignee_agent_id,assignee_user_id,checkout_run_id,execution_run_id,
  execution_locked_at,created_by_agent_id,created_by_user_id,issue_number,identifier,origin_kind,origin_id,
  origin_run_id,billing_code,execution_workspace_id,started_at,completed_at,cancelled_at,created_at,updated_at,
  conversation_agent_id,conversation_user_id,responsible_user_id` from same-company `issues` with `hidden_at IS NULL`.
  Context uses requested IDs in groups of at most 100 and sorts by ID. Candidate reads use a 200-row keyset on ID.
  Include `backlog,todo,in_progress,in_review,blocked,done`, including routine executions, and exclude standing chat
  (`scope='chat'` or nonnull `conversation_agent_id`) and plugin operations (origin `plugin:*:operation`,
  `plugin:*:operation:*` or `plugin:paperclipai.content-machine:` with suffix `case`, `evaluation` or `source-sync`).
  For channel tasks require user assignment or a pending request for the viewer.
- Preselect candidate IDs with a union of same-company user creator/assignee matches, user-authored comments,
  own issue activity and pending requests to that user. These are a superset; apply the exact participation rules
  below after fetching facts. Context reads use neither participation nor archive filters.
- Call `tree_board_actor` and `Store::readable_tree_issues` with the actual board actor and the existing same-company
  IDs. For any personal conversation in context require that its `conversation_user_id` equals the board user.
  In every issue read require the board user to match the owner of dashboard-origin tasks, including for admins.
  For `responsibility_dashboard` the owner is `origin_id`; for `responsibility_bar,responsibility_status_update,
  automation_conversation,onboarding_chat` it is `responsible_user_id`.
  Hide unreadable pointers: resolve parent IDs through the context reader before returning them and null the
  pointer when its target is unreadable, hidden, foreign or missing. A failed optional parent read also clears
  any unresolved pointer. Use only existing rows in the tree check even for instance admins.
- Use 0040 tables `issue_read_states` and `issue_inbox_archives` by `company_id,issue_id,user_id`. Use
  `issue_comments` by company/issue, `issue_thread_interactions` (0011) and `activity_log` by company and IDs.
  Read comment `id,issue_id,author_user_id,author_agent_id,author_type,created_by_run_id,metadata,body,deleted_at,created_at`;
  exclude same-company inbound comments from direct human comments by joining `chat_message_links.comment_id` to
  `chat_conversations` on company, endpoint and conversation ID and checking the same issue. Read interaction
  `issue_id,kind,status,addressee_user_id,addressee_agent_id,created_by_user_id,effective_resolver_policy,created_at`.
  Activity reads select `entity_id,actor_id,actor_type,action,details,created_at`; use same-company receipts for
  the viewer even when the entity type is approval. Scan company receipt rows by ID in batches, parse the two
  receipt fields before indexing by permitted issue ID, and retain only the latest matching timestamp per issue.
  Parse JSON text with `serde_json` in Rust. Fold per-issue facts
  in batches and release row buffers per batch. A malformed optional metadata/details value supplies no positive
  evidence for a personal rule.

### Personal facts

- A person participates through creation (their `created_by_user_id`, no agent creator, origin `manual` or
  `onboarding_first_task`), assignment, a direct human comment, a pending addressed request or an own activity
  from the allowlist below. A read receipt, archive, manufactured recovery cleanup or automatic routine touch
  alone never establishes participation.
- Direct human comment means undeleted, viewer's `author_user_id`, null agent and run IDs, null or `user`
  author type, no nonempty `metadata.sourceChannel`, no inbound chat link, and no metadata section whose title
  ends in ` sender` with a `key_value` row labelled `Provider ID`.
- Pending request means nonterminal task, status `pending`, viewer as `addressee_user_id` and no agent addressee.
  Exclude `not_creator` if the creator is that user, and exclude optional interaction kinds `suggest_routine`,
  `propose_responsibility_bar`, `propose_automation`, `propose_dashboard_changes`.
- Own activity must have `entity_type='issue'`, `actor_type='user'` and exact viewer `actor_id`. Allow these names
  (each starts with `issue.`): `accepted_plan_decomposition_updated,admin_force_release,approval_linked,approval_unlinked,
  approvers_updated,assigned,attachment_added,attachment_removed,blockers.updated,blockers_updated,checked_out,checkout,
  child_created,comment_cancelled,document_annotation_comment_added,document_annotation_comment_reaction_added,
  document_annotation_comment_reaction_removed,document_annotation_remapped,document_annotation_thread_created,
  document_annotation_thread_resolved,document_deleted,document_locked,document_restored,document_unlocked,document_updated,
  document_upserted,feedback_vote_saved,inbox_touched,low_trust_output_promoted,monitor_cleared,monitor_scheduled,
  recovery_action_resolved,relations.updated,released,reviewers_updated,scheduled_retry_retry_now,successful_run_handoff_resolved,
  task_watchdog_fingerprint_reviewed,thread_interaction_accepted,thread_interaction_answered,thread_interaction_cancelled,
  thread_interaction_created,thread_interaction_item_verdicts_submitted,thread_interaction_withdrawn,tree_cancel_status_updated,
  tree_hold_created,tree_hold_released,tree_restore_status_updated,updated,watchdog_created,watchdog_removed,
  work_product_created,work_product_deleted,work_product_updated`.
  Exclude `details.source='needs_you_responsibility_repair'`, `inbox_touched` with `details.source='manual_routine_run'`
  and `recovery_action_resolved` with source `source_revalidation` and trigger `read_projection`.
- Archive hides only for this user, until a newer task interaction of kind `suggest_tasks`, `ask_user_questions`
  or `request_confirmation`, a pending addressed request, a human comment from another user, a non-deleted
  comment containing the exact `](user://<viewer-id>)` mention, or `issue.updated` logging a status change into
  `in_review`, `blocked` or `done`. For the human comment require another user author and null agent, and exclude
  run-authored/inbound chat comments. Compare status with `details._previous.status`; for done, require null
  completion or `completed_at > archived_at`. Do not remove the archive row on read. Equal timestamps do not reactivate.
- `myLastTouchAt` is max(own direct comment, read, creation time when the viewer created or is assigned).
  `lastExternalCommentAt` is max undeleted comment time whose user author is null or different.
  Unread requires participation and a newer external comment than last touch, or a newer eligible pending request
  or withdrawal receipt than max(own direct comment, read). Receipt must have `details.handledForUserId` matching
  viewer and `details.receipt` with `outcome="withdrawn"` and the same `issueId`. A missing comparison time is
  earlier than any known event. Use parsed times for maxima and comparisons.
- Compute `lastActivityAt` as the maximum of issue `updated_at`, all comment creation times, and last issue audit
  time excluding read/archive actions and the automatic recovery cleanup above. Sort primary tasks by that time
  DESC, issue updated DESC, ID DESC. After visibility, participation and archive filtering keep at most 100
  with a bounded sorted buffer across batches. Primary rows have `isArchivedForMe=false`; the archive facts
  of context-only rows are null. Compute primary live descendant counts across readable nonterminal children
  and deeper descendants, deduplicated by ID and cycle-safe. A live descendant has a queued/running native run;
  running descendants count only running native runs. Walk readable branches in batches with a visited set.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 3 · Failure rows and context

Use one company-scoped read for the newest 200 `heartbeat_runs`, ordered `created_at DESC,id DESC`. First
rank within those 200 per agent using `ROW_NUMBER() OVER (PARTITION BY agent_id ORDER BY created_at DESC,id DESC)`,
then take rank 1 with `status IN ('failed','timed_out')`. A later success or running row suppresses that agent's
failure. Join agents on company and agent ID. Select explicit run columns `id,company_id,agent_id,scope_kind,issue_id,
invocation_source,status,responsible_user_id,started_at,finished_at,created_at,updated_at,error,error_code,exit_code,
signal,context_snapshot,usage_json,result_json` plus `agents.name,agents.adapter_type`. Preserve run order.
Never output raw snapshot, result JSON, token columns, logs, process/session data or config.

Authorize linkage before rendering any run. Read issue refs from native `issue_id`, then JSON snapshot `issueId`
or `taskId`. Require each present ref to be a UUID and agree when multiple are present. A run with a ref is
readable only when the linked issue is same-company, exists and passes `readable_mine_ids`; an issue-scoped run
without a valid link is locked. A company-scoped run with no reference may use the public company projection.
Treat malformed nonnull snapshot as locked. If the batched privacy check fails, fail the optional run source as a
whole. Reuse `paperclip_domain::redaction::redact_text` for projected error text, agent name and error code. Reuse the
tree reader for all parent, run and failure-context IDs. The run privacy lock is independent of the user's archive.

Every run has keys `id,companyId,agentId,agentName,adapterType,invocationSource,status,startedAt,finishedAt,createdAt,
updatedAt,durationMs,costUsd,usageJson,redacted,scopeKind,issueId,contextSnapshot,responsibleUserId,error,errorCode,
exitCode,signal`. Use the redacted run's identity, timing, status and numeric budget fields only: set
`redacted=true` and null the fields from `scopeKind` through `signal`. Duration is nonnegative milliseconds
between start and finish, else null. Pick cost from finite nonnegative `costUsd`, `cost_usd`, `total_cost_usd`
in result JSON then usage JSON, otherwise null. Usage is null or `{"inputTokens","cachedInputTokens","outputTokens","totalTokens"}`
with only finite nonnegative numeric values or numeric strings converted to numbers, using camelCase or snake_case.
An allowed run has `redacted=false`, the safe scalar fields, and `contextSnapshot` null or `{"issueId":<authorized id>}`.
Keep the company-wide run oversight rows as upstream does. `responsibleUserId` supports the client's personal failure filter.

Construct `failureIssueIds` as a sorted deduplicated list of authorized linked IDs from the disclosed run
projection, including issues already on the primary page. For missing parent captions, query unique parent
IDs not in the primary page. Compose `contextIssues` by parent IDs ascending as `index`, then failure context IDs
ascending as `rows`. If a failure issue also provides a caption, replace that parent row at its existing position.
An archived but readable task can appear in context. Fetch/render at most 100 context IDs per batch, and discard
a source's partial data if any of its batches fail.

For a `rows` issue, set a safe `interruption` from its latest same-company **native** run, using the disclosed
associated failure as the fallback when there is no newer native run. Use `resolved` for terminal tasks or later
success, `working` for queued/running, `retry_scheduled` for scheduled retry, otherwise `failed` for failed/timed
out. Emit `{"intentId":null,"responsibility":"system","state","nextRetryAt","canRetry":false,"userAction":null,
"sourceRunIds","observedRunId","observedRunStatus"}`; retry time comes from `scheduled_retry_at` only in scheduled
retry, and source IDs contain the authorized failure run IDs matched to the issue. No raw reason/output or actions.
An index row's interruption is null. If the rows read has no matching disclosed failure use a null interruption.
Read the latest native run by `created_at DESC,id DESC` with company/issue checked, including
`id,issue_id,status,scheduled_retry_at`; expose it only through this authorized issue's interruption.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 4 · Snapshot response and failure handling

Both `GET /api/companies/{cid}/inbox/mine` and `GET /api/companies/by-prefix/{companyPrefix}/inbox/mine`
return 200 `{"companyId","userId","issues","contextIssues","failureRuns","failureIssueIds","failureError","contextError"}`.
Use `Cache-Control: private, no-store`. Empty results are arrays. Optional errors are null or `{"status","message"}`.
If the primary candidate/facts/access read fails, fail the request with the generic 500. If only runs fail, answer
200 with empty failure arrays and `failureError: {"status":503,"message":"Could not load failed runs"}`.
If context fails, keep the primary and any successful optional branch, with
`contextError: {"status":503,"message":"Could not load task context"}`. If failure context fails, clear `failureIssueIds`.
Use `tokio::join!` for primary and failure branches, then for independent parent and failure context. Wait for both
branches of a join to settle even on error. No completed snapshot cache or in-flight sharing.

Use one in-flight counter shared by both paths per company and board identity, at most eight outstanding requests.
Add `fn enter_mine(company_id: Uuid, user_id: &str) -> Result<Option<MineAdmission>, ApiError>` and a drop guard that
decrements and removes idle entries on success, error and cancellation. Use an in-memory mutex held only during
admission/release. Refusal gives 429, `Retry-After: 1`, and
`{"error":"Too many concurrent issue-list requests for this actor/client","retryAfterSeconds":1}`; a poisoned
admission lock gives the generic 500.

Each compact issue uses this key set (missing fields are null, and list projection is `index` or `rows`).
Build JSON explicitly, with RFC 3339 times and credential-redacted title/description. Limit the redacted
description to its first 1,200 Unicode scalar values:

```text
id companyId projectId projectWorkspaceId goalId parentId visibility privacyRootIssueId title description
status scope workMode priority reviewPolicy assigneeAgentId assigneeUserId checkoutRunId executionRunId
executionAgentNameKey executionLockedAt createdByAgentId createdByUserId issueNumber identifier originKind originId
originRunId requestDepth billingCode executionWorkspaceId startedAt completedAt cancelledAt createdAt updatedAt
externalConversationState labelIds labels blockedBy blockerAttention reviewAttention blockedInboxAttention
scheduledRetry liveDescendantCount runningDescendantCount myLastTouchAt lastExternalCommentAt lastActivityAt
isUnreadForMe isArchivedForMe activeRecoveryAction interruption successfulRunHandoff listProjection
```

Set label arrays to `[]`. Set `privacyRootIssueId,reviewPolicy,executionAgentNameKey,requestDepth,blockedBy,
blockerAttention,reviewAttention,blockedInboxAttention,scheduledRetry,activeRecoveryAction,successfulRunHandoff`
to null. Primary projects live descendant counts and personal flags as in step 2. Context-only rows keep these
fields null. Populate `externalConversationState` from latest same-company `chat_conversations` by
`created_at DESC,id DESC`, matching its `chat_endpoints` company and assigned agent, active/verifying endpoint
and active/waiting row, provider Slack or Speko (Speko also matches endpoint ID to `origin_id`). Waiting additionally
requires in review, no execution run, no current live run or pending interaction. Otherwise use active for a match
and null if absent.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 5 · Register and prove

In `crates/paperclip-server/src/lib.rs` add `pub mod routes_inbox_mine;` after `routes_issues`, merge
`routes_inbox_mine::routes()` after the issue router merge and register both step 4 addresses after the company
issue list in `ROUTE_CATALOG`, with `&["get"]` and descriptions `Read the board user's Mine snapshot` and
`Read the board user's Mine snapshot by company prefix`. Use the pattern's in-memory router for fixtures, and
`crate::app(state)` once to check both real mounts. Use existing archive/read store writers to seed personal state.

| Test | Input | Expect |
|---|---|---|
| `mine_rights_and_prefix_are_uniform` | Both paths as anonymous, agent of A/B, viewer, member, admin, local board; lower/mixed-case, foreign, unknown and ambiguous prefixes | Rights matrix; inaccessible/unknown/ambiguous all same 404; same 200 by ID and prefix |
| `mine_rejects_any_query` | Both paths with `userId`, `limit`, `view`, and an unknown key | Exact 400, no override |
| `mine_is_personal_and_archive_reactivates` | Two people, own archive/read, direct comment, chat-origin comment and later mention/status change | Only qualifying participation, correct per-person unread and archive behavior |
| `mine_caps_and_sorts_before_projection` | 105 participating tasks, activity newer than updated time, tied IDs, more than 200 runs | Exactly first 100 visible sorted tasks, latest run by agent within 200, live descendant counts |
| `mine_loads_visible_archived_parents_and_rich_failure_context` | Missing-from-page archived parent, overlapping parent/failure row, newer success for another agent | One caption or richer row per ID, failure row carries interruption, superseded agent absent |
| `mine_locks_private_missing_foreign_and_conflicting_run_links` | Failed runs linked to unreadable or absent tasks, foreign run, mismatched stored/context UUIDs | Locked fields null, foreign run absent, private canaries/IDs absent from all arrays |
| `mine_optional_sources_fail_independently` | Inject failure in each optional read via local snapshot assembly test seam and fail primary | 200 with correct partial arrays and 503 source text, then primary 500 |
| `mine_repeats_without_caching_or_writing` | Read both paths repeatedly, then call archive writer and retry; hold eight admission guards | Same body until change, fresh state after, no writes on GET, ninth gives 429 and released slot works |

Check with `cargo test -j 8 -p paperclip-server --lib routes_inbox_mine`, then format and clippy from the guide.

## Differences

- Both TypeScript paths reject query filters. The Rust prefix lookup also folds stored mixed-case prefixes and
  conceals case collisions. Use the Rust 401/403 board gate and the port's 404 policy for ID access.
- The split names an existing run privacy redactor. Rust has the tree reader and credential sanitizer but lacks a
  run-list privacy redactor. The new narrow projection implements locking locally and requires agreement between
  native and fallback links. Unknown task IDs are never shown. Other people's archived/read state is never loaded.
- Compact issue and interruption projections use the supported Rust columns. The missing label, provider retry,
  recovery and handoff projections use the empty/null values above, and rich rows provide no retry action.
  Rust has no derived author column or full active-question arbitration; the explicit participation checks use
  stored authorship/link facts and exclude deleted comments from participation. Redaction and nullable keys
  are stable in both branches.
- No in-flight coalescing, ETag, cache-diagnostic or timing headers. Limit by company and board identity instead of
  client identity. Requests made after a mutation always start a fresh read.

For the coordinator's check, see TypeScript `server/src/routes/issues.ts:9071,9154,9179`,
`server/src/services/inbox-mine-read.ts`, `heartbeat/run-state.ts:1825`, `heartbeat-run-privacy.ts`,
`issue-participation.ts`, `issue-participation-candidates.ts`, `server/src/__tests__/inbox-mine-routes.test.ts`
and `server/src/services/inbox-mine-read.test.ts`.
