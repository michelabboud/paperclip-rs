# W2-04: chats, handoffs, decision receipts and pending questions

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 4 GET routes, 0 tables, 1 new file.
Production mode. A company's chat titles, transcripts and decisions are private to their participants. Resolve the caller and company before reading, match the requesting board user to the conversation owner, and apply task and project visibility again to each linked task. Reads never post comments, change read state or wake an agent.

**Goal.** List my company chats with unread counts and show the supported task decisions and questions in a conversation. The handoff route keeps its page contract while the handoff ledger is absent.

**Copy from** `crates/paperclip-server/src/routes_issues.rs` for handler structure, `ApiError` and in-memory tests.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add the read helpers below in the `impl Store` containing `list_issue_activity`. |
| `crates/paperclip-server/src/routes_issues.rs` | Make `p13_presence_user` `pub(crate)` and preserve its behavior. |
| `crates/paperclip-server/src/routes_mcp4.rs` | Extract the read-only interaction projection and make `validate_ask_user_questions` `pub(crate)`. |
| `crates/paperclip-server/src/routes_chat_reads.rs` | New routes, projections, query parser and tests. |
| `crates/paperclip-server/src/lib.rs` | Register the module after `routes_issues`, merge after it in `app`, and add four GET entries to `ROUTE_CATALOG` after the issue recent-comments entry. |

The coordinator owns the shared registrations. Build steps run in order. W2 lanes without a dependency may proceed in parallel with separate file ownership and coordinator integration.

## Step 1 — scoped store reads

Add these methods on `Store`. Use explicit columns, `?` binds and same-company joins. For `Issue` copy the column list of `get_issue_on` and use `issue_from`. Callers pass only issue IDs already authorized for response.

| Signature | Read |
|---|---|
| `list_owned_chats(&self, company_id: Uuid, user_id: &str) -> StoreResult<Vec<Issue>>` | `issues` with company, exact `conversation_user_id` and non-null `conversation_agent_id`, ordered `updated_at DESC, id ASC`. |
| `chat_unread_state(&self, company_id: Uuid, issue_id: Uuid, user_id: &str) -> StoreResult<(i64, Option<String>)>` | Read `issue_read_states.last_read_at` by all three keys and eligible comment timestamps plus `presentation` from `issue_comments`. Require matching issue/company, `deleted_at IS NULL`, `author_agent_id IS NOT NULL`, `origin = 'comment'`, and `author_type IS NULL OR author_type <> 'system'`. Parse presentation in Rust and discard `kind = "system_notice"`. Count timestamps strictly later than the watermark. With no watermark count all eligible comments. Return count and latest eligible timestamp, even if already read. |
| `list_chat_direct_tasks(&self, company_id: Uuid, user_id: &str, agent_id: Uuid) -> StoreResult<Vec<Issue>>` | `issues` in company with `created_by_user_id = user_id`, `assignee_agent_id = agent_id` and `conversation_agent_id IS NULL`. Exclude rows with `origin_issue_id` pointing at a conversation, since that column gives no handoff session proof. |
| `list_chat_decision_rows(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<Vec<(Value, Vec<Uuid>)>>` | `decisions` with matching company/origin issue and status other than `open`. Select `id, origin_agent_id, title, status, decided_at, updated_at, decided_by_user_id, chosen_option_id, options_json, metadata_json`. Return only these values as `id, originAgentId, title, status, decidedAt, updatedAt, decidedByUserId, chosenOptionId, options, metadata`, and all target issue IDs from `decision_target_issues`. Exclude a decision if any target row names a different company or its target issue is missing or belongs to another company. |
| `list_chat_approval_rows(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<Vec<(Value, Vec<Uuid>)>>` | `approvals` whose lowest `issue_approvals.issue_id` in this company is the requested issue, with status other than `pending`. Select `id, type, requested_by_agent_id, status, payload, decision_note, decided_by_user_id, decided_at, updated_at`; parse payload JSON. Return those keys in camelCase and all linked issue IDs. Skip an approval if any link names a different company, missing issue or foreign issue. |

