# W2-05: work products and Markdown review documents

Builder: strong — opt-in GitHub reads and attachment-backed document materialization cross network and storage boundaries.
For the builder: read `docs/guides/small-model-lanes.md` first. Size: 6 routes, 1 table, 2 new files.
Production mode. Protect task deliverables and review text from cross-company and cross-task access. Recheck issue visibility and mutation authority, derive run and trust attribution on the server, validate attachment provenance, and limit provider requests to a fixed destination.

**Goal.** List, register, edit and remove work products, list pull requests across readable issues, and materialize a review document for a Markdown attachment. Build the database-backed portion first. Finish attachment cases against W2-07's authorized reader when that lane lands. W2-08 can consume the stored work-product list as soon as step 3 lands.

**Copy from** `crates/paperclip-server/src/routes_mcp4.rs` for authenticated handlers, issue and document guards, revision writes, and in-memory tests.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_issue_work_products.sql` | New. Coordinator assigns the number at integration. |
| `crates/paperclip-db/src/lib.rs` | Append the migration tuple to `MIGRATIONS` and add the store methods after `get_issue_document_by_key`'s store section. |
| `crates/paperclip-db/tests/phase13_store.rs` | Append the ordered migration assertion and increment length in `fresh_migrate_applies_0001_through_0059_in_order` or its current successor. |
| `crates/paperclip-server/src/routes_work_products.rs` | New module with handlers, shared issue reader, provider reference parsing and tests. |
| `crates/paperclip-server/src/routes_mcp4.rs` | Expose `require_write_access` and add the review-document helper in step 5. |
| `crates/paperclip-server/src/services/skill_github_http.rs` | Add the bounded public GitHub lookup in step 4. |
| `crates/paperclip-server/src/error.rs` | Add `PayloadTooLarge(String)` and `UnsupportedMediaType(String)` with matching constructors, statuses 413/415 and normal JSON error strings. |
| `crates/paperclip-server/src/lib.rs` | Add `pub mod routes_work_products;` after `routes_mcp4`, merge after it in `app`, and add four addresses to `ROUTE_CATALOG` after the issue document entries. Group methods sharing an address. |

The coordinator serializes changes to the migration list and route catalog, and starts the next authorized step as soon as its inputs are accepted. W2-07 owns attachment storage. All route tests use in-memory fixtures and fake the provider.

## Step 1 — migration

```sql
CREATE TABLE IF NOT EXISTS issue_work_products (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
  project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
  execution_workspace_id TEXT REFERENCES execution_workspaces(id) ON DELETE SET NULL,
  runtime_service_id TEXT REFERENCES workspace_runtime_services(id) ON DELETE SET NULL,
  type TEXT NOT NULL CHECK (type IN ('preview_url','runtime_service','pull_request','branch','commit','artifact','document')),
  provider TEXT NOT NULL CHECK (length(provider) > 0),
  external_id TEXT,
  title TEXT NOT NULL CHECK (length(title) > 0),
  url TEXT,
  status TEXT NOT NULL DEFAULT 'active'
    CHECK (status IN ('active','ready_for_review','approved','changes_requested','merged','closed','failed','archived','draft')),
  review_state TEXT NOT NULL DEFAULT 'none'
    CHECK (review_state IN ('none','needs_board_review','approved','changes_requested')),
  is_primary INTEGER NOT NULL DEFAULT 0 CHECK (is_primary IN (0,1)),
  health_status TEXT NOT NULL DEFAULT 'unknown' CHECK (health_status IN ('unknown','healthy','unhealthy')),
  summary TEXT,
  metadata TEXT,
  source_trust TEXT,
  created_by_run_id TEXT REFERENCES heartbeat_runs(id) ON DELETE SET NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS issue_work_products_company_issue_type_idx
  ON issue_work_products (company_id, issue_id, type);
CREATE INDEX IF NOT EXISTS issue_work_products_company_execution_workspace_type_idx
  ON issue_work_products (company_id, execution_workspace_id, type);
CREATE INDEX IF NOT EXISTS issue_work_products_company_provider_external_id_idx
  ON issue_work_products (company_id, provider, external_id);
CREATE INDEX IF NOT EXISTS issue_work_products_company_updated_idx
  ON issue_work_products (company_id, updated_at);
CREATE UNIQUE INDEX IF NOT EXISTS issue_work_products_primary_uq
  ON issue_work_products (company_id, issue_id, type) WHERE is_primary = 1;
CREATE UNIQUE INDEX IF NOT EXISTS issue_work_products_run_attachment_uq
  ON issue_work_products (company_id, issue_id, external_id, created_by_run_id)
  WHERE type = 'artifact' AND provider = 'paperclip' AND external_id IS NOT NULL AND created_by_run_id IS NOT NULL;
```

Check with `cargo test -j 8 -p paperclip-db`.

## Step 2 — store

All DTOs use exactly `id, companyId, issueId, projectId, executionWorkspaceId, runtimeServiceId, type, provider, externalId, title, url, status, reviewState, isPrimary, healthStatus, summary, metadata, sourceTrust, createdByRunId, createdAt, updatedAt`. Absent optional values are null. Parse JSON text for metadata and trust. `isPrimary` is a JSON boolean. Use explicit columns. The validated camelCase field map in the signatures contains only the writable keys from step 3, plus internal `sourceTrust` set by the server.

| New method on `Store` | Behavior |
|---|---|
| `get_issue_work_product(&self, id: Uuid) -> StoreResult<Option<Value>>` | Look up ID. Route rechecks company and parent before exposing anything. |
| `list_issue_work_products(&self, cid: Uuid, issue_id: Uuid) -> StoreResult<Vec<Value>>` | Filter by both IDs, sort primary DESC, updatedAt DESC, id ASC. For runtime-service products with a service ID, scoped lookup in `workspace_runtime_services`: live URL wins when non-null, status becomes closed if missing or not running, health is healthy only when running and healthy, else unhealthy. This is a response projection. |
| `list_issue_pull_requests(&self, cid: Uuid, ids: &[Uuid]) -> StoreResult<BTreeMap<Uuid, Vec<Value>>>` | Initialize an empty array per passed ID. Bound IDs in a `QueryBuilder<sqlx::Any>`, select same-company pull requests, same order as above. Empty IDs returns an empty map. |
| `work_product_agent_issue_readable(&self, cid: Uuid, issue_id: Uuid, agent_id: Uuid, user_id: Option<&str>) -> StoreResult<bool>` | Select existence of same-company issue where visibility is `open`, agent is assignee or creator, or nonempty verified responsible user is issue creator, assignee or responsible user. Project and chat checks stay at the route. |
| `write_issue_work_product(&self, issue: &Issue, id: Option<Uuid>, expected_product: Option<&Value>, fields: &Map<String, Value>, actor_type: &str, actor_id: &str, authenticated_run_id: Option<Uuid>) -> StoreResult<Option<Value>>` | Create with fresh ID when id is absent, else update scoped row or return None. Record activity inside the same transaction. |
| `delete_issue_work_product(&self, issue: &Issue, id: Uuid, actor_type: &str, actor_id: &str, authenticated_run_id: Option<Uuid>) -> StoreResult<Option<Value>>` | Delete and return the scoped row and record activity atomically. Missing row returns None. |

For each write use `self.begin_write().await?`. Before reading the affected row, lock the owning issue on PostgreSQL using `SELECT id FROM issues WHERE company_id = ? AND id = ? FOR UPDATE`. Use the same SELECT without `FOR UPDATE` when `self.sqlite`; `begin_write` already holds the writer slot. Missing issue returns None. Read it again with `get_issue_on` inside the transaction. If its projection differs from the authorized issue snapshot, abort with 409 `Issue changed while updating work products`. Locate update/deletion rows by company, issue, ID while locked. On PATCH read the current scoped product again and perform all effective-field checks under the same lock. Pass the observed product for every PATCH and None on POST. If a supplied snapshot no longer matches, return 409 `Work product changed while updating it`. Omitted fields retain old values and null clears only nullable fields. On POST use the request's `projectId` or the issue's project, and defaults from step 3. Check non-null project, execution workspace and runtime service belong to the same company in the transaction. Named runtime services must be bound to this issue or to the chosen workspace. Reject an explicit different issue binding. Use `StoreError::InvalidData` with the field name, mapped to the fixed 422 text in step 3.

If the effective product is primary, demote the other primary in its **destination** company/issue/type before the insert or update, set the demoted row's `updated_at`, and exclude the product's own ID. A type change with inherited primary status uses the new type. Do not promote a replacement on delete. Read back before commit. Use `fmt_time(now())` and `new_id()`. On repeated canonical attachment POST with the same issue, attachment and verified run ID, update that row in place, retaining ID and createdAt; response stays 201. If a PATCH would collide with that registration key, answer 409 `Work product attachment is already registered for this run`.

Insert the activity with the same bound columns as `Store::log_activity` inside the transaction. Use entity type `issue`, entity ID the issue ID, and agent ID only for an agent actor. Actions are `issue.work_product_created` with `{workProductId,type,provider}`, `issue.work_product_updated` with `{workProductId,changedKeys}` (sorted supplied recognized public keys), and `issue.work_product_deleted` with `{workProductId,type}`. Repeated attachment creates record the create action. Failed transactions and repeated deletes produce no extra activity.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 3 — routes, rights and validation

| Route | Success |
|---|---|
| `GET /api/companies/{cid}/issues/pull-request-work-products` | 200 `{"workProductsByIssueId":{"<readable UUID>":[<products>]}}`, `Cache-Control: private, no-store`. Include each readable requested issue even when empty. Omit missing, foreign and unreadable issues. |
| `GET /api/issues/{id}/work-products` | 200 array, default stored metadata plus runtime reconciliation. Only `refreshPullRequests=true` asks for step 4. |
| `POST /api/issues/{id}/work-products` | 201 product. |
| `PATCH /api/work-products/{id}` | 200 product. |
| `DELETE /api/work-products/{id}` | 200 removed product. Repeat gives 404 `Work product not found`. |
| `POST /api/issues/{id}/work-products/{workProductId}/review-document` | 201 on document creation, 200 on existing document or appended revision. Step 5 supplies the exact document DTO and pre-W2-07 behavior. |

Add `pub(crate) async fn work_product_read_exposure(state: &AppState, actor: &Actor, issue: &Issue) -> Result<Exposure, ApiError>` and reuse it in W2-08. First reject anonymous and wrong company. Board visibility uses `tree_board_actor` and `readable_tree_issues` after verifying the issue belongs to the company. For an agent, apply `work_product_agent_issue_readable` and the existing `services::skill_access::readable_project_ids` to a non-null project. If the issue has a conversation agent, allow only the owning board principal or the conversation agent/agent with the exact nonempty responsible user of that chat, as in the recent-comments participant test and the board owner rule in W2-04. Reject a nil non-local board identity for a chat. Then call `services::trust_preset::reader_exposure` with `IssueTrustContext` from `routes_mcp4.rs`. Map `TrustDeny.reason == "store_error"` to 500 `internal server error` and log detail only on the server. For other denials use 403 `Issue access denied by trust policy`. Bulk routes omit denied rows and propagate internal errors. Never skip a check for administrator keys scoped to a different company.

For `Exposure::Redact`, omit quarantined product rows (use `is_low_trust_quarantined` on `sourceTrust`). Add `pub(crate) async fn read_work_products(state: &AppState, issue: &Issue, exposure: Exposure) -> Result<Vec<Value>, ApiError>` for the stored-only list, used by W2-08. Apply that same row mask to the batch and credential masking with `paperclip_domain::redaction::redact_value` to all product responses. Writes require `actor.require_company` after concealing missing/unreadable targets, then `routes_mcp4::require_write_access`. All writes call `resolve_document_write_source_trust` with the same `IssueTrustContext` and actor as document writes. Map trust failures on writes the same way. Only a server-derived stamp is stored. Non-low-trust PATCH preserves a prior stamp. Update, deletion and materialization of a quarantined product by a redacted reader are concealed.

Identify company by UUID and resolve issue paths by canonical UUID or uppercase identifier. For PATCH/DELETE look up UUID product then parent, ensuring same company before returning any information. For review require product same issue and company. 404 texts are `resource not found` for malformed or inaccessible company UUID, `Issue not found` for missing/unreadable issue paths, `Work product not found` for missing, malformed, mismatched or unreadable product IDs. Normalize hidden and missing to the same text for the address. Unforeseen failures return 500 `internal server error`.

| Caller | Reads | Writes |
|---|---|---|
| Nobody signed in | 401 `authentication required` | Same |
| Agent of this company | Readable issue and trust filters | Only readable unassigned or own issue, with the run checks below. Other assignee gives 403 `agent is not the assignee of this issue`. |
| Agent of another company | 404 or omitted from an otherwise readable batch | 404 |
| Viewer | Readable rows | 403 `Viewer access is read-only` |
| Member | Readable rows | Allowed on readable issue after run checks |
| Administrator | Readable rows within key scope | Allowed on readable issue after run checks |
| Local board | Readable rows | Allowed under the same issue and run checks |

Batch requires one `issueIds` query key. Take `OriginalUri(uri)` and call `Query::<PullRequestQuery>::try_from_uri(&uri)` after authorization. Add `PullRequestQuery` with a required `issue_ids: String`, rename it `issueIds` with Serde, and allow unknown fields. Serde rejects a duplicate `issueIds`. Value is 1–100 comma-separated hyphenated UUIDs, each without surrounding spaces. Normalize lowercase and dedupe. Bad input is 400 `issueIds must contain one to 100 comma-separated UUIDs`. Rust has no task bridge actor. Unknown opaque keys get 401 `invalid key` from auth and an invalid JWT gets 401 `invalid run token`. A normal authenticated run token remains an agent.

POST/PATCH accept a JSON object. Use `Result<Json<Value>, JsonRejection>` last and check it after rights. Map an extractor 413 to `Request body too large`, 415 to `Content-Type must be application/json` (JSON media types accepted by Axum qualify), and other extraction failures to 400 `Invalid JSON body`. A shape or field failure is 422 `Invalid work product payload`. Ignore unknown keys including actor, scope and trust fields. POST requires nonempty strings `title` and `provider` plus `type` from the SQL type list. Optional fields are nullable UUIDs `projectId, executionWorkspaceId, runtimeServiceId, createdByRunId`; nullable strings `externalId, url, summary`; nullable object `metadata`; enum `status, reviewState, healthStatus` from SQL; boolean `isPrimary`. Defaults on POST are active, none, unknown and false. On PATCH any recognized field may be absent, and null is valid only on the nullable fields. Parse a non-null URL with `reqwest::Url`. Require HTTP(S), a host and empty userinfo. A submitted URL is data. Metadata may contain other keys; when present and non-null, `resourceRef` must have kind `workspace_file`, workspaceKind `execution_workspace` or `project_workspace`, workspaceId UUID, nonempty relativePath and displayPath, optional issueId/projectId UUIDs, optional nonempty projectName, and optional positive integer or null line/column. Strip unknown resourceRef keys. Well-formed scope IDs that fail verification get the applicable fixed 422 below.

| Validation | Error |
|---|---|
| `projectId` missing from the company | 422 `projectId must identify a project in this company` |
| `executionWorkspaceId` missing from the company | 422 `executionWorkspaceId must identify an execution workspace in this company. Project workspace IDs are not execution workspace IDs. Omit this field when no execution workspace is available.` |
| `runtimeServiceId` missing or outside company/issue/workspace scope | 422 `runtimeServiceId must identify a runtime service for this issue or execution workspace` |
| Requested agent run differs from the verified agent token run | 403 `createdByRunId must match the authenticated agent run` |
| Verified agent run cannot be tied to its agent and this company | 403 `createdByRunId is not valid for this work product actor` |
| Board-supplied run or its agent is missing or belongs to another company | 403 `createdByRunId is not valid for this company` |
| Verified agent run context has `recoveryIntent:"status_only", allowDeliverableWork:false, allowDocumentUpdates:false, resumeRequiresNormalModel:true` | 403 `Status-only recovery runs cannot update issue documents, plans, or deliverable artifacts` |
| Turning into a paperclip artifact on PATCH without metadata | 422 `Attachment-backed artifact metadata is required` |
| Paperclip artifact metadata without a UUID `attachmentId` | 422 `Invalid attachment artifact metadata` |
| Attachment absent, inaccessible or for another issue/company, including before W2-07 | 422 `Attachment artifact must reference an attachment on the same issue` |

Use `get_run`, `get_agent` and `get_run_context_snapshot` for those checks, with only the authenticated token's run used for the recovery guard. On POST an agent's verified run is used even if the body omits it or supplies null. On PATCH an omitted run field stays unchanged. When the field is present an agent with a verified run can set only that run, and an agent without a run can set null only. Board may clear the field or set a valid company run. A bad requested run never changes a row.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 4 — provider and run diff reads

Add `list_work_product_diff_payloads(&self, cid: Uuid, run_id: Uuid) -> StoreResult<Vec<Value>>` beside `list_run_events`. Select only `payload` from `heartbeat_run_events` scoped by company and verified run. Filter kinds `workspace.change.updated` or `workspace.diff.recorded`, order `seq DESC`, limit 20. On pull-request or commit POST with a resolved creation run, take the first payload whose `totals.files` is a nonnegative safe integer after unwrapping `prpEvent.payload` or `payload` when schema is `paperclip.prp.event.v1`. Write `changedFiles` and valid nonnegative `additions` and `deletions` into metadata. When a GitHub commit has no saved diff summary, try its GitHub details once, before the write. Failure leaves submitted metadata.

Add `pub(crate) async fn read_public_work_product_details(&self, company_id: Uuid, caller_id: &str, owner: &str, repo: &str, kind: &str, reference: &str) -> Option<Value>` on `SharedGitHubDeps` in `skill_github_http.rs`. Use its no-redirect, no-proxy client on `https://api.github.com/repos/<owner>/<repo>/pulls/<number>` or `…/commits/<sha>`. Accept only ASCII alphanumeric, underscore, hyphen and dot for owner/repo and reject dot segments. Require a positive decimal safe integer for a PR and a 7–40 character hexadecimal commit SHA. Construct segments with URL APIs. Take a permit from `self.limiter.acquire(&company_id.to_string(), caller_id)` for each provider attempt and keep it through the body read. Use actor-attribution ID prefixed with `agent:` or `board:` as caller ID. A rejected permit keeps cached metadata. Send a fixed Paperclip user agent and an empty authorization context. Timeout 3 seconds per request and cap decoded body at 1 MiB while streaming. Provider errors, invalid shapes and timeouts give None. Commit uses `stats.additions`, `stats.deletions`, `files.length` when present.

For `refreshPullRequests=true` only, take recognized GitHub references in order from product URL, metadata.url, then metadata.repo or metadata.repository with number. Accept complete HTTPS GitHub PR URLs or `owner/repo#number`; for a commit use the product's GitHub commit URL or `metadata.repo` and SHA. Skip quarantined rows and limit a request to ten distinct PR lookups, serially with one 3-second request budget. Share results for repeated references within that request. Overlay only `repo, number, baseRef, headRef, additions, deletions, changedFiles, state, draft` on a successful PR response. Existing repo/number win if valid; use returned base/head ref and nonnegative counters. State order: merged first, then closed, then draft, then open. Failed reads and skipped rows keep their saved metadata. Never persist refreshed PR data. Test with injected futures returning canned JSON.

## Step 5 — attachment-backed review

Before W2-07, use the 422 attachment scope response above for canonical registration and 422 `Work product is not an attachment-backed Paperclip artifact` for explicit review of any stored product. Existing authorization and ownership checks still run. W2-07 integration supplies two adapters from its storage service in `routes_work_products.rs`. Add `async fn find_work_product_attachment(state: &AppState, actor: &Actor, issue: &Issue, attachment_id: Uuid) -> Result<Option<Value>, ApiError>` returning authorized W2-07 list metadata for exactly that company, issue and attachment or None. Add `async fn load_markdown_attachment(state: &AppState, actor: &Actor, issue: &Issue, attachment_id: Uuid, max_bytes: usize) -> Result<Option<Vec<u8>>, ApiError>` using the same scope and reading at most `max_bytes + 1` bytes. None means the object is absent. W2-07 supplies the scoped read and size enforcement behind both adapters. The coordinator binds the implemented W2-07 interface before admitting this integration. W2-05 is complete when the following attachment cases pass.

For `type:"artifact", provider:"paperclip"`, replace client metadata with canonical `{attachmentId,contentType,byteSize,contentPath,openPath,downloadPath,originalFilename}` and set `externalId` to the verified attachment UUID. contentPath/openPath are `/api/attachments/<id>/content`; downloadPath adds `?download=1`. Normalize MIME lowercase and strip parameters. PATCH with omitted metadata on an existing canonical artifact keeps and rechecks its stored attachment. A requested change of type/provider away from canonical may keep opaque metadata but may never materialize a document.

Explicit review checks rights, then canonical type/provider and metadata. A noncanonical product gives the same 422 above. Missing or mismatched attachment gives 422 `Work product attachment must reference an attachment on the same issue`. Accept `text/markdown, text/x-markdown, application/markdown, application/x-markdown`. With a `.md` or `.markdown` filename (case insensitive), also accept `text/plain, application/octet-stream, binary/octet-stream, application/x-binary`. Otherwise 415 `Work product attachment is not Markdown`. Check stored size and actual bytes against 524288, and return 413 `Markdown attachment exceeds the review document size limit` if either exceeds it. Require strict UTF-8 with optional BOM stripped, or 422 `Markdown attachment is not valid UTF-8`. A disappeared object for otherwise valid metadata gives 404 `Attachment content not found`; other storage errors give generic 500. The request supplies no body or path for the document.

Add to `routes_mcp4.rs` `pub(crate) async fn ensure_work_product_review_document(state: &AppState, actor: &Actor, issue: &Issue, product: &Value, body: &str, uploader_agent_id: Option<Uuid>, uploader_user_id: Option<&str>) -> Result<(bool, Value), ApiError>`. Adapt `upsert_document`, `fetch_document`, `create_document_row` and `insert_revision_row` for the stable key `artifact-review-<product UUID>`, format markdown, title from product and provenance from attachment uploader, product run and product sourceTrust. Use `state.store.begin_write().await?` and the existing document/revision/link schema. Scope and lock the product in the transaction before comparing its current metadata, title, trust and run with the inputs. In PostgreSQL use `SELECT … FOR UPDATE` on the product. Add a store helper `lock_work_product_review_source(&self, tx: &mut sqlx::AnyConnection, cid: Uuid, issue_id: Uuid, product_id: Uuid) -> StoreResult<Option<Value>>` so it can branch on `self.sqlite`. Stamp revisions from attachment uploader and product run. Use the trigger actor for activity. An identical body/title/format/trust/attribution is a no-op with 200, including when locked. A changed locked document gives 409 `document is locked` with no redirected key. A concurrent index/revision collision reloads once, then 409 `document changed while building review`. A changed or deleted product during materialization gives that same 409. When updating a document, use the latest-revision compare-and-set and call `flip_stale_targets` in the same transaction, as existing `upsert_document` does. Use change summary `Materialized from the Markdown work product attachment` on create and `Synced from the work product attachment` on update.

After commit on a new revision use `remap_open_annotations` on update and `sync_reference_source` for that document. Report a sanitized hook failure and preserve the committed review document. Record the issue document created/updated activity with `key, documentId, title, format, revisionNumber, workProductId, artifactReviewDocument:true`. The response has `id, companyId, issueId, key, title, format, body, latestRevisionId, latestRevisionNumber, createdByAgentId, createdByUserId, updatedByAgentId, updatedByUserId, lockedAt, lockedByAgentId, lockedByUserId, sourceTrust, createdAt, updatedAt`. Use document masking for a caller with redacted exposure.

After a canonical Markdown POST or PATCH touching type, provider, metadata, title, creation run or trust, try the same review helper once after the product commit. Log a sanitized review failure and preserve product success; explicit review is the retry path. Deleting a product keeps its review document.

## Step 6 — tests

In the new route module, use the `routes_mcp4.rs` setup and construct the caller cases in the rights table.

| Test | Input | Expected |
|---|---|---|
| `pull_request_batch_preserves_readable_empty_issues` | Empty readable issue, two PRs, foreign/hidden/duplicate IDs | Only authorized keys, order primary first, private/no-store. |
| `work_products_apply_rights_on_every_route` | Anonymous, agent elsewhere, wrong assignee, viewer, member, admin, local board and someone else's chat | Exact rights errors; no writes on refusal. |
| `work_product_payload_and_scope_checks` | Wrong enums, bad JSON, foreign project/workspace/service, invalid path UUID, bad/duplicate batch IDs | Exact 400/422/404 texts. |
| `primary_remains_unique_across_retries_and_type_changes` | Concurrent primary writes, repeated PATCH, change a primary's type, delete twice | One primary per resulting group, preserved creation fields, second delete 404. |
| `run_provenance_and_quarantine_are_server_owned` | Forged trust and attribution, foreign board run, status-only run, valid low-trust run | Refusals leave no row/activity; server stamp persists and redacted reader cannot see it. |
| `provider_reads_are_opt_in_and_response_only` | Fake success, duplicate references, timeout, malformed response, unrelated host and quarantined product | Only eligible requests, saved metadata unchanged, no network in test. |
| `attachment_scope_and_replays_are_checked` | Before W2-07, then same/foreign issue and same run duplicate with fake W2-07 adapter | 422 before backend or for foreign attachment; canonical metadata and one row with same ID on replay. |
| `review_document_is_scoped_bounded_and_idempotent` | Wrong issue, non-Markdown, oversized stream, invalid UTF-8, valid Markdown twice, changed title, locked change | 404/415/413/422 then 201/200 without extra revision, one titled revision, then 409. |

Check with `cargo test -j 8 -p paperclip-server --lib routes_work_products`, then format and clippy from the guide. Include the existing MCP4 document tests because the review helper reuses document transaction code.

## Differences from the original

- Cross-company lookups give 404. Runtime and project reference validation, destination-type primary uniqueness and run/attachment dedupe are enforced explicitly for both databases.
- The port accepts HTTP(S) URLs without userinfo and uses only public bounded GitHub lookups. The original also uses configured private-provider credentials. Rust's current GitHub credential resolver is scoped to skill operations, so this plan adds no credential delegation. The batch and bootstrap never call GitHub.
- Attachment-backed registration and review require W2-07's verified metadata and bytes. Error objects use the port's single `error` field. The Rust annotation remap and issue reference hooks run on document changes. Native recovery reassessment, external-object sync, product telemetry and approval-worker triggers need services outside this slice.
- Uses the port's issue assignee gate rather than inventing watchdog or checkout overrides. Ordinary product POSTs create distinct rows; only authenticated attachment registrations deduplicate.

Coordinator sources: TypeScript `server/src/routes/issues.ts:11529,12732,12950,13162,13259`, `routes/pull-request-work-product-query.ts`, `services/work-products.ts`, `services/artifact-review-documents.ts`, shared work-product validator and the work-product, issue-agent-mutation-ownership and artifact-review-document route tests.
