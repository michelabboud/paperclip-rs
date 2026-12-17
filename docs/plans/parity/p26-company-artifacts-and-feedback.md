# P26: company artifacts and feedback traces

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 2 routes, 6 tables (idempotent wave 2 + P03 substrate), 2 new files.

**Goal.** List a company's artifacts (agent documents, starred documents, attachment-backed work products, direct agent attachments) with filters, task grouping, and cursor paging, and list a company's feedback traces with filters. Nobody sees records from unreadable tasks or other companies.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (handlers, errors, test setup) and `get_workspace_preference` in `crates/paperclip-db/src/lib.rs` (store queries).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_company_artifacts_and_feedback.sql` | new. The coordinator tells you the number NNNN |
| `crates/paperclip-db/src/lib.rs` | one migration entry; the row types of step 2 next to `WorkspacePreferenceRow`; the functions of step 2 at the end of the `impl Store` block that holds `set_workspace_preference` |
| `crates/paperclip-server/src/routes_company_artifacts_feedback.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, 2 entries in the API description list |
| `crates/paperclip-db/tests/phase13_store.rs` | one line for your migration at the end of the ordered list, and the length one higher |

## Step 1: migration

`companies`, `agents`, `projects`, `issues`, `issue_comments`, `heartbeat_runs`, `execution_workspaces`, `workspace_runtime_services`, `documents`, `issue_documents`, and `project_access_members` already exist. Create the remaining tables with `IF NOT EXISTS` so this plan runs standalone or alongside P03 / wave 2:

```sql
-- Artifacts (work products, assets, attachments, starred documents) and feedback traces.
CREATE TABLE IF NOT EXISTS document_memberships (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  starred_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, document_id)
);
CREATE TABLE IF NOT EXISTS assets (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  provider TEXT NOT NULL,
  object_key TEXT NOT NULL,
  content_type TEXT NOT NULL,
  byte_size INTEGER NOT NULL,
  sha256 TEXT NOT NULL,
  original_filename TEXT,
  created_by_agent_id TEXT REFERENCES agents (id),
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, object_key)
);
CREATE TABLE IF NOT EXISTS issue_attachments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  asset_id TEXT NOT NULL REFERENCES assets (id) ON DELETE CASCADE,
  issue_comment_id TEXT REFERENCES issue_comments (id) ON DELETE SET NULL,
  originating_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  issue_level INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (asset_id)
);
CREATE INDEX IF NOT EXISTS issue_attachments_company_issue_idx ON issue_attachments (company_id, issue_id);
CREATE TABLE IF NOT EXISTS issue_work_products (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE SET NULL,
  runtime_service_id TEXT REFERENCES workspace_runtime_services (id) ON DELETE SET NULL,
  type TEXT NOT NULL,
  provider TEXT NOT NULL,
  external_id TEXT,
  title TEXT NOT NULL,
  url TEXT,
  status TEXT NOT NULL,
  review_state TEXT NOT NULL DEFAULT 'none',
  is_primary INTEGER NOT NULL DEFAULT 0,
  health_status TEXT NOT NULL DEFAULT 'unknown',
  summary TEXT,
  metadata TEXT,
  source_trust TEXT,
  created_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS issue_work_products_company_updated_idx ON issue_work_products (company_id, updated_at);
CREATE TABLE IF NOT EXISTS feedback_votes (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  author_user_id TEXT NOT NULL,
  vote TEXT NOT NULL,
  reason TEXT,
  shared_with_labs INTEGER NOT NULL DEFAULT 0,
  shared_at TEXT,
  consent_version TEXT,
  redaction_summary TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, target_type, target_id, author_user_id)
);
CREATE TABLE IF NOT EXISTS feedback_exports (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  feedback_vote_id TEXT NOT NULL REFERENCES feedback_votes (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  project_id TEXT REFERENCES projects (id) ON DELETE SET NULL,
  author_user_id TEXT NOT NULL,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  vote TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'local_only',
  destination TEXT,
  export_id TEXT,
  consent_version TEXT,
  schema_version TEXT NOT NULL DEFAULT 'paperclip-feedback-envelope-v2',
  bundle_version TEXT NOT NULL DEFAULT 'paperclip-feedback-bundle-v2',
  payload_version TEXT NOT NULL DEFAULT 'paperclip-feedback-v1',
  payload_digest TEXT,
  payload_snapshot TEXT,
  target_summary TEXT NOT NULL,
  redaction_summary TEXT,
  attempt_count INTEGER NOT NULL DEFAULT 0,
  last_attempted_at TEXT,
  exported_at TEXT,
  failure_reason TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (feedback_vote_id)
);
CREATE INDEX IF NOT EXISTS feedback_exports_company_created_idx ON feedback_exports (company_id, created_at);
```

