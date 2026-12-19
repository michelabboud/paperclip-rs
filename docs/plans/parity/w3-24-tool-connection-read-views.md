# W3-24 · Tool examples, icons, review counts and usage

Dev mode: production. Size: 4 routes, no migration, 1 new Rust file.

**Goal.** Display the built-in tool example, icons for visible connections, pending review totals, and daily usage summaries.

**Threat sketch.** IDs can target another company or another person's connection. Gate every lookup and aggregate before returning data, project only display metadata, and keep stored icon references out of filesystem and network clients.

**Copy from** `crates/paperclip-server/src/routes_tool_connections.rs` for the company and connection routes, 404 masking, and JSON response.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add the read methods and projection rows beside `Store::list_tool_connections` and `ToolConnectionRow` |
| `crates/paperclip-server/src/routes_tool_connection_read_views.rs` | Add the four GET handlers, view helpers, and tests |
| `crates/paperclip-server/src/lib.rs` | Add the module, merge after `routes_tool_connections::routes()`, and add four GET entries after `/api/tool-connections/{connectionId}` in `ROUTE_CATALOG` |

The builder begins after the schema owners below hand back accepted migrations. The coordinator admits the next ready task after this builder returns its check output.

**Lane split (builder, this session):** W3-09/W3-17 substrate exists (0077 catalog, 0079 profiles); W3-22 (`tool_invocations`, `tool_action_requests`) and W3-10 (`connection_token_issuances`) tables do not exist yet. This lane therefore builds **W3-24a**: examples + icons routes (Step 1 reads except review-counts/usage) with their tests. **W3-24b** (review-counts + usage) is deferred loudly until the W3-22/W3-10 tables land; its Step 1 rows and Step 2/3 sections remain the spec for that follow-up. One signature deviation: `get_tool_example_install_ids` takes the fixture connection name as a parameter instead of hardcoding it in the store.

## Step 1 · Schema contracts and store reads

Existing substrate is `crates/paperclip-db/migrations/0054_tool_connections_widening.sql` (`tool_applications`, `tool_connections`) and `0057_connection_grants.sql` (`connection_grants`). This plan consumes the following columns from the named upstream build tasks. Send the list to the coordinator before implementation. Apply the prerequisite migrations in the in-memory fixtures.

| Owner | Required table and columns |
|---|---|
| W3-09 | `tool_catalog_entries(id, company_id, application_id, connection_id, status, tool_name, icons)` with nullable JSON text `icons` |
| W3-17 | `tool_profiles(id, company_id, profile_key, status)` and `tool_profile_bindings(id, company_id, profile_id, target_type, target_id)` |
| W3-22 | `tool_invocations(id, company_id, connection_id, risk_level, created_at)` and `tool_action_requests(company_id, invocation_id, status, signed_arguments)` with nullable `signed_arguments` |
| W3-10 | `connection_token_issuances(company_id, connection_id, created_at, outcome, path)`. This dependency is needed for the usage issuance series. |

IDs and timestamps use the existing Rust UUID text and UTC timestamp conventions. Add these methods on `Store`. SQL binds all input via `?` and uses explicit columns. Exclude configuration and credential columns from the connection access projection.

