# W3-25 Stdio command templates

Frozen 2026-12-21 from a 6-lane research workflow + critic (research refs in
session 01a25bf0, workflow-run 01a29a36). TS source:
`server/src/routes/tool-access.ts:3288-3333` (3 routes),
`server/src/services/tool-access.ts` (`APPROVED_STDIO_TEMPLATES` :248,
`toStdioCommandTemplate` :654, `resolveStdioTemplate` :935,
`approvedStdioTemplates` :4208, `createStdioCommandTemplate` :4229,
`disableStdioCommandTemplate` :4266), `packages/db/src/schema/tool_access.ts:677`,
`packages/db/src/migrations/0153_tool_stdio_command_templates.sql`,
`packages/shared/src/validators/tool-access.ts:336-360`,
`server/src/services/cognee-connection.ts`. Split doc:
`docs/plans/parity/wave-3-split.md` W3-25 (3 routes, migration
`tool_stdio_command_templates`, tools:admin board-only). Prerequisite W3-06 landed.

## Migration decision

- OD-1 New migration `0096_tool_stdio_command_templates.sql` mirroring TS
  0153 columns/FKs/indexes/unique in house TEXT style (0095 pattern), one
  `MIGRATIONS` entry in `crates/paperclip-db/src/lib.rs`, and bump the
  latest-migration assertion in `crates/paperclip-db/tests/phase13_store.rs`
  ONLY (allowed file; split doc :98 rule). Recheck tip = 0095 at S0; if
  another landing took 0096 first, stop and ESCALATE. Do NOT edit
  `store.rs`, `phase19_store.rs`, `phase27_store.rs`, `phase31_store.rs`,
  `phase32_store.rs`, `phase36_store.rs`, `phase37_store.rs`,
  `phase44_store.rs` — if local db tests fail there on the 0096 assertion,
  ESCALATE with file names (coordinator bumps); CI lane does not run them.
- OD-2 Scope = template CRUD + resolve-or-reject at probe/health/catalog
  time (stored descriptors, no spawn). Live per-call spawn/handshake/env/
  timeout/kill (tool-gateway `callLocalStdioMcp`) deferred loud to W3-22b
  (D26). Null-command builtins (echo, synthetic, cognee) keep static
  descriptors — no TS 501 `local_stdio_command_unavailable` (D27). Runtime
  slots untouched (W3-26, D20 stands).
- OD-3 New module `crates/paperclip-server/src/routes_tool_stdio_templates.rs`
  (copy pattern `routes_tool_applications.rs` CRUD shape), one `.merge(...)`
  + 3 catalog entries in `lib.rs`. Builtin templates are code constants
  (OD-4), never DB rows.

## Frozen decisions

- OD-4 Builtins (exact TS consts, builder copies tools/envKeys/command/
  descriptions from TS bodies): `paperclip.echo-calculator-time`
  (command null; tools echo/add/now/fail_with_code),
  `paperclip.synthetic-todo-kv` (command null; the 6 onboarding tools),
  `paperclip.cognee-cloud` (command null; envKeys
  [COGNEE_BASE_URL, COGNEE_API_KEY]; tools remember/recall/forget),
  `paperclip.google-sheets` (command `paperclip-google-sheets-mcp-server`;
  3 GOOGLE_SHEETS_* envKeys; 9 tools with TS descriptions). Projection:
  `{templateId, name, description, source:"built_in", status:"active",
  command, args, envKeys, tools, id:null, companyId:null,
  createdByAgentId:null, createdByUserId:null, disabledAt:null,
  createdAt:null, updatedAt:null}` (builder verifies exact keys vs TS
  :629/:654 mapping).
- OD-5 Guards (house D1 mapping): GET = board membership → permission
  `tools:admin` held else 403 `Missing permission: tools:admin`. POSTs =
  validate body FIRST (400 house `Validation error` shape), then board
  membership → `tools:admin`. Agent actors fail the board gate (403
  `Board access required`; TS agent `board_access_required` details code
  not replicated, D28). No `managementGuard`/`connections:read` port.
- OD-6 Create: builtin collision → 409
  `A built-in stdio template already uses this templateId`; any existing
  admin row (incl. disabled) for (company, templateId) → 409
  `A stdio command template already uses this templateId`. Insert status
  active, tools normalized via TS `normalizeToolDescriptor` port (builder
  reads `catalog/descriptors.ts`; drop unknown keys, defaults). 201 bare
  template object. Activity `tool_stdio_command_template.created` details
  `{templateId, command, argCount, envKeyCount, toolCount}`.
- OD-7 Disable: builtin → 422 `Built-in stdio templates cannot be disabled`;
  unknown (no admin row) → 404 `Stdio command template not found`;
  already-disabled → return row unchanged (idempotent, still activity).
  Else status disabled + disabled_at + updated_at. 200 bare template.
  Activity `tool_stdio_command_template.disabled` details
  `{templateId, reason}` (reason from body, null when absent).
- OD-8 List: builtins sorted by templateId ascending, then admin rows for
  company by template_key ascending, disabled included, NO status filter.
  200 `{templates:[...]}`.
- OD-9 Validation (exact TS zod): templateId trim 1..160
  `/^[a-z0-9][a-z0-9._:-]*$/i`; name trim(not stated—builder reads) 1..160;
  description ≤4000 nullable optional; command trim 1..2000 LENGTH-ONLY;
  args string[] ≤100 default []; envKeys ≤200 default [] each
  `/^[A-Z_][A-Z0-9_]*$/i`; tools ≤500 default [] each name 1..240,
  title ≤240, description ≤8000 (optionals per TS). Disable: reason trim
  ≤1000 optional nullable; unknown keys stripped (builder mirrors TS
  strictness per schema read).
