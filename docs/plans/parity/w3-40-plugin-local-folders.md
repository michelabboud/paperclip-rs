# W3-40 — Plugin trusted local folders

Wave-3 plan. Research: workflow lanes 1–5 (TS `paperclip`,
Rust current state). Depends on W3-36. **No migration**
(uses `plugin_company_settings` per
`docs/plans/parity/wave-3-split.md:467-473`).

## Scope

Build: the 4 HTTP routes (GET list, GET status, POST
validate, PUT configure) at TS parameter/gate/response
parity with the Finding-6 gate tightening (Q4), a pure
settings-merge helper over `settings_json`, and a
host-side `inspect` port (existence, kind, readability,
writability probe, required-child containment) in
`routes_plugin_registry.rs`. First production writer of
`plugin_company_settings.settings_json`.

**Deferred loudly:** SDK host-client `ctx.localFolders.*`
(`configure/status/list/readText/writeTextAtomic/deleteFile`,
`server/src/services/plugin-host-services.ts:1637-1714`
plus capability map
`server/src/services/plugin-capability-validator.ts:87-91`
and protocol `packages/plugins/sdk/src/protocol.ts:1676-1714`;
no Rust host substrate exists, lane 3 grep = zero hits),
`preparePluginLocalFolder` mkdir-on-configure
(`plugin-local-folders.ts:310-343`; TS HTTP PUT does not
call it either), filesystem read/list/atomic-write/delete
ops (`plugin-local-folders.ts:370-592`) and their
`assertConfigured/assertWritable` gates (`:598-617`),
`localFolders.<key>.path/.agentsPath` template variables
(`plugin-host-services.ts:793-802`), install-time manifest
validation for declarations (duplicate keys
`packages/shared/src/validators/plugin.ts:1236-1246`,
capability-required `:1041-1049`), and the
`deleteFile` capability-map omission (lane 5 §6: missing
from `plugin-capability-validator.ts:86-91`, inferred
fail-closed, never runtime-probed).

## Frozen decisions (synthesis Q1–Q12)

1. **Q1** No migration. `plugin_company_settings.settings_json`
   is TEXT (`crates/paperclip-db/migrations/0082_plugin_registry.sql:37`,
   unique `(company_id,plugin_id)` `:42-43`). Reuse
   `get_plugin_company_settings`
   (`crates/paperclip-db/src/lib.rs:8028`) and
   `upsert_plugin_company_settings` (`lib.rs:8049`) as-is:
   whole-blob verbatim bind, no JSON validation in the
   store (`lib.rs:8060-8071`), conflict keeps the row id.
   Validation and merge live in the route layer (Q9).
   Today the blob has zero production writers (lane 3 §1:
   tests only). Read-modify-write race (concurrent PUTs on
   different keys can lose one) is TS parity — TS
   `upsertCompanySettings` also replaces the whole value
   (`plugin-registry.ts:532`).
2. **Q2** Routes register in `routes_plugin_registry.rs`
   `routes()` (`:56-109`), the only
   `/api/plugins/{pluginId}/companies/{companyId}/…`
   precedent family being disk lifecycle in
   `routes_plugins.rs:39`. Paths:
   `/api/plugins/{plugin_id}/companies/{company_id}/local-folders`,
   `…/local-folders/{folder_key}/status` (GET),
   `…/local-folders/{folder_key}/validate` (POST),
   `…/local-folders/{folder_key}` (PUT)
   (TS `server/src/routes/plugins.ts:2926`, `:2957`,
   `:2980`, `:3013`).
3. **Q3** `pluginId` resolution reuses the store resolver
   beside the registry block (`lib.rs:7916`, UUID→id else
   key; TS `resolvePlugin` `plugins.ts:382-396`), miss →
   `404 {error:"Plugin not found"}`
   (`plugins.ts:2932-2935` and siblings). System-wide
   there is no 501: TS handlers have no deps-null check
   (`plugins.ts:2926-3067`, lane 1).
