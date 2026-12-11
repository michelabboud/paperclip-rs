# Phase 20 contract — SELECT* closure, skills rename

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.21` (`1632d4d`, VERSION 0.1.21, migrations end
`0044_issue_conversation_trust`, 1118 tests enumerated per
`HANDOFF.md:7-9` and `docs/reviews/2026-12-09-phase19-review.md`
Counts — opened; `git tag -l checkpoint/0.1.21` hits — run this
contract). Route catalog base: **265 paths / 349 ops** (Phase-19
review Counts — opened).

**B2 choice (recorded here, rationale in section 2): B2 is the
skills rename** (bounded DB-managed analogue of upstream
`POST .../skills/:skillId/rename`, no migration). Secrets
declarations mediation is **rejected for B2**: it is not
substrate-complete — upstream `user_secret_declarations` has no
Rust table (section 1), so mediation would need a new migration
plus resolver-guard surface this phase does not pin. Skills
rename needs no migration: every column it touches already
exists (section 5.2). Cascade per task order: rename FEASIBLE
(bounded, no migration) wins; declarations mediation stays
deferred loud (section 6).

Sources for every pin below: `HANDOFF.md:3,7-9,25-31` (seam,
1118 tests, Phase-20+ smaller-chunks direction — opened),
`BACKLOG.md:40` (Phase 20+ line naming `routes_cases.rs:350`,
secrets declarations mediation, and skills
rename/import-install/policy gate — opened), the Phase-19
review (`docs/reviews/2026-12-09-phase19-review.md` — opened;
A19-2 deferred-loud acceptance at its Coordinator rulings),
the Phase-19 contract (`docs/plans/2026-12-09-phase19-contract.md`
sections 1, 5.1, 6, 8.1, 9 — structure and carried rows mirrored
here), and inventory sections 10–16
(`docs/plans/2026-12-09-phase11-inventory.md` — opened; rename
row at `:893`, addenda 10–16 in tail). **Evidence caveat:** no
VERIFY handoff parts were present in this architect lane's
context, so no V1/V2/V3 verdict is cited as evidence anywhere
below. Every load-bearing pin was re-derived this contract
from opened bodies (section 1); the coordinator MUST diff
these pins against the V-lane results before any lane starts,
and any mismatch is an amendment, never a silent lane choice
(section 10). Items carried without re-opening are attributed
in place as impl-time re-verification duties (section 10).

Carried loud, not reopened (section 6): **X16-9** (assign
both-fail reports `userReason` only), **W15-1** (skills DELETE
tx-serialization window), **W15-4** (skills lease-window parity
deferred), **W15-5** (lenient cancel unreachable), **Y17-7**
(proposals quota advisory-lock absence), **D1** in both
recorded senses — webhook none mode and the secrets
`secrets:propose` decide-gate omission divergence — and
**resolve-from-comment Blockers A–D** (conversation writers +
review-policy producer/restriction + run-write revocation +
atomic claim tx; still loud 404). **A19-2 is discharged by
slice B1** (the deferred `routes_cases.rs:350` SELECT* closes
here; it does not carry). None of the carried items is touched
by either slice here except as section 6 states.

Hard rules (owner, all lanes, no exceptions): workspace
`/home/michel/projects/paperclip-rs`; upstream TS read-only at
`/home/michel/projects/paperclip` (never edit it); never run
destructive commands (no rm/truncate/purge/git reset/clean/stash/
history rewrite; coordinator owns cleanup); NO `git add`/commit/
tag/push (coordinator owns registrar); `CARGO_HOME=/tmp/pl-cargo-home`
always; zero new dependencies (no `Cargo.toml`/`Cargo.lock`
edits); tests are oneshot + in-memory/temp SQLite the test
itself creates only; never bind ports (`127.0.0.1:0` if
unavoidable), never touch `DATABASE_URL`, ports 3100/10000, or
any existing DB; fake fixtures only, no real provider/vendor/
cloud calls. Deferred work must answer loud 422/404 (or the
existing deferred envelope), never fake success (section 6).

## 1. Baseline verification (this contract, current tree)

- Committed HEAD is `1632d4d` (`checkpoint/0.1.21`, Phase 19);
  VERSION is `0.1.21` (workspace root `VERSION` file — opened).
  Committed migrations end at `0044_issue_conversation_trust.sql`
  (listed `crates/paperclip-db/migrations/` this contract;
  `0044` opened in full during Phase 19). **No migration is
  allocated this phase** (section 3). Fresh-migrate pins stay
  through-0044 and do NOT move:
  `crates/paperclip-db/tests/store.rs:964`
  (`fresh_migrate_applies_0001_through_0044`) and twin
  `crates/paperclip-db/tests/phase13_store.rs:271`
  (`fresh_migrate_applies_0001_through_0044_in_order`) —
  grep-located this contract; bodies opened in Phase 19,
  neither file changes (section 8.1).
- **B1 census re-verified (this contract):** workspace
  `SELECT *` grep over `crates/` (`--include='*.rs'`) = exactly
  **1 hit**: `crates/paperclip-server/src/routes_cases.rs:350`
  (`SELECT * FROM case_issue_links WHERE company_id = ? AND
  case_id = ? ORDER BY created_at ASC, id ASC` at `:350-351` —
  opened; inline by-name reader at `:360-371` via
  `sqlx::Row::try_get(...).unwrap_or_default()` — opened;
  raw-pool query `state.store.pool()` at `:355` — opened).
  Table DDL `crates/paperclip-db/migrations/0025_cases.sql:48-57`
  (opened): `id, company_id, case_id, issue_id, role,
  created_by_run_id, created_at, updated_at` (8 cols,
  `UNIQUE (case_id, issue_id)`); no later migration ALTERs
  `case_issue_links` (grep over `migrations/` this contract:
  only `0025` defines it; Phase-19 contract section 1 ALTER
  inventory agrees). The db twin already uses the explicit
  list (Phase-19 contract section 5.1 pin 3, `case_issue_links`
  8-col list — carried). Reader needs exactly these 8 names
  (`:363-370` — opened), so the full-schema list is a strict
  superset and result-identical.
- **B2 upstream facts (all opened this contract).** Route:
  `POST /companies/:companyId/skills/:skillId/rename` with
  `validate(companySkillRenameSchema)` + `skills.edit` gate
  via `assertCanMutateCompanySkills` (`server/src/routes/
  company-skills.ts:1079-1096` — opened; activity
  `company.skill_renamed` details `{previousName,
  previousSlug, previousKey, name, slug, key,
  reassignedAgentIds}` at `:1093-1122` — opened). Request
  schema `{expectedVersionId?: guid|null, name: single-line
  min(1), slug?: min(1)|null}` (`packages/shared/src/
  validators/company-skill.ts:207-211` — opened); result
  `{skill, previousName, previousSlug, previousKey,
  reassignments[{agentId, previousSkillKey, nextSkillKey}]}`
  (`company-skill.ts:214-220` schema + `:269-276` types —
  opened). Service `renameSkill` (`server/src/services/
  company-skills.ts:4220` — opened): **managed branch**
  (`sourceType === "managed"`): requires `currentVersionId`
  (`Managed skill has no committed version.` 422), trims name,
  `newSlug = normalizeSkillSlug(slug ?? null) ??
  normalizeSkillSlug(newName)`, empty ⇒ 422 `Skill name must
  contain at least one letter or number.`,
  `newKey = company/{companyId}/{newSlug}`, rewrites
  `SKILL.md` frontmatter name, publishes with
  `reuseCurrentVersion: true` + `expectedVersionId`, in-tx
  collision check on slug OR key (other skill, same company)
  ⇒ conflict ``A company skill with slug "{newSlug}" already
  exists.`` with structured `{conflict: "slug"|"key", ...}`,
  then rewrites every company agent's desired-skill entry
  `previousKey → newKey` preserving `versionId` (agents
  `ORDER BY id`, `for("update")`). **File branch**
  (non-managed): refuses unless Paperclip-managed rename
  target (422 `Only Paperclip-managed skills can be renamed.
  Catalog, external, project-scanned, and unmanaged local
  skills are read-only.`), normalized no-op short-circuit,
  slug/key conflict scan, filesystem dir move
  `managedRoot/{newSlug}` + `SKILL.md` rewrite + DB update
  (`name/slug/key/sourceLocator/markdown`), same agent
  reassignment, runtime-cache cleanup after commit (all —
  opened at `:4220-4430` approx.). Helpers opened:
  `normalizeSkillSlug` (`:576`, delegates to
  `normalizeAgentUrlKey` — body not re-opened, section 10),
  `rewriteFrontmatterName` (`:663`: first `name:` line inside
  leading frontmatter block only; no block/no line ⇒
  unchanged), `resolveDesiredSkillEntries` (`:2403`:
  dedupe by resolved key, keep `versionId ?? null`).
  `writePaperclipSkillSyncPreference` is imported at `:48`
  (body NOT opened here — section 10 impl duty).
- **B2 Rust current state (all opened this contract).**
  Module doc: `rename/import stay deferred loud`
  (`crates/paperclip-server/src/routes_skills.rs:9`); router
  `routes()` (`:37-82`) registers star/comments/versions/
  fork-precheck/fork/create/PATCH+DELETE/files — **no rename
  route**. Catalog (`crates/paperclip-server/src/lib.rs`
  `ROUTE_CATALOG` at `:540`): skills rows at `:1125-1147`
  (list/create, categories, `{skillId}` get/patch/delete,
  embedded catalog) and `:1415-1450` (star, comments,
  versions, fork-precheck, fork, files) — **no
  `.../skills/{skillId}/rename` row exists** (read both
  ranges; grep `rename` over `lib.rs` hits no skills row).
  INT merge already registers the module (`lib.rs:169`
  `.merge(routes_skills::routes())` — grep this contract),
  so B2 wiring needs only the new route + one catalog row.
  Inventory row: `POST /api/companies/:companyId/skills/
  :skillId/rename` = ABSENT-FEASIBLE, slice
  `skills-crud-widening` (`phase11-inventory.md:893` — grep
  this contract; upstream cite `company-skills.ts:1079`).
  Store substrate complete: `company_skills` CREATE
  (`migrations/0014_company_skills.sql` — opened:
  `id, company_id, key, slug, name, description, markdown,
  categories_json, sharing_scope, created_at, updated_at`,
  `UNIQUE (company_id, key)`) + `0028` ALTERs (opened:
  `star_count, fork_count, current_version_id,
  forked_from_skill_id, forked_from_company_id` + stars/
  comments/versions tables). **No `sourceType`/
  `sourceLocator` columns exist** — every Rust skill row is
  DB-managed (no filesystem branch substrate). Projection
  `company_skill_from` (`lib.rs:21858` — opened) emits
  `id/companyId/key/slug/name/description/markdown/
  categories/sharingScope/starCount/forkCount/
  currentVersionId/forkedFrom*/timestamps`. Precedents
  opened: managed create (`create_company_skill_managed`
  `lib.rs:20223`, key-clash `Conflict` at `:20271-20280`,
  version `file_inventory_json` shape `{path:"SKILL.md",
  kind:"skill", content}` at `:20315-20323`, `p10_encode`
  at `:12878` grep); subset PATCH
  (`update_company_skill_subset` `lib.rs:20345` — patches
  ONLY `description/categories/sharingScope`; name/slug/key
  are NOT patchable today, so rename is a new op, not a
  PATCH widening); guarded delete tx pattern
  (`delete_company_skill_guarded` `lib.rs:20555`, in-tx
  re-reads, `desired_entry_for_skill_config` matcher at
  `lib.rs:379` + server delegate `routes_skills.rs:1622-1635`
  — grep/opened via delete handler `:681`); fork tx pattern
  (`fork_skill_db_only` `lib.rs:20632` — opened: in-tx
  select, key clash, inventory copy via `p10_encode`).
  Route precedents opened: board gate
  `require_company_board` (`routes_skills.rs:147-150`),
  `resolve_skill` (`:118-143`), `slugify` (`:163-179`),
  create key formula `company/{company_id}/{slug}`
  (`:1061`), subset handler allowlist pattern (`:1115`),
  DELETE handler order + warn-only activity (`:618-714`),
  test setup oneshot+memory (`:1880-1889` — opened).
  Errors: `StoreError::Conflict` (`lib.rs:211` — opened)
  maps to HTTP 409 (`error.rs:64,78` — grep this contract).
  Agent-config rewrite precedent in-db:
  `UPDATE agents SET adapter_config` at `lib.rs:19425`
  (grep; body impl-locates). No Rust writer for
  `paperclipSkillSync.desiredSkills` exists yet (grep:
  matcher/readers only) — B2 adds the rewrite inside the
  new store op (section 5.2 pin 3).
- **Secrets declarations substrate gap (why not B2; opened
  this contract).** Upstream table `user_secret_declarations`
  (`packages/db/src/schema/user_secret_declarations.ts:6-37`
  — opened: `company_id, user_secret_definition_id,
  target_type, target_id, config_path, env_key,
  version_selector, required, allow_missing_override, label`
  + unique `(company, target, config_path)`) drives the
  resolver declaration guard (`services/secrets.ts:4477+`,
  `:1445` 422 `User-scoped secrets must be resolved through
  user secret declarations` — grep this contract). Rust has
  **no such table**: `0039_user_secret_definitions.sql`
  (opened) creates definitions only; bindings substrate is
  `company_secret_bindings` (`0026` — opened) for company
  secrets. Rust deferral is explicit and loud:
  `user-scope secret bindings are deferred: user secret
  declarations are not available` (`routes_secrets.rs:3507`
  const `DEFER_USER_SCOPE_BINDINGS` — opened at `:3494-3530`;
  second cite `:4082` — opened). Mediation therefore needs
  a new `0045_*` migration + store + resolver/proposal
  surface — explicitly NOT the bounded substrate-complete
  slice the cascade requires. It stays deferred (section 6).

## 2. Slice map (smaller chunk: two slices, DB lane first)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| B1 | L-SRV only (`routes_cases.rs`) | SELECT* closure: replace the single remaining `SELECT * FROM case_issue_links` (`routes_cases.rs:350`) with the pinned 8-col explicit list, rest of query byte-identical. No store/migration/route change. Workspace `SELECT *` grep reaches ZERO | db-store hardening (A19-2 discharge) | GO per section 5.1 pin; grep gate is the proof |
| B2 | L-DB then L-SRV (sequential) | Skills rename: NEW store op `rename_company_skill` (L-DB first) + NEW route `POST /api/companies/{cid}/skills/{skillId}/rename` in `crates/paperclip-server/src/routes_skills.rs` (L-SRV second) + ONE INT catalog row. DB-managed analogue of upstream managed branch; no migration | skills-crud-widening (rename) | GO per section 5.2 pins; FS file branch N/A loud (no substrate) |

**B2 rationale (binding choice):** rename is feasible bounded
with zero migration because Rust skills are already uniform
DB-managed rows carrying `key/slug/name/markdown/
current_version_id` (0014+0028), the in-tx collision +
frontmatter + agent-reassignment mechanics all have opened
Rust precedents (fork/delete/matcher), and the only upstream
branch that does not map (filesystem file branch) has no Rust
substrate to serve — every Rust row takes the managed path.
Declarations mediation fails the cascade test: no substrate,
migration required. Lanes never re-decide this choice;
coordinator amendment only (section 9 B20-1 covers trim).

Execution order is binding: **L-DB implements FIRST, alone**
— the B2 store op (section 5.2 pin 3) + `phase20_store.rs`
cases hitting the store directly (section 5.2 pin 6) — and
only then does L-SRV start (B1 fix + B2 route), against the
landed signature. INT merges last with exactly one catalog
row (section 4). A server lane whose store op has not landed
reports BLOCKED-BY-LDB, never invents a local stub store.
B1 is store-independent but stays in L-SRV's sequential
landing after L-DB to keep one server writer (section 4).

## 3. Migration ledger (pinned once; lanes never renumber)

**No slice ships a migration.** Fresh-migrate stays exactly
`0001`–`0044`; both fresh pins stay through-0044
(section 8.1: zero migration flips).

| Slice | Migration | Why |
|---|---|---|
| B1 | none | Token swap naming columns `0025` already defines. No DDL change. |
| B2 | none | All touched columns exist: `company_skills.key/slug/name/markdown/current_version_id` (0014+0028), `company_skill_versions.file_inventory_json` (0028), `agents.adapter_config`. Slug uniqueness is enforced by the in-tx check (section 5.2 pin 3), not a new index — upstream likewise checks in-tx (managed branch select). No `0045` needed for rename. |

Lanes never renumber, never shadow a number, never edit a
shipped migration. If impl-time verify proves a migration
is required for either slice, the lane stops and reports
BLOCKED — the coordinator amends this ledger first (any
Phase-20 migration would be exactly one file `0045_*`) —
never mid-lane. Postgres live proof stays `0006`–`0044`
(range unchanged) and DEFERRED loud (section 6). A future
declarations-mediation slice would own its own `0045`
decision; nothing here reserves or spends it.

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only, sole
  owner** (B2: NEW `rename_company_skill` op + desired-entry
  rewrite helper, section 5.2 pin 3; NEW
  `crates/paperclip-db/tests/phase20_store.rs` — B2 store
  cases, section 5.2 pin 6). L-DB runs FIRST and alone
  (section 2). No existing signature changes, so mechanical
  flips are **zero** (section 8.1 exhaustive list).
  `crates/paperclip-domain/src/lib.rs`: **no lane edits
  it** — rename returns lane-internal JSON via the existing
  `company_skill_from` projection; no domain type change.
- L-SRV: `crates/paperclip-server/src/routes_cases.rs`
  (B1: the one-line explicit list ONLY, section 5.1; its
  inline `#[cfg(test)]` cases only if pin 2 needs a new
  links assertion) and
  `crates/paperclip-server/src/routes_skills.rs` (B2: rename
  route + handler + inline tests, section 5.2 pins 2/6;
  setup precedent `:1880-1889` — opened). L-SRV starts only
  after the L-DB landing (section 2). Within L-SRV, land
  B1 first, then B2 (single writer, two files).
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only**. Rename catalog row does **NOT** exist today
  (section 1), so INT's expected edit is exactly **one new
  `ROUTE_CATALOG` row** (plus its Phase-20 integration
  comment, house style):
  `("/api/companies/{cid}/skills/{skillId}/rename",
  &["post"], "Rename a company skill")` placed beside the
  fork/files rows (`:1440-1450` region — opened). Module
  merge already exists (`lib.rs:169`), so no wiring delta.
  Any further INT edit needs a coordinator amendment
  recorded loud first. Expected catalog after INT:
  266 paths / 350 ops (coordinator recounts at close-out,
  section 8 gate 8).
