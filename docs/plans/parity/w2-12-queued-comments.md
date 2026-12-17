# W2-12 · List and edit queued comments

Dev mode is production. For the builder, read `docs/guides/small-model-lanes.md` first. Size is 4 routes, 1 table.
Requires W2-11 for visibility and comment-link synchronization. The coordinator accepts this lane's evidence before admitting W2-13.

**Threat sketch.** A queue editor can submit another person's comment, another issue's wake ID, or a stale revision.
Check issue visibility before exposing queue data. Serialize queue edits with dispatch. Redact credential text and
quarantined content on every result. Discard can settle an undispatched receipt and never signals a running process.

**Goal.** Show messages waiting for delivery and let the board edit or reorder them or discard one within the original
ownership rules. Keep the queue consistent when another browser or the dispatcher gets there first.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for handlers, error responses and memory tests.

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_queued_comments.sql` | New. The coordinator assigns NNNN. |
| `crates/paperclip-db/src/lib.rs` | Migration entry, `pub mod queued_comments;`, and hooks at `enqueue_wakeup_inner`, `claim_next_run`, and `soft_delete_comment`. |
| `crates/paperclip-db/tests/phase13_store.rs` | Append version assertion in `fresh_migrate_applies_0001_through_0059_in_order` (currently 59). Raise length and update the test name for the assigned migration. |
| `crates/paperclip-db/src/queued_comments.rs` | New queue store and transaction helpers. |
| `crates/paperclip-server/src/routes_queued_comments.rs` | New routes and inline tests. |
| `crates/paperclip-server/src/routes_core.rs` | Run the queue issue-read gate for the existing verified board comment wake. |
| `crates/paperclip-server/src/services/heartbeat.rs` | Include ordered claimed comments when preparing the existing queued run's normal prompt. |
| `crates/paperclip-server/src/lib.rs` | Module, merge and three API description entries, one with PATCH and DELETE. |

## Step 1 · Migration

```sql
CREATE TABLE queued_comments (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL,
  queue_id TEXT NOT NULL REFERENCES agent_wakeup_requests (id) ON DELETE CASCADE,
  comment_id TEXT NOT NULL,
  position INTEGER NOT NULL CHECK (position >= 0 AND position < 500),
  created_at TEXT NOT NULL,
  PRIMARY KEY (company_id, queue_id, comment_id),
  FOREIGN KEY (company_id, issue_id) REFERENCES issues (company_id, id) ON DELETE CASCADE,
  FOREIGN KEY (company_id, comment_id) REFERENCES issue_comments (company_id, id) ON DELETE CASCADE
);
CREATE INDEX queued_comments_company_issue_idx ON queued_comments (company_id, issue_id, queue_id, position);
CREATE INDEX queued_comments_company_comment_idx ON queued_comments (company_id, comment_id);
```

`queue_id` is the wake request ID and survives promotion to dispatch. The wake table has no composite unique key
for company and ID. All joins still bind the same company, issue, agent and linked run. Append to `MIGRATIONS` after
the last entry, and to the ordered test ledger at index NNNN minus 1. Check with `cargo test -j 8 -p paperclip-db`.

## Step 2 · Store, admission and dispatch

Use `Uuid` and `serde_json::Value`. Add these types and methods to the new store module. The snapshot shape is in step 3.

```rust
pub enum QueuedCommentChange {
    Edit { comment_id: Uuid, body: String },
    Reorder { ordered_comment_ids: Vec<String> },
    Discard { comment_id: Uuid },
}
pub enum QueuedCommentResult {
    Updated(Value),
    IssueNotFound,
    NotPending,
    AlreadyDispatching,
    StaleQueue,
    StaleRevision,
    OrderMismatch,
    EditForbidden,
    DiscardForbidden,
    DeliveryTooLarge,
}
pub struct ClaimedQueuedComment { pub id: Uuid, pub body: String, pub source_trust: Option<Value> }