In `routes_mcp4.rs` extract `pub(crate) async fn read_issue_interactions(state: &AppState, issue: &Issue) -> Result<Vec<Value>, ApiError>` from `list_interactions` after its existing issue load. Keep its scoped `INTERACTION_SELECT`, ordering and `to_value` mapping. Existing handler retains its current auth and response; W2-04 calls the helper only after its own checks.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 2 — rights and filters

For every route, reject `Actor::None` first. Then resolve the company and check `actor.can_access_company` so viewers can read. Company route parses a UUID, uses `Store::get_company` and conceals malformed, missing and inaccessible companies. Issue routes trim a UUID or uppercase an issue identifier and use `Store::get_issue_by_ref`; conceal missing issues and inaccessible companies. Check board access next, then use `p13_presence_user` for the actual identity. Its local board value is `local-board`. A nil non-local user gets 401 `User identity required for issue presence`.

Use `tree_board_actor` from `routes_tree_control.rs` and `Store::readable_tree_issues` for the board task and project visibility test. Pass only rows from the already checked company. The company route filters its owned rows through that set. Issue routes require a readable row, a non-null `conversationAgentId` and the exact `conversationUserId`, even for instance administrators. Conceal mismatches as 404 `Conversation not found`. Filter direct tasks and every decision target by the same read check before using titles, IDs or payloads. Skip quarantined direct tasks and their cards when `is_low_trust_quarantined` on the issue's `source_trust` is true.

| Caller | Company chats | The three issue reads |
|---|---|---|
| Nobody signed in | 401 `authentication required` | 401 `authentication required` |
| Agent of this company | 403 `Board user access required` | 403 `board access required` |
| Agent of another company | 404 `resource not found` | 404 `Conversation not found` |
| Viewer | Own readable chats | Own readable conversation only |
| Member | Own readable chats | Own readable conversation only |
| Administrator | Own readable chats | Own readable conversation only |
| Local board | Readable chats for `local-board` | Readable conversation owned by `local-board` only |

Take `axum::extract::OriginalUri(uri)` in each issue handler. After authorization call `Query::<ChatFilters>::try_from_uri(&uri)`. Add `ChatFilters` with optional `cursor` and `limit` strings and derive `Deserialize` with `deny_unknown_fields`. Serde rejects repeated fields. For pending questions use an empty `PendingQuestionFilters` struct with the same attribute. Map extraction failure to the route's filter error. All API errors are `{"error":"…"}`. Unexpected store errors use 500 `internal server error`.

| Route | Accepted query and errors |
|---|---|
| `GET /api/companies/{cid}/chats` | Query is ignored. |
| `GET /api/issues/{id}/chat-handoffs` | Only optional `cursor` and `limit`; 400 `Invalid chat handoff filters`. |
| `GET /api/issues/{id}/decision-receipts` | Only optional `cursor` and `limit`; 400 `Invalid decision receipt filters`. |
| `GET /api/issues/{id}/pending-questions` | No query keys; 400 `Invalid pending question filters`. |

Limit defaults to 40. Accept a decimal integer 1–100 after trimming; reject duplicates, unknown keys, invalid numbers and cursor strings over 1000 characters. Empty cursor means first page. For nonempty cursors use `base64::engine::general_purpose::URL_SAFE_NO_PAD` and decode UTF-8 JSON. Handoffs require `{"at": "<RFC3339>", "id": "<uuid>"}`, else 400 `Invalid chat handoff cursor`. Receipts require `{"at": "<RFC3339>", "id": "<sourceKind>:<uuid>", "sort": "newest"}`, else 400 `Invalid decision history cursor`. Permit the cursor source kinds `decision`, `issue_thread_interaction`, `approval`. Parse time with `time` and compare timestamp instants and then ID. Return `Cache-Control: private, no-store` on successful reads.

## Step 3 — exact 200 payloads

