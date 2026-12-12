# Phase 37 contract — DL-A scan core + entries schema (0.1.38)

Base: `checkpoint/0.1.38` (Phase 36 close-out; §10 scan/publish
substrate sizing at
`docs/plans/2026-12-09-phase36-contract.md:879-930`).
Migrations through 0054
(`crates/paperclip-db/src/lib.rs:236-237` registry tail).
Phase 37 = DL-A only: (1) scan trait seam + pure scan core
ported against FAKE reader/snapshot/audit (zero network, git,
or process in tests), (2) entries schema migration 0055 +
versions widening + pinned store ops. Publish tx (DL-B) and
create/import wiring (DL-C) are LATER phases — §6 non-goals
are binding. Standing rules: open/read every body cited;
in-memory/temp SQLite only in tests; no destructive commands.

## 1. Opened upstream bodies (pins come from these)

- Scan core `github-skill-source.ts` (321 lines, read whole):
  `GitHubRead` seam `:13-19`, `withScan` wrap `:43-46`,
  fallback `:49-63`, `scanRepository` `:65-306`, preview
  (non-goal, DL-C) `:309-321`.
- Inspect `skill-package-inspection.ts` (79 lines, read
  whole): `referencesIn :7-23`, `indexSkillPackagePaths
  :26-42`, `inspectSkillPackage :44-79`.
- Snapshot trait `skill-source-git-snapshot.ts:11-25`
  (`GitSkillSnapshot`, `GitSkillTreeEntry`,
  `GitSkillSnapshotOptions`); real subprocess body `:29+`
  is DL-D, not DL-A.
- Snapshot helpers `skill-snapshot.ts:1-28` (constants,
  `skillFileBytes`, `snapshotFile`, hash, path assert).
- Limiter `skill-source-scan-limit.ts:1-45` (read whole);
  caller identity/wiring lives in the DL-D provider.
- Repo package `skill-repository-package.ts:6-8,28-34`
  (`MAX_REPOSITORY_FILES=9990`, `MAX_REPOSITORY_BYTES=61MiB`,
  `repositoryPackageInspection`); manifest projection
  `:40-53` is publish-side (DL-B), not scan.
- Dependencies closure `skill-repository-dependencies.ts`
  (read whole, ~50 lines): subset inventory builder.
- Audit entry `company-skills.ts:2725-2738`
  (`auditSkillSnapshot` = tempdir write + delegate
  `auditInstalledSkillBytes`); delegate body UNSIZED —
  see E37-9. `classifyInventoryKind` starts `:759`;
  implementer opens the remainder before porting (E37-8).
- Schema `company_skill_sources.ts:9-47,76-91` (sources,
  entries) and `company_skills.ts:138-196` (snapshots
  deferred, versions `:158-196`).
- Shared types `packages/shared/src/types/skill-source.ts:
  1-34` (`SkillPackageInspection`, references) and
  `company-skill.ts:25-34,303,314-319` (inventory entry,
  audit finding) per R-S2.

## 2. Rust landed state (verified in this lane)

- Versions: 12 cols only, `migrations/0028…sql:41-54`;
  `skill_version_from` projection
  `crates/paperclip-db/src/lib.rs:17835-17850` and SELECTs
  `:24251,24269` carry none of the 5 new cols. All 5
  version INSERT sites use explicit 12-col lists, so
  nullable ADD COLUMNs are backward-compatible; widened
  ops MUST extend SELECT + `skill_version_from` or the
  fields stay invisible.
- Entries table ABSENT: deferred
  `migrations/0051…sql:17-18`; detail hardcodes
  `entries: []` at
  `crates/paperclip-server/src/routes_skill_sources.rs:207`.
  0055 is next free (latest 0054; registry
  `lib.rs:35ff` `include_str!` list must gain 0055).
- Sources cols complete since 0051 (nullable vs upstream
  NOT NULL, partial uniques absent — `0051:8-18`).
- Parser: `parse_github_skill_repository_url`
  `lib.rs:7555-7631` drops case-preserved `fullName`
  (struct `lib.rs:7505-7508` = url + tracking_ref only);
  scan needs it for apiPath `/repos/{parsed.fullName}`
  (`github-skill-source.ts:79`). Known LOW divergences
  (WHATWG dot-segments, bare `?`/`#`, UTF-16 ref length,
  tab/newline stripping) recorded at E37-12.
- No scan/GitHubRead/Snapshot/inspect/audit code exists
  in `crates/` (grep 0 hits). `sha2` already a db+server
  dep; `tokio-util` already a server dep; `async-trait`
  already in workspace tree (adapters Cargo).
