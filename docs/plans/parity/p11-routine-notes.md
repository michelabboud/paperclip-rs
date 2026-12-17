# P11: notes on a routine's description

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 7 routes, 3 tables, 2 new files. Wait for P10 (`routine_revisions`).

**Goal.** People and the assigned agent can add anchored note threads on a routine's description, reply in a thread, resolve or reopen it, and react to comments.

**Copy from** `crates/paperclip-server/src/routes_case_annotations.rs` (handlers, validation, anchor verify/remap, errors) and `create_annotation_thread` / `list_case_annotation_threads` in `crates/paperclip-db/src/lib.rs` (store functions).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_routine_annotations.sql` | new. The coordinator tells you the number `NNNN` |
| `crates/paperclip-db/src/lib.rs` | one migration entry; the functions of step 2 at the end of the `impl Store` block that holds `create_annotation_thread` |
| `crates/paperclip-server/src/routes_routine_annotations.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, 4 entries in the API description list |
| `crates/paperclip-db/tests/phase13_store.rs` | one line for your migration at the end of the ordered list, and the length one higher |

## Step 1: migration

```sql
-- Routine description annotation threads, comments, and reactions.
CREATE TABLE IF NOT EXISTS routine_annotation_threads (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  routine_id TEXT NOT NULL REFERENCES routines (id) ON DELETE CASCADE,
  document_key TEXT NOT NULL DEFAULT 'description',
  status TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'resolved')),
  anchor_state TEXT NOT NULL DEFAULT 'active',
  anchor_confidence TEXT NOT NULL DEFAULT 'exact',
  anchor_reason TEXT,
  original_revision_id TEXT,
  original_revision_number INTEGER NOT NULL,
  current_revision_id TEXT,
  current_revision_number INTEGER NOT NULL,
  selected_text TEXT NOT NULL DEFAULT '',
  prefix_text TEXT NOT NULL DEFAULT '',
  suffix_text TEXT NOT NULL DEFAULT '',
  normalized_start INTEGER NOT NULL,
  normalized_end INTEGER NOT NULL,
  markdown_start INTEGER NOT NULL,
  markdown_end INTEGER NOT NULL,
  anchor_selector_json TEXT NOT NULL DEFAULT '{}',
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  created_by_run_id TEXT,
  resolved_by_agent_id TEXT,
  resolved_by_user_id TEXT,
  resolved_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS routine_annotation_threads_company_routine_status_idx
  ON routine_annotation_threads (company_id, routine_id, status);

CREATE TABLE IF NOT EXISTS routine_annotation_comments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  thread_id TEXT NOT NULL REFERENCES routine_annotation_threads (id) ON DELETE CASCADE,
  routine_id TEXT NOT NULL REFERENCES routines (id) ON DELETE CASCADE,
  body TEXT NOT NULL,
  author_type TEXT NOT NULL CHECK (author_type IN ('agent', 'user')),
  author_agent_id TEXT,
  author_user_id TEXT,
  created_by_run_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS routine_annotation_comments_company_thread_created_idx
  ON routine_annotation_comments (company_id, thread_id, created_at);

CREATE TABLE IF NOT EXISTS routine_annotation_comment_reactions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  comment_id TEXT NOT NULL REFERENCES routine_annotation_comments (id) ON DELETE CASCADE,
  reaction TEXT NOT NULL CHECK (reaction IN ('done', 'check', 'thumbs_up', 'question')),
  actor_type TEXT NOT NULL CHECK (actor_type IN ('agent', 'user')),
  actor_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  removed_at TEXT,
  UNIQUE (comment_id, reaction, actor_type, actor_id)
);
CREATE INDEX IF NOT EXISTS routine_annotation_comment_reactions_company_comment_idx
  ON routine_annotation_comment_reactions (company_id, comment_id);
```

Check: `cargo test -j 8 -p paperclip-db` passes.

## Step 2: store functions

Add these methods at the end of the `impl Store` block holding `create_annotation_thread` in `crates/paperclip-db/src/lib.rs`. Use `self.begin_write().await?` for every write, `?` binds, explicit column lists, `new_id()`, and `fmt_time(now())`. Use `text`, `opt_text`, `int`, `json_text`, `parse_uuid` from `crates/paperclip-db/src/lib.rs`.

