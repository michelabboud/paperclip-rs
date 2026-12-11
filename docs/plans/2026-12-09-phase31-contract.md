# Phase 31 contract — skill-sources DB subset + portability approval-in-batch (0.1.33)

Smaller chunk per owner direction (2 slices). S2 lands the
DB-bound skill-sources surface (list / settings /
adopt-project / project-repositories) over the Phase-27
0050 tables, widening producer columns as pinned. H3 folds
the portability sibling's hire approvals into its batch tx
(E30-8 excluded asymmetry), retiring H1b compensation there.

Base: `checkpoint/0.1.32` (1315 tests enumerated, catalog 279
distinct paths / 364 ops — HANDOFF.md:3-9, opened). Migrations
through 0050. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- Skill-sources routes (`routes/company-skills.ts:375-430`,
  opened this contract): GET project-repositories
  (`projectSkillRepositories`), POST adopt-project (202
  `{bindingId}`, activity publication), PATCH
  :sourceId/settings, GET :sourceId/branches (connectionId
  query — network), GET repositories (GitHub toolAccess —
  network), GET list (`sourceSvc.list`), POST discover
  (NDJSON stream — network). Service:
  `services/skill-sources.ts` (producer stamp `:171`
  opened Phase-28 recon: scope=projects ⇒
  accessSourceId = source.id).
- Rust 0050 tables (Phase 27, bounded subset): 
  `company_skill_sources(id, company_id, access_scope,
  created_at)` + `project_skill_sources(...)` — upstream
  producer columns omitted loud then (E27-5). S2 pins the
  widening migration from upstream `@paperclipai/db` schema.
- Portability batch: `import_apply_atomic` store op +
  `create_pending_hire_approvals` (routes_portability.rs
  :3159-3210 region, Phase-30 synthesis opened): approvals
  inserted post-commit per pending agent, H1b compensation
  on failure (agent N only). `create_approval_on` exists
  (Phase-30 extraction, db lib) for in-tx reuse.

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| S2 | L-DB then L-SRV (sequential) | Migration 0051 producer columns + source ops (list/settings/adopt/bind) + routes: GET list, GET project-repositories, POST adopt-project, PATCH settings | skills-import-install — skill-sources DB subset | GO per §5.1 pins; branches/repositories/discover deferred loud (network substrates) |
| H3 | L-DB then L-SRV (sequential, after S2 DB if same file) | Approval inserts move inside import batch tx (create_pending approvals via create_approval_on in-tx); H1b compensation deleted | secrets-widening (remainder) — portability approval-in-batch (E30-8 remainder) | GO per §5.2 pins |

## 3. Store ops

### 3.1 S2 — 0051 + bounded ops

- `0051_skill_source_columns.sql`: add upstream producer
  columns to `company_skill_sources` (exact set per V-lane
  schema pin: e.g. name/repo fields/status — whatever
  list/settings bodies read/write). ADD COLUMN only.
- Ops: `list_company_skill_sources` widened/existing +
  `get_company_skill_source`, `update_company_skill_source_
  settings`, `adopt_project_skill_source` (creates source
  row scope=projects + project_skill_sources bind rows +
  stamps skills' access_source_id per upstream `:171`
  semantics for skills of that project/source — V-lane
  pins exact sweep), `list_project_skill_repositories`
  (read over project_workspaces — pin from
  `projectSkillRepositories` body).
- Producer stamp on adopt: skills materialized from the
  adopted source get access_source_id = source.id when
  scope=projects (upstream parity; scope=company ⇒ NULL/
  preserved).

### 3.2 H3 — batch op internal change only

`import_apply_atomic` gains approval inserts in-tx for
pending agents (payload/requester parity with
`create_approval_on`); route deletes post-commit approval
loop + H1b compensation. Public op signature change only
if §12 pins it (callers enumerated by V-lane).

## 4. Routes

### 4.1 S2 — 4 routes, company gates per upstream

Paths (Rust `{companyId}` spelling): GET
`/api/companies/{companyId}/skill-sources`, GET
`.../skill-sources/project-repositories`, POST
`.../skill-sources/adopt-project` (202 `{bindingId}`),
PATCH `.../skill-sources/{sourceId}/settings`.
Gates: assertCompanyAccess-equivalent (`require_company`
per house pins) / sourceOperation actor context per
V-lane pins (adopt/settings may be board-only — pin from
bodies). Activity publication on adopt: upstream
`publishActivity(result.publication)` — persist activity
row iff substrate exists, else §12-bound loud omission.
Branches/repositories/discover: unregistered 404 deferred.