**Company chats.** Return an array. Each element has `id, companyId, projectId, goalId, parentId, title, description, status, priority, assigneeAgentId, assigneeUserId, checkoutRunId, executionRunId, identifier, issueNumber, startedAt, completedAt, cancelledAt, sourceTrust, conversationAgentId, conversationUserId, conversationState, conversationBoundaryCommentId, conversationSessionGeneration, createdAt, updatedAt, isUnreadForMe, unreadMessageCount, lastExternalCommentAt`. Start with serialized Rust `Issue`, insert null for omitted optional fields, and append the last three fields from step 1. `isUnreadForMe` is count > 0. No eligible comments yields count 0 and timestamp null. Empty list is `[]`.

**Handoffs.** Return `{"items":[],"nextCursor":null}` after authorization and validation, including when ordinary child tasks or external channel bindings exist. The original only lists committed `chat_task_handoffs` for the current conversation agent and generation. Rust has neither that ledger nor completion-delivery rows, and `suggest_tasks` acceptance cannot create tasks yet. No available Rust row proves the original handoff. The original item keys are `id, issueId, identifier, title, status, createdAt, sourceRunId, suggestionInteractionId, completionReportCommentId`.

**Receipts and questions.** Both use the filtered direct-task set from step 1. Receipts use the boundary comment's `createdAt` as their resolved-time lower bound. Read it with `get_issue_comment` and require its company and issue to match the conversation, or use the conversation's creation time at generation 0. At generation > 0 without a verifiable boundary, return an empty receipt page. Questions have no time cutoff because reset does not close a task's question. Exclude the conversation itself from both sets. Omit synthetic expirations from history by adding `pub(crate) async fn read_issue_interactions_as_stored(state: &AppState, issue: &Issue) -> Result<Vec<Value>, ApiError>` in `routes_mcp4.rs` using the same query as `read_issue_interactions` and `to_value(false)`. Omit interactions addressed to another user or an agent in both views. Verify a named document target's issue, company and visibility before emitting a receipt. Omit receipts targeting attachments until a same-company, same-issue attachment can be verified.

Receipt page is `{"items":[…],"nextCursor":null}` or with the encoded next cursor. Use resolved decisions and approvals plus interactions with stored status other than `pending` and non-null `resolvedAt`. Decision and approval time is `decidedAt ?? updatedAt`. Keep rows at or after the lower bound. If a cursor is present keep pairs strictly less than its `(at,id)`. Sort by that pair descending, retain at most `limit + 1`, send the first `limit`, and set `nextCursor` from the last emitted item only when there is another. Normalize history timestamps to UTC milliseconds before comparisons and encoding. Apply `paperclip_domain::redaction::redact_value` to each final receipt.