- `crates/paperclip-server/src/routes_catalog.rs`: **no lane
  edits it** (embedded skills/teams catalog manifest routes;
  distinct from `ROUTE_CATALOG` in `lib.rs`).
- `crates/paperclip-server/src/error.rs`: **no lane edits
  it** (409 `Conflict` mapping exists, section 1).
- `crates/paperclip-server/src/routes_secrets.rs`: **no lane
  edits it** (declarations mediation stays deferred loud,
  sections 1/6).
- Shared/existing test files are edited ONLY where section
  8.1 lists a flip (expected: none). No lane edits another
  lane's files.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs
  with `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 B1 — SELECT* closure (L-SRV only)

**Ship gate: satisfied.** The site is the sole workspace
`SELECT *` (section 1), the table has never been ALTERed
(`0025` only CREATEs it), the reader is by-name, and the
full-schema list is result-identical (Phase-19 A1 precedent:
Phase-19 review A1 PASS + 164-site sweep — opened). This
discharges A19-2.

Pin 1 — exact replacement (binding; rest byte-identical):
`routes_cases.rs:350-351` becomes
`SELECT id,company_id,case_id,issue_id,role,created_by_run_id,created_at,updated_at FROM case_issue_links WHERE company_id = ? AND case_id = ? ORDER BY created_at ASC, id ASC`
(list = `0025_cases.sql:48-57` CREATE order — opened; same
list as the db twin, Phase-19 section 5.1 pin 3). Placeholders
`?`, binds (`:353-354` — opened), `ORDER BY`, and the by-name
reader (`:360-371` — opened) are untouched. No other line in
`routes_cases.rs` changes for B1.

Pin 2 — verification (binding): (a) grep gate:
`grep -rn 'SELECT \*' crates/ --include='*.rs'` = **ZERO
hits** (run case-insensitive too; any hit = fail — this is
the closure proof for A19-2). (b) Existing cases suites
green unchanged (`cargo test -p paperclip-server` cases
tests per section 8). (c) Links-projection coverage: L-SRV
checks whether an existing inline test already exercises
`load_case_links` (impl locates it); if none does, L-SRV
adds ONE inline test in `routes_cases.rs` seeding a company/
case/link via the store and asserting the 8-field link JSON
(`id/companyId/caseId/issueId/role/createdByRunId/createdAt/
updatedAt`, reader `:362-371` — opened) through the public
case GET path. If coverage already exists, zero new B1
tests (grep gate + green suites are the pin) — recorded in
the lane report either way, never silently assumed.

### 5.2 B2 — skills rename (L-DB first, then L-SRV)

**Ship gate: satisfied for the DB-managed analogue.**
Upstream managed-branch semantics (section 1) map onto
opened Rust substrate with no migration; the file branch has
no Rust substrate (no `sourceType`/`sourceLocator`, no
managed root) and is deferred loud, never faked (pin 5).
Pins 1–2, 4, 6-route are L-SRV; pin 3 + pin 6-store are
L-DB. Upstream bodies are cited from section 1 opens;
re-verification duties are section 10.

Pin 1 — route registration (L-SRV,
`crates/paperclip-server/src/routes_skills.rs` only): add
to `routes()` (`:37-82` — opened)
`.route("/api/companies/{cid}/skills/{skillId}/rename",
post(rename_skill))` beside fork/files. Handler order
mirrors DELETE (`:618ff` — opened): `company_id_or_400` →
`require_company_board` → `resolve_skill` (absent/cross-
company 404 `Skill not found`, DELETE wording precedent) →
body validation → store op → warn-only activity → 200.
Gate divergence recorded loud: upstream gates on
`skills.edit` policy evaluate (`assertCanMutateCompanySkills`
+ `skillPolicyResource` — section 1); Rust has no
`skills.edit` substrate, so board-only pin stands (same
D4-style divergence family as create/PATCH/DELETE,
`routes_skills.rs:11-14` module doc — opened). The evaluate
is NOT wired; DELETE's `skills.remove` non-wiring note
(`:616-617`) is the precedent. No protected-pin/usage guard
on rename (upstream rename has none — section 1; W15-1/W15-4
posture untouched).

Pin 2 — request validation (L-SRV; upstream schema
`validators/company-skill.ts:207-211` — opened): allowlist
exactly `{name, slug, expectedVersionId}` via
`write_body_object` precedent (`:1115` — opened); unknown
key ⇒ existing validation error (never silently ignored).
`name`: required string, single-line (no `\r`/`\n` in raw),
trim non-empty — else `ApiError::validation` (422) via
existing helpers (impl reuses `opt_capped_text`-family
bounds from create/PATCH; exact helper is impl-locates,
semantics pinned). `slug`: absent/`null` ⇒ derive from
name; string min(1) ⇒ normalize; non-string ⇒ 422.
`expectedVersionId`: absent/`null` ⇒ skip OCC; string must
parse as UUID else 422; semantics in pin 3 step 2. Slug
normalization reuses the db segment normalizer semantics
(`normalize_skill_slug_segment`/`normalize_skill_key`,
`lib.rs:345-379` region — opened via matcher): trim,
lowercase, runs of non-`[a-z0-9]` collapse to `-`, edge `-`
trimmed. L-SRV/L-DB MUST diff this against upstream
`normalizeSkillSlug`/`normalizeAgentUrlKey` at build time
(section 10); a proven mismatch = BLOCKED report, never a
silently invented normalizer. Empty normalized slug ⇒ 422
`Skill name must contain at least one letter or number.`
(upstream managed-branch string — opened). `newKey =
company/{company_id}/{newSlug}` (create precedent `:1061`).

Pin 3 — store op (L-DB, `lib.rs` only). NEW signature
(pinned): `rename_company_skill(company_id: Uuid,
skill_id: Uuid, name: &str, slug: Option<&str>,
expected_version_id: Option<Uuid>) -> StoreResult<Value>`
where `slug: None` means derive-from-name already resolved
by the route (pin 2 owns wire validation + normalization;
the store re-normalizes defensively with the same helper
and never trusts the caller). Returns rename-result JSON
`{skill, previousName, previousSlug, previousKey,
reassignments:[{agentId, previousSkillKey, nextSkillKey}]}`.
ONE `pool.begin()` transaction (fork/delete precedent),
in order:
1. SELECT the skill row in-company on the tx (explicit
   16-col list as in `fork_skill_db_only` — opened);
   absent/cross-company ⇒ `NotFound`
   (`company skill {id}` shape precedent).
   Capture `previousName/Slug/Key` from this read.
2. OCC: `expected_version_id` present and !=
   `current_version_id` (incl. NULL current) ⇒
   `StoreError::Conflict` (409 via `error.rs:64,78`),
   zero writes. Exact upstream OCC message/status is an
   impl-time re-open duty (section 10; `managedContent.
   publish` body not opened here) — semantics pinned,
   message string MUST be quoted from that body in the
   lane report, never invented.
3. Collision: SELECT other skills same company
   (`id != skill_id`) with `slug = newSlug OR key =
   newKey` on the tx ⇒ `Conflict` with upstream managed-
   branch message ``A company skill with slug "{newSlug}"
   already exists.`` (byte-exact for both arms — upstream
   message names slug even on key collision, section 1).
   Structured `{conflict, slug|key}` detail is NOT carried
   (Rust `Conflict(String)` envelope `{error}` only —
   recorded divergence, B20-6). `UNIQUE (company_id, key)`
   (0014) is defense-in-depth via `constraint_conflict`
   precedent (create `:20309-20314` — opened).
4. No-op short-circuit (B20-2 default): normalized
   `name/slug/key` all equal previous ⇒ commit nothing,
   return `{skill: current projection, previous*:
   current, reassignments: []}`. (Upstream file branch
   short-circuits opened; managed branch publishes — Rust
   DB-only no-op avoids a spurious inventory rewrite.
   Recorded divergence, loudly pinned here + tested.)
5. Frontmatter rewrite port (`rewriteFrontmatterName`
   `:663` — opened): within the leading `---` block only,
   replace the FIRST line matching `^name\s*:` with
   `name: {newName}`; no block / no name line ⇒ markdown
   unchanged. Minimal byte rule, zero new deps (no YAML
   crate): names needing YAML quoting are an impl-time
   diff duty (section 10) — plain single-line names per
   pin 2 are the pinned test surface (B20-5).
6. UPDATE skill row on tx: `name, slug, key, markdown
   (rewritten), updated_at = now` (PATCH update shape
   `:20405-20416` — opened). If `current_version_id`
   present: load that version's `file_inventory_json` on
   tx, rewrite its `SKILL.md` entry `content` to the
   rewritten markdown (other entries byte-preserved;
   missing `SKILL.md` entry ⇒ inventory untouched),
   `p10_encode` write-back (create/fork precedent).
   **No new revision row** (`reuseCurrentVersion`
   analogue); `current_version_id` unchanged. If NULL
   current (seeded `insert_company_skill` rows): column-
   only rewrite, no version fabricated (B20-3 default;
   upstream managed 422 `Managed skill has no committed
   version.` explicitly NOT carried — Rust has no FS
   content store to require a commit; recorded).
7. Agent reassignments on tx: SELECT `id, adapter_config`
   FROM agents WHERE `company_id = ?` ORDER BY id
   (terminated included — upstream managed branch has no
   status filter, section 1). For each agent, resolve
   desired entries with the existing matcher semantics
   (`desired_entry_for_skill_config`, `lib.rs:379` —
   opened: normalized key/slug/last-segment/id arms).
   Agents with no match: untouched. Matching agents:
   rewrite `paperclipSkillSync.desiredSkills[]` entries
   matching the OLD key — string entry ⇒ `newKey` string;
   object entry ⇒ `key = newKey`, `versionId` and all
   other fields preserved — then UPDATE
   `agents.adapter_config` (precedent `lib.rs:19425`
   grep; impl-locates body). Push `{agentId,
   previousSkillKey: oldKey, nextSkillKey: newKey}` in id
   order. Writer shape MUST be diffed against upstream
   `writePaperclipSkillSyncPreference` at build time
   (section 10; import site `:48` — opened, body not):
   if upstream dedupe/normalization would change
   non-matching entries, that is a BLOCKED report, not a
   silent normalization — pinned behavior touches ONLY
   matching entries.
8. Commit; return result with `skill` = post-commit
   `get_company_skill` projection (`company_skill_from`
   `:21858` — opened; create/update post-commit precedent).
   Any in-tx error rolls back skill + version + agents
   together (single-tx posture). Recorded residual:
   AnyPool deferred tx, no BEGIN IMMEDIATE (W15-1 family,
   section 6) — guard hits stay loud errors, row intact.

Pin 4 — response + activity (L-SRV): 200 with the store
result Value byte-shaped `{skill, previousName,
previousSlug, previousKey, reassignments}` (upstream result
schema — opened, section 1). After commit, iff changed
(`previousName/Slug/Key` differ from result skill),
warn-only `company.skill_renamed` activity via
`log_skill_activity_async` precedent (create `:1081-1094`,
DELETE `:715ff` — opened) with details `{previousName,
previousSlug, previousKey, name, slug, key,
reassignedAgentIds}` (upstream route `:1110-1122` — opened).
No-op ⇒ no activity (upstream changed-gate parity).
Activity failure never fails the rename (warn-only,
DELETE precedent `:994-996` shape — opened).

Pin 5 — stays deferred / N/A loud (never fake success):
- Upstream **file branch** (dir move, `sourceLocator`,
  runtime-cache cleanup, read-only refuse for catalog/
  external/project-scanned/unmanaged-local): **N/A loud** —
  Rust rows carry no source columns (0014+0028 — opened),
  so no row can take this branch. If a future FS substrate
  lands, refusal string is pinned now verbatim: `Only
  Paperclip-managed skills can be renamed. Catalog,
  external, project-scanned, and unmanaged local skills
  are read-only.` (422, upstream — opened). This phase
  invents no sourceType and fakes no dir move.
- `skills.edit` policy evaluate: **divergence loud**
  (board-only pin 1 stands; evaluate substrate absent,
  same family as DELETE `skills.remove` note `:616-617`).
- Skills **import-install / policy gate** (register/
  import routes, `evaluate` wiring beyond existing policy
  store): **ABSENT-FEASIBLE unchanged** — not in B2 scope
  (inventory `:893` slice remainder; Phase-15 addendum
  row — opened in inventory tail). Rename landing does
  not claim it.
- Structured collision detail `{conflict: "slug"|"key"}`
  (upstream managed branch — opened): **divergence loud**
  (message-only 409, B20-6).
- Upstream managed 422 `Managed skill has no committed
  version.`: **divergence loud** (NULL-current column-only
  path, pin 3 step 6, B20-3).

Pin 6 — B2 test matrix (binding). Store cases in NEW
`crates/paperclip-db/tests/phase20_store.rs` (L-DB,
memory store style; fixtures via
`create_company_skill_managed`/`insert_company_skill` +
`create_agent` precedents — impl locates exact fixture
ops): (S1) happy rename with committed version: name+slug
change ⇒ row `name/slug/key/markdown` updated, frontmatter
`name:` rewritten in column AND current inventory
`SKILL.md` entry, no new revision, `current_version_id`
unchanged, result `previous*` correct, `skill` projection
new values. (S2) derive slug from name (`slug: None` at
store ⇒ route-derived value path covered route-side;
store-direct slug=`"Ship PR"` normalization ⇒ `ship-pr`).
(S3) collisions: other skill same slug ⇒ `Conflict` exact
message, row+versions+agents unchanged; key-only collision
arm ⇒ same message (pinned byte rule); cross-company same
slug ⇒ allowed. (S4) OCC: matching `expected_version_id`
⇒ ok; mismatched/NULL-current-with-expected ⇒ `Conflict`,
zero writes. (S5) no-op: identical normalized ⇒ result
previous==current, `reassignments: []`, `updated_at` +
inventory unchanged. (S6) reassignments: two agents (one
string entry, one object entry with `versionId`), one
non-matching agent, one terminated matching agent ⇒ exact
`newKey` rewrites preserving `versionId`/other fields,
non-match byte-identical, `reassignments` id-ordered;
slug/last-segment-matched entry (matcher arms) rewritten
once. (S7) NULL-current seeded row: rename updates column
(incl. frontmatter), no version row created. (S8)
rollback: collision after agent scan ordering ⇒ skill row
unchanged (single-tx; poison via collision case suffices
— no new fault injection). (S9) absent/cross-company ⇒
`NotFound`. Route cases inline in `routes_skills.rs`
(oneshot+memory per `:1880-1889` — opened): (R1) board
happy rename 200 exact result shape + GET detail reflects
new slug/key; agent actor ⇒ 403; anonymous ⇒ 401 (house
auth precedents). (R2) validation: missing/blank/multi-line
`name` ⇒ 422; non-string `slug` ⇒ 422; unknown body key ⇒
422; non-UUID `expectedVersionId` ⇒ 422; un-derivable slug
(name `!!!`) ⇒ 422 exact pin-2 string. (R3) collision ⇒
409 exact message, GET unchanged. (R4) cross-company/
absent skill ⇒ 404 `Skill not found`; malformed company
id ⇒ 400; agent-of-other-company ⇒ 404-first ordering
(DELETE precedent). (R5) no-op ⇒ 200 previous==current,
`reassignments: []`, no `company.skill_renamed` activity
row. (R6) activity: changed rename logs one
`company.skill_renamed` row with pin-4 details incl.
`reassignedAgentIds`. (R7) PATCH regression: existing
subset PATCH still rejects/ignores `name` (allowlist
`:1115` unchanged) — rename is POST-only.

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane
that cannot honour the envelope reports BLOCKED, never
invents a success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions assign both-halves combined deny reasons (upstream `decisions.ts:476-478`) | executor-first `userReason`-only deny stands (unchanged) | combined-deny alignment in executor (X16-9 carried loud) |
| Skills DELETE tx-serialization window (W15-1) | deferred-tx residual stands; guard verdicts in-tx, loud 422, never fake success. B2 rename inherits the same AnyPool deferred-tx residual (pin 3 step 8) | tx-serialization substrate (W15-1 carry) |
| Skills lease-window protected parity (W15-4) | bounded fail-closed approximation stands; lease parity **deferred** — needs lease substrate/migration. Rename adds NO protected guard (upstream parity, pin 1) | run-pin/lease substrate slice (W15-4 carry) |
| Lenient cancel unreachable (W15-5) | carried loud unchanged | executor alignment (W15-5 carry) |
| Secrets proposals pg advisory quota lock (upstream `createWithinQuota`) | **DIVERGENCE (loud, Y17-7)**: count-then-insert stands; SQLite serialized writes mitigate | quota-lock substrate (Y17-7 carry) |
| Webhook none mode (D1) | **DEFERRED**: none mode not shipped; existing loud behavior unchanged | webhook none-mode slice (D1 carry) |
| Secrets `secrets:propose` decide gate (upstream `secrets.ts:151-158`) | **DIVERGENCE D1 (loud)**: omitted, no decide faked (Phase-17 posture stands) | access/decide substrate (D1 carry) |
| Secrets declarations mediation (user-scope bindings/injection; upstream `user_secret_declarations` + resolver guard `services/secrets.ts:1445,4477+`) | **ABSENT-FEASIBLE deferred loud**: no Rust table (section 1); user-scope binding proposals keep 422 `user-scope secret bindings are deferred: user secret declarations are not available` (`routes_secrets.rs:3507` — opened); resolver keeps fail-closed user-scope posture, never fake resolution | declarations slice: NEW migration `0045_*` (table+indexes mirroring upstream schema — opened section 1) + store ops + resolver/proposal unblocking, its own contract |
| Issues resolve-from-comment (`POST .../interactions/{id}/resolve-from-comment`) | **ABSENT loud 404**: unregistered, no catalog row; `routes_mcp4.rs` untouched (Phase-18/19 posture stands) | Blockers A–D closed: conversation writers + review-policy producer/restriction + run-write revocation + atomic claim tx |
| Skills rename — upstream file branch (FS dir move / sourceLocator / runtime cache / read-only refuse) | **N/A loud**: no source substrate (pin 5); refusal string pinned verbatim for any future FS rows: `Only Paperclip-managed skills can be renamed. Catalog, external, project-scanned, and unmanaged local skills are read-only.` No dir move faked, no sourceType invented | FS skills substrate slice (if ever) |
| Skills rename — `skills.edit` policy evaluate gate | **DIVERGENCE (loud)**: board-only gate stands (pin 1); evaluate not wired, no allow faked | skills policy-gate wiring (with import-install wave) |
| Skills rename — structured collision detail `{conflict, slug\|key}` | **DIVERGENCE (loud, B20-6)**: message-only 409 envelope `{error}` stands | error-envelope widening slice |
| Skills rename — managed `currentVersionId` precondition | **DIVERGENCE (loud, B20-3)**: NULL-current column-only rename (pin 3 step 6); upstream 422 `Managed skill has no committed version.` not carried (no FS content store) | — (Rust DB-only adaptation; revisit only with FS substrate) |
| Skills import-install / policy gate (register/import routes + evaluate wiring) | **ABSENT-FEASIBLE unchanged**: rename landing claims none of it (pin 5) | skills import wave (own contract) |
| Postgres live proof `0006`–`0044` | deferred loud (range unchanged — no new migration) | owned instance only |

Discharged this phase (not carried): **A19-2** server
SELECT* (`routes_cases.rs:350`) — closed by B1 (section 5.1);
Phase-19 review acceptance converts to closure on B1 grep
ZERO. Not in this phase and not re-decided here: chat
management remainder, access Tier C/OAuth-AS, issues deferred
families beyond substrate, import skills wave + export
projects/goals, teams projects wave, plugin registry — all
stay as registered in `BACKLOG.md:40` and inventory addenda
through section 16.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers
below VERBATIM to
`docs/plans/2026-12-09-phase11-inventory.md` at close-out
(this lane edits ONLY this contract file; the append must
be mechanical). The inventory currently ends at section
16, the Phase-19 addendum (tail opened this contract).
This block becomes section 17. Reclassification applies
per landed slice on verification, never on merge alone.
Lanes never edit this block.

<!-- BEGIN Phase 20 addendum (verbatim) -->
### 17. Phase 20 addendum (2026-12-09-phase20-contract)

| Slice id | Routes | Phase-20 classification |
|---|---|---|
| db-store hardening — server SELECT* closure (B1) | 0 new (route-internal query; no route change) | PRESENT (routes_cases.rs:350 SELECT * replaced with pinned 8-col explicit list from 0025 DDL — id,company_id,case_id,issue_id,role,created_by_run_id,created_at,updated_at; WHERE/ORDER/binds and by-name reader byte-identical; workspace SELECT * grep ZERO discharging A19-2) |
| company skills — rename (B2) | 1 new (POST /api/companies/{cid}/skills/{skillId}/rename) | PRESENT DIVERGENT-BOUNDED (board-only gate vs upstream skills.edit policy evaluate not wired; DB-managed analogue of upstream managed branch: single-tx name/slug/key update with in-tx slug/key collision 409, frontmatter name rewrite in markdown column + current-version SKILL.md inventory with no new revision, expectedVersionId OCC, agent desiredSkills key rewrites preserving versionId with reassignments result + company.skill_renamed activity; upstream file branch N/A loud — no sourceType/sourceLocator substrate, refusal pinned verbatim; structured collision detail + managed current-version precondition divergences loud; import-install/policy gate ABSENT-FEASIBLE unchanged) |

<!-- END Phase 20 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 20)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1118 tests enumerated, 0
   failed** (`HANDOFF.md:7-9`; Phase-19 review Counts —
   opened; `--list` count reported alongside). Final =
   1118 + new tests (B2 store `phase20_store.rs` S1–S9 +
   B2 route R1–R7 inline + B1 pin-2(c) test iff coverage
   was absent) − 0 flipped assertions (section 8.1).
   Zero failures. Known ETXTBSY flakes stay isolated-green
   per HANDOFF (never counted as regressions; coordinator
   reruns isolated before judging).
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies
   fmt at close-out if needed).
4. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions, no
   `Cargo.toml`/`Cargo.lock` edits); `cargo audit` no new
   vulnerabilities.
5. Smokes IF PRESENT (coordinator runs; lanes must not
   break APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py`
   if present at close-out (`HANDOFF.md:16-17` — opened).
   Smoke edits are coordinator-owned, never lane-owned.
6. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound).
7. Migrations: fresh in-memory migrate applies
   `0001`–`0044` in order on SQLite; **zero new migration
   files**; both fresh pins unchanged through-0044
   (section 8.1); no existing DB touched; no
   `DATABASE_URL` used anywhere.
8. B1+B2 surface gates: workspace `SELECT *` grep ZERO
   (section 5.1 pin 2); catalog gains exactly the one INT
   rename row (expected 266 paths / 350 ops from 265/349
   base — coordinator recounts by the Phase-11 inventory
   section 1 method); rename route answers per section
   5.2 pins (200/401/403/404/409/422 matrix in pin 6).
9. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only
   (+ its NEW `phase20_store.rs`); `routes_cases.rs` +
   `routes_skills.rs` by L-SRV only; server `lib.rs` by
   INT only (+1 catalog row + comment); `main.rs`,
   `crates/paperclip-domain/src/lib.rs`, `error.rs`,
   `routes_catalog.rs`, `routes_secrets.rs`,
   `routes_mcp4.rs` untouched; upstream tree untouched;
   each lane's diff confined to its section-4 files (plus
   its NEW/inline test files and section 8.1 flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

- **Migration pins: NONE.** No migration ships; both fresh
  pins stay through-0044 (`store.rs:964`;
  `phase13_store.rs:271` — section 1). Neither file changes.
