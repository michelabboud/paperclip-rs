# W3-32 — Skill catalog files, install, workspace scan, audit, and reset

Frozen from the W3-32 research workflow (6 angles + synthesis; all
parts read). TS bodies named below are the authority — read them
directly before coding each step; this plan pins scope and the
decisions (D1–D8) that research left open.

TS sources: `server/src/routes/company-skills.ts` (:484-510 catalog
list/detail/files, :1636 install-catalog, :1687 browse-project,
:1698 scan-projects, :1775 audit, :1871 reset, :232-280
assertCanMutateCompanySkills, :5052-5099 installUpdate,
:5101+ resetSkill, :5223 browseProjectWorkspace, :5787-5812
buildCatalogSkillMetadata, :5864-6002 installFromCatalog),
`server/src/services/skills-catalog.ts` (:159 enrichment, :272-374
list/detail/read), `server/src/services/skill-access.ts`,
shared validators `packages/shared/src/validators/company-skill.ts`
(:253-300 audit/reset/scan/browse, :580 list query, :595
install-catalog), types `company-skill.ts:659-732`.

Rust already ships catalog list/detail for skills+teams
(`routes_catalog.rs`), the embedded manifests (17 skills, 106 file
entries: 16 local / 27 files + 1 GitHub `last30days` / 79 files),
teams body vendoring + integrity verifier, free-form
`source_type='catalog'`-capable `company_skills` rows, managed
publish ops, folders, and `LocalSkillAudit`. W3-32 is the missing
six routes + the vendored skills bodies + the catalog producer.

## Decisions

- D1 Substrate (smaller chunks): install-catalog ships on gates +
  provenance via existing ops (`import_legacy_company_skill` /
  managed inline publish) with `originPackageSnapshotId` omitted
  loud → W3-32c. No new migration (stub "No migration" holds;
  `source_type` is free-form TEXT). If the S0 spike shows the
  legacy op cannot express the TS gates (existing-by-key, slug
  409, force, unchanged short-circuit), add ONE dedicated catalog
  install db op in S1b instead — still no migration.
- D2 Vendor bodies compile-time (teams precedent): the 27 local
  skill files vendored under `assets/skills-catalog/catalog/**`
  with a `SKILL_BODY_FILES` pin table (sha256+sizeBytes from the
  manifest, generalized from `verify_team_bodies`). The GitHub
  entry (`last30days`) is excluded loud → W3-32b: files/install
  answer the pinned 422, never a fake 404/empty.
- D3 Hash mismatch status: skills routes use the TS 422
  `Pinned catalog file hash mismatch for <id>:<path>.` (teams
  route keeps its existing loud 500 — separate pin).
- D4 Path handling: Rust rejects unsafe paths
  (`catalog_path_is_safe`: absolute/`..`/backslash/NUL/empty
  segment) with the membership 404 — named divergence from TS
  normalize-and-pop; a normalized escape lands outside the
  manifest membership set either way.
- D5 List enrichment: S0 adds TS `packageName`/`packageVersion`
  injection (`skills-catalog.ts:159`) to the skills list response
  (candidate fix; do not reopen detail). Manifest-unavailable
  stays loud 500 (intentional divergence from TS `[]`).
- D6 Audit: R5 runs `LocalSkillAudit` over the skill's DB
  inventory (current version files); structurally absent
  findings (`inventory_mismatch`, `origin_unavailable`,
  `local_modifications`, `symlink`, `path_out_of_tree`) are
  enumerated in the module header, never faked. Persist stamps
  (`installedHash`, `originHash`, `auditVerdict/Codes/ScannedAt/
  ScanVersion`, `userModifiedAt`, `updateHoldReason`) exactly as
  the W3-31 fallbacks read them. Read TS `persistAuditMetadata`
  body at build time (research located it by symbol only).
- D7 Browse/scan host-FS boundary: reuse
  `assert_local_import_source_allowed` (approved roots,
  canonical containment, `__packages__` exclusion, provenance
  overlap invisible-404 / visible-422). Symlink TOCTOU between
  check and read is the accepted residual (re-canonicalize at
  read inside the same helper call); scan-import writes go
  through the S1b pipeline only.