- Each item has `id, sourceKind, sourceId, issueId, issueIdentifier, issueTitle, agentId, agentName, projectId, projectName, title, outcome, resultOutcome, label, action, reason, resolvedAt, resolvedByUserId, resolvedByAgentId, handledForUserId, href, target`. `id` is `<sourceKind>:<sourceId>`. Names come from `get_agent` and `get_project` only for same-company records. `outcome` is stored status. `handledForUserId` is null.
- Decision uses `sourceKind:"decision"`, origin agent, deciding user and null resolving agent and target. Match `chosenOptionId` in `options` for the label. Fallback labels are `Expired`, `Cancelled`, `Withdrawn by user` for cancelled with a recorded user, or `Decision recorded`. Its `resultOutcome` is `withdrawn` for a user cancellation, else null. `reason` is nonblank `metadata.cancelReason` or null. With a recorded user, `action` is `{"outcome":"decided","detail":<chosen label or null>}` for decided, or `{"outcome":"withdrawn","detail":null}` for cancelled. Otherwise null.
- Approval uses `sourceKind:"approval"`, requesting agent, deciding user, and null resolving agent and target. Validate every linked issue and any `payload.issueId` or `payload.sourceIssueId` as a readable, same-company issue UUID. Apply the chat owner requirement to any such target that is a conversation. An unreadable or invalid claim suppresses the entire receipt. Title is trimmed payload title, then summary, then type with underscores replaced by spaces. Labels are `Approved`, `Rejected`, `Revision requested`, `Cancelled`, user cancellation `Withdrawn by user`, or `Decision recorded`. With a deciding user, `action` is `{outcome,detail:null}` for approved/rejected/revision_requested/cancelled, with `withdrawn` used for cancelled. Otherwise null. `resultOutcome` is `withdrawn` for user cancellation, else null. `reason` is nonblank decisionNote for a cancellation, otherwise null. Link is `/<company issuePrefix>/approvals/<sourceId>`.
- Interaction uses `sourceKind:"issue_thread_interaction"`, creating agent, both resolver IDs, and title or `Interaction needs a decision`. `resultOutcome` is `withdrawn`, `skipped` or `issue_closed` when stored in `result.outcome`, else null. `reason` is nonblank `result.reason` or `result.cancellationReason`, else null. Labels by result outcome first, then status: accepted → Approved, rejected → Changes requested, answered → Answers recorded, cancelled → Cancelled, expired → Expired, failed → Failed, stale_target or superseded_by_newer_request → Superseded, superseded_by_comment → Answered in task, withdrawn → Withdrawn (Withdrawn by user with a resolving user), skipped → Skipped, issue_closed → Closed with task, default → Decision recorded. For `request_item_verdicts` with `result.outcome = resolved`, count recognized `approve`, `reject`, `defer` in `result.items`; join nonzero counts as `N approved · N rejected · N deferred` or use `Review recorded`. That label wins. With a resolving user, action outcome is withdrawn or skipped for those result outcomes, or approved/changes_requested/answered for accepted/rejected/answered with no recognized close outcome. Action detail is null except the item verdict label for an answered verdict. Other actions are null.
- Base link is `/<company issuePrefix>/issues/<identifier or issue UUID>`; percent-encode path segments. Append `#decision-<sourceId>` or `#interaction-<sourceId>`. For a verified `payload.target.type = issue_document` with a string key and revision UUID, `target` is `{"kind":"issue_document","issueId":<explicit ID or null>,"key":…,"revisionId":…}`. Use `#document-<encoded key>&revision=<revisionId>&interaction=<sourceId>` and add `&documentIssue=<id>` when explicitly present. Other targets are null. Never include raw decision options, response bodies or signed specs.

Questions return an array of attention cards for `ask_user_questions` whose projected status is `pending`, with no agent addressee. Sort by interaction `updatedAt DESC, id ASC`. Use the same issue link and scoped names. Validate a copy of the saved payload with `validate_ask_user_questions`. With an invalid legacy payload keep the card and set `interaction:null`. Otherwise use the full MCP4 value with its validated payload. Apply `paperclip_domain::redaction::redact_value` to the card and nested interaction before returning it. Card fields follow.

```text
id = "issue_thread_interaction:interaction:<id>", companyId, sourceKind = "issue_thread_interaction"
subject = {kind:"interaction", id, companyId, title, identifier:null, status:"pending", href,
           metadata:{kind:"ask_user_questions", issueId, createdByAgentId, createdByUserId,
                     isPlanTarget:false, targetDocumentKey:null, requestKind:null}}
relatedIssue = {kind:"issue", id, companyId, title, identifier, status, href,
                metadata:{priority,assigneeAgentId,assigneeUserId}}
whyNow = "Questions need answers on an issue thread."
decisionVerbs = [{id:"respond",label:"Respond",description:"Submit answers to the pending questions."}]
inlineResolvable = true, entryRule = "issue_thread_interactions.status = 'pending'"
exitRule = "Interaction resolves, expires, fails, or is cancelled."
dedupKey = "interaction:<id>", dismissalKey = "attention:interaction:<id>", dismissal = null
severity = "medium", rank = 0, activityAt = updatedAt, createdAt, updatedAt
audience = {kind:"user",userId:<owner>,reason:<"addressee" if explicit, or "instigator">}
stale = null, required = false, closeModes = ["withdraw","archive","snooze"]
obligationKey = null, obligationLeadId = null, project = null, workspace = null
expiresAt = null, ruleKey = null, originAgentName, requester, providerLimit = null
queues = [], shelf = false, retentionDays = 30, keep = false, archivedAt = null
retentionVersion = 0, decideBy = null, decideByAttribution = null, snoozedUntil = null, trainingExampleId = null
detail = {kind:"questions",questionCount,firstQuestionText,images:[]}
resolverAudience = {requestedResolverPolicy,effectiveResolverPolicy,effectiveResolverPolicySource,
                    resolverPolicyProvenance,addresseeAgentId,addresseeUserId,addresseeName,
                    createdByAgentId,createdByAgentName}
changeFingerprint, interaction
```