- **B1: ZERO expectation flips.** Replacement is
  result-identical (by-name reader superset, section 1).
  If impl-time search finds any test asserting raw SQL text
  at `routes_cases.rs:350`, the lane stops and reports
  BLOCKED for amendment — never flips unlisted. (Expected
  surface: none.)
- **B2 store: ZERO flips.** `rename_company_skill` is a NEW
  op; no existing signature changes
  (`update_company_skill_subset`, `delete_company_skill*`,
  `fork_skill_db_only`, `create_company_skill_managed`
  untouched). No mechanical argument flips anywhere.
- **B2 route/catalog: ZERO assertion flips expected.**
  PATCH subset behavior pinned unchanged (R7). INT adds
  one catalog row; this contract grepped
  `crates/paperclip-server/src/lib.rs` +
  `routes_catalog.rs` for `265`/`349` count asserts =
  none found — if impl-time search finds a count/census
  assertion anywhere else, the lane stops and reports
  BLOCKED for an amended flip entry — never flips
  unlisted. Catalog recount (266/350 expected) is a
  coordinator gate-8 check, not a test flip.
- **No-flip pins:** subset PATCH allowlist
  (`routes_skills.rs:1115`) unchanged (no `name/slug` keys
  leak into PATCH); `company_skill_from` projection
  unchanged; embedded catalog routes (`routes_catalog.rs`)
  unchanged; secrets deferred strings (`routes_secrets.rs:
  3507`) byte-unchanged; cases link JSON shape unchanged.