### 4.2 H3 — zero route-shape change

Portability apply/teams-install responses unchanged;
approval failure now rolls back the WHOLE batch (behavior
change recorded loud: previously batch committed + agent N
compensated).

## 5. Tests

- S2 store tests (new `phase31_store.rs`): 0051 round-trip,
  settings patch, adopt sweep stamps access_source_id
  (projects scope) / leaves NULL (company scope), company
  isolation, project-repositories read shape.
- S2 route tests (new `routes_skill_sources.rs`): list
  empty/populated, adopt 202 + binding visible, settings
  PATCH round-trip + unknown source 404, cross-company 404,
  gate posture per §12 pin.
- H3 route tests: portability apply with pending hire +
  abort-trigger approval failure (Phase-29 recipe) ⇒ whole
  batch rolled back (no agents/bindings/approvals);
  happy path approvals persisted in-tx (existing suites
  green, flips only where §12 names).
- Enumeration: 1315 + new − flips in §12-named set only.

## 6. Deferred loud / owner gates

- Skill-sources network arms (branches/repositories/
  discover + sync worker that stamps from remote) — SSRF/
  connector substrates.
- Standing: decideReads visibility (adopt stamps now exist
  but visibility bound stays Phase-27 fail-closed),
  connection arm (E24-8), Blockers A–D, D1, D6, OAuth-AS,
  PG proof 0006–0051, skills remote arms, chat remainder.

## 7. Inventory block (verbatim append to phase11-inventory §28)

### 28. Phase 31 addendum (2026-12-09-phase31-contract)

| Slice id | Routes | Phase-31 classification |
|---|---|---|
| skills-import-install — skill-sources DB subset (S2) | 4 new ops on 4 paths (GET list; GET project-repositories; POST adopt-project 202; PATCH :sourceId/settings) | PRESENT DIVERGENT-BOUNDED (0051 producer columns + source ops; adopt stamps access_source_id for projects-scope per upstream :171; branches/repositories/discover ABSENT-FEASIBLE deferred loud (network substrates); decideReads visibility unchanged fail-closed) |
| secrets-widening (remainder) — portability approval-in-batch (H3) | 0 new | PRESENT DIVERGENT-BOUNDED (hire approvals insert inside import_apply_atomic batch tx via create_approval_on; approval failure rolls back whole batch; H1b compensation deleted; E30-8 asymmetry discharged) |

## 8. Acceptance gates (normative, Phase 31)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1315 tests enumerated, 0
   failed**. Final = 1315 + new (§5) − §12-named flips.
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes; audit 1 allowed chrono.
5. Both smokes PASS; scenarios 10/10 at 0.1.33.
6. Catalog = 279+4 paths / 364+4 ops (INT recount exact).

### 8.1 Pins

0051 ledger flips (50→51, 3 files) authorized by this
contract (named class); anything else = BLOCKED → §12.

## 9. Coordinator defaults (stand unless §12 amends)

- E31-1: S2 ships exactly the 4 DB-bound routes; network
  arms deferred loud.
- E31-2: adopt activity publication only if substrate
  exists today; else loud omission recorded.
- E31-3: H3 whole-batch rollback on approval failure
  (behavior change vs H1b recorded loud).
- E31-4: no decideReads widening this phase.

## 10. Research-lane obligations

V1 (S2): upstream schema columns for company_skill_sources;
list/settings/adopt/project-repositories bodies; adopt
sweep semantics; actor gates per route. V2 (H3):
import_apply_atomic body + callers; pending-hire approval
loop current shape; failure surfaces today. Contradiction
= BLOCKED → amendment.

## 11. Amendment protocol (binding until close-out)

As Phase-30 §11.

## 12. Coordinator amendment (recorded pre-lane, 0.1.33)

Amended 2026-12-09 (architect lane, pre-lane; V1/V2 diff
below). Where this block supersedes §§1/3.1/3.2/4.1/5/7
wording, this block governs. Lane order is load-bearing:
L-DB alone first (0051 + S2 ops, then H3 body, same
file), then L-SRV-S2, then L-SRV-H3. SRV lanes start
only after L-DB reports done.