Check: `cargo test -j 8 -p paperclip-db` passes.

## Step 2: store functions

Use the private helpers near the top of `crates/paperclip-db/src/lib.rs`: `text`, `opt_text`, `int`, `opt_json`, `parse_uuid`, `fmt_time`, `parse_time`. Add next to `WorkspacePreferenceRow`:

```rust
#[derive(Debug, Clone)]
pub struct ArtifactDocumentRow {
    pub document_id: String, pub issue_id: String, pub issue_identifier: Option<String>, pub issue_title: String,
    pub project_id: Option<String>, pub project_name: Option<String>, pub key: String, pub title: Option<String>,
    pub latest_body: String, pub created_by_agent_id: Option<String>, pub created_by_agent_name: Option<String>,
    pub updated_at: String, pub starred_at: Option<String>,
}
#[derive(Debug, Clone)]
pub struct ArtifactWorkProductRow {
    pub work_product_id: String, pub issue_id: String, pub issue_identifier: Option<String>, pub issue_title: String,
    pub project_id: Option<String>, pub project_name: Option<String>, pub title: String, pub summary: Option<String>,
    pub metadata: Option<Value>, pub created_by_agent_id: Option<String>, pub created_by_agent_name: Option<String>,
    pub updated_at: String,
}
#[derive(Debug, Clone)]
pub struct ArtifactAttachmentRow {
    pub attachment_id: String, pub issue_id: String, pub issue_identifier: Option<String>, pub issue_title: String,
    pub project_id: Option<String>, pub project_name: Option<String>, pub content_type: String,
    pub original_filename: Option<String>, pub created_by_agent_id: Option<String>,
    pub created_by_agent_name: Option<String>, pub updated_at: String,
}
#[derive(Debug, Clone)]
pub struct ArtifactIssueNode {
    pub id: Uuid, pub parent_id: Option<Uuid>, pub identifier: Option<String>, pub title: String, pub updated_at: String,
}
#[derive(Debug, Clone)]
pub struct FeedbackTraceRow {
    pub id: String, pub company_id: String, pub feedback_vote_id: String, pub issue_id: String,
    pub project_id: Option<String>, pub issue_identifier: Option<String>, pub issue_title: String,
    pub author_user_id: String, pub target_type: String, pub target_id: String, pub vote: String,
    pub status: String, pub destination: Option<String>, pub export_id: Option<String>,
    pub consent_version: Option<String>, pub schema_version: String, pub bundle_version: String,
    pub payload_version: String, pub payload_digest: Option<String>, pub payload_snapshot: Option<Value>,
    pub target_summary: Value, pub redaction_summary: Option<Value>, pub attempt_count: i64,
    pub last_attempted_at: Option<String>, pub exported_at: Option<String>, pub failure_reason: Option<String>,
    pub created_at: String, pub updated_at: String,
}
```