- Placement edges: server Cargo depends db+adapters;
  adapters depends only `paperclip-domain`. Scan in
  adapters would force an `adapters->db` edge (parser) —
  rejected at E37-1.
- Test harness precedent: `Store::connect_memory()`
  (`lib.rs:618-624`); `phase36_store.rs:25-27,85-124`
  (own memory store + `run(test_block_on)` + latest-version
  + PRAGMA shape). Server services use inline
  `#[cfg(test)] mod tests` (`services/mod.rs:3-13` registry).

## 3. SLICE SCAN — traits + pure core + inspect + limiter

New module `crates/paperclip-server/src/services/skill_scan.rs`,
registered in `services/mod.rs`. Fake impls live in its
`#[cfg(test)] mod tests` only (never shipped).

### 3.1 Trait shapes (E37-2, E37-3)

```rust
#[async_trait]
pub trait GitHubRead: Send + Sync {
    async fn api_path(&self, api_path: &str,
        cancel: &CancellationToken) -> Result<Value, ScanError>;
    async fn open_snapshot(&self, input: OpenSnapshotInput,
        opts: SnapshotOptions) -> Result<Arc<dyn GitSkillSnapshot>, ScanError>;
    fn connection_id(&self) -> Option<&str> { None }
    fn grant_id(&self) -> Option<&str> { None } // carried, never branched on
    async fn with_scan(&self,
        op: futures::future::BoxFuture<'_, Result<ScannedSkillSource, ScanError>>
    ) -> Result<ScannedSkillSource, ScanError> { op.await } // identity default
}

#[async_trait]
pub trait GitSkillSnapshot: Send + Sync {
    fn commit_sha(&self) -> &str;
    fn tree_sha(&self) -> Option<&str> { None }
    fn download_bytes(&self) -> Option<u64> { None }
    fn entries(&self) -> &[TreeEntry];
    async fn read_blob(&self, e: &TreeEntry,
        cancel: &CancellationToken) -> Result<Vec<u8>, ScanError>;
    async fn read_blobs(&self, es: &[TreeEntry],
        cancel: &CancellationToken) -> Result<HashMap<String, Vec<u8>>, ScanError> {
        /* default: loop read_blob keyed by entry.sha */
    }
    async fn release(&self) -> Result<(), ScanError>;
}
```

- `TreeEntry { path: String, type_: String, mode: String,
  sha: String, size: Option<u64> }` mirrors
  `skill-source-git-snapshot.ts:11`; `type_` carries
  `blob|tree|commit` verbatim (tree skipped, symlink =
  mode `120000`, submodule = type `commit`).
- `OpenSnapshotInput { repository_url, ref_, commit_sha:
  Option<String> }`; `SnapshotOptions { cancel,
  on_download: Option<Arc<dyn Fn(DownloadProgress)+Send+Sync>>`
  — scan passes signal+onDownload only (`:91-94`);
  `beforeDownload` is provider-internal, DL-D limiter hook.
- `api_path` returns `serde_json::Value` (upstream
  `Promise<unknown>` `:14`, cast at `:79,:87`): scan core
  parses typed internal `RepoInfo { id: i64, full_name,
  default_branch }` / `CommitInfo { sha }` and validates.
  R-S2's typed-enum alternative REJECTED: the seam is a
  generic path call; DL-D real adapter needs the generic
  shape (401-retry/fallthrough). Fakes key `Value` by
  exact apiPath string.
- Cancellation = `tokio_util::CancellationToken`
  (server dep exists). Checked before+after every
  `api_path` (`:66-71` `read()` wrapper) and at every
  upstream `throwIfAborted` site; breach → `ScanError::Cancelled`.
- `connection_id` read into result (`?? null`, `:110,303`);
  `grant_id` NEVER read by scan (`:18` provider-side only).
- Server gains `async-trait.workspace = true` (already in
  workspace tree via adapters; no new crate). Mixed-style
  alternative (boxed futures per `plugin_host.rs:137-142`
  `HttpFetcher`) rejected for the two main traits; only
  `with_scan` is boxed (generic future is awkward under
  `async_trait`).
- Audit seam (E37-9): `#[async_trait] trait SkillAudit {
  async fn audit(&self, files: &[InventoryEntry],
  require_entrypoint: bool) -> Vec<AuditFinding>; }`
  injected into scan fns. `AuditFinding { code, severity:
  Warning|Error, message, path: Option<String> }`.
  DL-A ships only test fakes; real delegate is DL-D.