| Function on `Store` | Does |
|---|---|
| `get_routine_annotation_target(&self, routine_id: Uuid) -> StoreResult<Value>` | `SELECT r.id, r.company_id, r.description, r.assignee_agent_id, r.latest_revision_number, rev.id AS latest_revision_id, rev.description AS rev_description FROM routines r LEFT JOIN routine_revisions rev ON rev.routine_id = r.id AND rev.revision_number = r.latest_revision_number WHERE r.id = ?`. Returns `StoreError::NotFound` if missing; JSON `{"id", "companyId", "assigneeAgentId", "description": rev_description.or(description).unwrap_or_default(), "latestRevisionId", "latestRevisionNumber"}` |
| `list_routine_annotation_threads(&self, company_id: Uuid, routine_id: Uuid, status: Option<&str>, include_comments: bool, viewer_type: &str, viewer_id: &str) -> StoreResult<Vec<Value>>` | reads `routine_annotation_threads` for `(company_id, routine_id)` with `status` (`None`/`"all"` -> all, `"open"` or `"resolved"` -> match, else `InvalidData`), `ORDER BY updated_at DESC, id DESC`. When `include_comments` is true, attaches `"comments"` (`ORDER BY created_at ASC, id ASC`) with summarized reactions |
| `get_routine_annotation_thread(&self, company_id: Uuid, routine_id: Uuid, thread_id: Uuid, viewer_type: &str, viewer_id: &str) -> StoreResult<Option<Value>>` | reads one thread scoped by `(company_id, routine_id, id)` with `"comments"` and summarized reactions; `None` if missing |
| `create_routine_annotation_thread(&self, thread: &Value, comment: &Value) -> StoreResult<Value>` | in one `begin_write` tx, inserts into `routine_annotation_threads` and `routine_annotation_comments` with one `stamp = fmt_time(now())`, reads the thread with comments back before commit |
| `add_routine_annotation_comment(&self, company_id: Uuid, routine_id: Uuid, thread_id: Uuid, comment: &Value) -> StoreResult<Option<Value>>` | in one `begin_write` tx, checks thread exists for `(company_id, routine_id, id)` (`None` if missing), inserts into `routine_annotation_comments`, sets `routine_annotation_threads.updated_at = stamp`, reads the comment back (`"reactions": []`) before commit |
| `update_routine_annotation_thread_status(&self, company_id: Uuid, routine_id: Uuid, thread_id: Uuid, status: &str, agent_id: Option<Uuid>, user_id: Option<&str>) -> StoreResult<Option<(Value, bool)>>` | in one `begin_write` tx, reads current row (`None` if missing). If `status` unchanged, returns `(row, false)`. Else updates `status`, `resolved_by_agent_id`/`resolved_by_user_id`/`resolved_at` (set on `"resolved"`, `NULL` on `"open"`), and `updated_at = stamp`; reads row back (no `"comments"`) before commit and returns `(row, true)` |
| `set_routine_annotation_reaction(&self, company_id: Uuid, routine_id: Uuid, thread_id: Uuid, comment_id: Uuid, reaction: &str, actor_type: &str, actor_id: &str, present: bool) -> StoreResult<Option<(Value, bool)>>` | checks `reaction` in `done|check|thumbs_up|question` and `actor_type` in `agent|user` (`InvalidData` otherwise). In one `begin_write` tx, verifies comment sits on `(company_id, routine_id, thread_id)` (`None` if missing). On `present`: inserts or clears `removed_at`; `changed` is true only when inserted or revived. On `!present`: sets `removed_at = stamp` where `removed_at IS NULL`; `changed` is `rows_affected == 1`. Reads comment back with summarized reactions before commit |
| `list_open_routine_annotation_threads(&self, company_id: Uuid, routine_id: Uuid) -> StoreResult<Vec<Value>>` | reads open threads for `(company_id, routine_id)` ordered `created_at ASC, id ASC` |
| `remap_open_routine_annotation_threads(&self, company_id: Uuid, routine_id: Uuid, next_revision_id: Option<Uuid>, next_revision_number: i64, updates: &[(Uuid, Value)]) -> StoreResult<Vec<Value>>` | in one `begin_write` tx, updates `current_revision_id`, `current_revision_number`, `anchor_selector_json`, `selected_text`, `prefix_text`, `suffix_text`, `normalized_start`, `normalized_end`, `markdown_start`, `markdown_end`, `anchor_state`, `anchor_confidence`, `anchor_reason`, `updated_at` where `(company_id, routine_id, id)` match |

Reaction summary on each comment: iterate `["done", "check", "thumbs_up", "question"]` over active rows (`removed_at IS NULL`, ordered `created_at ASC, id ASC`). Omit reactions with 0 rows; emit `{"reaction", "count", "reactedByMe", "actors": [{"actorType", "agentId", "userId"}]}` where `reactedByMe` is true when `(actor_type, actor_id) == (viewer_type, viewer_id)`.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 3: routes