- OD-10 Resolve linkage (probe time only): `resolve_stdio_template`
  (builtin first → descriptors/command; else active admin row by
  (company, templateKey) → stored tools; else Err 400
  `Local stdio MCP connections must use an approved templateId`).
  Wired into onboarding `probe_connection_tools` local_stdio branch:
  templateId present → resolve tools (synthetic builtin keeps current
  static path); admin template → descriptors from row.tools (normalized);
  unresolvable → probe failure code from the 400 text path (health records
  error, surface via existing health-failure coded error). Write-time
  enforcement on generic connection create deferred loud (D25, W3-22b
  family) — do not touch `routes_tool_connections.rs`/
  `routes_tool_gallery.rs` connect paths for enforcement.

## Contracts

### GET /api/companies/{companyId}/tools/stdio-templates
Guard OD-5. 200 `{templates}` per OD-8. Admin projection:
`{id, companyId, templateId: template_key, name, description, source:"admin",
status, command, args, envKeys, tools, createdByAgentId, createdByUserId,
disabledAt, createdAt, updatedAt}` (builder verifies vs :654).

### POST /api/companies/{companyId}/tools/stdio-templates
Guard+validation OD-5/OD-9. Body
`{templateId, name, description?, command, args?, envKeys?, tools?}`.
201 bare admin template (status active). Errors OD-6.

### POST /api/companies/{companyId}/tools/stdio-templates/{templateId}/disable
`templateId` is the templateKey string (no UUID validation). Body
`{reason?}`. 200 bare template. Errors OD-7. Activity always on success
(incl. idempotent re-disable).

### Registration + CI
`lib.rs`: `pub mod routes_tool_stdio_templates;` + merge + 3 catalog
entries. CI: db lane add `--test tool_stdio_templates_store`; server lane
add `routes_tool_stdio_templates`. Activity entity type/id per TS route
lines (builder reads :3302/:3327 `logActivity` call shapes).

## DB ops

Migration 0096 (OD-1): table `tool_stdio_command_templates` (id TEXT PK,
company_id FK cascade, template_key, name, description NULL, status
CHECK active|disabled DEFAULT active, command, args TEXT-JSON '[]',
env_keys TEXT-JSON '[]', tools TEXT-JSON '[]', created_by_agent_id FK
agents SET NULL, created_by_user_id, disabled_at, created_at, updated_at;
indexes (company_id), (company_id,status), UNIQUE (company_id,
template_key)) mirroring TS 0153 in house style (see 0095 sql header).
Row `ToolStdioCommandTemplateRow`; ops:
`list_stdio_command_templates(company_id)`, `get_stdio_command_template(
company_id, template_key)`, `create_stdio_command_template(New...)`,
`disable_stdio_command_template(company_id, template_key, now)` returning
row-or-None (status set only when active; idempotent re-disable returns
existing row via get). ESCALATE if TS column set differs from research.

## Steps

Each step: run its check; continue only on pass. Env prefix every cargo
command: `CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0`.
Builder reads cited TS bodies before coding each step.

- S0 Migration + db ops + phase13 assertion bump. Store tests in
  `crates/paperclip-db/tests/tool_stdio_templates_store.rs`: create/list
  order, unique conflict surfaces as StoreError, disable stamps +
  idempotent, cross-company isolation (get/list fenced). Check:
  `cargo test -j 8 -p paperclip-db --test tool_stdio_templates_store --test phase13_store -- --test-threads=4`.
- S1 Routes module (builtins, guards, validation, CRUD, activity).
  Tests `stdio_templates_*`: list includes 4 builtins sorted + empty admin;
  create happy 201 (bare object, source admin, tools normalized);
  create builtin collision 409 text; create duplicate admin 409 text;
  create invalid templateId/envKey/command-empty 400 Validation error;
  non-admin 403 `Missing permission: tools:admin`; validate-before-admin
  (bad body + non-admin → 400); disable happy 200 + activity; disable
  builtin 422 text; disable unknown 404 text; re-disable idempotent 200;
  cross-company create/list isolation. Check:
  `cargo test -j 8 -p paperclip-server --lib routes_tool_stdio_templates -- --test-threads=4`.
- S2 Probe resolution linkage (OD-10) in onboarding module. Tests in
  onboarding_tests: local_stdio connection with admin templateId →
  reconnect health ok (`Approved stdio template is ready.`) + catalog
  published from admin tools; unknown templateId → health failure coded
  error, catalog untouched. Check: onboarding lane.
- S3 Registration (catalog entries) + CI lanes. Check:
  `cargo check -j 8 -p paperclip-db -p paperclip-server` + fmt check scoped.
- S4 Close-out (coordinator): clippy db+server `-D warnings`; regressions
  `routes_tool_stdio_templates routes_tool_onboarding routes_tool_gallery
  routes_tool_connections` + db `tool_stdio_templates_store phase13_store`;
  commit, push `lane/w2-42-recovery-actions`, dispatch CI, confirm.
  ESCALATE note for coordinator: bump remaining 0095-pinned ledger files
  (names from local `cargo test -p paperclip-db` if run).

## Divergences

- D24 Guard substrate: managementGuard(connections:read) not ported;
  board+tools:admin only (OD-5). Agent board_access_required details
  code dropped.
- D25 Write-time approved-template enforcement on generic connection
  create/connect deferred loud (W3-22b family); probe-time resolution
  implemented (OD-10).
- D26 Live spawn/handshake/env/timeout contract deferred to W3-22b;
  gateway stays recorded-only.
- D27 Null-command builtins serve static descriptors (no TS 501).
- D28 Cognee tenant-URL validation + public-gate exemption semantics are
  NOT implemented beyond builtin listing (no cognee connection write path
  in Rust yet); straight/curly apostrophe texts deferred with it.