- D8 Reset: gates + stamps full in W3-32 (catalog-only 422,
  expectedVersionId 409, force/`userModifiedAt`, audit
  hard-stop). Both restore arms (managed originVersionId read;
  pinned-origin `__catalog_origins__` materialization) need the
  deferred substrate → loud 409 `Pinned catalog origin bytes
  are unavailable; run skills update explicitly instead.` →
  W3-32c. Never silently no-op.

## Steps

### S0 — vendor + pin + unify (no routes)
Copy the 27 local files; generalize the teams verifier to every
manifest file (safe path, present body, sha256+sizeBytes);
unify duplicate manifest consts (`routes_skills.rs` copy goes);
language union (html/css) in `infer_catalog_language`; S0/D5
list enrichment; fix stale `routes_catalog.rs` header. Spike:
legacy-op semantics vs TS gates + in-memory inventory audit
acceptance — record the outcome in-step.
Entry-diff the vendored Rust manifest against TS
`generated/catalog.json` and copy any drift with provenance.
Check: `cargo test -p paperclip-server --lib routes_catalog` green.

### S1a — R1 catalog files route
`GET /api/skills/catalog/{catalogId}/files` in
`routes_catalog.rs`: `assertAuthenticated` (401
`Unauthorized` only for actor none), `?ref=` overrides path,
`?path=` default `SKILL.md`, ambiguous-slug 409
`Catalog skill slug "<ref>" is ambiguous. Use an id or key.`,
unknown 404 `Catalog skill not found`, file miss 404
`Catalog skill file not found`, asset 415 `Catalog asset
previews are not supported.`, hash mismatch 422 (D3), GitHub
entry loud pinned 422 (D2). Response `{catalogSkillId, path,
kind, content, language, markdown}`.
Check: routes_catalog lane green incl. new files tests.

### S1b — R2 install-catalog
`POST /api/companies/{companyId}/skills/install-catalog` in
`routes_skills.rs`: schema (`catalogSkillId` min-1, `slug`
nullable opt, `force` opt) → coded `skills.install` authorize
`{sourceType:"catalog", sourceLocator: catalogSkillId}`
(route + publish re-assert) → resolve (404/409 literals) →
compatibility 422 `Catalog skill <id> is not compatible.` →
slug invalid 422 → slug/key conflicts 409 verbatim →
unchanged short-circuit → audit gates (hard-stop / local
modifications 422s with `{updateHoldReason, audit}` details,
force overrides) → provenance stamps exact (D1 list:
`sourceKind:"catalog"`, `catalogId/Key/Kind/Category/Path/
Source`, `packageName/Version`, `originHash=contentHash`,
`originVersion`, `originSnapshotLocator`, `sourceRef=
contentHash`, row `sourceType:"catalog"`,
`sourceLocator: source.url ?? null`) → activity
`company.skill_catalog_installed|_updated` →
`201 created / 200 updated|unchanged {action, skill,
catalogSkill, warnings}`. Trust gate: `scripts_executables`
(`last30days`) blocked by the compatibility arm.
Check: `cargo test -p paperclip-server --lib routes_skills` green.

### S2 — R3 browse-project (read-only)
`POST .../skills/browse-project`: schema `{projectId guid,
workspaceId guid, path nullable opt}` → coded `skills.import`
`{sourceType:"workspace"}` → project/workspace lookup 404s →
`remote_managed`/no-cwd 422 → D7 boundary → entries
`{name, path, kind directory|file, isSkill}`, no symlinks, no
`.git`/`node_modules`, 250 cap + `truncated`.
Check: routes_skills lane green (symlink-escape / `..` /
remote-managed / missing-cwd cases).

### S3a — R4 scan-projects discover-only
`POST .../skills/scan-projects` mode `preview` (or selection
absent): schema `{projectIds?, workspaceIds?, mode
import|preview, selection[]}` → candidates/conflicts/skipped/
warnings, ZERO writes (asserted in test).
Check: routes_skills lane green.

### S3b — R4 scan selection import
Mode `import` with selection: per candidate reuse the S1b
pipeline (provenance + audit gates per skill, force rules);
result shape mirrors TS scan-import response.
Check: routes_skills lane green both halves.