4. **Q4** Gate order per route (first check → …), Finding-6
   fix (`wave-3-split.md:91`) applied over TS parity:
   (1) `board_org_gate` (`routes_plugin_registry.rs:185-212`;
   TS `assertBoardOrgAccess` `plugins.ts:2927,2958,2981,3014`,
   `authz.ts:185-191`) — anon 401 house shape, agent
   `403 board_access_required` (`routes_plugin_registry.rs:158-182`;
   TS `authz.ts:133-146`). Agent company branches are
   unreachable after this gate in TS too (`authz.ts:214-239`
   vs `:169-183`, lane 1).
   (2) PUT only: `plugins_hidden`
   (`routes_plugin_registry.rs:113-118`) → `403`
   `settings_operator_managed` ("Plugin management is
   managed by the hosting operator on this instance";
   TS `assertPluginManagementVisible` `plugins.ts:107-113,3015`).
   GETs and POST validate carry no hidden gate (TS comment
   `plugins.ts:101-106`: writes rejected, reads stay open).
   Do **not** reuse `write_gate` (`routes_plugin_registry.rs:216-249`):
   it bundles the instance-admin check into every write.
   (3) Company: parse `companyId`, unparseable → 404;
   `Actor::require_company`
   (`crates/paperclip-server/src/auth.rs:225-241`) hides
   inaccessible companies as 404; company existence →
   404. Verbatim `lifecycle_for_company` order
   (`routes_plugins.rs:121-145`). Recorded divergence:
   TS `assertCompanyAccess` answers 403 company messages
   (`authz.ts:243-264`); the path-param Rust precedent
   answers 404-hide.
   (4) Viewer tier, all 4 routes: explicit role lookup
   (`list_user_company_roles`, `lib.rs:15568`); role
   `viewer` on the target company → `403` "Viewer access
   is read-only", unless instance-admin or local-implicit.
   `require_company` alone cannot do this on GETs:
   `read_only_companies` is filled only for mutating
   methods (`auth.rs:366-374`). Recorded divergence:
   TS viewers could GET list/status (`authz.ts:272-274`
   fires on unsafe methods only) — Finding 6 removes that.
   (5) Admin tier, POST validate + PUT only: instance-admin,
   local-implicit, or company-admin role (U1) →
   else `403 {error:"Instance admin or company admin
   access required"}` (no TS precedent; Finding-6 fix).
   GETs carry no admin tier. Scoped/restricted board keys
   stay covered by `can_access_company` (`auth.rs:201-222`)
   and the mutating-method extraction refusal
   (`auth.rs:318-321`); TS `scope_denied` branches
   (`authz.ts:254-258`) have no separate Rust step.
   (6) Plugin resolve → 404 (Q3). Then per route:
   list → nothing; status → declaration check (Q5);
   validate/PUT → body `path` check, then declaration
   check (Q6). All gates precede the plugin 404 in TS
   (`plugins.ts:2927-2931` and siblings) and so do they here.
5. **Q5** `folderKey` + declaration. Pattern
   `/^[a-z0-9][a-z0-9._:-]*$/` (`plugin-local-folders.ts:27`),
   assert → `400 "folderKey must start with a lowercase
   alphanumeric and contain only lowercase letters,
   digits, dots, colons, underscores, or hyphens"`
   (`plugin-local-folders.ts:37-41`). `require` (status,
   validate, PUT): pattern, then declared-in-manifest
   else `400 "Local folder key is not declared by this
   plugin manifest"` (`plugin-local-folders.ts:50-60`).
   List uses find (null-tolerant, `plugin-local-folders.ts:43-48`).
   Declarations come from `manifest_json.localFolders ?? []`
   (`plugins.ts:2939`), typed `{folderKey, displayName,
   description?, access?, requiredDirectories?,
   requiredFiles?}` (`packages/shared/src/types/plugin.ts:336-349`;
   there is no `label`/`path`/`hint` field, lane 2 §3).
   First match wins on duplicates (install-time duplicate
   rejection is deferred, Scope). List entries derive
   from declarations in manifest order, never from stored
   keys; stored-but-undeclared keys are silently ignored
   (`plugins.ts:2940-2947`, lane 5 §5). Invalid manifest
   `access` strings parse as absent (fallback in Q9);
   recorded divergence from TS cast-through.
6. **Q6** Body handling (POST validate, PUT). Read the
   body as a JSON `Value`; only `path` is read. Body
   `access`/`requiredDirectories`/`requiredFiles` are
   typed in TS (`plugins.ts:2991-2996`, `:3025-3030`) but
   never read, validated, or passed — inspect receives
   `overrideConfig:{path}` only (`plugins.ts:3003-3009`,
   `:3042-3044`). Malformed extra fields must not 400.
   Validation (`plugins.ts:2997-3000`, `:3031-3034`):
   `typeof path !== "string" || path.trim().length === 0`
   → `400 {error:'"path" is required and must be a
   non-empty string'}`. Ordering is frozen: plugin 404
   → path 400 → declaration 400, so a bad path beats an
   undeclared key (`plugins.ts:2985-3002`, `:3019-3037`).
   The value is inspected and stored **untrimmed**
   (raw request string, lanes 1/5). Validate persists
   nothing and reads no stored config (`plugins.ts:3002-3009`).