| Function on `Store` | Does |
|---|---|
| `list_company_non_hidden_issue_ids(&self, company_id: Uuid) -> StoreResult<BTreeSet<Uuid>>` | `SELECT id FROM issues WHERE company_id = ? AND hidden_at IS NULL` |
| `readable_agent_issues(&self, company_id: Uuid, agent_id: Uuid, responsible_user_id: &str, issue_ids: &BTreeSet<Uuid>) -> StoreResult<BTreeSet<Uuid>>` | chunks of 500: keeps issues where `(i.visibility = 'open' OR i.assignee_agent_id = ?)` and `(COALESCE(p.visibility, 'open') <> 'private' OR EXISTS (SELECT 1 FROM project_access_members a WHERE a.company_id = i.company_id AND a.project_id = p.id AND a.subject_type = 'agent' AND a.subject_id = ?))`; if `Uuid::parse_str(responsible_user_id.trim())` succeeds, intersects with `self.readable_tree_issues(company_id, &tree_control::TreeControlActor { user_id: uid.to_string(), instance_admin: false }, &set).await?` |
| `list_artifact_documents(&self, company_id: Uuid, starred_user_id: Option<&str>, project_id: Option<Uuid>, agent_id: Option<Uuid>, group_issue_id: Option<Uuid>, q_like: Option<&str>, allowed_issues: Option<&BTreeSet<Uuid>>, fetch_limit: usize) -> StoreResult<Vec<ArtifactDocumentRow>>` | joins `issue_documents`, `documents`, `issues` (`i.hidden_at IS NULL`), left joins `projects`, `agents ca`, `agents ua`, and (when `starred_user_id` is `Some`) `document_memberships m` on `m.user_id = ? AND m.starred_at IS NOT NULL`. When `starred_user_id` is `None`: requires `(d.created_by_agent_id IS NOT NULL OR d.updated_by_agent_id IS NOT NULL)` and `id_doc.key NOT IN ('continuation-summary', 'pipeline-case-body')`. Uses `LOWER(...) LIKE LOWER(?) ESCAPE '\'` on `COALESCE(d.title,'')`, `d.latest_body`, `COALESCE(i.identifier,'')`, `i.title`. Orders by `COALESCE(m.starred_at, d.updated_at) DESC, d.id DESC`, filters by `allowed_issues` and truncates to `fetch_limit` |
| `list_artifact_work_products(&self, company_id: Uuid, project_id: Option<Uuid>, group_issue_id: Option<Uuid>, q_like: Option<&str>, allowed_issues: Option<&BTreeSet<Uuid>>) -> StoreResult<Vec<ArtifactWorkProductRow>>` | joins `issue_work_products wp`, `issues i` (`i.hidden_at IS NULL`), left joins `projects p`, `heartbeat_runs r` (`r.company_id = wp.company_id`), `agents a` (`a.company_id = wp.company_id`). Filters `wp.company_id = ? AND wp.type = 'artifact' AND wp.provider = 'paperclip'`, optional `project_id`, `group_issue_id`, `q_like` on `wp.title`, `COALESCE(wp.summary,'')`, `COALESCE(i.identifier,'')`, `i.title`. Orders `wp.updated_at DESC, wp.id DESC`; filters `allowed_issues` |
| `list_artifact_attachments(&self, company_id: Uuid, project_id: Option<Uuid>, agent_id: Option<Uuid>, group_issue_id: Option<Uuid>, q_like: Option<&str>, allowed_issues: Option<&BTreeSet<Uuid>>) -> StoreResult<Vec<ArtifactAttachmentRow>>` | joins `issue_attachments ia`, `assets a` (`a.company_id = ia.company_id`), `issues i` (`i.company_id = ia.company_id AND i.hidden_at IS NULL`), left joins `projects p`, `agents ag` (`ag.company_id = a.company_id`). Filters `ia.company_id = ? AND ia.issue_comment_id IS NULL AND a.created_by_agent_id IS NOT NULL`, optional `project_id`, `agent_id`, `group_issue_id`, `q_like` on `COALESCE(a.original_filename,'')`, `COALESCE(i.identifier,'')`, `i.title`. Orders `ia.updated_at DESC, ia.id DESC`; filters `allowed_issues` |
| `load_artifact_issue_nodes(&self, company_id: Uuid, seed_ids: &BTreeSet<Uuid>, allowed_issues: Option<&BTreeSet<Uuid>>) -> StoreResult<BTreeMap<Uuid, ArtifactIssueNode>>` | walks `parent_id` chains in `issues` (`company_id = ? AND id IN (...)`), keeping only rows allowed by `allowed_issues` |
| `list_feedback_traces(&self, company_id: Uuid, issue_id: Option<&str>, project_id: Option<&str>, target_type: Option<&str>, vote: Option<&str>, status: Option<&str>, from: Option<&str>, to: Option<&str>, shared_only: bool, allowed_issues: Option<&BTreeSet<Uuid>>) -> StoreResult<Vec<FeedbackTraceRow>>` | joins `feedback_exports fe` and `issues i` (`fe.issue_id = i.id AND fe.company_id = i.company_id`). Filters `fe.company_id = ?`, optional exact matches, `fe.created_at >= ?`, `fe.created_at <= ?`, `shared_only` (`fe.status <> 'local_only'`), `allowed_issues`. Orders `fe.created_at DESC, fe.id DESC` |

