# W3-07 · Tool applications list

Dev mode: production. Size: 1 route, no migration, 1 new Rust file.

**Goal.** List the company-visible tool application records used by the Connectors page.

**Threat sketch.** The route takes a company ID and returns connector metadata. Admit the same board actors as the Rust connection list, scope the SQL to that company, and project the public metadata keys used by the client.

**Copy from** `crates/paperclip-server/src/routes_tool_connections.rs` for company parsing, admission, and JSON response.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add a list projection next to `Store::get_tool_application` |
| `crates/paperclip-server/src/routes_tool_applications_list.rs` | Add the GET route and its in-memory tests |
| `crates/paperclip-server/src/lib.rs` | Add `pub mod routes_tool_applications_list;`, merge after `routes_tool_connections::routes()`, add `/api/companies/{companyId}/tools/applications` with `get` to `ROUTE_CATALOG` after the connections list |

The builder waits for W3-06's accepted schema and then runs the steps in order. The coordinator admits the next ready task at close-out and uses the builder's check output as evidence.

## Step 1 · Contract with W3-06

`tool_applications` already exists in `crates/paperclip-db/migrations/0054_tool_connections_widening.sql`. W3-06 owns the widening of that table and its write paths. W3-07 adds no SQL migration and creates no table. The final read requires these columns:

| Columns | Contract |
|---|---|
| `id`, `company_id` | Existing UUID text, required. Both are selected. `company_id` fences every read. |
| `application_key` | Existing nullable text |
| `name`, `type`, `status` | Existing required text |
| `metadata` | Existing JSON object as text, default `{}` |
| `created_at`, `updated_at` | Existing required RFC 3339 text |
| `description`, `owner_user_id`, `archived_at` | W3-06 adds nullable text. `archived_at` uses the same time format as `updated_at`. |
| `plugin_id`, `owner_agent_id` | W3-06 adds nullable UUID text |

Send the column list to the coordinator before building. The table's existing rows remain readable with null for newly added fields. W3-06's POST module owns the same address with `post`, so register both methods on the shared path without duplicating either handler. If W3-06 already has a `ROUTE_CATALOG` entry at this address, extend its method slice to `&["get", "post"]` instead of adding a second entry.

Check the accepted W3-06 migration contains the five nullable additions and leaves the nine existing columns readable.

## Step 2 · Store and handler

Add `pub struct ToolApplicationListRow` beside `ToolApplicationRow` with `pub application: ToolApplicationRow`, `pub description: Option<String>`, `pub plugin_id: Option<Uuid>`, `pub owner_agent_id: Option<Uuid>`, `pub owner_user_id: Option<String>`, and `pub archived_at: Option<String>`. The existing `ToolApplicationRow` has the base columns.

Add `pub async fn list_tool_applications(&self, company_id: Uuid) -> StoreResult<Vec<ToolApplicationListRow>>`. Select exactly the above columns `WHERE company_id = ? ORDER BY updated_at DESC, id DESC`. Use `tool_application_from` for the nine existing fields and the store's `opt_text` and UUID parsing for the additional nullable fields. Include archived, disabled and active rows in the same sort. Read only.

`GET /api/companies/{companyId}/tools/applications`: parse the company segment as a UUID. Use `actor.require_company(cid)?`, then `actor.require_board()?`, then `state.store.get_company(cid).await?` to verify the company exists. An unknown query parameter or body has no effect.

Skip a row when `plugin_id` is set, `type` is `paperclip_plugin`, or the first nonempty `metadata.sourceTemplateKey`/`metadata.galleryKey` starts with `plugin-`. The Rust parity lane has no ready connector catalog to admit these entries. Apply this rule after the company fence and before the JSON projection.

200 `{"applications":[...]}`. An empty company returns `{"applications":[]}`. Each row has exactly these fields:

```json
{"id":"<uuid>","companyId":"<uuid>","applicationKey":null,"name":"Example","description":null,"type":"mcp_http","status":"active","pluginId":null,"ownerAgentId":null,"ownerUserId":null,"metadata":{},"archivedAt":null,"createdAt":"<time>","updatedAt":"<time>"}
```

Use the stored values for ordinary fields, including owners. Emit `metadata: null` for malformed or non-object metadata. For an object, copy only `sourceTemplateKey` and `galleryKey` when they are nonempty identifier strings of at most 300 ASCII letters, digits, `_`, `-`, `.`, or `:`. Copy `purpose` only when it is `tool`, `channel`, or `ai`. Apply `paperclip_domain::redaction::redact_value` to the result. Missing scalar fields are `null`.

Errors are `{"error":"<text>"}`. A malformed company UUID gives 404 `company not found`. An absent/inaccessible company gives 404 `resource not found`. Unexpected store errors give 500 `internal server error`.

**Rights**

| Caller | Result |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 403 `board access required` |
| Agent of another company | 404 `resource not found` |
| Viewer | Allowed in own company, 404 outside it |
| Member | Allowed in own company, 404 outside it |
| Administrator | Allowed in reachable companies under `require_company` |
| Local board | Allowed on the existing loopback-only path |

Check `cargo check -j 8 -p paperclip-server`.

## Step 3 · Tests

| Test | Input | Expected |
|---|---|---|
| `applications_list_empty_and_repeatable` | Two GETs for a known empty company | 200, `{"applications":[]}`, no write or audit |
| `applications_list_exact_projection_and_order` | A legacy row, a newer archived row with a description/owner, and two rows with equal timestamps | Exact keys and nulls, `updatedAt DESC, id DESC`, archived row included |
| `applications_list_preserves_company_boundary` | Application in another company and guessed IDs | No foreign row. Direct other-company list gives 404. |
| `applications_list_uses_board_admission` | Anonymous, own-company agent, foreign agent, viewer, member, admins and local board | Rights above |
| `applications_are_shared_company_metadata` | Two different board people in the same company, only first owns a company-visible app | Both see the same app descriptor and no connection credential data |
| `applications_hide_unavailable_plugin_sources` | Plugin FK, plugin type, or plugin source slug | No plugin rows returned, ordinary built-ins remain |
| `applications_refuse_bad_id_and_filter_metadata` | Malformed path UUID, legacy malformed metadata, and an object with extra keys | 404 `company not found`, then `metadata:null` and allowlisted object on valid company reads |

Check `cargo test -j 8 -p paperclip-server --lib routes_tool_applications_list`, then format and run clippy from the guide.

## Differences from the original

- Rust uses the existing company-plus-board connection-list gate until the delegated `connections:read` evaluator is available. Unreachable companies get 404.
- Upstream admits ready plugin connectors by consulting its plugin app catalog. This lane hides plugin-backed descriptors while that readiness contract is unavailable.
- The JSON metadata projection retains the client-facing source keys and purpose. Absent fields use `null`, and tied timestamps sort by ID.

Coordinator reference `server/src/routes/tool-access.ts:1959`, `server/src/services/tool-access.ts:4531`, `server/src/services/tool-access/applications/projection.ts:4`, `packages/db/src/schema/tool_access.ts:85`, and `server/src/__tests__/connection-management-delegated-policy.integration.test.ts:192`.