- Everything else stays green byte-identical. NEW tests
  required: B2 store (`phase20_store.rs`, L-DB), B2 route
  (inline in `routes_skills.rs`, L-SRV) per section 5.2
  pin 6; B1 test only per section 5.1 pin 2(c).

## 9. Open decisions (loud; lanes never resolve)

- B20-1 — B2 trim to row-only rename (section 5.2 pin 3
  step 7): pinned FULL managed analogue including agent
  `desiredSkills` rewrites + `reassignments`. Coordinator
  may trim BEFORE L-DB starts to skill-row-only (agents
  keep stale keys; `reassignments: []` + loud divergence
  registered in section 6 by amendment). Default: full.
  (Secrets-declarations-as-B2 is NOT a B20 trim option —
  rejected at contract time, sections 1–2; reopening it
  needs a new contract with its `0045` ledger.)
- B20-2 — No-op short-circuit (pin 3 step 4): pinned
  SHORT-CIRCUIT (return current, zero writes, no
  activity). Coordinator may rule managed-branch publish
  parity (rewrite even when identical) before L-DB starts.
  Default: short-circuit.
- B20-3 — NULL `current_version_id` rows (pin 3 step 6):
  pinned ALLOW column-only rename (no fabricated version).
  Coordinator may impose upstream managed 422 `Managed
  skill has no committed version.` before L-DB starts.
  Default: allow.