Subject title is interaction title, then summary, then `Questions need answers`. Subject href adds `#interaction-<id>` to the task link, while relatedIssue uses the task link alone. Get count and first prompt from the stored `payload.questions` array, also for legacy cards. Empty or missing gives 0 and null. `requester` is null when unattributed, otherwise `{kind:"agent"|"user",id,name}`, agent first, user name null. Hash the redacted payload serialized as compact JSON with sorted object keys using `auth::sha256_hex`, take 32 hex characters and append `.me`. A prompt change changes the fingerprint. No stored per-user dismissal applies in this slice.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 4 — tests

Create tests in `routes_chat_reads.rs`. Seed rows with bound SQL in the in-memory setup. Use the existing board actor and recent-comments fixtures as the pattern.

| Test | Input | Expected |
|---|---|---|
| `chat_reads_require_company_and_board` | Anonymous, same-company agent, foreign agent, unknown company | Exact 401/403/404 matrix. |
| `owned_chats_count_only_incoming_messages` | Agent comment before, at and after read time; user, deleted, system and system-notice comments | Exactly one unread; latest eligible agent comment timestamp. Empty chat has null timestamp. |
| `another_users_chat_stays_hidden` | Two owners in the same company, including an admin and the local board; also foreign company | No foreign list item; all three detail reads return the same 404 for foreign and missing chats. Viewer can read their own. |
| `chat_queries_have_exact_errors` | Unknown or duplicate keys, zero, 101, corrupt or wrong-type cursor | The applicable 400 text. No query errors before access check. |
| `handoffs_require_committed_provenance` | Direct child, external channel binding and valid cursor | Empty page both times, no writes. |
| `receipts_page_resolved_readable_tasks` | Resolved decision, interaction and linked approval; open decision; approval claiming a private target; another user's task; tied timestamps | Exact JSON, stable IDs and cursor, no IDs or titles from unreadable sources, repeated page unchanged. |
| `reset_boundary_does_not_hide_current_questions` | Direct before and after reset, valid and missing boundary; terminal, pending and another user's question | History uses lower bound, fails closed when reset boundary is missing, returns only the caller's live questions. |
| `pending_questions_keep_legacy_cards_without_inline_payloads` | Valid v1 and invalid legacy payloads on two live direct-task questions | Two cards, a hydrated interaction on the valid card and explicit null on the legacy card. |
| `chat_reads_leave_state_unchanged` | Repeat all four successful reads, compare read state, activities and interaction rows | Identical JSON and no changes. |

Check with `cargo test -j 8 -p paperclip-server --lib routes_chat_reads`, then format and clippy from the guide.

## Differences from the original

- Missing company access returns 404 and the local implicit board has its own `local-board` principal.
- Handoff history is empty without the handoff and completion ledgers. Receipts and questions cover provable direct tasks only. Rust has no handoff generation provenance or enabling task-creation writer in this slice.
- Handled-for and budget-owner receipt enrichment lack the corresponding Rust desk and activity projections. Resolved stored interactions supply receipts, so read-time terminal expiry never creates one.
- Pending questions use the task's current pending interaction and caller's audience. Attention triage, retention rules, dismissals, attachment images and escalation are outside the available projection. The stable fingerprint is local to the port.
- The list emits the Rust issue DTO with explicit nulls. Cursor errors are validated even on an empty set. Successful reads are private and non-cacheable.

Coordinator sources: TypeScript `server/src/routes/issues.ts:18817,20352`, `services/issues.ts:10470`, `services/agent-chat-read-state.ts`, `services/conversation-decision-receipts.ts`, `services/decision-history.ts`, `services/attention.ts:2729` and the `decision-history` and `issue-thread-interaction-routes` tests.