7. **Q7** Root-path rules ported verbatim — permissive,
   no denylist (`plugin-local-folders.ts`, lane 5 §2A):
   absolute is a health property, not a hard reject
   (`not_absolute` problem `:186-188`, still inspected
   and persisted). Relative roots resolve lexically
   against server CWD (`path.resolve` `:174`, collapsing
   `.`/`..`; Rust: absolutize like
   `canonicalize_local_plugin_path`
   `routes_plugin_registry.rs:752-758`, NUL reject `:749`).
   `fs.realpath` only when the target exists and is a
   directory (`:196`) → `status.realPath`; the root may
   be a symlink to anywhere — no allowed-base check on
   the root itself. No must-exist on save (`missing`
   problem, still persisted). No home/system denylist,
   no `..` rejection on the root, no length limit, no
   `~` expansion (route check is Q6 only). Canonical
   path safety (Finding 6) therefore lives in Q8 child
   containment and `realPath`, not in a root allowlist.
   `canonicalize_local_plugin_path` (`routes_plugin_registry.rs:748`)
   is **not** reused as the inspector: it hard-errors on
   missing/non-directory (`:759-765`) where inspect must
   emit problems and PUT must persist unhealthy configs.
8. **Q8** Host-side inspection (`inspectPluginLocalFolder`
   `plugin-local-folders.ts:134-269`) — what runs in
   W3-40 vs deferred (Q11). Runs, in TS flow order:
   key assert (`:140`) → config merge (Q9) → required-path
   validation (`validateRequiredPath` `:74-80` via
   `:147-152`; a malformed declaration path throws **400
   out of inspect**, it is not a problem code) → unconfigured
   early return (`:155-172`: `configured:false, path:null,
   realPath:null, readable:false, writable:false`,
   missing = all required, `healthy:false`, one problem
   `not_configured` "No local folder path is configured.")
   → lexical resolve (`:174`) → checks:

   | Check | Mechanism (TS) | Problem |
   |---|---|---|
   | absolute | `path.isAbsolute` `:186` | `not_absolute` |
   | exists | `fs.stat` `:191`, ENOENT `:242-247` | `missing` (+ all required missing) |
   | is directory | `stat.isDirectory()` `:192` | `not_directory` (+ required missing) |
   | readable | `fs.access(R_OK)` on realPath `:198` | `not_readable` |
   | writable, `readWrite` only | `fs.access(W_OK)` **plus probe**: write+rm `.paperclip-local-folder-probe-<pid>-<Date.now()>` `:205-210` | `not_writable` |
   | required dirs | `inspectChildPath(…,"directory")` `:216-227`, `:345-368` | `missing_directory` / `symlink_escape` |
   | required files | `inspectChildPath(…,"file")` `:229-240` | `missing_file` / `symlink_escape` |
   | other stat errors | catch-all `:242-244` | `not_readable` |

   Rust mechanisms: `std::fs` only, no new dependency.
   Readable = std probe of the canonical dir (U4);
   writable = real create+remove probe file named to
   TS parity (create-new, both removed on every path).
   For `access:"read"`: no probe, `writable` forced
   `false` (`:257`). The probe runs inside GET list/status
   too — TS parity, recorded side effect.
   Child containment, inspect-only slice of
   `resolvePluginLocalFolderPath` (`:370-406`):
   `normalizeRelativePath` (`:62-72`) rejects empty,
   absolute, any backslash, and any `""`/`"."`/`".."`
   segment (required paths rewrap as 400, `:74-80`);
   then lexical `..`-prefix check (`:378-381`) and
   realpath containment of the target, or of the parent
   when missing (`:385-388`, `:399-404`), via the house
   canonicalize+`starts_with` idiom
   (`plugin_worker.rs:831`, `:1462`; `routes_plugins.rs:652`).
   Any resolution throw inside `inspectChildPath`
   becomes `{exists:true, contained:false}` →
   `symlink_escape` (`:345-368`); wrong kind counts as
   missing. `isInsideRoot` string-prefix semantics
   (`:271-274`) are kept, including the `..foo`
   false-positive. Emitted problem codes are exactly
   `not_configured|not_absolute|missing|not_directory|
   not_readable|not_writable|missing_directory|
   missing_file|symlink_escape`; the SDK also declares
   `path_traversal|atomic_write_failed`
   (`packages/plugins/sdk/src/types.ts:488-503`) which
   inspect never emits — do not emit them.
   `healthy = problems.is_empty() && readable &&
   (access=="read" || writable)` (`:262-265`).