- B20-4 — OCC mismatch surface (pin 3 step 2): pinned
  409 `Conflict` semantics; exact upstream message MUST be
  quoted from `managedContent.publish` at build time
  (section 10). Coordinator records acceptance of
  message-from-body (never invented) before L-SRV wires
  pin 2. Default: quote-from-body.
- B20-5 — Frontmatter rewrite rule (pin 3 step 5): pinned
  minimal first-`name:`-line byte replacement (zero new
  deps). Coordinator may require fuller YAML-stringify
  parity (still zero deps, hand-rolled) before L-DB
  starts. Default: minimal rule.
- B20-6 — Structured collision detail (pin 3 step 3):
  pinned message-only 409 (no `{conflict, slug|key}` in
  body). Coordinator records acceptance before L-DB
  starts. Default: message-only.
- B20-7 — Rename gate (pin 1): pinned board-only
  (`require_company_board`) over upstream `skills.edit`
  evaluate. Coordinator records acceptance (D4-family
  divergence) before L-SRV starts. Default: board-only.

Coordinator rulings already recorded and NOT reopened
here: **X16-9 CARRIED loud** — assign both-fail reports
`userReason` only. **W15-1, W15-4, W15-5 CARRIED loud.**
**Y17-7 CARRIED loud** — quota count-then-insert. **D1
CARRIED loud** in both senses (webhook none mode deferred;
secrets decide omission divergence) — section 6.
**Resolve-from-comment Blockers A–D CARRIED loud** —
section 6. **A19-1…A19-9 RATIFIED as shipped** (Phase-19
review Coordinator rulings — opened); A19-2 accepted-
deferred converts to B1 closure this phase.

