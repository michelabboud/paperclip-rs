# W3-31 — Skill sources discovery, GitHub sync, and updates

Frozen from the W3-31 research workflow (12 angles + critic + synthesis;
all parts read). TS bodies named below are the authority — read them
directly before coding each step; this plan pins scope and the critic
corrections (F1–F18).

TS sources: `server/src/routes/company-skills.ts` (:108-122 param
guards, :182-275 sourceOperation/assertCanMutate, :356-482 source
routes, :1208-1265 update-status/diff, :1810-1868 install-update,
legacy :4422-4524 + :5052-5099), `server/src/services/skill-sources.ts`
(508 lines), `skill-source-sync.ts`, `skill-source-github-access.ts`,
`github-skill-source.ts`, `skill-source-git-snapshot.ts`,
`skill-source-scan-limit.ts`, `skill-source-retry.ts`,
`skill-update-diff.ts`, schema `company_skill_sources.ts` +
`company_skills.ts:128-168`, migrations 0334/0415.

Rust already has the pipeline core (tables 0050/0051/0055/0056, scan
(`skill_scan.rs`), HTTP reader (`skill_github_http.rs`), grant fallback
(`skill_github_auth.rs`), git snapshot subprocess, publish one-tx,
5s worker). W3-31 is the missing HTTP surface + snapshot schema +
update lifecycle + fallback faithfulness (critic F16: not wholesale
reuse at the route layer).

## Decisions