9. **Q9** Merge semantics + persistence.
   `mergeFolderConfig` (`plugin-local-folders.ts:93-109`):
   `path` = override ?? stored; `access` = declaration
   ?? override ?? stored ?? `"readWrite"` (`:102`);
   `requiredDirectories/Files` = declaration ?? override
   ?? stored ?? `[]`, whole-list replacement (`:103-106`).
   Routes pass only `override.path`, so effective access
   = declaration ?? stored ?? `readWrite`, effective
   required lists = declaration ?? stored ?? `[]`.
   Stored shape (`setStoredLocalFolder` `:117-132`):
   top-level keys of the existing blob preserved
   verbatim, sibling folder keys preserved, the one
   folder entry replaced wholesale with
   `{path: <raw body path>, access: status.access,
   requiredDirectories: status.requiredDirectories,
   requiredFiles: status.requiredFiles,
   updatedAt: <now>}` (no deep merge; index signature
   allows extra top-level keys `:22-25`).
   PUT persists **even when unhealthy** — only throwing
   failures (Q5/Q6/Q8 validation) block the save
   (`plugins.ts:3047-3057`). Upsert arguments:
   `enabled: existing?.enabled ?? true`,
   `lastError: healthy ? null : problems.map(message)
   .join("; ")` (`plugins.ts:3053-3057`). Then activity
   `plugin.local_folder.configured` with details
   `{pluginId, pluginKey, companyId, folderKey, healthy}`
   (`plugins.ts:3058-3064`) via the existing fan-out
   `log_plugin_activity` (`routes_plugin_registry.rs:700-726`;
   W3-37 Q11 precedent). Reading the blob:
   `getStoredLocalFolders` returns `localFolders` if an
   object else `{}` (`plugin-local-folders.ts:111-115`);
   corrupt-blob edge cases are U3.
10. **Q10** Response shapes. Status object is exactly
    `{folderKey, configured, path, realPath, access,
    readable, writable, requiredDirectories,
    requiredFiles, missingDirectories, missingFiles,
    healthy, problems:[{code,message,path?}], checkedAt}`
    (`packages/plugins/sdk/src/types.ts:505-520`;
    UI mirror `ui/src/api/plugins.ts:163-178`).
    `path` in status is the lexically resolved path or
    null (Q8) — the **stored** path stays raw (Q9).
    `realPath` is canonical-or-null (directory only).
    GET status / POST validate / PUT: bare status,
    implicit 200, PUT included when `healthy:false`
    (`plugins.ts:2977`, `:3010`, `:3066`). GET list:
    `200 {pluginId: <resolved DB id>, companyId,
    declarations: <raw manifest array>, folders:
    [<status>…]}` (`plugins.ts:2949-2954`; companyId
    echoed as the parsed UUID string — the UI reads
    only `data.folders`, lane 2 §2b). Errors are the
    house `{error}` shape; TS `HttpError` mapping is
    400/401/403 (`server/src/errors.ts:12-22`), no
    handler try/catch (`plugins.ts:2926-3067`).
    Problem message strings port verbatim from the TS
    bodies (U2). The UI's only real callers are list +
    configure (`PluginSettings.tsx:617-623`, `:690-704`,
    lane 2); status/validate have API-client methods
    (`ui/src/api/plugins.ts:400-417`) but no UI callers —
    ship all 4 anyway (parity).
11. **Q11** Live-vs-deferred line. **Live:** the 4 HTTP
    routes, Q8 inspection (including the writable probe
    and inspect-only child containment), Q9 merge +
    persistence + activity. **Deferred loudly** (Scope):
    everything that needs the SDK host substrate —
    `preparePluginLocalFolder` mkdirs
    (`plugin-local-folders.ts:310-343`; note TS HTTP PUT
    never calls it, SDK `configure` does,
    `plugin-host-services.ts:1637-1672`), the
    read/list/write-atomic/delete filesystem ops
    (`plugin-local-folders.ts:370-592`, atomic TOCTOU
    revalidation `:483-543`, listing skip-escape
    `:417-481`, delete lstat-dir-reject `:545-592`),
    `assertConfigured/Writable` (`:598-617`, incl. the
    missing-required-paths writable-repair exception),
    template variables, and capability enforcement
    (`local.folders`, `plugin-capability-validator.ts:87-91`).
    Children are **inspected** (existence/kind/
    containment) but never read, listed, written, or
    deleted by W3-40. `defaultLocalFolderBasePath`
    (`plugin-local-folders.ts:594-596`) is unused in TS
    and is not ported. No approval state exists in TS
    (lane 5 §6: no pending/approved column; generic
    capability-upgrade approval `plugin-lifecycle.ts:690-707`
    aside) — none is added; Q4 gates are the control.