## 10. Research-lane gaps carried (not hidden)

No VERIFY handoff parts were present in this architect
lane's context (no resolved prior results, no handoff
files supplied), so no V-lane verdict is cited as evidence.
Pins were re-derived from bodies opened in section 1.
Items left open — NOT hidden, NOT waived — are binding
impl-time checks; the coordinator MUST diff this contract
against the three VERIFY results before lanes start and
amend any mismatch loudly (amendment is coordinator-owned,
recorded before the affected lane starts):

- V-diff duty (coordinator): compare sections 5.1/5.2 pins
  against V1 (B1/SELECT* census), V2 (skills rename
  feasibility), V3 (declarations substrate) results. Any
  V-pinned narrower trim, exact string, or substrate fact
  contradicting this contract wins only via recorded
  amendment — lanes never pick silently between texts.
- Agent-config writer body (contract-open gap):
  `writePaperclipSkillSyncPreference` imported at
  `company-skills.ts:48` (opened) but its definition body
  was NOT opened here. L-DB re-opens it (and
  `readPaperclipSkillSyncPreference`) at build time before
  landing pin 3 step 7; dedupe/normalization side effects
  on non-matching entries = BLOCKED report (pin 3 step 7).
- OCC body (contract-open gap): `managedContent.publish`
  `expectedVersionId` check (message + HTTP status) NOT
  opened here. L-DB/L-SRV re-open before pin 3 step 2 /
  B20-4; quote verbatim in lane report.
- Slug normalizer diff (contract-open gap):
  `normalizeAgentUrlKey` body NOT opened here (only its
  call site `normalizeSkillSlug:576` — opened). Lanes diff
  Rust segment normalizer (`lib.rs:345ff` region) vs
  upstream before pin 2 lands; mismatch = BLOCKED.
- Frontmatter stringify edges (contract-open gap):
  `stringifyFrontmatter` quoting (names containing `:`,
  `#`, quotes, leading/trailing space post-trim) NOT
  opened beyond `rewriteFrontmatterName:663` (opened).
  L-DB re-opens; pinned test surface is plain names
  (B20-5) — exotic-name divergence must be reported, not
  papered over.
- Upstream rename tests (grep-located only:
  `company-skills-service.test.ts:3303+`,
  `managed-skill-content.test.ts:328`): L-SRV mirrors the
  case shapes in pin 6 R1–R7; any upstream case proving
  extra pinned behavior (e.g. publish-side version bump)
  is a BLOCKED/amendment trigger, never silently dropped.