V-diff outcomes. V1 (skill-sources): §3.1 adopt premise
FALSIFIED — upstream adopt creates no source and stamps
nothing (C1); settings is not wholly DB-bound (C2);
`project_skill_sources` widening omitted from §3.1 (C3);
list/settings answer is `detail()`, needing visibility
rules + an entries table Rust lacks (C4); gates exceed
`require_company` (C5). Resolved E31-5..E31-10 (option A
below). §1 route range corrected: the four DB routes are
`routes/company-skills.ts:375-411` (branches `:390`,
repositories `:399`, discover `:412` deferred loud).
V2 (H3): no contradiction with §§1/3.2/4.2; gaps are
pin-shaped only (P1 gate/requester source, P2 dead-helper
deletion superseding E30-8, P3 both callers named), all
resolved in E31-11. No §11 BLOCKED trigger fires: chain
(Phase 31 → 30 → 29 → 28 …) triggers are unbounded
executor refactor, unsafe lock discipline, any unlisted
flip — H3 is body-only inside `import_apply_atomic`,
S2 locks are one tx + a unique index, and every flip is
listed in E31-12 BEFORE lanes start.

### E31-5 S2 adopt — option A: binding-only (resolves V1 C1; supersedes §3.1/§5/§7 stamp wording)

Upstream `adoptProjectSkillRepository`
(`skill-source-sync.ts:54-100`, opened) only enqueues
one `project_skill_sources` binding via
`enqueueProjectSkillSource`
(`project-skill-source-bindings.ts:38-62`); the source
row is created later by the deferred sync worker
(`importBinding`, `skill-source-sync.ts:195-245` →
`sources.create(..., projectBindingId)`), and the
`:171` stamp fires only inside `publish()` for
selected, error-free, new/changed skills
(`skill-sources.ts:160-184`, opened), company scope
preserving `current.accessSourceId` (`:171`).
Pinned: adopt = binding-only, exactly upstream minus
the deferred worker. NO source row, NO
`access_source_id` write, NO sweep (option B's
invented predicate is rejected as a fake producer).
§5's adopt-sweep test is DROPPED; the stamp stays
deferred loud with the sync worker (§6 stands).

DB op (exact):
```rust
pub struct ProjectSkillSourceSetup {
    pub refresh_user_id: Option<String>,
    pub refresh_agent_id: Option<String>,
    pub refresh_local_trusted: bool,
    pub connection_id: Option<String>,
    pub refresh_grant_id: Option<String>,
}
pub async fn adopt_project_skill_source(&self,
    company_id: Uuid, workspace_id: Uuid,
    setup: &ProjectSkillSourceSetup) -> StoreResult<Uuid>
```
One tx (`pool.begin()`), steps in order: workspace by
(id, company) else `NotFound("Project repository not
found")` (no trailing period, verbatim); derive repo
below else same 404; re-read workspace, derived repo
changed ⇒ `Conflict("Project repository changed.
Reload Sources and try again.")`; previous binding
joined to a removed source for (workspace, url, ref)
⇒ detach (`workspace_id` NULL, `active` 0); capacity:
pending = `active=1 AND source_id IS NULL` counts
(company, and per-project) read in-tx, `available` =
existing row has `source_id`, or existing row is
itself active-pending, or (company < 100 AND
project < 20) (`skill-source-import-queue.ts:4-6`
constants/message verbatim); deactivate every other
binding of the workspace (`active` 0, `last_error`
NULL where url or ref differs); upsert on
`(workspace_id, repository_url, tracking_ref)`
(insert `status='pending'`, `next_sync_at=now`, setup
fields, `active=available`, `last_error` = NULL or
`Waiting for earlier repository imports to finish.`;
conflict update touches only `active`/`last_error`
per `bindings.ts:58-59`); iff the returned binding
has `source_id` NULL: re-pend it (`status='pending'`,
`next_sync_at=now`, `failure_count=0`, `last_error` =
wait-message iff it was the wait message else NULL,
setup fields overwritten — `sync.ts:91-93`); activity
in-tx per E31-10. Returns binding id. Route:
202 `{bindingId}` only. Setup is built by the route
(board-only gate, E31-8): `refresh_user_id` = board
user id or `local-board` for nil, `refresh_agent_id`
NULL, `refresh_local_trusted` = LocalImplicit or
`local-board`, connection/grant NULL (agent_jwt
run-identity reuse deferred loud; the struct keeps
the deferred agent path signature-free).