In `crates/paperclip-server/src/routes_routine_annotations.rs`, reuse `body_object`, `reject_only_keys` from `crate::routes_cases`; `board_user_id` from `crate::routes_issues`; `ANNOTATION_REACTIONS`, `actor_run_id`, `annotation_actor_fields`, `parse_annotation_body`, `parse_annotation_selector`, `path_uuid`, `value_uuid` from `crate::routes_mcp4`; and `document_anchors::{verify_anchor, remap_anchor}`.

| Route | Handler & Answer |
|---|---|
| `GET /api/routines/{id}/description/annotations` | 200 array of threads (`comments` only when `includeComments` is `"true"` or `"1"`). `status`: `"resolved"`, `"all"`, else `"open"` |
| `POST /api/routines/{id}/description/annotations` | 201 created thread with `"comments": [comment]` and activity |
| `GET /api/routines/{id}/description/annotations/{threadId}` | 200 thread with `"comments"`, or 404 `"Annotation thread not found"` |
| `PATCH /api/routines/{id}/description/annotations/{threadId}` | 200 thread (no `"comments"`), activity when status changed |
| `POST /api/routines/{id}/description/annotations/{threadId}/comments` | 201 comment with `"reactions": []` and activity |
| `PUT /api/routines/{id}/description/annotations/{threadId}/comments/{commentId}/reactions/{reaction}` | 200 comment with `"reactions"`, activity when `changed` |
| `DELETE /api/routines/{id}/description/annotations/{threadId}/comments/{commentId}/reactions/{reaction}` | 200 comment with `"reactions"`, activity when `changed` |

**Shapes.** Missing optional fields are explicit `null`.
- Thread: `{"id", "companyId", "issueId": null, "routineId", "caseId": null, "documentId": null, "documentKey": "description", "status", "anchorState", "anchorConfidence", "anchorReason", "originalRevisionId", "originalRevisionNumber", "currentRevisionId", "currentRevisionNumber", "selectedText", "prefixText", "suffixText", "normalizedStart", "normalizedEnd", "markdownStart", "markdownEnd", "anchorSelector", "createdByAgentId", "createdByUserId", "createdByRunId", "resolvedByAgentId", "resolvedByUserId", "resolvedAt", "createdAt", "updatedAt"}` (plus `"comments"` where listed above).
- Comment: `{"id", "companyId", "threadId", "issueId": null, "routineId", "caseId": null, "documentId": null, "body", "authorType", "authorAgentId", "authorUserId", "createdByRunId", "issueCommentId": null, "reactions", "createdAt", "updatedAt"}`.

**Rights**, in this order, on all seven routes before reading any body:

| Caller | Answer |
|---|---|
| nobody signed in (`Actor::None`) | 401 `authentication required` |
| malformed `{id}`, unknown routine, or unreachable company | 404 (via `path_uuid` + `actor.require_company(company_id)?`) |
| agent of another company | 404 (from `actor.require_company`) |
| agent of this company, not `assigneeAgentId` | 403 `only the board or the assigned agent may do this` |
| agent of this company, matching `assigneeAgentId` | allowed |
| viewer of this company | 200 on `GET`; 403 `Viewer access is read-only` on writes (from `actor.require_company`) |
| member, administrator, local board | allowed |

**Body & parameter checks.** Validation errors use `ApiError::validation` (422) except stale revision (409 `ApiError::conflict`).
- `POST .../annotations`: `body_object` -> `reject_only_keys` (`baseRevisionId`, `baseRevisionNumber`, `selector`, `body`, `issueCommentId`) -> `baseRevisionId` required UUID (`missing or invalid required field: baseRevisionId` / `field baseRevisionId must be a UUID`) -> `baseRevisionNumber` positive integer (`field baseRevisionNumber must be a positive integer`) -> `parse_annotation_selector` -> `parse_annotation_body` (`issueCommentId` accepted-ignored, forced `null`). If `latestRevisionId != Some(baseRevisionId)` or `latestRevisionNumber != baseRevisionNumber`, return 409 `"Annotation anchor requires the current document revision"`. Call `document_anchors::verify_anchor(&latest_body, &selector)?`.
- `POST .../comments`: `body_object` -> `reject_only_keys` (`body`, `issueCommentId`) -> `parse_annotation_body`; check thread exists -> 404 `"Annotation thread not found"`.
- `PATCH .../annotations/{threadId}`: `body_object` -> `reject_only_keys` (`status`); `None` or `null` -> 422 `"At least one field must be provided"`; anything other than `"open"` or `"resolved"` -> 422 `"field status must be open or resolved"`; missing thread -> 404 `"Annotation thread not found"`.
- `PUT` / `DELETE .../reactions/{reaction}`: check `ANNOTATION_REACTIONS.contains(&reaction.as_str())`, else 422 `"Invalid reaction"`. Verify thread exists (`404 "Annotation thread not found"`), then reaction op (`404 "Annotation comment not found"` when comment missing).