### 3.2 Pure scan core (E37-4..E37-7)

`scan_github_skills(input, read: &dyn GitHubRead,
audit: &dyn SkillAudit, options) -> Result<ScannedSkillSource,
ScanError>` + `scan_github_skills_with_package_fallback`
mirroring `:43-63`. `release()` exactly once after open
(success OR error; finally `:305`) via inner-result-then-
release structure; fake counts asserted in tests.

Pinned step order (line refs = upstream body):

1. `parseSkillRepository` (`:78`): invalid URL →
   422 `Enter an HTTPS GitHub repository or branch URL
   without credentials.` (`:29`, via db parser E37-12).
2. Repo: `GET /repos/{parsed.fullName}` (`:79`); falsy
   id/full_name/default_branch → 422 `GitHub returned
   incomplete repository information.` (`:80`).
   Canonical reparse from `repo.full_name` (`:81`).
3. Ref: `trackingRef = input.trackingRef || parsed` (`:82`);
   empty/`HEAD` → `default_branch` (`:83`). `commitSha`
   input bypasses commits call (`:86`); else
   `GET /repos/{canonical.fullName}/commits/{encodeURIComponent(trackingRef)}`
   (`:87`, percent-encode = encodeURIComponent set).
   Resolved + snapshot sha each revalidated
   `/^[a-f0-9]{40}$/i` else 422 (`:88,:97`, distinct
   messages `GitHub did not…` / `Git did not…`). Result
   `commitSha` = SNAPSHOT sha (`:96,303`). Scan does NOT
   compare snapshot.sha == resolved.sha (upstream `:91-97`
   never checks; real adapter does) — pinned as upstream
   parity, fake-divergence test documents it (LOW).
4. `openSnapshot({canonical.repositoryUrl, trackingRef,
   resolved.sha})` (`:91`). Entry guards: every entry
   `assertSkillSnapshotPath` (`skill-snapshot.ts:24-28`:
   non-empty, no leading `/`, no `\`/`\0`, no `X:`, no
   empty/`.`/`..` segment → `Invalid skill file path`,
   a plain Error not 422) + path >4096 chars or >64
   segments → 422 (`:104`).
5. Roots: blob + `/(^|\/)skill\.md$/i` + mode ∈
   {100644,100755} (`:107`), grouped by posix dirname
   (`:114-120`); >1/dir → per-skill error string, no
   throw (`:209`). Zero roots → early return (`:108-113`)
   bypassing package/file limits.
6. Selection: all roots if `packageMode=repository` or no
   `onlySkillPath`, else exact `path == onlySkillPath`;
   sorted `localeCompare` (`:121`) → pinned BYTE order
   with recorded divergence (see E37-10 hash note; root
   order only affects candidate order, tests pin byte
   order for ASCII paths).
7. Ownership (`:125-144`): owners seeded dir→self,
   memoized ancestor climb, `.`→null, trees skipped,
   only selected owners inventoried. Nested root steals
   subtree from outer root.
8. Limits (all 422 via `ScanError::Unprocessable`):
   >1000 selected pkgs (`:122`), >10000 expanded files
   (`:150`), declared bytes >100MiB (`:152-154`, blobs
   ≤1MiB only), actual bytes >100MiB (`:194-195`, reused
   blob counts per copy `:193`). Per-file >1MiB (declared
   or actual) = warning+exclude, never throw (`:185,190,216`).
   Constants: 1MiB `:22`, 1000 `:24`, 100MiB/10000 from
   `skill-snapshot.ts:4-5`.
9. Per-skill (`:201-236`): non-regular → file warning
   (`:214`); `kind=script` iff mode 100755 or `#!` prefix
   else `classifyInventoryKind` (`:218`, E37-8); relative
   path root→`SKILL.md` else strip prefix (`:217`);
   `snapshotFile` binary rule (`skill-snapshot.ts:10-15`:
   NUL or non-UTF8-roundtrip → base64); SKILL.md missing
   → error `:222`, base64 SKILL.md → error `:224`;
   name = frontmatter.name.trim ‖ basename(dir) ‖
   full_name (`:225`), description frontmatter|string→null
   (`:226`); audit skipped when pre-error, severity-error
   findings joined `{path}: {msg}` into `error` (`:227-228`);
   inspect + commitSha (`:229`); `retainFiles=false` →
   `files: []` (`:231`); candidate progress event (`:233`).
10. Result (`:299-304`): `repositoryUrl =
    https://github.com/{full_name.toLowerCase()}` (≠
    canonical used for snapshot), `repositoryId =
    String(repo.id)`, `scanBytes` informational ONLY
    (`min(100MiB, Σ blob sizes, missing size = 100MiB)`
    `:300` — never an enforcement value), `candidates` =
    skills minus files, global symlink/submodule warnings
    (`:156`).
11. Fallback (`:49-63`): ONLY repository mode + error
    whose message starts `Repository package exceeds`
    (9990-file `:174` / 61MiB `:166,176,253` throws) →
    retry `repositorySubset=true`; subset same-prefix
    fail → skills-mode rescan + exact warning push
    (`:59`); all else rethrow; abort checked (`:53`).
    Rust dispatches on typed `ScanError::RepositoryPackageExceeds`
    variant whose Display keeps the exact prefix (message
    parity; regex dispatch rejected, behavior identical).
    1000/10000/100MB messages NEVER match/fallback.
12. Repository mode (`:239-298`): subset inventory via
    ported `skillRepositoryDependencies` (1MiB/file +
    61MiB total-throw in callback `:159-173`; non-subset =
    all non-tree entries `:173`), readable filter
    (`:175`), audit `require_entrypoint=false` (`:261`),
    unsafe = severity-error ∧ code ∈
    {`remote_fetch_exec`, `secret_exfiltration`} (`:262`);
    unsafe without path → 422 (`:263`); unsafe files
    omitted, other errors → warnings (`:264-267`); only
    affected skills re-audited/re-inspected (`:270-294`);
    all references filtered to non-included paths (`:296`).
    `repositoryPackageInspection` ported verbatim
    (`skill-repository-package.ts:28-34`, incl. invalid
    manifest → warning + auto-discovery).
13. Inspect port (`skill-package-inspection.ts:7-79`)
    verbatim: fenced-block strip, prose-code strip,
    md-link/ref-def + inline-code resource extraction,
    scheme/`/`#` skip, `decodeURIComponent` (malformed →
    skip), root-relative vs dirname resolution, in-package
    skip, `missing|outside_package` kinds, dedup
    `{file}:{resolved}`, files projection with byte
    sizes, `requirements` = compatibility trim‖null,
    warnings = severity-warning messages EXCLUDING
    `broken_internal_link`. `indexSkillPackagePaths`
    100k cap → 422 (`:30`). Posix helpers (dirname/
    basename/join/normalize/relative) hand-rolled on `/`
    in-module (no `std::path` host semantics).