Check: `cargo check -j 8 -p paperclip-db`.

## Step 3: routes

User id: use `crate::routes_issues::board_user_id(&actor)`.

**Rights** (checked before query validation):

| Caller | `GET /api/companies/{cid}/artifacts` | `GET /api/companies/{cid}/feedback-traces` |
|---|---|---|
| nobody signed in | 401 (`require_company`) | 401 (`require_board`) |
| agent of this company | allowed (`require_company`); `starred=true` returns empty; sees only open or assigned/granted tasks | 403 `board access required` (`require_board`) |
| agent of another company | 404 (`require_company`) | 403 `board access required` (`require_board`) |
| `{cid}` not UUID, unknown, or unreachable | 404 (`parse` + `require_company` + `get_company`) | 404 (`parse` + `require_company` + `get_company`) |
| viewer, member, administrator, local board | allowed; sees artifacts on tasks they can read and own `starred` docs | allowed; sees traces on tasks they can read |

**Readability helper:** for `Actor::Board { instance_admin: true, .. }` pass `allowed_issues = None`. Otherwise collect `list_company_non_hidden_issue_ids(cid)`: for `Actor::Board` call `crate::routes_tree_control::tree_board_actor(&actor)` + `state.store.readable_tree_issues(cid, &board, &ids)`; for `Actor::Agent { agent_id, responsible_user_id, .. }` call `state.store.readable_agent_issues(cid, *agent_id, responsible_user_id, &ids)`.

### `GET /api/companies/{cid}/artifacts`

**Query params** (invalid -> 400 `{"error": "…"}` via `ApiError::bad_request`):
- `kind`: `"image" | "video" | "text" | "document" | "file" | "all"` (default `"all"`). Text: `kind must be image, video, text, document, file, or all`.
- `projectId`, `agentId`, `groupIssueId`: optional UUID (`projectId must be a UUID`, etc.).
- `q`: optional string, trimmed (empty becomes `None`), max 160 chars (`q must be at most 160 characters`).
- `groupBy`: `"none" | "task" | "parent_task"` (default `"none"`; `groupBy must be none, task, or parent_task`).
- `starred`: `"true"` -> `true`, `"false"` or absent -> `false`, else 400 `starred must be a boolean`.
- `limit`: integer 1..=100, default 30 (`limit must be an integer between 1 and 100`).
- `cursor`: optional non-empty base64url JSON (`URL_SAFE_NO_PAD`) `{"updatedAt":"...","id":"..."}` where `updatedAt` parses via `OffsetDateTime::parse(..., &Rfc3339)`. Empty string or decode error -> 400 `Invalid artifacts cursor`.