Repo derivation (single port in paperclip-db, used by
adopt + list): `parse_github_skill_repository_url`
verbatim from `github-skill-repository.ts:2-26`
(https://github.com only, no port/userinfo/search/
hash, `.git` stripped, optional `/tree/<ref>` with
the ref validation at `:18-20`, url lowercased);
`project_skill_repository`: `git@github.com:` →
`https://github.com/` first (`bindings.ts:30-35`),
`tracking_ref = default_ref ?? repo_ref ??
parsed.tracking_ref ?? 'HEAD'`, url lowercased.

### E31-6 Migration 0051 — exact DDL (resolves V1 C3; ADD COLUMN only)

`0051_skill_source_columns.sql`, house TEXT/INTEGER
style (0050 precedent), header records the divergences
below. `company_skill_sources` ADD (existing `id,
company_id, access_scope, created_at` untouched;
upstream `company_skill_sources.ts:12-42`, opened):
`repository_id TEXT, repository_url TEXT, full_name
TEXT, tracking_ref TEXT, connection_id TEXT,
package_mode TEXT NOT NULL DEFAULT 'skills' CHECK
(package_mode IN ('skills','repository')),
repository_package TEXT, excluded_folders TEXT NOT
NULL DEFAULT '[]', enabled INTEGER NOT NULL DEFAULT
1, removed_at TEXT, automatic_updates INTEGER NOT
NULL DEFAULT 1, import_new_skills INTEGER NOT NULL
DEFAULT 0, refresh_user_id TEXT, refresh_agent_id
TEXT, refresh_local_trusted INTEGER NOT NULL DEFAULT
0, refresh_grant_id TEXT, next_sync_at TEXT,
failure_count INTEGER NOT NULL DEFAULT 0, revision
INTEGER NOT NULL DEFAULT 0, last_attempt_at TEXT,
last_success_at TEXT, last_scan_commit TEXT,
last_scan_tree_sha TEXT, automatic_budget_bytes
INTEGER NOT NULL DEFAULT 536870912,
automatic_budget_at TEXT, last_error TEXT,
lease_token TEXT, lease_expires_at TEXT`.
`repository_url/full_name/tracking_ref/next_sync_at/
automatic_budget_at` stay nullable (upstream NOT NULL
has no SQLite ADD-COLUMN default equivalent);
`project_skill_sources` ADD (upstream `:54-69`):
`workspace_id TEXT REFERENCES project_workspaces(id)
ON DELETE SET NULL, repository_url TEXT,
tracking_ref TEXT, active INTEGER NOT NULL DEFAULT
1, status TEXT NOT NULL DEFAULT 'pending' CHECK
(status IN ('pending','ready','error')),
refresh_user_id TEXT, refresh_agent_id TEXT,
refresh_local_trusted INTEGER NOT NULL DEFAULT 0,
connection_id TEXT, refresh_grant_id TEXT,
next_sync_at TEXT, failure_count INTEGER NOT NULL
DEFAULT 0, last_error TEXT, lease_token TEXT,
lease_expires_at TEXT`, plus `CREATE UNIQUE INDEX
project_skill_sources_workspace_repo_ref_idx ON
project_skill_sources (workspace_id, repository_url,
tracking_ref)` (upstream `:72`; the source/project
index already exists from 0050) and `CREATE INDEX
project_skill_sources_sync_idx ON
project_skill_sources (active, status, next_sync_at)`
(upstream `:74`). Explicitly NOT in 0051: the company
partial uniques (`:45-46`, deferred with the
source-creating producer) and the
`company_skill_source_entries` table (`:76-91`,
deferred; `entries: []` loud per E31-9). No workspace
widening (`project_workspaces` already carries
`repo_url/repo_ref/default_ref/is_primary`, 0001).

### E31-7 Settings — DB-only arm; connection arm 422 loud (resolves V1 C2)