### 3.3 Limiter pure port (E37-11)

`create_skill_source_scan_limiter(now: impl Fn() -> u64`)
porting `skill-source-scan-limit.ts` verbatim into
`skill_scan.rs`: process-local `Mutex<HashMap<String,
Bucket>>`, buckets `caller:` (active1/scans30/downloads6)
+ `company:` (active2/scans60/downloads12), 60_000ms
sliding window (strict `> now-60000` prune), caller-before-
company check order, denied never charged, `before_download`
checks both buckets before pushing any, idempotent
`release` decrements active only, errors
`ScanError::TooManyRequests { msg, code:
skill_source_scan_limited, retry_after_seconds }` (5
active / 60 scans+downloads). WIRING into `withScan` is
DL-D provider work — DL-A lands the pure limiter + fake-
clock tests only (no scan-core call sites).

Error taxonomy (E37-5): `ScanError::{Unprocessable(String)
→422, RepositoryPackageExceeds(String)→422+fallback,
TooManyRequests{..}→429, Cancelled, Provider(String),
InvalidPath(String)}`. Messages verbatim from bodies
above; HTTP mapping is DL-C, DL-A asserts variants+text.

## 4. SLICE SCHEMA — migration 0055 + store ops (DB lane)

File `crates/paperclip-db/migrations/0055_skill_source_entries.sql`,
registered after 0054 in the `lib.rs` `include_str!` list.
House TEXT translation, header records every divergence
loud (0050/0051 precedent). Exact DDL pinned:

Entries (upstream `company_skill_sources.ts:76-91`; FK
targets companies/sources/skills exist):

```sql
CREATE TABLE IF NOT EXISTS company_skill_source_entries (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_id TEXT NOT NULL REFERENCES company_skill_sources (id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT,
  inspection_json TEXT,
  skill_id TEXT REFERENCES company_skills (id) ON DELETE SET NULL,
  selection TEXT NOT NULL DEFAULT 'new'
    CHECK (selection IN ('selected','excluded','new')),
  present INTEGER NOT NULL DEFAULT 1,
  error TEXT,
  UNIQUE (source_id, path)
);
CREATE INDEX IF NOT EXISTS company_skill_source_entries_company_skill_idx
  ON company_skill_source_entries (company_id, skill_id);
```