// On impl Store
pub async fn get_queued_comments(
    &self, cid: Uuid, issue_id: Uuid, writer_id: Option<&str>,
) -> StoreResult<Value>;
pub async fn change_queued_comments(
    &self, cid: Uuid, issue_id: Uuid, writer_id: &str, queue_id: &str, revision: &str,
    change: QueuedCommentChange,
    extract_refs: impl Fn(&str, &[(Uuid, String)], Uuid) -> Vec<(Uuid, String)>,
) -> StoreResult<QueuedCommentResult>;
pub async fn claimed_queued_comments(
    &self, cid: Uuid, issue_id: Uuid, run_id: Uuid,
) -> StoreResult<Vec<ClaimedQueuedComment>>;
```

For ordinary reads join `queued_comments` to the scoped `issues`, `issue_comments`, `agent_wakeup_requests` and
`heartbeat_runs` rows. Require a live comment,
the current assignee on the wake, and both wake/run pointers to match. A runnable queue has wake/run status
`queued`. For data with a `deferred_issue_execution` wake and no run ID, the company, issue, wake and assignee
must still match. Prefer the oldest queue containing a human comment, else the oldest agent-only queue. Break
ties by `requested_at, queue_id`. Within a queue use `position, comment_id`. If a different live run owns the
same issue's `execution_run_id` or `checkout_run_id`, display the waiting queue as `deferred`. Populate
`targetRunId` only for a verified same-company, same-issue, running target. A missing assignee or no pending
entries gives the empty snapshot.

In `Store::enqueue_wakeup_inner` hook only the existing verified board comment wake (`issue_commented`,
`issue.comment`, live comment authored by that board user). Reuse `tree_control::verified_interaction` on the
transaction after existing issue/assignee/pause checks. Other wake sources remain unchanged. For the board wake
route `agent_wakeup` in `routes_core.rs`, call the issue-read predicate from step 3 before enqueuing.

- Insert position zero for an admitted comment on its wake in the existing transaction. If another still-queued
  verified comment wake for the same company, issue, assignee and board author exists, append to that wake and
  return its queued run instead of creating a second one. Retain standard wake admission and idempotency checks.
  A comment already in a live queue returns its existing run. For a different comment with an explicit idempotency
  key, keep a separate wake so its key has a durable receipt. Bound a queue to 500 live messages or 1 MiB of body
  UTF-8 bytes. When full, admit the next wake with the existing per-agent cap. A single body over 1 MiB gives
  409 `Queued messages are too large for one delivery` from the existing wake address.
- For pre-migration verified single-comment wakes, the read path may project the one live comment identified by
  the two-way linked queued run and wake's already-verified board receipt, even without an index row. Match
  company, issue, assignee and author on the live comment. Under the existing writer lock, materialize this legacy
  row before mutating or coalescing. A legacy query reads only in-company queued runs for the target issue and
  their matching wake. It never accepts arbitrary payload-supplied comment lists or materializes rows from GET.
- Keep the ordered list in wake `payload._paperclipWakeContext.wakeCommentIds` and run
  `context_snapshot.wakeCommentIds`, and last ID in the matching nested wake and top-level run
  `commentId`/`wakeCommentId` keys. Keep unrelated payload and context keys. Leave the wake's top-level
  `wakeCommentId` and `commentId` for verified pause admission only. Set them to the last surviving comment
  admitted by the wake's original board author, or remove both when none remains. Remove any top-level
  `wakeCommentIds` from the wake so `tree_control::interaction_comment` sees only the verified anchor.
  Strip queue-owned projections from unverified new wake input.
- In `claim_next_run`, use its existing company tree lock. Skip a queued comment run if another running run
  holds that issue's execution/checkout lock. Check same-company and same-issue run ownership. Materialize a
  verified legacy receipt before claiming it. Claim with `start_queued_run` after the existing pause gate; its
  state changes hide the queue from the next GET and fence mutations. Retain row identity for the dispatching error.
- `claimed_queued_comments` reads the same scoped join, only after the run was claimed, in queue order.
  In `execute_heartbeat_run`, preserve the verified one-comment paused-run prompt when `interaction_comment`
  is present. Otherwise append claimed bodies with a `Queued comments` heading and one ID per entry. Replace
  quarantined bodies via `services::trust_preset::redact_quarantined_body` before adding them to the prompt.
  A non-queue run uses its original prompt. Keep the appended comment text in memory only.

For queue changes start a write transaction with the **same company tree lock as claim**. Reuse
`Store::begin_tree_write` from `crates/paperclip-db/src/tree_control.rs`, which already uses `begin_write` on
SQLite and takes the PostgreSQL advisory transaction lock. Recheck issue/assignee, wake and run state from the
transaction. A missing issue gives `IssueNotFound`. An ID for an in-scope claimed/running receipt gives
`AlreadyDispatching`. A different ID from a current pending queue gives `StaleQueue`. No usable queue, an
absent entry for the selected pending queue, or an old cancelled receipt gives `NotPending`. An ID belonging to
another scope and no in-scope queue gives the same `NotPending`. Check revision next, then the entry/action rules.

- Revision is the first 32 lowercase hex characters of SHA-256 of UTF-8 compact JSON
  `{"queueId":<id-or-null>,"comments":[[<comment UUID>,<updatedAt UTC with fixed millisecond width>],...]}`.
  Serialize the keys in this order via a derived struct, using the authoritative order and timestamps. The
  empty snapshot revision is `5e99497165f934b249e2d2ffb7532e93`. Use the same helper for GET and all writes. On edit, make
  `updated_at` at least one millisecond past its old value when necessary, with `fmt_time(now())` as the usual stamp.
- PATCH requires a board writer matching `author_user_id`. Reject a merged queue over 1 MiB as `DeliveryTooLarge`.
  Preserve all body whitespace after validating. Update
  the comment body and timestamp and the issue timestamp. Use `crate::issue_references::extract_reference_targets`
  from the server as the callback. Pass `(id, identifier)` pairs from the same company's issues. Extract a
  connection-taking version of the existing reference replacement SQL out of
  `Store::replace_issue_reference_mentions` for atomic ref sync, with signature
  `async fn replace_issue_reference_mentions_on(conn: &mut sqlx::AnyConnection, company_id: Uuid, source_issue_id: Uuid, source_kind: &str, source_record_id: &str, document_key: Option<&str>, targets: &[(Uuid, String)]) -> StoreResult<()>`.
  Keep its existing caller's validation and behavior. Use an empty target list on discard. Use issue ID plus
  company ID in every write.
- PUT requires the new sequence to be an exact permutation of the current visible pending entries. Duplicate,
  missing and extra IDs give `OrderMismatch`. Update positions and wake/run context as one write. Identical order
  keeps the revision. Board writers with scope may reorder the whole queue.
- DELETE allows the author or a writable board reader discarding an agent-authored entry. No administrator
  override for someone else's user comment. Soft-delete using the same attribution columns as
  `Store::soft_delete_comment`, remove the queue entry and compact remaining positions. If empty, set the wake
  cancelled with error `Queued message discarded before dispatch`, and if linked, update only a still-queued run
  to `cancelled` with the same error and `error_code = 'queued_comment_discarded'`. Set finished/updated timestamps
  and clear checkout and execution pointers independently where they equal that run. Clear
  `execution_locked_at` only when its execution pointer matched. Update issue timestamp.
  If a conditional run/wake write loses admission, roll back every change and return `AlreadyDispatching`.
- Guard the existing ordinary delete's `Store::soft_delete_comment` inside its tree writer transaction. A live
  queue entry must produce `StoreError::Conflict("Queued comment must be discarded from its queue".into())`;
  apply the same guard to verified pending legacy receipts. Other comment deletions keep their existing behavior.
- Read the result inside the transaction. Write one activity row on success using the column and redaction
  pattern in `Store::log_activity` on that transaction. Actor type `user`, entity `issue`, null agent and run IDs.
  Use `issue.queued_comment_edited` with `commentId,queueId,revision`,
  `issue.queued_comments_reordered` with `orderedCommentIds,queueId,revision`, or
  `issue.queued_comment_discarded` with `commentId,queueId,revision,cancelledRunId` (null without cancelled run).
  Audit uses the input queue ID and output revision. Commit before returning. Use `new_id()` for activity rows.
  After successful PATCH or DELETE call W2-11's `sync_external_source_safely` with that comment ID.

Check with `cargo check -j 8 -p paperclip-db` and `cargo check -j 8 -p paperclip-server`.

## Step 3 · Routes, rights and errors

| Address and handler | Body | 200 response |
|---|---|---|
| `GET /api/issues/{id}/queued-comments` · `get_queued_comments` | none | Current snapshot |
| `PATCH /api/issues/{id}/queued-comments/{commentId}` · `edit_queued_comment` | `{"queueId":"…","revision":"…","body":"…"}` | Snapshot after edit |
| `PUT /api/issues/{id}/queued-comments/order` · `reorder_queued_comments` | `{"queueId":"…","revision":"…","orderedCommentIds":["…"]}` | Snapshot after reorder |
| `DELETE /api/issues/{id}/queued-comments/{commentId}` · `discard_queued_comment` | `{"queueId":"…","revision":"…"}` | Snapshot after discard, including an empty snapshot when final |

Each handler takes `State<AppState>` and `Actor`. Use `Path<String>` for GET/PUT and `Path<(String, String)>`
for PATCH/DELETE. All writes add `Result<Json<Value>, JsonRejection>`. Return `Result<Response, ApiError>`
and use `Cache-Control: private, no-store` for snapshots.

Snapshot keys are `issueId,queueId,state,targetRunId,revision,protocol,steeringDisposition,executionWait,
firstTurnCommentIds,entries`. Use `queued` or `deferred` for applicable state. Use `legacy` and `unsupported`
for the current Rust runner in every snapshot. Without a pending queue, `queueId,state,targetRunId` are null and
`entries` is `[]`. The current producer has no first-turn receipts or admission message, so `firstTurnCommentIds`
and `executionWait` are null. Entry JSON is `{"comment":<comment>,"position":0,"canEdit":true,"canDiscard":true,"source":null}`.
`canEdit` means a writable board caller is the user author. `canDiscard` also allows that board caller when
the comment has an agent author. Both are false for other callers. On GET derive a viewer's effective write
status from `Store::list_user_company_roles`, effective instance privilege and the board-key flags.

Comment keys are `id,companyId,issueId,authorType,origin,authorAgentId,authorUserId,onBehalfOfUserId,createdByRunId,
body,presentation,metadata,clientRequestId,conversationSessionGeneration,sourceTrust,createdAt,updatedAt,
deletedAt,deletedByType,deletedByAgentId,deletedByUserId,deletedByRunId,derivedAuthorAgentId,derivedCreatedByRunId,
derivedAuthorSource,fastResponseRequestId,actorProfile,kvLabels,schemaBlocks,noSync`. Select explicit columns from
`issue_comments`. Parse nullable presentation, metadata and source trust as JSON. Null for absent values,
with `kvLabels:{},schemaBlocks:[],noSync:false` as the original defaults for ordinary comments.
For source trust apply `services::trust_preset::reader_exposure` and `sanitize_quarantined_comment` to standard
agent readers as in `routes_issues::comment_exposure`. On every response apply
`paperclip_domain::redaction::redact_value` to the projected comments for credential fields and inline
token patterns, as `Store::list_comments` does. Queue payloads, run environment and raw run snapshots are
never serialized.

Add `pub(crate) async fn load_queued_comment_issue(state: &AppState, actor: &Actor, reference: &str) -> Result<Issue, ApiError>`.
Delegate to W2-11's `routes_external_objects::issue_for_external_objects` for company, project, issue,
conversation and trust visibility. This helper works independently of the external-objects feature flag.
Use it on the verified board comment wake as well as the four queue routes.

| Caller | GET | PATCH / PUT | DELETE |
|---|---|---|---|
| Nobody signed in | 401 `authentication required` | Same | Same |
| Agent of this company | 200 for readable issue | 403 `board access required` | Issue visibility first, then the agent rule below |
| Agent of another company | 404 `Issue not found` | 403 `board access required` | 404 `Issue not found` |
| Viewer | 200 for readable issue | 403 `Viewer access is read-only` for readable issue | Same |
| Member | 200 for readable issue | Writable and can edit own body or reorder the queue | Writable and can discard own or agent-authored entry |
| Administrator | Same read and ownership rules | Same | Same |
| Local board | 200 for readable issue | Same write rules with identity `local-board` | Same |

For PATCH/PUT gate with `actor.require_board()` first. All board writes then load issue visibility and call
`actor.require_company` for write rights before validating the body. A nonlocal board identity without a
user ID gives 403 `Board user context required`. On agent DELETE load the issue first. Fetch the live comment
with `Store::get_issue_comment` and require matching company and issue; absent, bad UUID or mismatched
gives 404 `Comment not found`. A visible agent-authored comment gives 403
`Agents cannot discard queued comments through the board queue route`. A visible human-authored comment
gives 403 `Only the queued message author can discard it`. Never mutate on this branch.

For board writes accept JSON objects and ignore extra keys. `queueId` and `revision` are required nonempty
strings, passed literally; IDs obtained from a snapshot are canonical strings. PATCH body must be a nonblank
string of at most 200000 UTF-16 code units, stored untrimmed. PUT takes an array of zero to 500 nonempty
strings. JSON syntax errors give 400 `Invalid JSON body`; other bad shapes give 400 `Validation error`.
Malformed board comment paths give 404 `Comment not found`. Missing/inaccessible issues use 404
`Issue not found`. Retain the auth extractor's
403 `read-only board key` where applicable. Internal store failures give 500 `internal server error`.

Use `ApiError` for ordinary error bodies `{"error":"..."}`. For a 409 below use the status of
`ApiError::conflict` and exact response `{"error":"<text>","details":{"code":"<code>"}}`.

| Outcome | Status and text | Code for 409 |
|---|---|---|
| IssueNotFound | 404 `Issue not found` | |
| NotPending | 409 `The queued message is no longer pending` | `queued_comment_not_pending` |
| AlreadyDispatching | 409 `The queued message is already being dispatched` | `queued_comment_already_dispatching` |
| StaleQueue | 409 `The queued message targets a stale queue` | `queued_comment_stale_queue` |
| StaleRevision | 409 `The queued messages changed in another session` | `queued_comment_revision_conflict` |
| OrderMismatch | 409 `The queued message order does not match the current queue` | `queued_comment_order_mismatch` |
| EditForbidden | 403 `Only the queued message author can edit it` | |
| DiscardForbidden | 403 `Only the queued message author can discard it` | |
| DeliveryTooLarge | 400 `Queued messages are too large for one delivery` | |

Add `pub mod routes_queued_comments;` beside `routes_issues`, merge after it, and add the three addresses in
`crates/paperclip-server/src/lib.rs` with methods `get`, `patch/delete`, and `put`. Check with
`cargo check -j 8 -p paperclip-server`.

## Step 4 · Tests

Use in-memory routes and store fixtures. For actual admission, use the existing board wake with `issueId` and
`commentId`. For dispatch races use the store claimer with no adapter. Use test-only seeds for mixed authors.

| Test | Input | Expected |
|---|---|---|
| `queued_comments_empty_and_verified_wake` | GET empty, admit two real comments by the same board caller, repeat admission | Empty shape, then one ordered queue with two entries; no duplicate wake/comment. |
| `queued_comments_legacy_receipt_and_redaction` | Old verified wake, comment containing credential markers, unauthorized seeded ID in wake payload | GET projects just the verified, redacted comment. No new row until a write; queued snapshot contains no raw run context. |
| `queued_comment_edit_and_replay` | Author sends Markdown with current revision, then retries old body/revision | Body exact in storage, updated revision and references, first 200 then 409 stale revision, one audit. |
| `queued_comments_order_requires_a_permutation` | Reverse two IDs, repeat with new revision, then send a repeat or foreign ID | Order and wake/run contexts agree; second 200 keeps revision; invalid permutation gives coded 409. |
| `queued_comment_discard_is_scoped_and_atomic` | Other board person and instance admin try to discard human entry. Member discards agent entry; author discards final own entry, then repeats. | 403 ownership, 200 with remainder, 200 empty and cancelled queued run, then 409 not pending. Ordinary delete of pending entry gives 409. |
| `queued_comment_claim_wins_the_race` | Claim the queued run, then send the previously valid PATCH, PUT and DELETE | Coded 409 already dispatching. Bodies and receipt unchanged. Failed writes record no activity. |
| `queued_comment_delivery_keeps_board_order` | Reorder two live entries, claim the pending run and load its claimed comments | The claimed bodies follow the new order and exclude any queued comment from another issue. |
| `queued_comments_permissions_conceal_issue_and_people` | Anonymous, foreign company, private conversation of another person, viewer, and an agent with a visible issue and absent/foreign comment | Status and exact error per table. Visible matching agent DELETE yields 403. |
| `queued_comments_validation` | Missing queue/revision, whitespace-only or too-long body, malformed JSON, 501 IDs | 400 `Validation error`. Stored rows unchanged. |

Check with `cargo test -j 8 -p paperclip-server --lib routes_queued_comments`, database tests, formatting and
clippy from the guide.

## Differences from the original

- Index actual wake/comment links and use the existing Rust verified wake as the producer. Coalesce one initiating
  user's receipts within a byte cap so delivery stays bounded and the pause exception stays author-scoped. Keep Rust soft deletion.
- The current Rust runner has no native first-turn or saved interaction-response receipt in this queue. The
  ordinary queue returns the compatible fields with null defaults and offers the legacy protocol.
- Use the Rust credential and quarantine projectors. The TypeScript encrypted per-run redaction registry has no
  Rust equivalent in this checkout. Rust agents get a board-route denial without a link to the unported agent
  cancellation mode. Retain the conflict codes the queue client consumes.
- Issue references synchronize atomically. External-object mentions use the same post-commit source hook as ordinary
  comment writes, which W2-11b can repair on refresh.

For the coordinator, TypeScript `server/src/routes/issues.ts:498`, `:18517`, `:18565`, `:18597`, `:18761`,
`server/src/services/issue-queued-comment-queue.ts:25`, `server/src/modules/wake-queue/application/queued-comment-use-cases.ts:145`,
and `server/src/__tests__/issue-queued-comments-dispatch-routes.test.ts:160`.