**Activity**, best-effort after commit (`entityType: "routine"`, `entityId: routine_id`, `runId: actor_run_id(&actor)`):

| Event | Action | Details |
|---|---|---|
| thread created | `routine.document_annotation_thread_created` | `key`, `documentKey` (`"description"`), `documentId`: `null`, `threadId`, `commentId`, `revisionNumber`, `quote` (first 240 chars) |
| comment added | `routine.document_annotation_comment_added` | `key`, `documentKey`, `threadId`, `commentId`, `bodySnippet` (first 120 chars) |
| resolved / reopened | `routine.document_annotation_thread_resolved` / `_reopened` | `key`, `documentKey`, `documentId`: `null`, `threadId`, `status` |
| reaction added / removed | `routine.document_annotation_comment_reaction_added` / `_removed` | `key`, `documentKey`, `documentId`: `null`, `threadId`, `commentId`, `reaction` |

Also export `pub(crate) async fn remap_open_routine_annotations(state: &AppState, company_id: Uuid, routine_id: Uuid, next_revision_id: Option<Uuid>, next_revision_number: i64, previous_body: &str, next_body: &str) -> Result<(), ApiError>` modeled on `remap_open_case_annotations`.

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_routine_annotations;` next to `routes_routines`, `.merge(routes_routine_annotations::routes())` after `routes_routines::routes()`, and 4 description entries after `/api/routines/{id}/runs`.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4: tests

In `routes_routine_annotations.rs` (copy setup from `routes_workspace_preferences.rs`; create routines via `POST /api/companies/{cid}/routines` or `store.create_routine`, seed `description` on `routines` and `routine_revisions` if needed, and fetch `latestRevisionId`/`latestRevisionNumber` via `store.get_routine_annotation_target`). Use direct handler calls with `Actor` for `viewer`, a second board user, and an assigned vs unassigned agent.

| Test | Expect |
|---|---|
| `create_list_get_comment_resolve_and_reopen` | POST 201, GET list (`status=open|resolved|all`, `includeComments`), GET one, POST comment 201 (`updatedAt` bumps), PATCH resolve & reopen 200, activities recorded |
| `stale_revision_and_bad_anchors_are_refused` | mismatched `baseRevisionId`/`baseRevisionNumber` -> 409; mismatched quote/position -> 422 |
| `bad_bodies_and_reactions_are_refused` | non-object, unknown keys, missing/invalid fields, null/missing `PATCH` status, invalid `{reaction}` -> 422; malformed path UUID -> 404 |
| `reactions_are_idempotent_and_per_viewer` | repeated `PUT` keeps count 1 and writes 1 activity; second user sees `reactedByMe: false` then adds own reaction (count 2); repeated `DELETE` writes 1 activity |
| `scoped_to_company_routine_and_thread` | cross-company routine -> 404; thread under another routine -> 404; comment under another thread -> 404; nothing written |
| `rights_refuse_signed_out_unassigned_and_viewers` | signed out -> 401; unassigned agent -> 403; assigned agent -> allowed; viewer -> 200 GET, 403 writes; cross-company agent -> 404 |
| `remap_open_threads_on_description_update` | `remap_open_routine_annotations` shifts open thread positions and marks missing text `orphaned`, leaving resolved threads untouched |
| `deleting_routine_cascades_notes` | `DELETE FROM routines WHERE id = ?` removes threads, comments, and reactions |

Check: `cargo test -j 8 -p paperclip-server --lib routes_routine_annotations`, then `cargo fmt --all` and clippy from the guide.

## Differences from the original

- Dedicated `routine_annotation_*` tables instead of `document_annotation_*` + `routine_documents` (`documents`), so `documentId` is `null`.
- 404 instead of 403 for unreachable companies and malformed path UUIDs; 422 instead of 400 for invalid `{reaction}` and validation errors, matching `routes_case_annotations.rs`.
- `issueCommentId` is accepted-ignored and forced `null`; `agentActsForRoutinePerson` fallback is omitted until run-identity lands.
- No-op `PATCH` and reactions do not log duplicate activity; `remap_open_routine_annotations` is provided for P10/future description updates (`routes_routines.rs` is unchanged here).

For the coordinator's check: `server/src/routes/routines.ts` (lines 278–484), `server/src/services/document-annotations.ts`, `packages/shared/src/validators/document-annotation.ts`, and `server/src/__tests__/routine-document-annotation-routes.test.ts`.