| Signature | Read |
|---|---|
| `pub async fn get_tool_connection_read_target(&self, id: Uuid) -> StoreResult<Option<ToolConnectionReadTarget>>` | `tool_connections` by UUID, projecting `id`, `company_id`, `uid`, `status`, `credential_policy`, `created_by_user_id`. UUID fields are `Uuid`, the last field is `Option<String>`, remaining fields are `String`. Name the new struct fields after those columns and make them public. |
| `pub async fn list_tool_connection_read_targets(&self, cid: Uuid) -> StoreResult<Vec<ToolConnectionReadTarget>>` | Same columns fenced by `company_id = ?`, sorted by `id`. |
| `pub async fn has_active_personal_tool_grant(&self, cid: Uuid, id: Uuid, user_id: &str) -> StoreResult<bool>` | `SELECT 1` from `connection_grants` fenced by company and connection, `kind = 'user'`, `status = 'active'`, `subject_user_id = ?`. Return whether a row exists. |
| `pub async fn get_tool_example_install_ids(&self, cid: Uuid, app_key: &str, profile_key: &str) -> StoreResult<ToolExampleInstallRows>` | `tool_applications.id` by key and company, the connection read targets of that application and the exact fixture connection name below, profile `id,status` by `profile_key` and company, and binding `id` by company, profile, `target_type = 'company'`, `target_id = cid`. Name the new public fields `application_id: Option<Uuid>`, `connection: Option<ToolConnectionReadTarget>`, `profile_id: Option<Uuid>`, `profile_archived: bool`, `profile_binding_id: Option<Uuid>`. If several matching connections exist, take the newest `updated_at`, then greatest `id`. |
| `pub async fn list_tool_icon_rows(&self, cid: Uuid, visible_ids: &[Uuid]) -> StoreResult<Vec<ToolIconRow>>` | Select catalog `tool_name, icons`, connection `id, name, transport, config`, application `application_key, name`. Join by both IDs and company on all sides and require catalog application ID to equal the connection's application ID. Use only active entries with `icons IS NOT NULL` on nonarchived connections. Sort and deduplicate the allowed IDs, bind them in chunks of at most 500, and sort each query by connection ID, tool name and catalog ID. Bind a limit of 500 minus the rows already fetched. Stop after 500 rows total. Empty allowed IDs return `[]`. Add `ToolIconRow` with public `tool_name, icons, connection_name, transport, config, application_name: String`, `connection_id: Uuid`, and `application_key: Option<String>`. Only the naming helper may read `config`. |
| `pub async fn tool_connection_review_counts(&self, cid: Uuid, id: Uuid) -> StoreResult<(i64, i64)>` | Select two independent `COUNT(*)` subqueries for an existing company/connection row. The first counts pending `tool_action_requests` joined on `invocation_id = tool_invocations.id`, both company-scoped, matching invocation connection, and `signed_arguments IS NOT NULL`. The second counts matching `tool_catalog_entries` where status is `quarantined`. Archived connection gives `(0, 0)`. If the connection disappears after admission, return `StoreError::NotFound` and map to the same connection 404. |
| `pub async fn tool_connection_usage_groups(&self, cid: Uuid, id: Uuid, first_day: &str, next_day: &str) -> StoreResult<ToolUsageGroups>` | In two queries filter both tables by company, connection and `created_at >= ? AND created_at < ?` using UTC date string boundaries. Group issuances by `substr(created_at, 1, 10), outcome, path`; group invocations by date and `risk_level`. Select `COUNT(*)` per group. Add `ToolUsageGroups` with public `issuances: Vec<(String, String, String, i64)>` and `invocations: Vec<(String, Option<String>, i64)>` in that order. Never select tokens, arguments or request data. |

Check `cargo check -j 8 -p paperclip-db`.

## Step 2 · Routes, rights and response bodies

Company routes parse the UUID (bad syntax gives 404 `company not found`), use `actor.require_company(cid)?`, then `actor.require_board()?`, then `Store::get_company(cid)` (missing gives 404 `resource not found`).

Connection routes check signed-in status first. Parse the UUID and use `get_tool_connection_read_target` to get the company. Invalid ID, missing row, inaccessible company, or invisible connection give 404 `Tool connection not found`. Before any count read call `require_company` with that company (mask 404), then `require_board`. All queries after lookup must bind the authorized company and loaded connection UUID.

Add `async fn can_read_connection(state: &AppState, actor: &Actor, row: &ToolConnectionReadTarget) -> Result<bool, ApiError>` to the new routes file. Use `routes_issues::board_user_id` for the viewer and `routes_access::effective_grant_keys` to check `tools:manage_connections`. Follow upstream draft admission: draft is visible only to its creator or a manager. For `credential_policy == "per_user"`, require the creator or that caller's own active user grant, including for instance administrators and managers. The trusted local board can view a row it created (`local-board`). Managers can see a shared draft. A manager cannot borrow another person's grant. Apply the helper before emitting an icon, connection usage or review counts, or example connection IDs.

All errors use `{"error":"<text>"}`. Unexpected store errors are 500 `internal server error`. Query errors for `usage` are 400 `Usage range must be 7d or 30d`, after checking the connection. Ignore unrelated query keys and all request bodies.

**Rights**

| Caller | Company reads | Connection reads |
|---|---|---|
| Nobody signed in | 401 `authentication required` | 401 `authentication required` |
| Agent of this company | 403 `board access required` | 403 `board access required` for existing same-company ID |
| Agent of another company | 404 `resource not found` | 404 `Tool connection not found` |
| Viewer | Allowed in own company with row visibility filtering | Allowed on visible own-company connections |
| Member | Allowed in own company with row visibility filtering | Allowed on visible own-company connections |
| Administrator | Allowed in reachable companies. Effective managers see shared drafts. | Same company and personal visibility rules |
| Local board | Allowed on the existing loopback-only path | Sees shared and own personal connections |

### GET /api/companies/{companyId}/tools/examples