**Behavior:**
- If `starred` is `true` and actor is not `Actor::Board`, return `200 {"artifacts": [], "nextCursor": null}`.
- `fetch_limit = if groupBy == "none" { limit + 1 } else { 1000 }`.
- Classify `mediaKind` from lowercase `contentType`: `image/*` -> `"image"`; `video/*` -> `"video"`; `text/*`, `application/json`, `application/xml`, `application/markdown`, `*+json`, `*+xml` -> `"text"`; else fallback (`"document"` for docs, `"file"` for attachments/attachment-backed work products, `"empty"` for non-attachment work products).
- Normalize `previewText` (max 280 chars): strip ```` ```...``` ````, unwrap `` `code` ``, drop `![...](...)`, unwrap `[label](url)` to `label`, replace `#>*_-~|` with space, collapse whitespace; empty -> `null`. (Attachment `previewText` is `null`.)
- Dedupe work product attachments: from `list_artifact_work_products` (before `agentId` filter), collect `metadata["attachmentId"]` matching `kind`/`projectId`/`q`/`groupIssueId` (up to `fetch_limit`) plus valid attachment-backed rows (`attachmentId` UUID, non-empty `contentType`, non-negative int `byteSize`, `contentPath == "/api/attachments/{attachmentId}/content"`, `openPath == contentPath`, `downloadPath == "{contentPath}?download=1"`), then filter work products by `kind` and `agentId` (up to `fetch_limit`) and omit any attachment whose id is in that dedupe set.
- `href`: use `crate::services::skill_scan::encode_uri_component`: `"/{prefix}/issues/{id_or_uuid}#{anchor}"` where anchor is `document-{key}`, `work-product-{id}`, or `attachment-{id}`.
- Sort merged artifacts by `(sort_date DESC, id DESC)` where `sort_date` is `starred_at` for starred docs and `updated_at` otherwise.
- Each artifact JSON has keys: `"id"`, `"source"` (`"document"|"attachment"|"work_product"`), `"mediaKind"`, `"title"`, `"previewText"`, `"contentType"`, `"contentPath"`, `"openPath"`, `"downloadPath"`, `"issue": {"id","identifier","title"}`, `"project": {"id","name"} | null`, `"createdByAgent": {"id","name"} | null`, `"updatedAt"`, `"href"`.
- If `groupBy == "none"`: filter after `cursor`, slice `limit`, encode `nextCursor` if more items exist, return `200 {"artifacts": page, "nextCursor": next_cursor}`.
- If `groupBy` is `"task"` or `"parent_task"`: load `load_artifact_issue_nodes` for artifact issue ids + `groupIssueId`. Root issue for `parent_task` walks `parent_id` up while present in the map (with cycle guard). Group key is `"{groupBy}:{groupIssueId}"`; `previewArtifacts` takes up to 3 artifacts; `mediaKinds` keeps distinct kinds in artifact order; `updatedAt` is the newest artifact `updatedAt` (or group issue's `updated_at` when empty); `href` is `"/{prefix}/artifacts?groupBy=...&groupIssueId=..."` plus non-default `kind`, `projectId`, `agentId`, `q` (via `encode_uri_component`). Sort groups by `(updatedAt DESC, id DESC)`.
  - With `groupIssueId`: if missing/unreadable in nodes map -> `200 {"artifacts": [], "selectedGroup": null, "nextCursor": null}`; else page the group's artifacts by `cursor` and `limit` -> `200 {"artifacts": page, "selectedGroup": group, "nextCursor": next_cursor}`.
  - Without `groupIssueId`: page `groups` by `cursor` and `limit` -> `200 {"artifacts": [], "groups": page, "nextCursor": next_cursor}`.

### `GET /api/companies/{cid}/feedback-traces`

**Query params:** `issueId`, `projectId` (trimmed, empty ignored); `targetType` (`issue_comment | issue_document_revision`, else 400 `targetType must be issue_comment or issue_document_revision`); `vote` (`up | down`, else 400 `vote must be up or down`); `status` (`local_only | pending | sent | failed`, else 400 `status must be local_only, pending, sent, or failed`); `from`, `to` (RFC3339, formatted via `fmt_time` for comparison; invalid -> 400 `Invalid from query value` / `Invalid to query value`); `sharedOnly`, `includePayload` (`"true"` or `"1"` -> `true`, else `false`).

**Answer:** `200` JSON array `[trace, …]` (`created_at DESC, id DESC`), each with keys `"id"`, `"companyId"`, `"feedbackVoteId"`, `"issueId"`, `"projectId"`, `"issueIdentifier"`, `"issueTitle"`, `"authorUserId"`, `"targetType"`, `"targetId"`, `"vote"`, `"status"`, `"destination"`, `"exportId"`, `"consentVersion"`, `"schemaVersion"`, `"bundleVersion"`, `"payloadVersion"`, `"payloadDigest"`, `"payloadSnapshot"` (`null` unless `includePayload=true`), `"targetSummary"` (stored JSON object or fallback `{"label": targetType, "excerpt": null, "authorAgentId": null, "authorUserId": null, "createdAt": null, "documentKey": null, "documentTitle": null, "revisionNumber": null}`), `"redactionSummary"`, `"attemptCount"`, `"lastAttemptedAt"`, `"exportedAt"`, `"failureReason"`, `"createdAt"`, `"updatedAt"`.

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_company_artifacts_feedback;` next to `routes_workspace_preferences`, `.merge(routes_company_artifacts_feedback::routes())` after `routes_workspace_preferences`, and two entries after the `workspace-preferences` ones in the API description list (`&["get"]`).

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4: tests

In `routes_company_artifacts_feedback.rs`, using helpers copied from `routes_workspace_preferences.rs` and SQL inserts for seed rows.

| Test | Expect |
|---|---|
| `artifacts_lists_docs_work_products_and_attachments_with_dedupe` | includes agent docs (excluding `continuation-summary`), direct agent attachments, and `artifact`/`paperclip` work products; excludes user uploads, comment attachments, other companies, and attachments already owned by a work product even past `limit` |
| `artifacts_filters_and_cursor_pagination_work_repeatedly` | `kind`, `projectId`, `agentId`, `q`, `limit`, and `cursor` return deterministic pages across repeated GET calls with no duplicates and no DB writes |
| `artifacts_starred_is_personal_and_empty_for_agents` | `starred=true` returns only the caller's starred docs sorted by `starredAt`; second person sees only theirs; agent gets `[]` |
| `artifacts_grouping_by_task_and_parent_task` | `groupBy=task` and `groupBy=parent_task` build counts, `mediaKinds`, `previewArtifacts` (max 3), `href`, and `selectedGroup`; unknown/foreign `groupIssueId` returns `selectedGroup: null` |
| `artifacts_respects_task_and_project_privacy_for_users_and_agents` | private task/project artifacts hidden from non-owner member/viewer and unassigned agent, shown to owner, admin, local board, and assigned/granted agent |
| `artifacts_bad_queries_are_refused` | bad `kind`, `projectId`, `agentId`, `groupBy`, `groupIssueId`, `starred`, `limit` (0, 101), `q` (>160 chars), and malformed `cursor` all return 400 |
| `feedback_traces_filters_and_payload_toggle` | filters by `issueId`, `projectId`, `targetType`, `vote`, `status`, `from`, `to`, `sharedOnly`; `payloadSnapshot` is `null` unless `includePayload=true`; private-task traces hidden from non-owner; repeated calls identical |
| `feedback_traces_bad_queries_are_refused` | invalid `targetType`, `vote`, `status`, `from`, `to` return 400 |
| `auth_gates_and_other_companies` | anonymous -> 401 on both; own/other agent -> 403 on feedback-traces; other agent -> 404 on artifacts; non-member/unknown/non-UUID company -> 404 on both; viewer/member/admin/local board -> 200 |

Check: `cargo test -j 8 -p paperclip-server --lib routes_company_artifacts_feedback`, then `cargo fmt --all` and clippy.

## Differences from the original

- 404 instead of 403 for unreachable company or cross-company agent on `artifacts`, and 403 `board access required` before company check on `feedback-traces`.
- `issues.harness_kind` does not exist here, so it is omitted.
- Attachment `previewText` is `null` (no blob storage service yet; the attachment wave will wire it).
- `feedback-traces` also filters by issue readability so private tasks stay hidden.

For the coordinator's check: `server/src/routes/companies.ts` lines 424 and 503, `services/company-artifacts.ts`, `services/feedback.ts`, `packages/shared/src/validators/artifact.ts`, and `__tests__/company-artifacts-service.test.ts`.