Upstream `settings()` (`skill-sources.ts:362-409`,
opened): `trackingRef` present ⇒ 422 for projects-scope
or actively bound sources (`:368-372`, rechecked in-tx
`:385-394`) + duplicate (url, ref) ⇒ 409; `connectionId`
or `trackingRef` present ⇒ live GitHub reads (`:373-382`).
Pinned: only `automaticUpdates`/`importNewSkills`
patches are DB-bound. Validator mirror (422
`ApiError::validation` on violation):
`skill-source.ts:28-34` — `revision` int ≥ 0 required,
bools optional, `connectionId` uuid-or-null optional,
`trackingRef` trim 1–255 without control chars optional.
Route order: board gate (E31-8) → visible-source 404 →
if the `connectionId` OR `trackingRef` key is present
at all (null included) ⇒ 422 validation
`"connectionId and trackingRef changes are deferred in
the bounded skill-sources slice"` (loud; accept-and-store
rejected — it would fake the GitHub identity/ref checks
at `:375-381`) → store CAS. DB op (exact):
```rust
pub async fn update_company_skill_source_settings(
    &self, company_id: Uuid, id: Uuid, revision: i64,
    automatic_updates: Option<bool>,
    import_new_skills: Option<bool>,
    actor_type: &str, actor_id: &str)
    -> StoreResult<CompanySkillSourceDetailRow>
```
In-tx guarded UPDATE (`automatic_updates`/
`import_new_skills` from the `Some`s, `revision =
revision + 1`, `next_sync_at = now`) WHERE company +
id + `revision = input` + (`lease_token IS NULL` OR
`lease_expires_at < now`); zero rows ⇒
`Conflict("This source is refreshing or changed. Reload
before saving.")` (409; upstream code
`skill_source_settings_changed` at `:404` has no Rust
wire-code shape — message verbatim is the pin). Audit
row in-tx (E31-10 shape): action
`company.skill_source_settings_updated`, entity
`company_skill_source`, details `{automaticUpdates,
importNewSkills, connectionChanged: false}` (post-update
values; the trackingRef details branch is unreachable
behind the 422). Returns the fresh detail row (E31-9);
a patch naming neither bool still CAS-bumps
revision/nextSync, upstream-verbatim.

### E31-8 Gates + visibility — board mutations, fail-closed reads (resolves V1 C4/C5; E31-4 stands)

Upstream gates (`company-skills.ts:119-122` param hook,
`:232-275` `assertCanMutateCompanySkills`, `:356-373`
`sourceOperation`, `:375-411` routes, all opened):
reads = `assertCompanyAccess` + service visibility;
adopt/settings = company access + `skill_config:update`
decide (legacy deny reasons forgiven) + company
skill-policy evaluate (`skills.import`/`skills.edit`).
Rust has no such decide/policy wiring for these routes
(house precedent: skill mutations board-only, policy
evaluate NOT wired — `routes_skills.rs:626-627`,
opened) and no `decideReads`/per-project read decide
(deferred loud, `routes_skills.rs:2744,2811`, opened).
Pinned house gates (`auth.rs:148-181` `require_company`:
cross-company/agent 404, None 401; `routes_core.rs:
138-141` `require_company_board` = it + board):
- GET list, GET project-repositories: `require_company`.
- POST adopt-project, PATCH settings: `require_company_board`
  (same-company agents 403). Recorded divergence:
  upstream agents may adopt/settings subject to policy;
  Rust policy evaluate stays unwired, board-only pin —
  the struct/signature carry the deferred agent path.