200 with exactly this envelope and static fixture. Use application key `paperclip.examples.safe-read-only-todo-kv`, connection name `Paperclip example: Safe read-only Todo / KV`, and the profile key below.

```json
{
  "examples": [{
    "id":"safe-read-only-todo-kv",
    "title":"Safe read-only Todo / KV fixture",
    "description":"Installs a deterministic local MCP fixture and grants only its read-only catalog entries.",
    "fixture":{"transport":"local_stdio","templateId":"paperclip.synthetic-todo-kv","available":true,"tools":[
      {"name":"list_items","description":"List synthetic todo items.","riskLevel":"read","readOnly":true},
      {"name":"create_item","description":"Create a synthetic todo item.","riskLevel":"write","readOnly":false},
      {"name":"mark_done","description":"Mark a synthetic todo item done.","riskLevel":"write","readOnly":false},
      {"name":"delete_item","description":"Delete a synthetic todo item.","riskLevel":"destructive","readOnly":false},
      {"name":"get_value","description":"Read a synthetic KV value.","riskLevel":"read","readOnly":true},
      {"name":"set_value","description":"Write a synthetic KV value.","riskLevel":"write","readOnly":false}
    ]},
    "safeDefaultProfile":{"profileKey":"paperclip.examples.safe-read-only-todo-kv.profile","name":"Example safe read-only tools","defaultAction":"deny","allowedToolNames":["list_items","get_value"]},
    "install":{"installed":false,"canInstall":true,"reason":null,"applicationId":null,"connectionId":null,"profileId":null,"profileBindingId":null}
  }]
}
```

Fill each install ID from stored matches. When the fixture connection exists but is invisible, return all four IDs as null. `installed` is true only when all four IDs are visible and present and connection and profile are nonarchived. `canInstall` is a deployment feasibility flag. It is false in an authenticated public deployment (`!state.config.is_local_trusted()` and `deployment_exposure == "public"`), with reason `Local stdio examples require a trusted MCP runtime host in authenticated public deployments.` Otherwise use true and null. `fixture.available` describes the static reference entry. This GET never installs or checks a process.

### GET /api/companies/{companyId}/tool-icons

200 with `Cache-Control: private, max-age=300` and `{"icons":[{"gatewayToolName":"mcp.example-12345678:list-items","nativeToolName":"<derived>","icons":[{"src":"<stored safe reference>","mimeType":null,"sizes":null,"theme":null}]}]}`. Return `{"icons":[]}` when no entry survives. Filter connection targets first, then use `list_tool_icon_rows`.

Add `fn tool_icon_names(row: &ToolIconRow) -> (String, String)` and `fn safe_tool_icons(raw: &str) -> Vec<Value>`. Name the gateway tool `<prefix>.<namespace>-<id8>:<tool>`. Prefix is `app` for `rest_api` or `plugin`, otherwise `mcp`. Use a nonempty string `config.paperclipPeerToolNamespace` first, then `application_key`, then `connection_name`, then `application_name` if the earlier fields are absent. For the namespace and tool names trim and lowercase, replace each run outside `[a-z0-9]` with one `-`, trim leading/trailing hyphens, take the first 64 bytes, fallback `mcp`/`tool`. The ID part is the first eight hex digits of the UUID without hyphens. Native name is `app_<left>_<right>_<digest>` with left and right produced from the two sides of the final colon by replacing runs outside `[a-zA-Z0-9_]` with `_` and trimming edge underscores. Use the first 20 bytes of left and last 26 of right, fallback `tool`/`action`. Digest is the first 12 lowercase hex digits of SHA-256 of the full gateway name.

Accept up to four stored entries per tool, skipping malformed and rejected entries. Normalize the optional MIME type to lowercase, allow `image/png`, `image/jpeg`, `image/gif`, `image/webp`, `image/x-icon`, `image/vnd.microsoft.icon`. A present unknown type rejects that entry. Accept trimmed credential-free HTTPS URLs up to 2048 bytes with no query or fragment and no path ending `.svg` or `.svgz`. Use `reqwest::Url::parse` for syntax only. Also accept `data:<allowlisted raster MIME>;base64,<payload>` up to 32768 bytes with nonempty base64 using the existing `base64` dependency, requiring MIME agreement if supplied. Reject other schemes, file paths and SVG, including inline SVG. `sizes` is up to eight strings matching `any` or 1–4 ASCII digits, `x`, 1–4 digits, case-insensitive. Empty or absent lists use null. Theme is `light`, `dark` or null. Skip tools with no safe icon. Return stored references and metadata only.

### GET /api/tool-connections/{connectionId}/review-counts