### S4 — R5 audit route
`POST .../skills/{skillId}/audit`: coded `skills.test`
authorize (resource from stored skill) BEFORE load; missing →
404 `{error:"Skill not found"}`; `LocalSkillAudit` over DB
inventory (D6); persist metadata stamps; activity
`company.skill_audited` `{verdict, codes, installedHash,
originHash, scanVersion}`; response = audit result schema
(`skillId, installedHash, originHash, verdict, codes,
findings[{code,severity,message,path}], scannedAt,
scanVersion`). Interop pin: W3-31 update-status fallbacks
read the stamped fields.
Check: routes_skills lane green + interop test.

### S5 — R6 reset + close-out
`POST .../skills/{skillId}/reset`: schema `{force?,
expectedVersionId?}` → coded `skills.reset` → missing 404 →
non-catalog 422 `Only catalog-managed company skills support
reset.` → expectedVersionId 409 `Skill version changed. Read
the current version before retrying.` → `userModifiedAt` &
!force 422 → audit hard-stop gate → restore arms loud 409 per
D8. Close-out: ROUTE_CATALOG 6 rows, CI lanes (server
`routes_catalog` + `routes_skills`; db only if an op landed),
fmt + clippy `-D warnings`, commit/push/CI watch.
Check: both server lanes + fmt/clippy green; CI success.

## Explicitly deferred

- W3-32b: GitHub-sourced catalog entry live fetch via the
  GitHubRead seam (pinned commit, per-file sha verify) +
  catalog sync/store refresh.
- W3-32c: package-snapshot substrate
  (`originPackageSnapshotId`, managed prepare/read/publish,
  `skill_package_deletions`) + reset origin-restore arms +
  teams skills-materialization bridge (coordinate with the
  teams lane; do not duplicate).
- Teams catalog parity (full preview/install, agent rights,
  `collisionStrategy`) — separate lane, out of scope here.
- W3-31b (package storage) and W3-31c (legacy re-import
  substrate) unchanged by this plan except D1's producer.

## ROUTE_CATALOG + CI lanes

Six rows: files GET, install-catalog POST, browse-project
POST, scan-projects POST, audit POST, reset POST. CI: server
lanes `routes_catalog` + `routes_skills` (existing names —
verify at S5); db lane only if S1b lands a new op.

## Build record (executed)

- S0: 27 bodies vendored + sha256-verified at copy time; Rust
  manifest verified byte-identical to TS `generated/catalog.json`
  (entry-diff clean). Verifier generalized (`verify_catalog_bodies`,
  label team/skill); manifest const unified into
  `routes_catalog::catalog_skill_content_hash`; list+detail
  package enrichment shipped. Legacy-op spike outcome: existing
  ops cannot express multi-file inventory versions → S1b landed
  ONE new db op (`install_catalog_company_skill`, generalized in
  S3 with a `sourceType` input; still no migration — D1 holds).
- S1a: files route shipped; GitHub entry answers the pinned
  422 `Unsupported catalog source type: github` (D2).
- S1b: install-catalog shipped with exact provenance stamps;
  `originPackageSnapshotId` omitted loud → W3-32c (D1). Folder
  ensure via new `ensure_bundled_skill_category_folder` op.
  Audit via `LocalSkillAudit` + inventory hash port
  (`sha256:`-prefixed, SKILL.md-first sort).
- S2: browse-project shipped on canonical containment (realpath
  pair checks; symlink entries filtered at listing).
- S3a/S3b: scan-projects shipped as one handler with preview/
  import modes (plan split kept as modes; preview asserts zero
  writes in tests). Persist via the generalized install op
  (`sourceType:"local_path"`) + new
  `ensure_project_skill_folder` op. Binary file contents are
  read lossy-UTF8 into inventory (divergence noted; TS reads
  bytes into managed storage — W3-32c substrate).
- S4: audit route shipped; absent findings enumerated (disk
  walk findings + inventory reconstruction limits; mismatch is
  producible on the disk arm and implemented there).
- S5: reset shipped with the vendored-body origin arm fully
  implemented (local entries) — better than the D8 loud-409
  fallback; `originVersionId` arm and GitHub entries keep the
  loud pinned 409 → W3-32c. `originSnapshotLocator` stamped
  null (no FS materialization).