12. **Q12** Tests are temp/in-memory SQLite + **temp
    dirs only**, std-only (no `tempfile` dependency in
    tree; manual unique subdir under `std::env::temp_dir`
    + cleanup, precedent `routes_plugin_registry.rs:2495`).
    Store tests extend `plugin_registry_store.rs`
    patterns (`Store::connect_memory`); route tests
    inline in `routes_plugin_registry.rs` `mod tests`
    (`:2145`). Ported TS pins: healthy/missing-required/
    missing-root/declaration-wins/symlink-escape-required
    (`plugin-local-folders.test.ts:31-50`, `:52-70`,
    `:72-91`, `:93-125`, `:192-208`); undeclared validate
    and PUT → 400 with no upsert
    (`plugin-routes-authz.test.ts:510-521`, `:523-534`);
    hidden-settings PUT → 403 `settings_operator_managed`
    (`plugin-routes-authz.test.ts:1305-1316`). Deferred
    pins stay deferred with Q11 (prepare-dirs `:127-155`,
    writable-repair `:157-182`, traversal-resolve
    `:184-190`, atomic write `:210-228`, listing `:240-257`,
    TOCTOU `:259-281`, worker configure/read/write
    `plugin-orchestration-apis.test.ts:365-533`).
    New Finding-6 pins (intentional TS divergence):
    viewer GET → 403, non-admin member POST/PUT → 403,
    agent → 403 `board_access_required`, anon → 401,
    cross-company → 404-hide.

## Open questions (lanes left UNKNOWN — builder resolves from TS/Rust bodies, records the pick)

- **U1** Company-admin role vocabulary for the Q4 admin
  tier: `Actor` carries no company-admin flag
  (`auth.rs:84-106`), `membership_role` is free TEXT
  (`crates/paperclip-db/migrations/0001_phase1.sql:54`),
  and only `viewer` is pinned anywhere in Rust
  (`auth.rs:370`). Builder pins the TS/Rust role values
  (e.g. an `admin` role) before coding the tier; if no
  company-admin role exists, Q4(5) defaults to
  instance-admin/local-implicit only. Role lookup op
  exists: `list_user_company_roles` (`lib.rs:15568`).
- **U2** Exact problem message strings beyond those the
  lanes quote verbatim (`not_configured`, folderKey
  pattern, not-declared, path-required): builder ports
  every `problem()` call (`plugin-local-folders.ts:29`)
  in `:134-269` verbatim, including the full
  `validateRequiredPath` message prefix (`:74-80`, lanes
  quote only the "must contain only relative paths…"
  suffix).
- **U3** Corrupt `settings_json` handling: lanes pin
  only the `{}` fallback for missing/non-object
  `localFolders` (`plugin-local-folders.ts:111-115`).
  TS `settings_json` is jsonb; the Rust TEXT column can
  hold invalid JSON, arrays, or scalars. Frozen default
  in Q9 is treat-as-`{}` (other keys lost); builder
  verifies TS `setStoredLocalFolder` spread behaviour
  (`:117-132`) on non-object top-levels and records the
  pick before coding.
- **U4** Std-only readable probe: TS uses `fs.access(R_OK)`
  (`plugin-local-folders.ts:198`); Rust std has no
  `access(2)` without a new dependency (forbidden by
  Scope). Builder picks the probe (`read_dir` on the
  canonical dir, or metadata permission bits) and pins
  a chmod-000-dir test; note root-run CI makes
  permission probes vacuous — skip-guard if euid is root.
- **U5** Timestamp format for `updatedAt` (TS
  `new Date().toISOString()`, `plugin-local-folders.ts:128`)
  and `checkedAt`: house `fmt_time` vs ISO-8601 with
  millis/Z. The core UI reads neither field (lane 2
  §2c), so builder records the pick without a parity pin.