- Column name `inspection_json` pinned (house `_json`
  consistency with `file_inventory_json` 0028:50; upstream
  `inspection` name REJECTED). `selection` CHECK is house
  hardening over upstream `$type`-only (0050 precedent).
  NO timestamps (upstream none `:76-87`).

Versions widening (upstream `company_skills.ts:164-168,180-194`):

```sql
ALTER TABLE company_skill_versions ADD COLUMN repository_snapshot_id TEXT;
ALTER TABLE company_skill_versions ADD COLUMN repository_skill_path TEXT;
ALTER TABLE company_skill_versions ADD COLUMN package_snapshot_id TEXT;
ALTER TABLE company_skill_versions ADD COLUMN package_file_map TEXT;
ALTER TABLE company_skill_versions ADD COLUMN migration_at TEXT;
CREATE INDEX IF NOT EXISTS company_skill_versions_repository_snapshot_idx
  ON company_skill_versions (repository_snapshot_id);
CREATE INDEX IF NOT EXISTS company_skill_versions_package_snapshot_idx
  ON company_skill_versions (package_snapshot_id);
CREATE INDEX IF NOT EXISTS company_skill_versions_migration_idx
  ON company_skill_versions (migration_at) WHERE migration_at IS NOT NULL;
DROP INDEX IF EXISTS company_skill_versions_skill_created_idx;
CREATE INDEX IF NOT EXISTS company_skill_versions_company_skill_created_idx
  ON company_skill_versions (company_id, company_skill_id, created_at);
```

- E37-13 snapshots-FK DECISION = option A: plain TEXT, NO
  FK. Upstream RESTRICT FKs target
  `company_skill_repository_snapshots` (`:138-156`) ABSENT
  in Rust; SQLite REFERENCES to a missing parent is
  unsafe. Precedent: plain-TEXT-no-FK `access_source_id`
  (0050). Snapshots table + FKs deferred DL-B/DL-D.
- E37-14 `migration_at` NO default: pre-existing rows NULL
  = not migration-pending (partial-index semantics
  `:180`); upstream `defaultNow` `:168` would mark every
  legacy row pending. DL-B writers stamp explicitly.
- `package_file_map` TEXT (JSON array text, house style);
  projection parses via `json_text` like file inventory.

Sources partial uniques (upstream `:45-46`; cols exist
since 0051 — deferred there for the absent producer):

```sql
CREATE UNIQUE INDEX IF NOT EXISTS company_skill_sources_repository_ref_idx
  ON company_skill_sources (company_id, repository_url, tracking_ref)
  WHERE removed_at IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS company_skill_sources_identity_ref_idx
  ON company_skill_sources (company_id, repository_id, tracking_ref)
  WHERE removed_at IS NULL;
```

Risk pinned: pre-existing duplicate non-NULL rows abort
index creation loudly (correct fail-closed; NULL rows
exempt in SQLite, matching upstream). NOT-NULL hardening
of 0051(a) cols needs a table rebuild — explicitly
DEFERRED, not in 0055. PG mirror sealed deferred
(0051 precedent).

Store ops (pinned signatures; DL-B consumes, DL-A lands
+ tests them standalone):

- `list_skill_source_entries(company_id, source_id) ->
  Vec<Value>` ORDER BY `path`; camelCase projection
  `{id, companyId, sourceId, path, name, description,
  inspection (parsed JSON|null), skillId, selection,
  present (bool), error}`. Cross-company/source rows
  never returned.
- `upsert_skill_source_entry(company_id, source_id,
  entry: NewSkillSourceEntry{path,name,description,
  inspection_json: Option<String>, skill_id: Option<Uuid>,
  selection: Option<String>, present: bool, error}) ->
  Value`: `INSERT … ON CONFLICT(source_id,path) DO UPDATE`
  name/description/inspection_json/present/error always;
  `skill_id`/`selection` updated only when `Some`
  (insert defaults: skill_id NULL, selection `'new'`,
  CHECK enforced by DDL). Returns projected row.
- Versions: extend `skill_version_from` (`lib.rs:17835`)
  with `repositorySnapshotId`, `repositorySkillPath`,
  `packageSnapshotId` (opt_text), `packageFileMap`
  (json_text→null when NULL), `migrationAt` (opt_text);
  extend both SELECT lists (`:24251,24269`). Existing
  INSERT sites unchanged (new cols NULL default).