- Line-shift duty: line numbers re-opened at
  `checkpoint/0.1.21` (`1632d4d`). L-DB lands first and
  shifts `lib.rs` lines below its insertion point; L-SRV
  re-derives exact lines from the symbols named here —
  pins rest on the bodies, not stale numbers. Items cited
  as grep-located in section 1 (`lib.rs:169` merge,
  `:19425` agent UPDATE, `error.rs:64,78`, fresh-pin twin
  `phase13_store.rs:271`, upstream test cites) must be
  body-opened by the owning lane before editing near them.
- Postgres: B1 explicit list + B2 DML argued PG-safe from
  shared DDL only (no live PG run — section 6 deferred
  stands, Phase-19 carry).

No slice above claims evidence it does not cite.
Amendments to this contract (B20 resolutions, ledger
changes, flips) are coordinator-owned and recorded loud
before the affected lane starts.

## 11. Coordinator amendment (recorded at close-out, 0.1.22)

The §10 BLOCKED triggers fired at build time (L-SRV report;
L-DB deviation note 2). Rulings, recorded before the affected
work resumed:

- **B20-A (version bump) — pin 3 step 6 AMENDED to upstream
  append semantics.** Managed rename publishes: identical
  rewritten content reuses the current version; changed
  content appends revision max+1 and flips
  `current_version_id` (upstream tests
  `company-skills-service.test.ts:3294,3572` — versions
  length 2, currentVersionId changes). NULL-current and
  dangling-current rows mint revision 1 from the
  single-file markdown fallback (publish precedent);
  upstream managed 422 NOT carried. This supersedes the
  B20-3 default (column-only) and the §6 register line.
  Flip authorization: `phase20_store.rs` S1 (append +
  prior-revision-preserved assertions) and S7 (renamed
  `rename_null_current_mints_rev1`) expectations amended —
  both tests shipped this phase under the old pin; no
  pre-existing test flips.
- **B20-B (agent writer shape) — touch-only ACCEPTED loud.**
  Pin 3 step 7's BLOCKED trigger (upstream writer would
  normalize non-matching entries) is discharged by ruling:
  matching-entry-only rewrites via the shipped broader
  matcher stand; desired-set outcomes are reader-equivalent
  (upstream reader normalizes both shapes); config-shape
  divergence on exotic mixed configs recorded in §6.
- **B20-C (slug normalizer) — ASCII-only ACCEPTED loud.**
  Upstream `normalizeAgentUrlKey` Unicode-lowercases;
  Rust `normalize_skill_slug_segment` is ASCII-only
  (identical on ASCII; differs only for U+0130/U+212A-class
  inputs). Pre-existing shipped normalizer, workspace-wide.
- **B20-D (dotted-star sites) — folded into B1 closure.**
  V1 census found 8 `SELECT x.*` sites in db `lib.rs`
  (approvals, issues, budget_incidents ×2,
  execution_workspaces, decisions, cases, labels) — same
  statement-cache class as A1; the `issues` site is live
  against 0044. All expanded to qualified explicit
  final-schema lists (PRAGMA-derived over 0001..0044);
  result-identical (by-name readers), zero flips.
  Workspace star grep (`SELECT *` and `SELECT x.*`) = 0.
- **B20-1..B20-7 dispositions:** B20-1 full analogue
  RATIFIED (shipped). B20-2 no-op short-circuit RATIFIED.
  B20-3 SUPERSEDED by B20-A. B20-4 quote-from-body RATIFIED
  (byte-exact, `managed-skill-content.ts:117`). B20-5
  minimal rule RATIFIED as shipped (YAML quoting exceeds
  minimal, matches upstream `stringifyYamlScalar`). B20-6
  message-only 409 RATIFIED. B20-7 board-only RATIFIED.
- **OCC null (pin 2):** absent/`null` `expectedVersionId`
  skips OCC (house `opt_expected_version`) — recorded
  divergence from upstream explicit-null 409-on-publish
  check. RATIFIED.
- **Process note:** the review/gap-fix/synthesis lanes of
  the first Phase 20 workflow died on provider quota
  (429, reset 2026-12-14). Independent re-review then ran
  to completion in a follow-up workflow (security +
  correctness + census + gap-fix + synthesis lanes);
  dispositions are §12 below. The quota loss and recovery
  are recorded in `docs/reviews/2026-12-09-phase20-review.md`.

## 12. Review dispositions (coordinator, at close-out)

Independent re-review ran in a follow-up workflow
(security + correctness + census lanes, gap-fix,
synthesis). Security: B1 CLEAN, B2-store 1 MEDIUM
(deferred-tx guard race), B2-route CLEAN-with-LOWs,
catalog CLEAN. Correctness: COMPLIANT, F1–F5 Low +
2 ratifications. Census: all five checks PASS (delta
exactly +1/+1; 266/350 recounted; star grep 0 under
every variant; migrations/Cargo untouched). Dispositions:

- **MEDIUM (deferred-tx race) FIXED by gap-fix,
  mutation-proved (S10):** `rename_company_skill` now
  takes a serialized begin — SQLite `BEGIN IMMEDIATE`,
  Postgres `pg_advisory_xact_lock` keyed per company —
  and the version INSERT is `constraint_conflict`-wrapped
  (OCC-message 409). §6 W15-1 row + pin-3-step-8 residual
  are SUPERSEDED for rename only (DELETE/snapshot ops
  unchanged, W15-1 carried). Residuals loud: PG advisory
  branch SQLite-unproven (PG proof deferred); snapshot-op
  interleave can still 500 in the snapshot op;
  `BEGIN IMMEDIATE` contention past busy_timeout surfaces
  loud `Database` with rollback intact.
- **R-A/F1 (matcher breadth):** ACCEPTED as intentional
  divergence. The shipped broader matcher (last-segment /
  case-insensitive-id / ambiguous-slug arms) preserves
  agent skill mounts across rename where upstream's
  narrower resolver would drop them; §11 B20-B
  "reader-equivalent" is CORRECTED by this note (holds
  for shape/dedupe, not for last-seg/id arms). Registered
  here as the §6 B20-B row §11 promised.
- **R-B/F2 (empty-string slug):** ACCEPTED loud. `""` (or
  normalizes-empty) slug derives from the name, matching
  the upstream service `??` fallback chain; only the
  upstream zod `min(1)` rejection differs.
- **Security LOWs accepted loud:** corrupt
  `adapter_config` anywhere in the company aborts rename
  500 (fail-closed); no name/slug length caps on rename
  (board-only; create's slug cap not mirrored — recorded);
  by-ref rename may target the first row under legacy
  duplicate slugs.
- **F3 (test-fidelity gaps):** carried loud, no action —
  R4 agent-of-other-company sub-case, route-level OCC
  HTTP body, YAML-quoted-name HTTP test, S6 id-arm
  fixture all untested (behavior correct by construction
  / store-covered where noted).
- **F4/F5 fixed at close-out:** stale
  `phase20_store.rs` header corrected; inventory §17
  moved to EOF append after §16 (placement error by
  coordinator anchor choice, corrected before commit;
  wording carries B20-A/B/D corrections vs the §7 block,
  deviation recorded here).
- **§11 wording:** "revision 1" for NULL/dangling mint
  means max+1 (rev 1 when no versions exist), matching
  upstream append — mechanism as shipped, wording noted.