- **U6** Axum capture of `folderKey` segments containing
  `:`/`.` and percent-encoding (UI sends
  `encodeURIComponent(folderKey)`, `ui/src/api/plugins.ts:400-431`):
  builder verifies `Path<String>` decoding, including
  `%2F` (must end as the Q5 pattern 400 or a routing
  404 — record which), with a route test.
- **U7** Whether Rust install-time manifest validation
  rejects duplicate `folderKey`s or undeclared
  `local.folders` capability (TS validators
  `plugin.ts:1041-1049`, `:1236-1246`): lanes did not
  survey the Rust install validator for these fields.
  Route layer ports find-first (Q5) either way; builder
  records whether install validation already covers it.
- **U8** `localFolders.deleteFile` reachability through
  the real bridge: lane 5 §6 infers fail-closed from the
  capability-map omission
  (`plugin-capability-validator.ts:86-91` vs reject-by-default
  `:397-411`) with no runtime probe. Deferred with the
  SDK substrate (Q11); re-verify when that substrate
  lands, do not fix it in W3-40.

## Steps (each with its check)

1. **Pure helpers + inspection port** in
   `routes_plugin_registry.rs` beside
   `canonicalize_local_plugin_path` (`:748`): folderKey
   assert, declaration parse/find/require (Q5),
   `normalizeRelativePath`/`validateRequiredPath` (Q8),
   config merge + stored-blob get/set on `Value` (Q9),
   `inspect` status producer (Q7/Q8) with std FS probes.
   *Check:* `cargo test -p paperclip-server local_folder`
   — temp-dir pins: healthy, missing required,
   missing root, `not_absolute` (relative root still
   inspected), not-directory, declaration-wins over
   stored (access + required lists), unconfigured
   shape, required-symlink-escape → `symlink_escape`,
   probe file cleaned up on success and failure,
   malformed declaration required-path → 400.
2. **Persistence wiring (no store change):** PUT reads
   `get_plugin_company_settings` (`lib.rs:8028`), merges
   (Q9), writes `upsert_plugin_company_settings`
   (`lib.rs:8049`) with `enabled` preserved (default
   `true` on no row) and `lastError` = joined problem
   messages or null; validate writes nothing.
   *Check:* `cargo test -p paperclip-db --test plugin_registry_store`
   — settings round-trip, conflict keeps row id,
   enabled preservation; plus route-level pins in
   step 3 for raw-path storage and `lastError`.
3. **Routes ×4** registered in `routes()` (Q2) with the
   Q4 gate chain: `board_org_gate` → PUT-only hidden →
   company parse/`require_company`/existence → viewer
   tier → admin tier (validate/PUT) → plugin 404 → Q6/Q5
   ordering. PUT adds activity
   `plugin.local_folder.configured` (Q9). *Check:*
   inline route tests — gate matrix (anon 401, agent
   `board_access_required`, viewer 403 ×4 incl. GET,
   non-admin member POST/PUT 403, hidden PUT 403
   `settings_operator_managed` with GET/POST still open,
   cross-company 404-hide, unknown plugin 404 before
   path 400), ordering pin (bad path 400 beats
   undeclared-key 400; undeclared PUT/validate persist
   nothing per `plugin-routes-authz.test.ts:510-534`),
   persistence pins (raw untrimmed path stored,
   sibling keys + top-level keys preserved, entry
   replaced wholesale, `updatedAt` stamped,
   `lastError` null iff healthy, unhealthy PUT still
   200 + persisted), response shapes (bare status ×3,
   list wrapper with manifest-order folders and
   unconfigured entries, stored-undeclared keys hidden).
4. **Close-out**: ROUTE_CATALOG rows in the plugin
   block (`crates/paperclip-server/src/lib.rs:796`,
   block around `:1900-1925`), CI filters, clippy
   `-D warnings`, fmt, regression suites (registry
   store, `routes_plugins` lifecycle, phase13 — no
   migration count change). *Check:* targeted suites
   green; commit/push/CI dispatched.

## ESCALATE triggers

- TS handler/service bodies contradict the lane
  summaries on gate order, body handling, response
  shapes, or merge precedence → stop, name the divergence.
- U1 resolves to a company-admin role that no existing
  Rust store op can read without a migration → stop,
  name the gap (do not invent a role).
- Temp-dir FS probes (symlink creation, chmod-000)
  cannot run in the test environment → stop, name the
  environment (do not weaken the pins to pass).
- Existing `tests/plugins.rs` lifecycle or registry
  flows break under the new `{companyId}`-in-path routes
  beyond test adaptation → stop, name the tests.