- `set_skill_version_package(company_id, skill_id,
  version_id, repository_snapshot_id: Option<Uuid>,
  repository_skill_path: Option<String>,
  package_snapshot_id: Option<Uuid>,
  package_file_map_json: Option<String>,
  migration_at: Option<String>) -> StoreResult<Value>`:
  company+skill-scoped UPDATE, NotFound when no row,
  returns widened projection. DL-B publish stamps via this.
- Parser field (E37-12, DB lane): add
  `pub full_name: String` (case-preserved owner/repo
  post-`.git`-strip) to `ParsedGithubSkillRepository`
  (`lib.rs:7505`); only construction site is the parser
  itself. No behavior change to existing consumers.

## 5. Pins

- E37-1 PLACEMENT: scan core+traits+inspect+limiter in
  `paperclip-server::services::skill_scan` (module file
  `services/skill_scan.rs`, registered `services/mod.rs`).
  Adapters placement REJECTED (forces `adapters->db` for
  parser/types or duplicates the parser). Schema+ops in
  `paperclip-db`. Filename `skill_scan.rs` pinned over
  `skill_source_scan.rs` (upstream fn name; peers
  `skill_policy`/`skill_source_worker`).
- E37-2 TRAITS: §3.1 shapes verbatim (`GitHubRead`,
  `GitSkillSnapshot`, tree entry, options). `api_path`
  returns `Value`; `grant_id` carried never read;
  `with_scan` boxed-future identity default.
- E37-3 ASYNC: `#[async_trait]` on both traits; server
  Cargo adds workspace `async-trait` (in tree already).
- E37-4 REF: §3.2 steps 1-4 verbatim (repo→canonical
  reparse→trackingRef precedence→HEAD/default→commitSha
  bypass→40-hex×2→snapshot sha wins; no sha-equality check).
- E37-5 ERRORS: §3.2/§3.3 taxonomy; messages verbatim;
  fallback dispatches on typed variant, Display prefix
  `Repository package exceeds` preserved.
- E37-6 LIMITS: 1000 pkgs / 10000 files / 100MiB declared+
  actual / 1MiB per-file warn-exclude / 9990 files + 61MiB
  repo / 4096-char + 64-segment paths / 100k index paths.
  Existing `publish_skill_file_version` caps
  (`lib.rs:24419-24420`) are a different path — NOT reused.
- E37-7 FALLBACK+REPO-MODE: §3.2 steps 11-12 verbatim
  incl. subset deps port, unsafe-code omission, re-inspect
  affected only, exact skills-mode fallback warning (`:59`).
- E37-8 CLASSIFY+FRONTMATTER: `classifyInventoryKind`
  ported from `company-skills.ts:759+` (implementer opens
  remainder first); `snapshotFile`/`skillFileBytes`/
  `assertSkillSnapshotPath` from `skill-snapshot.ts:7-28`.
  Frontmatter = scalar subset ONLY (name/description/
  compatibility; plain + single/double-quoted scalars in
  `---` block): full YAML (`frontmatter.ts`, 652 lines)
  DEFERRED loud — folded/literal styles diverge (MEDIUM,
  recorded; DL-C revisit if discovery parity demanded).
- E37-9 AUDIT SEAM: `SkillAudit` trait injected (§3.1);
  fakes only in DL-A. Real `auditInstalledSkillBytes`
  delegate BLOCKED/deferred DL-D (body unsized beyond
  `company-skills.ts:2725-2738` tempdir writer). Scan
  control flow (skip-on-error, join, omission) pinned now.
- E37-10 HASH: `skillSnapshotHash` NOT in DL-A (scan core
  never hashes; publish DL-B does). BLOCKED for DL-B:
  upstream `[...files].sort(localeCompare)`
  (`skill-snapshot.ts:18`) is JS default-locale ICU order;
  Rust std byte order diverges on case/punct/non-ASCII.
  DL-B must pin ICU-subset port vs accepted divergence
  with golden vectors before stamping `snapshotHash`.
  `sha2` dep already present (no new dep when unblocked).
- E37-11 LIMITER: pure port §3.3; wiring DL-D.
- E37-12 PARSER: add `full_name` field only. Existing
  divergences (dot-segments MEDIUM; bare `?`/`#`, UTF-16
  length, control stripping LOW) DEFERRED loud, untouched.
- E37-13 SNAPSHOT FKs: plain TEXT no FK in 0055 (§4).
- E37-14 MIGRATION_AT: NULL/no-default (§4).
- E37-15 ENTRIES DDL+OPS: §4 verbatim incl.
  `inspection_json` name, selection CHECK, partial
  uniques in 0055, NOT-NULL hardening deferred.
