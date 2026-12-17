# W2-01 · Task summaries and blocked count

Dev mode: production.
Builder: strong — apply the agent issue-read boundary to lists, counts and related records.
For the builder, read `docs/guides/small-model-lanes.md` first. Size is 3 GET routes, 0 tables, 1 new file.
This lane has no prerequisite. The coordinator accepts the evidence and starts the next authorized task at close-out.

**Threat sketch.** A signed-in reader can request arbitrary IDs and filters. Scope every read to the authorized company.
Filter hidden issues, private issues, private projects and personal conversations before projecting titles, counts or hints.
Use bound values and fixed SQL fragments. Navigation uses the authenticated board identity. These reads never write.

**Goal.** Give task views a small ordered summary batch and an unpaged blocked-attention count. Give callers of the
unscoped address a fixed pointer to the existing company list.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for handlers, errors and memory tests.

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_issue_summaries.rs` | New handlers, narrow store readers and inline tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and three catalog entries in step 4 |

## Step 1 · Parsers and access

Use `State<AppState>`, `Actor`, `Path<String>` for the company and `RawQuery`. Decode the query into ordered pairs using
`reqwest::Url` with a constant dummy origin, `set_query` and `query_pairs`. No request uses that URL. Preserve repeats.
For the two company addresses, refuse `Actor::None`, parse a UUID, call `require_company` and then `Store::get_company`.
GET extraction leaves a viewer's `read_only_companies` empty. Use `ApiError` for all errors.

| Caller | Unscoped GET | Count and summaries |
|---|---|---|
| Nobody signed in | 400 static | 401 `authentication required` |
| Agent of this company | 400 static | 200 for allowed tasks. Navigation is 403 `Navigation summaries require board authentication` |
| Agent of another company | 400 static | 404 `resource not found` |
| Viewer | 400 static | 200, including own navigation, after row authorization |
| Member | 400 static | Same as viewer |
| Administrator | 400 static | Same as member. Effective instance admin follows the tree reader's admin path |
| Local board | 400 static | 200, using `local-board` for personal fields |

Malformed, missing and inaccessible company IDs share 404 `resource not found` after authentication. Authentication
extractor errors use their existing status and body. Internal read errors use 500 `internal server error`.

**Summaries query.** Require one `ids` key with 1–50 comma-separated hyphenated UUIDs, counting entries before
deduplication. Trim and normalize UUIDs, preserve first occurrence. Allow one optional `navigation=true` and no other
keys. Every shape or value error is 400 `ids must contain one to 50 comma-separated UUIDs; navigation=true is the only optional parameter`.
Check navigation rights after parsing.

**Count query.** Validate in order. Require exactly `attention=blocked`, else 400
`issues/count currently requires attention=blocked`. Any `limit` or `offset` is 400
`issues/count does not accept limit or offset`. Optional `hasPlanDocument` accepts `true`, `false`, `1`, `0`;
anything else or a repeat is 400 `hasPlanDocument must be true or false when provided`.
Then parse these optional UUIDs in order: `participantAgentId`, `projectId`, `workspaceId`, `executionWorkspaceId`,
`parentId`, `parentIssueId`, `descendantOf`, `createdFromIssueId`, `labelId`. Whitespace-only means absent; malformed
or repeated means 422 `<field> must be a UUID`. `parentId` wins over its alias. Validate both.
Split repeated `scope`, `status` and `displayStatus` values on commas, trim and drop empties. Join repeated
`originKindPrefix` values with commas into a single literal prefix.
Allow scopes `board`, `channel`, `agent`, `chat`. First invalid scope gives 400 `Invalid issue scope: <value>`.
Match status lists literally, so unknown values match no row. Trim `assigneeAgentId`; blank means absent,
case-insensitive `null` means unassigned, otherwise require a UUID. Error 422 `assigneeAgentId must be a UUID or 'null'`.
Treat `assigneeUserId` as literal text, including `me`. For remaining scalar duplicates take the first value.
Enable `includeRoutineExecutions`, `excludeRoutineExecutions` and `includePluginOperations` only on `true` or `1`.
Ignore unknown keys. A present `labelId` has no matches because this checkout has no issue-label join.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 2 · Read narrow rows and authorize

Add these helpers in the new module. SQL helpers take `&paperclip_db::Store` and use `Store::pool()`, `sqlx::Row::try_get`
and `StoreError`. All WHERE/JOIN paths include company ID; use placeholders for every value and batches of at most 200 IDs.
An empty ID batch runs no query. Use these existing modules for the named types and functions:
`crates/paperclip-db/src/tree_control.rs`, `crates/paperclip-db/src/lib.rs`,
`crates/paperclip-server/src/routes_tree_control.rs`, `crates/paperclip-server/src/routes_issues.rs`,
`crates/paperclip-server/src/services/skill_access.rs` and `crates/paperclip-server/src/services/trust_preset.rs`.

```rust
async fn read_summary_rows(store: &Store, cid: Uuid, selected: SummarySelection<'_>)
    -> StoreResult<Vec<SummaryRow>>;
async fn readable_summary_ids(state: &AppState, actor: &Actor, cid: Uuid, rows: &[SummaryRow])
    -> Result<BTreeSet<Uuid>, ApiError>;
async fn read_agent_boundary(store: &Store, actor: &Actor, cid: Uuid)
    -> Result<Option<Value>, ApiError>;
async fn read_summary_signals(store: &Store, cid: Uuid, ids: &[Uuid])
    -> StoreResult<BTreeMap<Uuid, SummarySignals>>;
async fn read_summary_navigation(store: &Store, cid: Uuid, user: &str, ids: &[Uuid])
    -> StoreResult<BTreeMap<Uuid, SummaryNavigation>>;
async fn read_summary_edges(store: &Store, cid: Uuid, blocked_ids: &[Uuid])
    -> StoreResult<BTreeMap<Uuid, Vec<Uuid>>>;
async fn read_count_comments(store: &Store, cid: Uuid, issue_ids: &[Uuid])
    -> StoreResult<BTreeMap<Uuid, Vec<CountComment>>>;
```

- Add `SummarySelection<'a>` with `Ids(&'a [Uuid])`, `Children(&'a [Uuid])` and `CountPage(&'a CountQuery, Option<Uuid>)`.
  All read `issues` with `hidden_at IS NULL`. Read explicit columns into new `SummaryRow`: `id, company_id, title, identifier,
  status, updated_at, parent_id, project_id, assignee_agent_id, assignee_user_id, visibility, scope, conversation_agent_id,
  conversation_user_id, created_by_user_id, created_by_agent_id, created_at, completed_at, execution_run_id, checkout_run_id,
  responsible_user_id, origin_kind, origin_id, origin_run_id, origin_issue_id, project_workspace_id, execution_workspace_id`. Fetch description
  only in count mode. For children use `parent_id` and exclude rows with `conversation_agent_id`.
  For count use keyset pages of 200, `id ASC` and `id > last ID` when there is a cursor. Exclude done/cancelled.
- For count, bind the UUID, status and assignee predicates. `workspaceId` matches either workspace column.
  Require a same-company readable anchor for parent, descendant and creation-source filters. Walk `descendantOf` via a
  company-scoped recursive CTE with `UNION` on IDs and exclude the anchor itself. `createdFromIssueId` matches
  `origin_issue_id`; when null match `origin_run_id` to a run whose native Rust `issue_id` equals the anchor, then
  fall back to `issue.created`/`issue.child_created` activity joined to such a run if both origin columns are null.
  `participantAgentId` matches creator, assignee, comment author or `activity_log.agent_id` on an issue entity.
  `hasPlanDocument` compares existence of an `issue_documents` link with key `plan`.
  Match `originKind` and `originId` exactly and `originKindPrefix` by literal starts-with.
  By default exclude `plugin:*:operation`, `plugin:*:operation:*` and `plugin:paperclipai.content-machine:` with suffix
  `case`, `evaluation` or `source-sync`. Include them when enabled or an origin kind, prefix, ID or project is set.
  Routine runs are included by default; `excludeRoutineExecutions` excludes `routine_execution` unless an explicit
  origin kind or ID is set. Explicit scopes win. With no scope and blank `q`, exclude chat/channel scopes and
  rows with a conversation agent.
- For boards, get the reader through `tree_board_actor` then call `Store::readable_tree_issues`. For agents, use
  `readable_project_ids` for linked projects. Allow a private issue only for its assigned agent; when there is a
  delegated responsible user other than `local-board`, intersect with `readable_tree_issues` using
  `TreeControlActor { user_id, instance_admin: false }`. For a personal conversation, require
  `conversation_user_id == board_user_id(actor)` for board, or the conversation's assigned agent for agent.
  Also guard dashboard-origin tasks: `responsibility_dashboard` takes its owner from `origin_id`; origins
  `responsibility_bar, responsibility_status_update, automation_conversation, onboarding_chat` use
  `responsible_user_id`. Require the matching board owner or assigned agent (and matching delegated user when set).
  A requested UUID absent from the authorized rows is omitted. Null any unreadable parent pointer, including on admin
  paths where the parent is missing or foreign. Reuse this filter for graph rows and count provenance anchors.
- Resolve agent scope once from `Store::get_agent_permissions` and the verified actor's optional run. Fetch the run
  with `Store::get_run`, require the same company and agent (otherwise 403 `Agent run is outside this company`), then
  take a JSON object at `executionPolicy` from `Store::get_run_context_snapshot`. Pass these as `PolicySource` in
  `ResolveCoreInput` to `resolve_core_trust_preset`; project, workspace-source project and issue sources are `None`
  for the company read. Board or `Standard` gives no boundary; `Denied` is 403 with its `detail`; `LowTrustReview`
  applies `is_issue_within_low_trust_boundary` to roots and all related reads before using their facts.
- Read `SummarySignals` for authorized rows and graph nodes in batches. Use company-bound `heartbeat_runs` (native
  `issue_id`, statuses `queued`/`running`; `scheduled_retry` counts as work to come), pending `issue_thread_interactions`,
  and `issue_approvals` joined to `approvals` with status `pending` or `revision_requested`. For a root displayed
  `in_progress` with agent assignee and no user assignee, choose `in_progress` for queued/running, `in_review` for a
  pending thread interaction, else `todo`. Other rows keep their stored status in `displayStatus`.
  For `externalConversationState`, select the latest `chat_conversations` by `created_at DESC, id DESC` with endpoint
  in the same company, matching assigned agent, active/verifying endpoint and active/waiting conversation.
  Accept provider `slack`, or `speko` when the endpoint ID equals `origin_id`. No match is null. A matching waiting
  conversation reports waiting only for `in_review` with no execution run, pending interaction, approval, live run or
  unresolved blocker. Other matching conversations report active. Use these lookups from 0034, 0008 and 0011.

### Blocker state and what counts

Use `issue_relations(company_id, issue_id, related_issue_id, type)` with `type='blocks'`. The blocker is at `issue_id`.
Traverse same-company blockers and their open children in batches with a visited set per path, at most 200 nodes
per root. Exclude done blockers. A cancelled blocker or a cycle/capped branch needs attention. For a visible path,
queued/running/retrying work on the blocker or an open descendant covers that branch. A pending interaction or
approval and an assigned human also cover an open blocker. An uncovered `in_review` leaf stalls. Otherwise walk
nested blockers; all branches covered yields covered, any hard attention wins over stalled.
Ignore unreadable nodes in text and samples. A blocked root with no visible unresolved edges is covered only when
the root itself is live.

Emit glyphs only for stored `blocked`: `{"state","reason","unresolvedBlockerCount","coveredBlockerCount",
"stalledBlockerCount","attentionBlockerCount","sampleBlockerIdentifier","sampleStalledBlockerIdentifier"}`.
Counters count distinct top-level visible edges by class. State/reason are `needs_attention`/`attention_required`,
`stalled`/`stalled_review` or `covered` with `active_child` if every covered edge is a direct child,
`active_dependency` otherwise, or null reason for a live root without edges. Choose the first sample by blocker ID
within class, hard attention before stalled before covered. Use the terminal visible node's identifier (null if
absent). The stalled sample is null unless a stalled terminal node has an identifier.

Count each authorized candidate once when it has any of: pending thread interaction or linked pending approval,
an open recovery origin `harness_liveness_escalation` or `stranded_issue_recovery`, a blocked glyph with stalled or
needs-attention state, or stored blocked with nonempty `external owner:` and `external action:` description lines.
Apply the `displayStatus` list against the step 2 projection. For nonblank `q`, require a literal case-insensitive
substring in the authorized row's identifier, title, description or undeleted comments. Remove external-wait
owner/action lines and occurrences of their values from the searchable description. For agents also skip quarantined
comment text using `is_low_trust_quarantined`. Read `issue_comments(issue_id,body,source_trust)` with `deleted_at IS NULL`
for allowed company/issue IDs. Redact content with `paperclip_domain::redaction::redact_text` before comparing.
Only the candidate's own text contributes. Accumulate across every page.

### Personal navigation

Read own `issue_read_states.last_read_at` and `issue_inbox_archives.archived_at`; use the authenticated board ID.
For the summary and readable direct children, participation means own manual/onboarding-first-task creation without
an agent creator, own user assignment, a direct human comment, an addressed pending interaction, or own issue activity
matching the company's viewer, `entity_type='issue'` and `actor_type='user'`. Allow issue actions with the
`issue.` prefix and these suffixes:
`accepted_plan_decomposition_updated,admin_force_release,approval_linked,approval_unlinked,approvers_updated,assigned,
attachment_added,attachment_removed,blockers.updated,blockers_updated,checked_out,checkout,child_created,comment_cancelled,
document_annotation_comment_added,document_annotation_comment_reaction_added,document_annotation_comment_reaction_removed,
document_annotation_remapped,document_annotation_thread_created,document_annotation_thread_resolved,document_deleted,
document_locked,document_restored,document_unlocked,document_updated,document_upserted,feedback_vote_saved,inbox_touched,
low_trust_output_promoted,monitor_cleared,monitor_scheduled,recovery_action_resolved,relations.updated,released,reviewers_updated,
scheduled_retry_retry_now,successful_run_handoff_resolved,task_watchdog_fingerprint_reviewed,thread_interaction_accepted,
thread_interaction_answered,thread_interaction_cancelled,thread_interaction_created,thread_interaction_item_verdicts_submitted,
thread_interaction_withdrawn,tree_cancel_status_updated,tree_hold_created,tree_hold_released,tree_restore_status_updated,updated,
watchdog_created,watchdog_removed,work_product_created,work_product_deleted,work_product_updated`.
In JSON text details exclude source `needs_you_responsibility_repair`, `inbox_touched` from `manual_routine_run`,
and `recovery_action_resolved` with source `source_revalidation` and trigger `read_projection`.
Direct human comment requires own `author_user_id`, no agent/run author, user or null author type,
non-deleted, no source channel in metadata, no metadata section with a title ending in ` sender` and a
`key_value` row labelled `Provider ID`, and no same-company inbound `chat_message_links` link for the issue.
Pending means nonterminal task, matching `addressee_user_id`, no agent addressee and a resolver policy that allows
this user (exclude a `not_creator` request from the same user). Exclude optional kinds `suggest_routine`,
`propose_responsibility_bar`, `propose_automation`, `propose_dashboard_changes`. Recents adds the person's own read row
or a `routine_runs` row with `source='manual'`, same company, `id = origin_run_id` and `linked_issue_id = issue.id`
for a task created by that user without a creating agent.
Unread requires participation and either an undeleted comment from another author after max(own direct comment,
own read, own manual creation/assignment's creation time), an allowed pending request after max(own comment, own
read), or a newer `activity_log.details` receipt addressed to that user with `handledForUserId` and
`receipt.{outcome:"withdrawn",issueId}`. Use parsed times and treat missing timestamps as older than any event.
An own archive remains effective until newer pending request, `suggest_tasks`/`ask_user_questions`/`request_confirmation`
interaction, human comment by another person, comment containing `](user://<own id>)`, or a status change into
`in_review`, `blocked` or `done`. For the last rule use `issue.updated` with changed `details.status` vs
`details._previous.status`; done also requires absent `completed_at` or completion after archive.
Counts include only authorized direct children, irrespective of their archive state. Unread child count uses the
same per-child rule. Unrequested navigation fields are null. Requested empty counts are 0.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 3 · Return exact JSON

- `GET /api/issues` returns 400 `{"error":"Missing companyId in path. Use /api/companies/{companyId}/issues."}`
  for every query, including one containing `companyId`. The handler has no extractors and touches no store.
- `GET /api/companies/{cid}/issues/count` returns 200 `{"count":0}` for no matches, otherwise the integer count.
- `GET /api/companies/{cid}/issues/summaries` returns 200 an array in deduplicated request order, with keys
  `{"id","companyId","title","identifier","status","displayStatus","updatedAt","externalConversationState","parentId",
  "isParticipantForMe","isRecentEligibleForMe","isUnreadForMe","isArchivedForMe","subtaskCount","unreadSubtaskCount",
  "blockerAttention"}`. Times are RFC 3339 strings. Use null for unknown/unrequested fields, including the entire
  glyph on a nonblocked issue. With no authorized matches return `[]`. Set `Cache-Control: private, no-store`
  on both authorized responses.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 4 · Register and prove

In `crates/paperclip-server/src/lib.rs`, add `pub mod routes_issue_summaries;` after `routes_issues`, merge
`routes_issue_summaries::routes()` after its merge, and insert the three step 3 addresses after the company issue
list in `ROUTE_CATALOG`, each with `&["get"]` and descriptions `Explain the missing company path`,
`Count blocked issues`, `Read issue summaries`. Leave the existing company issue list route alone.
Use the pattern's memory router for row behavior and `crate::app(state)` for a mounted-route smoke test. Construct
viewer actors as GET actors. Use named handlers directly where needed for per-user fixtures.

| Test | Input | Expect |
|---|---|---|
| `unscoped_list_is_always_the_hint` | Anonymous GET with empty query and with `companyId` | Identical static 400 |
| `summaries_validate_and_preserve_order` | Uppercase/padded/repeated UUIDs, 50 and 51 entries, blank/malformed/repeated keys, `navigation=false` | First occurrence order, exact 400s for rejected inputs |
| `company_gates_apply_to_both_reads` | Anonymous, own agent, foreign agent, viewer, member, admin, local board and missing company | Rights table; navigation off-limits to own agent |
| `private_rows_and_graph_data_do_not_leak` | Mixed hidden, foreign, private parent, private-project child and visible IDs; private blocker with canary | Only readable rows, no private parent, child count or blocker hint |
| `navigation_is_for_the_caller` | Same readable parent and child as two members; A commented, then B posted; A pauses by archive then gets a newer mention | Per-person unread/participant/archived flags and child counts |
| `count_validates_before_scanning` | Missing attention, limit/offset, bad boolean, bad UUID, bad scope and no matches | Exact 400/422 bodies; valid empty returns zero |
| `count_uses_blocked_attention_and_filters` | Pending review, a blocked chain with live child and one stalled, a cancelled row, plan link, parent alias and repeated origin prefix | Stalled and pending count; active covered and cancelled excluded; repeated prefix is one comma-joined literal |
| `agent_boundary_covers_summaries_and_count` | Low-trust run in A, scoped and out-of-scope rows in A, foreign row in B, denied policy | Only in-bound matches, then 403 with resolver detail |
| `repeated_reads_follow_current_state` | Same query twice, then mark read/change blocker run state | Identical bodies before change, new state immediately afterwards, GET writes nothing |

Check with `cargo test -j 8 -p paperclip-server --lib routes_issue_summaries`, then format and clippy from the guide.

## Differences

- The split describes a missing query value. TypeScript registers a fixed path helper and ignores all query keys.
  `/api/companies/issues` is a separate alias outside these three routes.
- The port uses 401 for signed-out company reads and 404 for an inaccessible company, following `Actor` and `ApiError`.
  The Rust extractor carries no task-bridge credential variant. Use its existing credential paths.
- Rust tree and project readers replace upstream privacy grant folding. Personal conversation ownership and a
  verified low-trust boundary also constrain derived data. Counts and samples are based on readable graph edges.
- Rust has no issue-label join, typed monitor/recovery state, upstream execution-state column or full liveness
  classifier. Use existing task/run/approval/thread state and recovery origins as specified. The light graph uses a
  200-node cap and lacks upstream pending-finalize, successful-run disposition, provider-specific review holds and
  full queue/monitor and external conversation readiness heuristics. Searchable text excludes related records.
- Navigation uses the Rust activity and comment fields and the named action allowlist. Upstream participation has
  derived comment attribution and active-question arbitration. Optional fields are explicit nulls per the lane guide.
  Omit diagnostic timing headers; they carry no client state.

For the coordinator's check, see TypeScript `server/src/routes/issues.ts:8464,8564,9627`,
`server/src/services/issue-summaries.ts`, `issue-status-presentation.ts`, `issues.ts:6687`,
`packages/shared/src/validators/issue.ts:62`, `server/src/__tests__/issue-summaries-routes.test.ts` and
`low-trust-red-team-routes.test.ts:1914`.