Visibility (fail-closed, E31-4; supersedes detail()'s
`visibleSourceIds`/`projectIds` filtering,
`skill-access.ts:24-42`): list/get show ONLY
`access_scope='company'` rows with `removed_at IS NULL`
— projects-scope sources are hidden (404 on settings,
absent from list), `detail.projects` is always `[]`,
`detail.entries` always `[]` (E31-6). Project-repositories:
board actors see all parseable company workspaces;
agent actors see `[]` (no decideReads substrate; board
bound precedent E27-2). Existing
`list_company_skill_sources` (db `lib.rs:12873-12885`,
gate op for Phase 27) is UNCHANGED — new ops alongside:
```rust
pub async fn list_visible_company_skill_sources(&self,
    company_id: Uuid) -> StoreResult<Vec<CompanySkillSourceDetailRow>>
    // WHERE company AND removed_at IS NULL
    // AND access_scope='company' ORDER BY full_name, id
pub async fn get_visible_company_skill_source(&self,
    company_id: Uuid, id: Uuid)
    -> StoreResult<CompanySkillSourceDetailRow>
    // same predicates; NotFound("Skill source not found.")
pub async fn list_project_skill_repository_workspaces(
    &self, company_id: Uuid)
    -> StoreResult<Vec<ProjectSkillRepositoryWorkspaceRow>>
    // workspaces ⋈ projects, ORDER BY projects.name,
    // workspaces.name, then ids (sync.ts:29-32)
pub async fn list_project_skill_sources(&self,
    company_id: Uuid) -> StoreResult<Vec<ProjectSkillSourceRow>>
    // + source_removed via LEFT JOIN on source_id
```
`CompanySkillSourceDetailRow` carries id, company_id,
repository_id, repository_url, full_name, tracking_ref,
connection_id, package_mode, repository_package (JSON
text), excluded_folders (JSON text), enabled,
automatic_updates, import_new_skills, access_scope,
revision, last_attempt_at, last_success_at,
last_scan_commit, last_error, lease_token,
lease_expires_at. `ProjectSkillSourceRow` carries id,
project_id, workspace_id, source_id, source_removed,
repository_url, tracking_ref, active, status,
last_error, lease_token, lease_expires_at.

### E31-9 Response shapes — detail() bounded port (completes V1 C4)

List and settings answers are upstream `detail()`
(`skill-sources.ts:67-85`, opened) minus the deferred
tables: strip `leaseToken, leaseExpiresAt, createdAt,
removedAt, refreshUserId, refreshAgentId,
refreshLocalTrusted, refreshGrantId, failureCount,
nextSyncAt, lastScanTreeSha, automaticBudgetBytes,
automaticBudgetAt`; emit camelCase `id, companyId,
repositoryId, repositoryUrl, fullName, trackingRef,
connectionId, packageMode, repositoryPackage (parsed
JSON or null), excludedFolders (parsed array), enabled,
automaticUpdates, importNewSkills, accessScope,
revision, lastAttemptAt, lastSuccessAt, lastScanCommit,
lastError` (NULL columns emit null — bounded divergence
for 0050-seeded rows) plus: `repairAction` ported
verbatim (`skill-source-problems.ts:2-7`: null ⇒ null;
`The tracked GitHub branch or revision is unavailable.`
prefix ⇒ `'branch'`; connection-error regex ⇒
`'connection'`; else `'retry'`); `trackingActive` =
company-scope || any active bound project (upstream
`:81`; projects-scope unreachable behind E31-8, formula
kept); `entries: []`; `projects: []`; `syncState`
upstream `:84` verbatim (`paused` if !enabled ||
!automaticUpdates || !trackingActive, `refreshing` if
lease unexpired, `error` if lastError, `ready` if
lastSuccessAt, else `pending`). Project-repositories
rows (`SkillSource` types `skill-source.ts:123-135`;
`sync.ts:39-50` opened): derive repo (skip workspace
if unparseable), binding match = (`active` OR
(!sourceId AND lastError non-null)) AND workspace/url/
ref equal; row `{projectId, projectName,
projectVisibility, workspaceId, repositoryUrl,
trackingRef, bindingId|null, sourceId|null (null when
the source is removed), status: removed?'available':
binding?.status??'available', lastError}` plus
`importState` ONLY when binding status is `pending`:
lease unexpired ⇒ `'importing'` else `'queued'`.
Shipped-route subset CONFIRMED untrimmed: exactly the
§4.1 four routes ship (branches/repositories/discover
stay unregistered deferred); catalog delta stays
279+4 / 364+4 (§8.6).

### E31-10 Activity — persist in-tx, required (resolves E31-2)

Substrate EXISTS, so the E31-2 default resolves YES:
upstream adopt persists `project.skills_import_requested`
in-tx (`sync.ts:94-96`, opened) and publishes post-commit
(route `:383`); settings audits in-tx the same way
(`skill-sources.ts:405-406`). Rust pins the durable half
only: in-tx `activity_log` INSERT on the caller's
connection (pattern `p13_log_presence`, db
`lib.rs:10538-10562`, incl. `redact_value`; pool
`log_activity` `lib.rs:5297-5327` must NOT be called
inside these txs — atomicity). Adopt row:
`actor_type='user'`, `actor_id` = board user/`local-board`,
`agent_id`/`run_id` NULL, entity `project`/projectId,
details `{workspaceId, bindingId}`. Settings row per
E31-7 with the route's board actor. WS `publishActivity`
fan-out is deferred loud (no pin; the row is the contract).