200 `{"pendingActionRequestCount":0,"quarantinedCatalogEntryCount":0}` shape, filling the two independent store counts. Archived returns the displayed zero counts. A zero count also describes an unreviewed-empty connection.

### GET /api/tool-connections/{connectionId}/usage

Accept exactly one `range` value `7d` or `30d`, default `7d`. Read the query as `Result<Query<Vec<(String, String)>>, QueryRejection>` and validate after connection access. A duplicate, empty, unrecognized, or undecodable value produces the 400 above. Compute today's UTC date via `time::OffsetDateTime::now_utc()` and include today plus the previous 6 or 29 UTC days. Query half-open dates `[first_day, tomorrow)` and produce buckets in ascending order, including every empty day. The 200 shape is:

```json
{"connection":{"id":"<uuid>","uid":"<stored-uid>"},"range":"7d","buckets":[{"date":"YYYY-MM-DD","issuances":{"total":0,"byOutcome":{},"byPath":{}},"invocations":{"total":0,"byRiskLevel":{}},"deliveries":{"received":0,"forwarded":0}}]}
```

Sum the grouped counts into totals and dimension maps. Allowed paths are `exchange`, `oauth_access`, `static`. Outcomes are `success`, `denied`, `rate_limited`, `use_env_lease`, `upstream_error`, `failure`. Risk levels are `low`, `medium`, `high`, `critical`, `read`, `write`, `destructive`. Group unknown and null labels under `unknown`, so totals still account for them. Deliveries remain zero as in upstream. No writes or credential reads.

Check `cargo check -j 8 -p paperclip-server`.

## Step 3 · Tests

| Test | Input | Expected |
|---|---|---|
| `tool_views_admission_masks_foreign_resources` | Anonymous, own/foreign agent, viewer, member, instance admin, local board and another company | The rights table and same missing/foreign connection 404 bodies |
| `connection_views_hide_another_persons_account` | Owner, teammate and manager try a personal connection. Add then revoke a user grant for the teammate. | Icons, usage and counts appear for the owner and while the teammate's grant is active. No manager override of another person's account. |
| `example_is_static_and_tracks_installation` | Empty company, then all four matching rows, then archive profile, then authenticated public config | Exact fixture, null IDs before install, `installed` true only with visible nonarchived records, host blocker reason on public |
| `icons_use_stored_metadata_only` | Visible/foreign draft, archived and quarantined entries, stored HTTPS and inline raster, SVG and path strings | Only visible active rows with allowed stored references. Exact names and null fields, private cache header. |
| `review_counts_ignore_unsigned_and_archived` | Pending signed presence, pending unsigned, completed request, two quarantined entries and a foreign row | Separate counts `1` and `2`. Both zero when archived. No payload is returned. |
| `usage_fills_utc_buckets` | Events at today, oldest accepted boundary, one day before it and tomorrow, plus another connection | 7 or 30 ascending buckets as requested. Correct totals, explicit empty days, only admitted connection's records. |
| `tool_views_reject_bad_input` | Bad company/connection UUID, `range=`, `range=90d`, repeated range | Exact 404 or 400 errors above |
| `tool_views_are_repeatable_reads` | Repeat all four calls against fixed fixtures and same UTC date | Equal bodies and unchanged audit, grants, catalog and invocation data |

Check `cargo test -j 8 -p paperclip-server --lib routes_tool_connection_read_views`, then format and run clippy from the guide.

## Differences from the original

- The Rust tool routes currently gate on company and board access. These views follow that gate and apply the upstream draft and personal visibility rules. Delegated agent `connections:read` and UID-based resource routes wait for the corresponding shared implementation. Raw connection UIDs still appear in usage responses.
- Both upstream icon and example GETs read saved or built-in metadata. This variant also rejects inline SVG and URLs with credentials in query strings. URL data is returned as a reference and never fetched by this API.
- The fixture read uses the Rust deployment exposure floor for `canInstall`. A trusted remote runtime override is outside this read lane. Install and smoke-test work belongs to W3-20.
- Add stable sort and count bounds. Invalid or unknown usage labels use `unknown`, and future dates outside the requested buckets are ignored.

Coordinator reference `server/src/routes/tool-access.ts:1876,2301,2309,2820`, `server/src/services/tool-access.ts:457,1178,4357`, `server/src/services/tool-access/catalog/icons.ts:17`, `catalog/review-counts.ts:6` and `activity/service.ts:14` under that service directory, `server/src/__tests__/tool-connection-review-counts-http.test.ts`, and `mcp-apps.test.ts:343`.