- E37-16 NO ROUTE CHANGE: detail keeps `entries: []`
  (`routes_skill_sources.rs:207`) through DL-A; wiring
  the list op into routes is DL-C.

## 6. Lanes (disjoint files; sequence DB → SCAN)

- Lane DB (FIRST, alone): `migrations/0055…sql`,
  `lib.rs` (registry entry, `full_name` field,
  `skill_version_from`+SELECTs, entries ops,
  `set_skill_version_package`), `tests/phase37_store.rs`.
  No server files.
- Lane SCAN (AFTER DB): `services/skill_scan.rs` (new),
  `services/mod.rs` (one registration line), server
  `Cargo.toml` (`async-trait.workspace`). No db files.
  Sequence required ONLY for the `full_name` parser field
  (E37-12); scan core otherwise needs no DB-lane output
  (pure over traits). File sets disjoint either way.
- Coordinator: run DB lane tests green before dispatching
  SCAN. Each lane: `CARGO_HOME=/tmp/pl-cargo-home`, memory
  SQLite only, zero network/git/process in tests.

## 7. Test plan

SCAN (inline `mod tests`, `#[tokio::test]`; fakes:
`FakeGitHubRead{api: HashMap<String,Value>, snapshot:
Arc<FakeSnapshot>, connection_id}` keyed by EXACT apiPath;
`FakeSnapshot{entries, blobs: HashMap<sha,Vec<u8>>,
commit_sha, tree_sha, download_bytes, release_count:
AtomicUsize, batch: bool}` with `read_blobs` absent-variant
coverage; `FakeAudit{findings by (path,code)}`):

1. Ref: invalid URL 422; incomplete repo 422; input
   commitSha bypasses commits call (fake has no commits
   entry); HEAD/empty→default_branch; input trackingRef
   beats URL ref; non-40hex at resolved AND snapshot
   sites (distinct messages); snapshot sha (≠resolved)
   becomes result commitSha.
2. Roots/ownership: nested SKILL.md steals subtree;
   repo-root skill (dir `.`); unowned files inventoried
   nowhere; `onlySkillPath` exact filter; repository mode
   selects all; multiple SKILL.md/dir → error string,
   audit NOT called; zero roots early-return shape.
3. Limits: >1000 pkgs (fake size fields, no big allocs);
   >10000 files; declared >100MiB via `size` fields;
   actual >100MiB via ONE shared 1MiB blob ×101 entries
   (sha-cache reuse counts per copy, 1MiB alloc); path
   4097 chars / 65 segments 422; invalid path segment.
4. Per-file: >1MiB declared+actual warn-exclude (exact
   `:216` text); symlink+submodule global AND per-file
   warnings, excluded from `files[]` but in `fileCount`;
   binary SKILL.md base64 error `:224`; oversize SKILL.md
   missing error `:222`; script kind via 100755 and `#!`.
5. Audit/inspect: severity-error findings joined into
   `error` (no throw/omit); warning findings excluding
   `broken_internal_link` reach `inspection.warnings`;
   references: md link, ref-def, inline-code resource,
   fenced/prose-code stripped, `missing` vs
   `outside_package`, malformed % skipped; requirements
   from compatibility; 100k-path index cap 422.
6. Fallback: repo 9990/61MiB → subset success
   (`repositorySubset=true`); subset fail → skills mode +
   exact `:59` warning; 1000-limit error does NOT fall
   back; non-repository mode never falls back.
7. Repo-mode omission: `remote_fetch_exec` finding →
   file omitted + affected skill re-inspected, sibling
   untouched; unsafe finding without path → 422;
   non-unsafe error findings retained as warnings.
8. Lifecycle: `release()` count ==1 on success and on
   mid-scan error; cancellation before repo call and
   after commits call → `Cancelled`, snapshot never
   opened in first case; `read_blobs` None-variant scan
   still correct (per-blob fallback).
9. Limiter (fake clock): caller/company active caps,
   scan/download windows, exactly-60s expiry, denied not
   charged, idempotent release, 429 codes/retryAfter.

SCHEMA (`crates/paperclip-db/tests/phase37_store.rs`,
phase36 harness copy):

1. Latest == `0055_skill_source_entries`; PRAGMA:
   entries cols/types, versions has 5 new cols,
   `foreign_key_list` entries FKs (3), indexes present
   (entries company_skill, 3 versions idxs, 2 partial
   uniques; old skill_created idx gone).