### E31-11 H3 — option A, end placement, helper deleted (resolves V2 P1–P3; supersedes E30-8 premise)

P1 (gate/requester, option A): NO signature change
(`import_apply_atomic` db `lib.rs:1462-1470`, delegate
`import_agents_atomic` `:1335-1349` unchanged; the
signature-change alternative and its 20+ test flips are
REJECTED). Insert after the reportsTo pass
(`lib.rs:3000-3025`), before `tx.commit()` (`:3026`),
reusing `created: Vec<(String, usize)>` (`:1737`, pushed
only for creates at `:1921`):
```rust
for (agent_id, index) in &created {
    let input = &inputs[*index];
    if input.get("pending_approval")
        .and_then(Value::as_bool) != Some(true) { continue; }
    Self::create_approval_on(&mut tx, new_id(), company_id,
        &ApprovalType::HireAgent, None,
        input.get("created_by_user_id")
            .and_then(Value::as_str),
        &serde_json::json!({"agentId": agent_id})).await?;
}
```
End placement preserves today's error precedence (any
batch-section error surfaces before an approval error).
Requester parity: production routes always set
`pending_approval` + `created_by_user_id` from the same
company flag/board user (`routes_portability.rs:2287-2289`,
`routes_catalog.rs:1633-1635`, opened), so the tuple is
identical to today's post-commit loop (`type HireAgent`,
agent None, user Some(board), payload `{"agentId":…}` —
`routes_portability.rs:3177-3186`). Direct store callers
with `pending_approval=true` and no `created_by_user_id`
insert with NULL requester (pool `create_approval`,
`lib.rs:3978-4001`, permits None; no existing assertion
flips). Skipped agents never enter `created`; renamed
creates do — matching today's `action=="created"` filter.
Doc input-shape note (`lib.rs:1318-1332`) gains:
pending_approval also inserts the in-tx HireAgent approval.
Failure surface (E31-3 ratified): approval `?` drops the
tx — zero agents/projects/goals/issues/secrets/bindings/
approvals, no terminated residue, same `ApiError::from`
mapping at the call sites; the compensation-500 text is
gone. Success bodies/counts unchanged (§4.2).
P2 (dead code, supersedes `phase30-contract.md:349-351`
"helper STAYS live"): delete `compensate_create_sync_failure`
(`routes_core.rs:1183-1202`) and its two sole-purpose
wrappers `sync_agent_secret_refs` (`:1158-1169`) +
`sync_agent_user_secret_declarations` (`:685-703`) —
sole external caller is the portability loop below;
retention rejected (clippy `-D warnings`, §8 gate 2).
P3 (both callers named; §3.2's singular "route" amended):
delete the whole `create_pending_hire_approvals` fn
(`routes_portability.rs:3159-3210`), its call + comment
(`:3343-3344`), the `compensate_create_sync_failure`
import (`:48`), and tidy the now-test-only `ApprovalType`
import (`:41`, test use at `:4352`); delete the catalog
call (`routes_catalog.rs:1653`) and the name from its
import (`:36-38`). After L-DB lands (before L-SRV-H3)
the loop still runs: `import_apply_pending_approval_honored`
sees 4 approvals until 2 — expected mid-sequence, named
in E31-12, not a migration of the assertion.

### E31-12 Tests, flips, lane pins (supersedes §5 S2 wording)

Enumeration: 1315 + new − 0 flips = 1315+new; the ONLY
authorized existing-assertion changes are the §8.1
migration-ledger count flips (50→51) by L-DB. Anything
else red = BLOCKED → amendment first.
- L-DB (`phase31_store.rs`): 0051 defaults on a
  0050-upgraded DB + CHECK/unique-index rejections +
  nullable url round-trip; settings CAS (happy, stale
  409, live-lease 409, expired-lease ok) + audit row in
  `activity_log`; adopt binding-only (pending, source
  NULL, no source row, no skill stamp touched),
  idempotent re-adopt same id, other-binding
  deactivation, capacity-wait seeding (100 active
  source-less bindings ⇒ `active=0` + wait message),
  removed-source detach, changed-repo 409 construction
  noted untestable-in-tx (pin by code path), activity
  row; list visibility (company shown, projects-scope
  + removed hidden, full_name order, gate op unchanged);
  project-repositories derivation cases (git@, /tree/
  ref, default_ref>repo_ref>parsed>HEAD, invalid skip)
  at store-row level; H3 direct: pending input ⇒
  in-tx approval (requester from input; NULL when
  absent), non-pending/skipped ⇒ none.
- L-SRV-S2 (`routes_skill_sources.rs`): list
  empty/populated detail shape (stripped keys absent,
  `entries`/`projects` `[]`, syncState/repairAction),
  settings round-trip + stale 409 + connectionId/
  trackingRef 422s + unknown/projects-scope 404,
  adopt 202 `{bindingId}` + binding visible in
  project-repositories + activity persisted, agent
  403 on mutations, agent `[]` on repositories,
  cross-company 404s, invalid bodies 422. New file
  `pub mod` + merge in server `lib.rs` (house pattern).
- L-SRV-H3: new abort-trigger test (recipe
  `tests/routes_declaration_writers.rs:1659-1665`,
  opened: `BEFORE INSERT ON approvals … RAISE(ABORT)`)
  on import apply with the hire flag on ⇒ 500 generic +
  zero agents/bindings/approvals; existing
  `import_apply_pending_approval_honored`
  (`routes_portability.rs:4316-4354`, opened) UNCHANGED
  and green after the deletions. Catalog teams-install
  happy path unchanged.
Lane pins: L-DB alone first (0051 + ops + H3 body;
expected mid-sequence red ONLY in
`import_apply_pending_approval_honored` approval count,
4 vs 2, until L-SRV-H3); L-SRV-S2 next (new routes file
only, no store changes); L-SRV-H3 last (deletions per
E31-11 P2/P3 only). §7 inventory S2 row is appended with
the E31-5 amended wording (binding-only adopt, stamp
deferred with the sync producer), not §3.1's.

## 13. Close-out dispositions (coordinator, 0.1.33)

- **S2 PASS as bounded by §12 (E31-5..E31-10).** 0051
  widens BOTH source tables (company 27 cols, project 15
  cols + indexes; entries table + partial uniques NOT
  ported, E31-6). Adopt is BINDING-ONLY (E31-5 option A):
  enqueue upsert + in-tx activity, NO source creation, NO
  access_source_id stamp sweep — the contract §3.1/§7
  stamp wording is superseded by §12 (stamp deferred with
  the sync worker). Settings DB-arm only (connectionId/
  trackingRef ⇒ loud 422 before CAS-409). Detail port
  bounded (entries/projects [], stripped keys absent).
  Gates: reads require_company, mutations board (E31-8).
  Catalog 283/368 INT-exact. Branches/repositories/
  discover ABSENT-FEASIBLE deferred (network substrates).
- **H3 PASS (E31-11 option A).** Hire approvals insert
  in-tx inside import_apply_atomic (end placement before
  commit); approval failure rolls back the WHOLE batch
  (E31-3 behavior change recorded loud here). Compensation
  helper + both wrappers + portability/catalog call sites
  deleted (supersedes E30-8 "STAYS live"). E30-8 asymmetry
  discharged.
- **Reviews COMPLIANT both lanes; gap-fix zero edits.**
  Ledger flips: 50→51 in FOUR files (contract §8.1 said
  three; same authorized class, ratified here).
- **Carried LOWs loud (11, all deferred):** company
  predicate omitted on id-keyed adopt follow-ups +
  source JOIN (unreachable via HTTP today); pre-tx
  project_id staleness in adopt (same-company board-only);
  adopt capacity race (queue fairness only); settings
  UPDATE relies on route pre-check (defense-in-depth);
  SQLite IS NOT vs Drizzle <> sweep edge (NULL rows no
  producer creates); no project-exists recheck on adopt
  (E31-5 pin; FK 500 vs 404 edge); GitHub URL parser
  WHATWG exotics; revision float 3.0 rejected (422 vs
  upstream accept); corrupt-JSON silent degrade (raw-seed
  only); 404 trailing-period pin (E31-8, intentional);
  stale helper-live comment at routes_core.rs:1190
  (docs-only). Standing: decideReads, producers/sync
  worker, connection arm, Blockers A–D, D1, D6, OAuth-AS,
  PG proof 0006–0051.