- D1 Scope (smaller chunks): S0 snapshot schema migration; S1
  discover/preview/branches/repositories routes + shared
  assertCanMutate guard; S2 selection PATCH / manual refresh /
  disconnect DELETE; S3 update-status/update-diff/install-update
  (managed arm full, legacy arm shape-complete behind the reader
  seam); S4 ScanError status-keyed fallback faithfulness; S5
  close-out. Create/list/detail/settings/adopt/project-repositories
  already exist in Rust (out of scope except shared guards on new
  routes; adopt's board-only posture divergence stays named).
- D2 Migration 0102: `company_skill_repository_snapshots` mirroring TS
  0334+0415 (id TEXT PK, company_id cascade, content_hash NOT NULL,
  file_inventory_json TEXT NOT NULL DEFAULT '[]', storage_json /
  upload_json / restore_json TEXT NULL, migration_at / maintenance_at
  TEXT NULL **no default** (explicit-stamp house rule, F15),
  restore_retry_at TEXT NULL, created_at TEXT NOT NULL; UNIQUE
  (company_id, content_hash); partial indexes on migration_at /
  maintenance_at WHERE NOT NULL). Then **rebuild
  `company_skill_versions`** adding `REFERENCES
  company_skill_repository_snapshots(id) ON DELETE RESTRICT` on both
  repository_snapshot_id and package_snapshot_id (same table, TS has
  no package-snapshots table), preserving data + indexes (house
  rebuild precedent; read 0028/0055 DDL at build). `skill_package_deletions`
  deferred to the package-storage lane (no writer exists; named).
  PG trigger semantics (deletion queue, maintenance, 0348 runtime
  invalidation) deferred with storage — app-code ports only when the
  storage lane lands. 0051 nullable-column divergences stay (named;
  NOT-NULL rebuild is a separate decision, not bundled).
- D3 Store ops for snapshots: record (insert-or-get by
  (company, content_hash), id assigned), get by id, get by hash,
  maintenance-due scan (rows with maintenance_at set, oldest first,
  limit) — minimal set the routes/S4 need; FK restrict verified by
  test (delete referenced snapshot fails; unreferenced succeeds;
  company cascade).
- D4 assertCanMutateCompanySkills port (shared helper for all new
  W3-31 routes, in routes_skill_sources.rs or a small shared module):
  order — none actor 401 → agent cross-company 403
  skill_company_boundary_denied → company access → platform
  `skill_config:update` decide (forgiven: deny_no_grant /
  deny_missing_consent / deny_missing_grant; other denials 403
  skill_actor_restricted / skill_company_boundary_denied with details
  {reason: platform_invariant}) → skill policy `skills.{action}`
  evaluate with resource {skillId?, skillKey?, sourceType:
  "git_repository"? — read TS locator shape at build} → deny 403
  {error:"Skill action denied by company policy", code:
  "skill_policy_denied", reason, remediation}. Mirror the W3-29
  assert_can_review implementation (same coded shapes). Actions:
  discover/preview/create=import, branches/settings/selection=
  edit, refresh/install-update=update, disconnect=edit (+per-skill
  remove/create inside service).
- D5 Param-guard order (critic F6): `:sourceId` visibility (company
  access + assertSource → 404 `Skill source not found`, no period;
  removed-source row variant WITH period only where TS row() does)
  runs BEFORE validate; collection POSTs (discover/preview/create)
  validate BEFORE company/policy authz beyond param context;
  branches parses query in-handler after param guard, before
  sourceOperation; repositories = bare company access (read
  toolAccess listGitHubRepositories body at build — shape authority);
  DELETE re-asserts company access before validate (redundant, keep
  order). Visible-source ALS: Rust passes actor explicitly (never the
  TS null-actor see-all, F18).
- D6 Discover: authorize skills.import first (service, :95-103).
  JSON mode = scan result minus files/repositoryFiles/tree/
  downloadBytes. NDJSON mode (Accept contains application/x-ndjson):
  headers Content-Type application/x-ndjson, Cache-Control
  no-cache,no-transform, X-Accel-Buffering: no; events progress
  {connecting → downloading{stage,percent,receivedBytes} → listing →
  checking{checkedSkills,totalSkills,checkedFiles,totalFiles,
  currentPath}} / candidate {path,name,description,fileCount,error} /
  complete {discovery} / error {status,error}. Pre-stream HttpErrors
  surface as normal HTTP; post-stream errors sanitize to
  `Repository scan interrupted. Try again.` (500 event); client
  disconnect aborts (axum body drop = abort; scan runs in the handler
  task so drop cancels future polls — document the mechanism chosen).
  If the Rust scan core lacks progress callbacks, emit connecting →
  candidate* → complete with downloading/listing phases collapsed
  (named divergence; event TYPES and terminal semantics exact).
  30s stall: axum/tower has no express drain timer — document as
  deferred (stream write failure cancels scan).
- D7 Preview: JSON only; authorize skills.import; re-scan
  onlySkillPath at pinned commitSha (mismatch ⇒ 422 sanitized);
  64KB byte cap on returned file content (lossy UTF-8, F2); NO
  activity audit (F2). Scan runs outside any publish tx (F1 —
  discover/preview are stateless re-scans; create/refresh scans also
  run outside the publish tx, do not promise scan atomicity).
- D8 Branches: authorize skills.edit; list via GitHubRead
  `/repos/{owner}/{repo}/branches` (read TS service for pagination/
  shape at build); branch-repair 409 `skill_source_settings_changed`
  flows through settings (existing PATCH route — verify the 409 arm
  exists or add it in S1 if trivial).
- D9 Selection PATCH: initiator-only authorize skills.edit (F3 —
  never dual-authorize; setup identity is written by refresh, not
  consulted here); runs the refresh core synchronously with the
  selection (reuse worker/service refresh path with selection input,
  no checkCommit/budget). Manual POST refresh: dual-authorize
  initiator (coded 403s) + stored setup identity (codeless 403
  texts) when setup exists, initiator-only otherwise (F3/F4);
  synchronous, no checkCommit/budget/reconciliation bump; authorize
  failures before persistence do NOT stamp lastError (F4). Lease
  (10min token) + revision CAS + identity 409s verbatim texts.
- D10 Disconnect DELETE: company access → validate {revision,
  skills: copy|delete} → sourceOperation skills.edit → per-skill
  skills.remove (delete) or skills.edit+skills.create (copy);
  session-scoped tx semantics per TS body (read at build); 409
  disconnect wording set verbatim.
- D11 Update-status: managed arm (skill has tracked source): compare
  live HEAD (reader resolve) vs source.lastScanCommit; literals omit
  audit fields; case-sensitive hasUpdate (F14). Legacy arm: catalog
  skills compare skill.sourceRef vs catalog contentHash; github
  skills resolve legacy-ref sha — **conscious fix**: resolve through
  the GitHubRead seam (grant fallback) with sanitized 422s instead of
  TS's anonymous ghFetch leaking URL+status (F7); local_path ⇒
  supported:false literal. Audit-hold metadata fields per TS body.
- D12 Update-diff: managed-only (others ⇒ unsupported literal with
  exact reason text); current = installed skill.sourceRef, latest =
  live HEAD (case-insensitive equality skips scans); two
  onlySkillPath scans (F12); per-file unified diff, 3 context lines;
  caps: 4M LCS cells/file, 24M total cells, 1M chars, 1000 files;
  binary/omitted/too_large partial markers; partial repo still
  hasUpdate:true. Pure diff engine in `services/skill_update_diff.rs`
  ported from skill-update-diff.ts, unit-tested with pinned cases.
- D13 Install-update: route authorize skills.update first. Managed:
  whole-source refresh (reuse S2 manual-refresh core minus dual
  section? TS managed arm calls sourceSvc.refresh directly — read
  body; deselected/entry-error ⇒ 409); audit
  company.skill_source_refreshed. Legacy: expectedVersionId 409
  (github arm has no publication expectedVersionId — F13; catalog
  arm does), unsupported 422 (local_path dead gate F14 — replicate
  shape), catalog audit/drift gate, github re-import at newly pinned
  sha through snapshot+publish with storage-conditional version
  reuse (F13); audit company.skill_update_installed in-tx. Live
  legacy import runs behind the reader seam with fake-reader tests;
  anonymous GHES fetch NOT replicated (D11 fix).
- D14 Fallback faithfulness (S4): extend ScanError to carry provider
  status (Option<u16>); scan_with_fallback: pre-operation credential
  failures fall through regardless of status (F10); post-start only
  401/403/404 fall through; forced refresh only on 401. Sanitized
  422 table verbatim incl. full details {code,status,retryAfterMs}
  (F8); scan limiter 429 skill_source_scan_limited with the exact
  quotas (F17).
- D15 Live transport posture: routes use the existing GitHubRead
  seam + production HttpGitHubRead wiring; in test/outbound-disabled
  posture failures surface as the sanitized 422s (zero network in
  tests via fakes — house pattern from routes_skill_sources_create).
  Cloud-connector broker OAuth refresh, snapshot cache (keep
  no-cache transient), delivery-coordinator deadline/wake (keep 5s
  poll), recoverSetup + 403-deactivation worker parity: deferred,
  named (W3-31b).
- D16 ROUTE_CATALOG: 10 rows (board_or_agent per OpenAPI stamp —
  catalog rows are documentation in Rust; actor kinds in summary
  text). CI lanes: db `--test skill_snapshots_store`, server
  `--lib routes_skill_sources` (existing lane name? verify; add
  update routes lane if split) + skill_update_diff unit tests live
  in the new routes' module or services test lane per house pattern.

## Steps

### S0 — migration 0102 + snapshot ops
Table + versions rebuild (D2) + ops (D3) +
`crates/paperclip-db/tests/skill_snapshots_store.rs` (insert/get-by-hash
idempotent, unique, FK restrict both cols, company cascade,
migration_at explicit stamp preserved, existing version rows survive
rebuild with cols intact). Bump phase13 to 102.
Check: db lane green + phase13 migration test green; ESCALATE ledger
files other than phase13 if they fail.

### S1a — assertCanMutate guard + discover/preview/branches
(Repositories splits to S1b: the TS catalog body is a standalone
~200-line grant/membership/pagination port in tool-access.ts; budget
it separately rather than diluting S1a. S1b = repositories route +
tests, then S2.)

### S1 — discover/preview/branches/repositories + guard
assertCanMutate helper (D4) + 4 routes (D5–D8) in
routes_skill_sources.rs (+ repositories service read). Tests: guard
order matrix (404-before-403, validate position per route), discover
JSON shape on fake reader, NDJSON event sequence + headers +
complete/error terminals, preview pinned-sha match/mismatch + 64KB
cap, branches list shape, repositories shape.
Check: `cargo test -p paperclip-server --lib routes_skill_sources`
green (existing lane must stay green).

### S2 — selection / manual refresh / disconnect
D9/D10 handlers reusing worker refresh core. Tests: selection
initiator-only (setup-broken source still selectable by initiator),
manual refresh dual-authorize (setup denied ⇒ codeless 403 text;
initiator denied ⇒ coded), lease/revision 409s, disconnect
copy/delete + per-skill policy gates, unchanged-tree checkCommit
NOT taken on manual path.
Check: routes_skill_sources lane green.

Build decisions (executed): refresh core reuses
`publish_skill_source_scan` Existing arm (lease-guarded
in-tx) + new db ops `claim_skill_source_manual_lease`,
`stamp_skill_source_selection_setup` (post-publish,
lease-clearing publish noted), `disconnect_company_skill_source`
(bindings+entries+source one tx), `get_skill_source_refresh_state`.
Manual refresh dual-authorizes initiator (coded) then the
stored setup actor (visibility 404 → codeless forbidden
text); selection path authorizes per changed entry.
Disconnect copy-mode conversion to managed editable copies
is DEFERRED LOUD to W3-31b (package-storage lane): tracking
removal + counts match upstream, skills retained untouched;
delete mode uses `delete_company_skill_guarded` per skill.

### S3 — update-status / update-diff / install-update
D11–D13 + diff engine service. Tests: managed status literals
(hasUpdate case rules), legacy catalog/github status via fake reader,
diff reasons/hunks/bounds/caps + latest==current skip, install-update
managed refresh + deselected 409, legacy expectedVersionId 409 +
unsupported 422, storage-conditional reuse.
Check: server lanes green (routes_skill_sources + diff units).

Build decisions (executed): diff engine ported to
`services/skill_update_diff.rs` (bounded LCS, budgets,
omitted not_compared, repository-subset partial).
Managed status/diff/install arms full (install via the
S2 refresh core). Legacy status: catalog manifest arm +
github/skills_sh arm via reader seam; audit fields fall
back to stored metadata (audit substrate deferred,
W3-31c). Legacy install: expectedVersionId 409 +
unsupported 422 + catalog-incomplete 422 verbatim; the
re-import itself is deferred loud to W3-31c (managed
content substrate), answering 422 after gates pass.

### S4 — fallback faithfulness
ScanError status + fallthrough matrix (D14) with unit tests pinning
pre-op/post-start/401-refresh behavior against TS table.
Check: skill_github_auth + skill_scan lanes green.

Build decisions (executed): `ScanError::Http{status,
code, message, retry_after_ms}` carries provider status;
HTTP mapping emits it on every arm (TS sanitized table);
`scan_api_error` maps Http → Detailed 422
{code, details{status, retryAfterMs?}} and the limiter
TooManyRequests → Detailed 429 {code,
details{retryAfterSeconds}} with verbatim msg (was a
hardcoded substitute). Fallthrough keys on status
{401,403,404}; forced refresh is 401-only
(`is_refreshable`); legacy NotFound/denied predicates
kept for fake producers. Pre-op credential failures
already fell through per candidate in the E41 loop.
Limiter quotas/code were already TS-verbatim
(`skill_source_scan_limited`).

### S5 — close-out
ROUTE_CATALOG 10 rows, ci.yml lanes, fmt/clippy gates, lanes green,
commit + push + dispatch CI, watch.

## Explicitly deferred (loud, named follow-ups)

- W3-31b: cloud-connector broker token refresh/leases, GHES legacy
  anonymous transport (conscious-fix divergence stands unless
  revisited), snapshot cache + cacheScope re-auth, package storage /
  skill_package_deletions / PG-trigger app-code ports, catalog
  sync/store (static catalog stays), delivery-coordinator
  deadline/wake + recoverSetup + 403-deactivation worker parity,
  NOT-NULL rebuild of 0051 nullable cols, PG DDL mirror (SQLite-only
  like 0050–0056 + 0102).
- Standing residuals unchanged; coordinator ESCALATE for ledger
  bumps beyond phase13.