2. CHECK: bogus `selection` insert rejected; UNIQUE
   (source_id,path) conflict; partial uniques: dup
   (company,url,ref) removed_at NULL rejected, removed
   row exempt, NULL repository_id exempt.
3. Ops: upsert insert→conflict-update (selection/skill_id
   preserved when None, overwritten when Some); list
   order + cross-company isolation; cascade delete
   source→entries, skill delete→entry skill_id NULL.
4. Versions: legacy INSERT path (create snapshot op)
   round-trips 5 new keys as null; `set_skill_version_
   package` stamps + projection reads back; wrong
   company → NotFound.

## 8. Non-goals (binding)

Publish tx + selection state machine + `newSkillKey`
(DL-B); create/importFromUrl/preview wiring + detail
route `entries` (DL-C); real `GitHubRead` HTTP adapter
and git-snapshot subprocess/cache (DL-D); repository
snapshots table + version FKs (DL-B/DL-D); package
store; real audit delegate (E37-9); snapshotHash
stamping (E37-10); limiter wiring into provider
`withScan` (pure port only); worker tick changes
(`skill_source_worker.rs` links-only stays); full YAML
frontmatter (E37-8); parser divergence fixes (E37-12);
NOT-NULL hardening rebuild; PG mirror.

## 9. Close-out dispositions (coordinator, 0.1.39)

- **SCAN PASS after gap-fix (E37-1..E37-8/E37-11/E37-12).**
  Traits + pure scan core + inspect + classify + limiter
  pure port in `services/skill_scan.rs` (40 tests, fakes
  only, zero network/git). Security MEDIUM (batch-prefetch
  1MiB-actual bypass) FIXED by gap-fix at all named sites
  + consumers, 4 failing-without tests. Correctness
  MEDIUMs (inline-code prefix case; frontmatter dup-key/
  comment/non-string) were NOT passed to gap-fix (script
  read only security findings) — FIXED inline by
  coordinator: case-insensitive prefixes, dup-key
  last-wins, plain-comment strip, YAML non-string guard;
  parity test added. Recorded loud.
- **SCHEMA PASS after gap-fix (E37-13..E37-16).** Migration
  0055 exact DDL (entries + 5 versions cols plain-TEXT
  no-FK option A + partial uniques; `migration_at`
  NULL/no-default pinned). Entries ops + cross-company
  skill-link guard (security MEDIUM FIXED by gap-fix with
  failing-without test). Parser `full_name` landed
  (E37-12). Ledger bumps 54→55 mechanical + phase35 seed
  derivation fix (partial-unique survivorship) — same
  class, ratified. Route `entries:[]` untouched (E37-16).
- **Dependency note:** `async-trait` added as a direct
  `paperclip-server` dependency edge (workspace dep
  already in tree via adapters; Cargo.lock +1 edge line,
  zero new crates). Live-vetted by prior tree presence.
- **Coordinator clippy fix:** SCAN lane code carried 9
  clippy errors under `-D warnings` (8 machine-fixed via
  `cargo clippy --fix`, 1 manual type alias in test
  fakes); behavior-identical, skill_scan tests rerun
  green (40). Second coordinator-side clippy cleanup in
  two phases — lanes should run `-D warnings` locally.
- **Carried LOWs loud:** entries cloned before count cap
  (upstream parity; DL-D provider allocates anyway);
  size=None skips pre-allocation gate (DL-D must supply
  sizes); snapshot sha != resolved sha accepted (DL-D
  MUST enforce equality); inspect fence/% edges
  fail-visible advisory only; store upsert length caps
  absent (scan asserts pre-write); invalid legacy base64
  reads empty (DL-B must not feed external base64);
  UTF-16 length parity (astral paths); inspect index-cap
  swallow (unreachable in scan flow); has_read_blobs
  additive trait method (recorded).
- **Gates (0.1.39):** fmt clean; enumeration exactly
  1476; full workspace 1476 passed / 0 failed; clippy
  clean (after fixes); audit 1 allowed chrono; catalog
  unchanged 285/373 exact; both smokes PASS; scenarios
  10/10 (both binaries built). Disk: pre-gate clean per
  lesson; suite ended at 4.4G free but green.
- Standing: DL-B publish tx + snapshotHash ICU decision
  (E37-10 BLOCKED golden vectors), DL-C create/import
  wiring (E35-12/E35-13), DL-D real adapters (GitHubRead
  HTTP, git snapshot subprocess, limiter wiring, audit
  delegate E37-9), Blockers A–D, D1, D6, OAuth-AS, PG
  proof 0006–0055.
