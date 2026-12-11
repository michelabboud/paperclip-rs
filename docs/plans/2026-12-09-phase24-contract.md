# Phase 24 contract — declaration sync writers + skills legacy substrate (0.1.26)

Smaller chunk per owner direction (2 slices). Both slices
complete Phase-23 deferrals: the heartbeat guard shipped in
Phase 23 reads 0045 declarations that only tests could write;
Slice W1 wires the writers. Slice S1 lands the skills-legacy
substrate pinned at Phase 21 B21-6 (source-columns migration +
upsert op + policy wiring) with the import route's local arm;
the URL/GitHub arms stay behind the owner SSRF decision.

Base: `checkpoint/0.1.25` (1213 tests enumerated, catalog 276
distinct paths / 361 ops — HANDOFF.md:3-9, opened). Migrations
through 0047. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- Store sync op EXISTS (Phase 21, test-seeded only):
  `sync_user_secret_declarations_for_target(company_id,
  target_type, target_id, refs: &[UserSecretDeclarationRef],
  replace_all, path_prefix)` — `crates/paperclip-db/src/lib.rs:9360`
  (opened; doc block `:9336-9359`). `UserSecretDeclarationRef`
  (`:6420-6436`): definition_id pre-resolved, config_path,
  env_key, version_selector/required/allow_missing_override/
  label `None` = upstream defaults. Serialized begin +
  `(company, target, config_path)` Conflict semantics pinned
  Phase 21.
- Definition lookup EXISTS:
  `get_user_secret_definition_by_key` (`lib.rs:8989`) +
  `get_user_secret_definition` (`:8966`) — W1 needs no new
  lookup op unless the V-lane proves a shape gap.
- Upstream writers: `collectUserSecretRefs(adapterConfig)` +
  `syncAgentAdapterEnvBindings` (`agent-secret-bindings.ts:148-180`
  — opened; collector body `:90-146` region to re-open),
  driven from `agent-credentials.ts:20` on agent create/update;
  `syncUserSecretDeclarationsForTarget` (`secrets.ts:4350-4430`
  region) resolves definitionKey and rewrites rows;
  connection-credential apply drives the same sync from
  `connection-credential-bindings.ts:93`. Target types:
  `agent` (targetId = agent id); connection target shape per
  V-lane pin.
- Rust agent write sites: `create_agent` (`routes_core.rs:496`)
  and update path (`:640` region) accept `adapterConfig`; S7
  credential-shape reject (`:482-495`) must keep firing for
  credential-shaped values while `user_secret_ref` entries
  collect. NO binding sync exists server-side today (grep
  zero for `sync_secret_refs_for_target` /
  `sync_user_secret_declarations_for_target` in
  `crates/paperclip-server/src` outside heartbeat tests —
  opened this contract).
- Skills: `company_skills` table (`0014_company_skills.sql:6`),
  projection widened by 0028 (`company_skill_from`); routes
  module doc pins "import stays deferred loud"
  (`routes_skills.rs:1-11`, opened). Upstream import family:
  `import`/`install-catalog`/`browse-project`/`scan-projects`/
  `install-update` (Phase-21 contract §1 V3, opened:
  `company-skills.ts:1590,1635,1686,1697,1810` route region;
  `importFromSource :6632+` local/URL/GitHub readers;
  `readLocalSkillImports :1613+` — opened this contract:
  local arm derives slug/key from SKILL.md frontmatter,
  `sourceKind: "local_path"`, error string
  `Skill source path does not exist: <path>` verbatim).
- Phase-21 pins carried: B21-6 (V3 = source-columns migration
  + policy wiring, queued Phase 22+), B21-7 (sync writers
  deferred; discharged by W1). Phase-23 §13: writers deferred
  to Phase 24; skills legacy 0048 candidate.

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| W1 | L-SRV (store op exists) | Wire declaration sync into agent create/update adapter-config paths + connection-credential apply: collect user_secret_refs from env objects (upstream collector parity), resolve definitionKey via existing lookup, call `sync_user_secret_declarations_for_target` replaceAll. Zero new routes | secrets-widening (remainder) — writers | GO per §5.1 pins |
| S1 | L-DB then L-SRV (sequential) | Migration `0048_skill_sources.sql` (source_type/source_locator/metadata-json columns on company_skills) + store upsert op + projection widen + POST import route, local_path arm only (URL/GitHub arms loud 422 deferred) | skills-import-install (legacy substrate) | GO per §5.2 pins; SSRF arms deferred loud |

## 3. Store ops (L-DB spec)

### 3.1 W1 — zero new ops expected

`sync_user_secret_declarations_for_target` and
`get_user_secret_definition_by_key` suffice. If the V-lane
proves definitionKey resolution needs company scoping the
existing lookup lacks, ONE bounded lookup op may be added by
recorded §12 amendment BEFORE L-SRV starts — never mid-lane.

### 3.2 S1 — 0048 + one upsert op

- `0048_skill_sources.sql`: `ALTER TABLE company_skills ADD
  COLUMN source_type TEXT`, `source_locator TEXT`,
  `source_metadata TEXT` (JSON) — exact column set per V-lane
  pin against upstream `sourceType`/`sourceLocator`/`metadata`
  (V3 pin). ADD COLUMN form must be valid SQLite + Postgres
  (shared-DDL rule). No backfill; NULL = legacy-unset.
- `import_legacy_company_skill(company_id, key, slug, name,
  description, source_type, source_locator, metadata_json,
  markdown?)` — upsert on (company, key): insert or update
  source fields + name/description; returns the skill row id.
  Serialized begin (house pattern). Signature finalized by
  L-DB against the V-lane route pin; any deviation is a §12
  amendment, not a lane improvisation.
- `company_skill_from` projection widened to carry the new
  columns (explicit lists only — SELECT* ban stands).

## 4. Routes (L-SRV spec)

### 4.1 W1 — zero new routes

- Agent create/update (`routes_core.rs`): after adapterConfig
  validation, collect user refs from `env` objects at any
  depth upstream collector parity (V-lane pins exact scan:
  top-level `env` record only vs nested — upstream body
  decides), resolve each definitionKey (unknown/inactive
  definition ⇒ upstream error string/status verbatim — V-lane
  pins from `secrets.ts:4350+`), then sync replaceAll for
  target {agent, agentId}. Sync failure ⇒ request fails with
  the pinned surface; no partial agent write (order: collect
  + resolve BEFORE insert/update commits, mirroring upstream
  transactionality as pinned).
- Connection-credential apply: same collector+sync for the
  connection target shape (V-lane pin from
  `connection-credential-bindings.ts:93`).
- Plain `secret_ref` twin sync (`syncSecretRefsForTarget`):
  store op does NOT exist in Rust. OUT of scope unless the
  V-lane proves agent create already depends on it — record
  loud deferral in §13 either way.
- Heartbeat guard (Phase 23) unchanged; S7 credential reject
  unchanged and still ordered BEFORE sync.

### 4.2 S1 — one new route, local arm only

- `POST /api/companies/{companyId}/skills/import` (exact path
  per V-lane route pin). Board-only gate (existing skills
  write pin: `skills.create` policy has no Rust substrate).
- Body per upstream import handler (V-lane pin). Local arm:
  `sourceType: "local_path"` + sourcePath ⇒ read SKILL.md
  frontmatter via the existing skills-file substrate, derive
  slug/key (upstream `deriveImportedSkillSlug` /
  `deriveCanonicalSkillKey` parity as pinned), upsert via
  §3.2 op, respond with the upstream success shape. Missing
  path ⇒ 422 `Skill source path does not exist: <path>`
  verbatim.
- URL / GitHub / skills.sh arms ⇒ loud 422 with a deferred
  string naming the pending owner SSRF decision (string
  recorded in §12; never a silent stub, never a fetch).
- `install-catalog` / `browse-project` / `scan-projects` /
  `install-update` stay ABSENT-FEASIBLE deferred loud
  (unregistered 404, unchanged).
- Catalog: +1 path / +1 op (276→277 paths, 361→362 ops) —
  INT recounts any-path; mismatch = review blocker.

## 5. Tests (each slice; failures included)

- W1 route tests (new `routes_declaration_writers.rs` or
  pinned sibling): agent create with env user_secret_ref ⇒
  declaration rows at `env.<KEY>` (store-read back);
  update replacing env ⇒ replaceAll netting (stale rows
  gone); unknown definitionKey ⇒ pinned error, zero agent
  row; required/allowMissingOverride/label/versionSelector
  fields round-trip; credential-shaped env still rejected
  (S7) with zero sync; connection apply syncs its target.
  Guard end-to-end (Phase-23 heartbeat T-tests stay green —
  writers now reachable via routes).
- S1 store tests (new `phase24_store.rs`): upsert insert +
  update-by-key, company isolation, 0048 columns round-trip
  through projection.
- S1 route tests: local import happy path (fixture SKILL.md
  under temp dir the test creates), missing path 422
  verbatim, URL arm loud 422 deferred, non-board 403,
  cross-company 404.
- Enumeration: 1213 + new tests − 0 flipped assertions
  outside §8 pins. Any through-0047 pin flip surfaced by
  0048/projection widening = BLOCKED → §12 amendment first.

## 6. Deferred loud / owner gates

- Skills URL/GitHub arms: owner SSRF decision (standing).
- install-catalog/browse/scan/install-update family.
- Plain secret_ref twin sync substrate.
- resolve-from-comment Blockers A–D; D1 (webhook none mode);
  D6 runner gate; OAuth-AS substrate; PG live proof
  0006–0048 (owned instance only).

## 7. Inventory block (verbatim append to phase11-inventory §21)

### 21. Phase 24 addendum (2026-12-09-phase24-contract)

| Slice id | Routes | Phase-24 classification |
|---|---|---|
| secrets-widening (remainder) — declaration sync writers (W1) | 0 new (rides agent create/update + connection-credential apply) | PRESENT DIVERGENT-BOUNDED (collectUserSecretRefs parity from adapterConfig env, definitionKey resolved via existing lookup, store sync replaceAll per target; unknown/inactive definition upstream error verbatim; sync failures fail the request pre-commit; plain secret_ref twin sync ABSENT-FEASIBLE deferred loud — no store op) |
| skills-import-install — legacy substrate (S1) | 1 new op on 1 path (POST /api/companies/{companyId}/skills/import, local_path arm) | PRESENT DIVERGENT-BOUNDED (0048 source_type/source_locator/source_metadata columns + upsert op + projection widen; local arm reads SKILL.md frontmatter, missing-path 422 verbatim; URL/GitHub/skills.sh arms loud 422 deferred pending owner SSRF decision; install-catalog/browse-project/scan-projects/install-update ABSENT-FEASIBLE deferred loud unchanged) |

## 8. Acceptance gates (normative, Phase 24)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1213 tests enumerated, 0
   failed**. Final = 1213 + new (§5) − 0 flipped assertions
   outside §12-authorized pins. Zero failures. Known
   ETXTBSY/probe flakes stay isolated-green per HANDOFF.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --all --check` clean (coordinator
   applies fmt at close-out if needed).
4. Dependency audit: git diff on Cargo files shows ZERO
   dependency changes; `cargo audit` no new findings (1
   allowed chrono RUSTSEC-2026-0543 may remain).
5. Both smokes PASS; scenarios 10/10 at 0.1.26.
6. Catalog recount: 277 paths / 362 ops (INT any-path
   recount exact; W1 adds 0).

### 8.1 Migration pins

Lanes modifying shared files first grep for count/projection
pins by symbol. 0048 + projection widening inside
`company_skills` may surface through-0047 asserts in
phase13/19/store skills tests — each flip needs a §12
amendment naming it BEFORE editing. No flip authorized
pre-lane.

## 9. Coordinator defaults (stand unless §12 amends)

- E24-1: W1 scope = user declarations only; plain twin
  deferred loud.
- E24-2: sync failure fails the whole request pre-commit
  (no partial agent write).
- E24-3: S1 route = local_path arm only; URL/GitHub arms
  loud 422 deferred (SSRF owner gate).
- E24-4: board-only gate on import (existing skills-write
  pin).
- E24-5: catalog 277/362 via INT recount.
- E24-6: one new lookup op allowed ONLY via §12 amendment
  (W1) and the §3.2 upsert op signature finalized pre-lane
  by L-DB against the V-lane pin.

## 10. Research-lane obligations

V-lanes (in-workflow) MUST open and cite: upstream
`collectUserSecretRefs` + `syncUserSecretDeclarationsForTarget`
error strings/statuses, `connection-credential-bindings.ts:93`
target shape, import route handler body + `importFromSource`
local arm + slug/key derivation, current `company_skills`
schema (0014+0028) vs upstream source columns. Any V-lane
evidence contradicting §1 substrate claims = BLOCKED →
coordinator amendment before impl lanes start.

## 11. Amendment protocol (binding until close-out)

Amendments (E24 resolutions, V-diff outcomes, pin flips,
op-signature deviations) are coordinator-owned, recorded
loud as dated blocks appended here BEFORE the affected lane
starts (Phase-21/22/23 §11-13 precedents). BLOCKED triggers:
second migration beyond 0048; unlisted pin flip; sync
ordering cannot be made pre-commit; local import arm needs
FS substrate beyond existing skills-file readers; URL arm
tempts itself into existence.

## 12. Coordinator amendment (recorded pre-lane, 0.1.26)

Dated 2026-12-09 (architect lane; V1 + V2 verify diff,
decisive bodies re-opened both trees). This block
supersedes conflicting §1/§2/§3.2/§4/§5/§7 wording where
named. Lanes implement exactly these pins; anything else
is a further §12 amendment, not lane improvisation.

### E24 resolutions

- E24-1 STANDS: W1 = user declarations only; plain
  `secret_ref` twin sync deferred loud (§6).
- E24-2 AMENDED (bounded): true shared-tx agent+sync
  rollback is unavailable (store ops commit independently).
  Pinned instead: collect + resolve ALL refs BEFORE any
  agent write (the only expected failure, unknown key,
  fails pre-commit with zero agent write — upstream
  phase-1 parity); sync replaceAll immediately after the
  create/update commit. Create: sync failure ⇒
  `terminate_agent` (pattern `routes_core.rs:567-571`)
  then fail the request. Update: sync failure ⇒ fail the
  request; declarations atomically unchanged (sync tx
  rollback), agent row keeps the new adapterConfig —
  recorded divergence. Shared-tx substrate = future
  phase, not 0.1.26.
- E24-3 STANDS as corrected by E24-10 (wire body is
  `{source}`; arms are parse-derived, not body fields).
- E24-4 STANDS: board-only import gate. Recorded
  divergence: upstream action is `skills.import`,
  policy-evaluated per principal
  (`company-skills.ts:1596,232-275`); Rust has no
  skills-policy substrate (D4 precedent,
  `routes_skills.rs:12-15`).
- E24-5 STANDS: catalog 277 paths / 362 ops.
- E24-6 RESOLVED: W1 needs NO new lookup op —
  `get_user_secret_definition_by_key` (`lib.rs:8989`)
  is company-scoped as required. S1 upsert signature
  pinned by E24-7 below.
- E24-7 (new, S1 store): 0048 columns pinned as
  `source_type TEXT`, `source_locator TEXT`,
  `source_metadata_json TEXT` (house `_json` suffix,
  supersedes §3.2 name `source_metadata`). Upstream
  `source_ref` OMITTED loud (always null on the local
  arm; adding it later needs its own amendment).
  Projection keys: `sourceType`, `sourceLocator`,
  `metadata` (parsed JSON); legacy NULL rows project
  all three as `null` (NULL = legacy-unset, no
  coalesce to `local_path`). Upsert op signature
  pinned in §12-S below.
- E24-8 (new, W1): collector/resolve/error/ordering
  pins in §12-W below. Headline corrections to
  §4.1/§5/§7: (a) INACTIVE definitions do NOT error at
  sync — no status gate at sync (unknown-only 404);
  the 422 "not active" fires only at value resolution.
  (b) Connection arm DEFERRED LOUD: no Rust
  `tool_connections` substrate or credential-apply site
  exists; §4.1 connection bullet, §5 connection test,
  and §7 "connection-credential apply" wording are
  struck (moved to §6 deferral; upstream connection
  derivation also differs — `envKey = configPath`).
- E24-9 (new, S1 gate omission): the upstream local
  boundary gate (`assertLocalImportSourceAllowed`,
  `company-skills.ts:3039-3087`: approved roots =
  managed skills root + project workspace cwds +
  `codebase.managedFolder`, plus protected-snapshot
  provenance refusal) is NOT implemented in 0.1.26.
  Recorded security divergence: a board actor may
  import any server-readable local path upstream would
  403 (missing path upstream-422s as "not available"
  at the gate, before `readLocalSkillImports`). Under
  this omission the §4.2 missing-path pin holds
  verbatim and the §5 temp-dir fixture stands. Carried
  to §13 hardening (implement with a managed-root /
  workspace-roots substrate verify lane). If the
  coordinator requires gate parity instead: STOP —
  that needs substrate verification first; do not
  improvise a partial gate mid-lane.
- E24-10 (new, S1 wire): pins in §12-S below. §4.2
  "`sourceType: local_path` + sourcePath" is struck as
  wire shape — those are derived internal values.
  §1 readLocal region corrected to `:1608+`.

### §12-W — W1 pins (L-SRV; zero new ops, zero new routes)

- Collector (upstream `agent-secret-bindings.ts:94-146`
  parity): non-record `adapterConfig` ⇒ no refs. Site A:
  entries of record `adapterConfig.env` ⇒
  `configPath "env.<key>"`, `envKey "<key>"`. Site B:
  top-level entries except `env` ⇒ `configPath "<key>"`,
  `envKey "<key>"`. NO deeper recursion. Each candidate
  must satisfy the `user_secret_ref` binding shape
  (`secret.ts:75-89`): object, `type == "user_secret_ref"`,
  `key` trimmed 1–120 chars matching
  `/^[a-zA-Z0-9_.-]+$/`, `version` absent | `"latest"` |
  positive integer, `required`/`allowMissingOverride`
  absent | bool. Invalid ⇒ binding silently skipped (no
  error, no declaration). Unknown keys ignored (a
  `label` field is dropped — the agent collector NEVER
  produces a label; stored label stays NULL). Defaults:
  version `"latest"` (integer ⇒ decimal string, e.g.
  `"2"`), required `true`, allowMissingOverride `false`.
- Resolve (route, per ref, collector order): 
  `get_user_secret_definition_by_key(company_id, key)`.
  `None` (unknown / cross-company / soft-deleted) ⇒
  404 with upstream composed message verbatim
  (`secrets.ts:977-994`): `User secret definition not
  found for environment variable "<envKey>", agent
  <agentId>, definition key "<key>"`. Found ⇒ NO status
  check. (Recorded micro-divergence: Rust filters
  `deleted_at IS NULL` vs upstream `status != "deleted"`
  — low risk, no new op.)
- Store call (exact): 
  `sync_user_secret_declarations_for_target(company_id,
  "agent", &agent_id.to_string(), &refs, true, None)`
  with `UserSecretDeclarationRef { definition_id:
  resolved.id, config_path, env_key, version_selector:
  Some(..), required: Some(..), allow_missing_override:
  Some(..), label: None }` (`lib.rs:6426-6434,9360-9368`).
  Route pre-resolution is what emits the composed 404;
  the store's own NotFound text is unreachable absent
  races. Sync `Err` surfaces via the existing
  StoreError→ApiError house mapping.
- Ordering create (`routes_core.rs`): S7 reject (`:517`)
  → collect+resolve ALL (404 ⇒ zero writes; message
  agentId = a route-generated UUID used only for the
  error text — no row is persisted on this path) →
  `create_agent` (`:524`) → sync replaceAll (fail ⇒
  terminate + fail request) → optional-field update
  (`:539`) → approval block (`:554`). Sync runs
  regardless of `pending_approval`.
- Ordering update/PATCH: S7 (`:641`) → only when body
  has own `adapterConfig`: collect+resolve ALL (404 ⇒
  agent unchanged) → `update_agent` (`:654`) → sync
  replaceAll (fail ⇒ fail request, see E24-2). No
  `adapterConfig` ⇒ no sync. Self-patch agents cannot
  send `adapterConfig` (`:615-624`) — parity, no sync.
- S7 stays BEFORE collect/resolve (direction already
  pinned): credential-shaped env keys (token/secret
  parts, e.g. `API_TOKEN`) 422 at S7 and never reach
  the collector. W1 tests use non-credential env keys.
- §5 amendments: strike "connection apply syncs its
  target" and strike agent-arm "label round-trip" (pin
  stored label == NULL instead). Add: inactive
  definition syncs successfully; unknown key ⇒ composed
  404 + zero agent/declaration rows; deeper-than-two-
  levels binding NOT collected; invalid binding
  silently skipped; S7-fires-first case.

### §12-S — S1 pins (L-DB then L-SRV)

- Migration `0048_skill_sources.sql` (exact DDL):
  `ALTER TABLE company_skills ADD COLUMN source_type TEXT;`
  `ALTER TABLE company_skills ADD COLUMN source_locator TEXT;`
  `ALTER TABLE company_skills ADD COLUMN source_metadata_json TEXT;`
  No backfill, no NOT NULL, no `source_ref`.
- Upsert op (exact signature, serialized begin):
  `pub async fn import_legacy_company_skill(&self,
  company_id: Uuid, key: &str, slug: &str, name: &str,
  description: Option<&str>, source_type: &str,
  source_locator: Option<&str>, source_metadata_json:
  Option<&str>, markdown: &str) -> StoreResult<Value>`
  — insert (store-generated id/timestamps) or
  ON CONFLICT `(company_id, key)` DO UPDATE
  slug/name/description/markdown/source_type/
  source_locator/source_metadata_json/updated_at
  (id + created_at preserved); returns the full
  `company_skill_from` projection of the final row
  (supersedes §3.2 "returns the skill row id").
- Projection widening: `company_skill_from`
  (`lib.rs:22748`) += `sourceType`/`sourceLocator`/
  `metadata` (NULL ⇒ `null`); EVERY SELECT feeding it
  adds the three columns (explicit lists; grep by
  symbol `company_skill_from` before editing, §8.1).
  Authorized pin flips: only exact-key projection
  asserts on company-skill rows (phase13/19/store
  tests) gain the three keys — lane enumerates them
  first; any other flip stays BLOCKED. Visibility-only:
  `normalize_skill_slug_segment` (`lib.rs:360`) and
  `normalize_skill_key` (`lib.rs:379`) widen
  private→`pub` (no behaviour change; route reuses them).
- Route registration: `POST
  /api/companies/{cid}/skills/import` in
  `routes_skills.rs::routes()` (house `{cid}` spelling;
  catalog row +1 path `/api/companies/{companyId}/skills/import`
  +1 op, §4.2/§7 spelling). Handler order: companyId
  parse (house 400) → `require_company_board`
  (`routes_skills.rs:153`; non-board 403, scoped
  cross-company 404 `company {id} not found`) → body.
- Body (exact upstream wire): `{"source": string}`,
  required min-length 1
  (`validators/company-skill.ts:281-283`). Missing /
  non-string ⇒ 422 house validation. No other fields.
- Arm detection (parse-derived, upstream
  `parseSkillImportSourceInput` `company-skills.ts:923-1010`
  parity, in this order): trim; empty ⇒ 422 `Skill
  source is required.`; `npx skills add <src>
  [--skill <slug>|--skill=<slug>]` unwrap (slug via
  `normalize_skill_slug_segment`); 2-segment
  `org/repo` or 3-segment `org/repo/skill` key-forms ⇒
  REMOTE arm; skills.sh URL ⇒ REMOTE arm; any
  `scheme://` not `https://` (incl. `http://`) ⇒ 422
  `Remote skill sources must use HTTPS`; `https://`
  (incl. github.com — upstream's managed-GitHub arm is
  NOT implemented) ⇒ REMOTE arm. REMOTE arm ⇒ loud 422
  `Remote skill import is deferred pending the owner
  SSRF decision` (string pinned here; never fetch).
  Else LOCAL with resolvedSource = trimmed input
  unchanged. Warning (upstream parity): bare relative
  paths with exactly 2–3 segments are captured by the
  key-form arms — tests MUST use absolute temp paths.
- Local arm (upstream `readLocalSkillImports:1608-1678`
  parity; std::fs only, zero new deps): stat miss ⇒
  422 `Skill source path does not exist: <resolvedSource>`
  (unresolved input string). FILE arm: any file read as
  markdown; sourceDir = parent; slug fallback =
  basename(sourceDir). DIR arm: recursive walk skipping
  `.git`/`node_modules`; `SKILL.md` basename
  case-insensitive; none ⇒ 422 `No SKILL.md files were
  found in the provided path.` Post-read slug filter
  (`--skill`): empty ⇒ 422 `Skill <slug> was not found
  in the provided source.` / `No skills were found in
  the provided source.` `name` = raw frontmatter name
  ?? slug; `description` raw nullable.
- Frontmatter: NEW never-error scalar parser
  `parse_skill_frontmatter` in `routes_skills.rs`
  (do NOT reuse `parse_agent_frontmatter` —
  `routes_catalog.rs:923` requires name+slug and
  loud-errors; upstream no/unclosed fence ⇒ `{}`).
  Surface: top-level scalars (`slug`, `name`,
  `description`, `key`, `skillKey`) + one nested level
  under `metadata:` incl. `paperclip.skillKey` /
  `paperclip.key` (path or dotted form). Slug:
  `normalize(slug) ?? normalize(name) ??
  normalize(fallback) ?? "skill"`. Key: explicit
  precedence frontmatter.key ?? frontmatter.skillKey
  ?? metadata.skillKey ?? metadata.canonicalKey ??
  metadata.paperclipSkillKey ?? metadata.paperclip.skillKey
  ?? metadata.paperclip.key (each via
  `normalize_skill_key`); else
  `local/<sha256hex(abs sourceDir)[..10]>/<slug>`
  (sha2 already a direct `paperclip-server` dep —
  zero new deps). Stored metadata JSON:
  `{skillKey: <final key>, ...frontmatter metadata
  scalars, sourceKind: "local_path"}` (sourceKind last).
  Per-skill: `source_type "local_path"`,
  `source_locator` = sourceDir (file arm) / skill dir
  (dir arm), absolute.
- Success: 201 `{"imported": [<projection>...],
  "warnings": []}` (upstream `CompanySkillImportResult`;
  local-arm warnings always `[]` bounded). Multiple
  dir-arm skills upsert in walk order.
- §5/§7 amendments: S1 tests use absolute temp-dir
  fixtures (file arm + dir arm); add non-https-scheme
  422 verbatim + https deferred-string 422 cases;
  §7 inventory: `source_metadata` ⇒ column
  `source_metadata_json` / projection `metadata`, and
  record the E24-9 boundary-gate omission divergence.

### §11 trigger assessment (this amendment)

No second migration (0048 only). Pin flips: ONLY the
§12-S projection class is pre-authorized; any other
flip remains BLOCKED. Sync ordering: pinned failure
made pre-commit via pre-resolution (E24-2); residual
post-commit window recorded — true atomicity would
STOP the lane for a shared-tx substrate verify. Local
arm: std::fs reads in-lane need no new dependency or
DB substrate; under E24-9 the gate substrate is
explicitly not attempted (requiring it ⇒ STOP per
E24-9). URL/GitHub/skills.sh arms stay unimplemented
loud 422. §1 corrections recorded: collector two-site
scan `:94-146`; sync callers are agent-hiring create/
hire-approval and agent-configuration update
(adapterConfig-present gate), `:20` is the inner
wrapper; `readLocalSkillImports` starts `:1608`.

### E24-11 (gap-fix ratification, 2026-12-09, post-review)

Correctness review BLOCKER, ratified here before tagging
0.1.26: the migration-ledger asserts flipped 47→48 in
exactly three places, none named in §12-S's authorized
projection-flip class — (a) `phase13_store.rs`
`fresh_migrate_applies_0001_through_0047_in_order` →
`..._through_0048_...`, count 47→48, new
`versions[47] == "0048_skill_sources"`; (b) `store.rs`
`fresh_migrate_applies_0001_through_0047`, count 47→48,
latest `0047_chat_foundation` → `0048_skill_sources`;
(c) `phase19_store.rs` ledger 47→48, latest
`0047_chat_foundation` → `0048_skill_sources`. The new
values are numerically required by 0048 (one migration,
one ledger row); no other pin flips in the diff. These
three flips are ratified as the §12-S ledger class,
effective for 0.1.26. No code change follows from this
block.

Gap-fix lane (same date) also records, for §13 below:
fork summaries copy real `sourceType`/`sourceLocator`
rows; import paths are dot-segment normalized
(`path.resolve` parity); reserved
`paperclipai/paperclip/` import keys 422 verbatim. Each
carries a regression test in
`routes_skills_import.rs`.

## 13. Close-out dispositions (coordinator, 0.1.26)

- **W1 PASS.** Agent create/update collect user_secret_refs
  (env-record + top-level sites), resolve company-scoped
  pre-commit (unknown key ⇒ composed upstream 404 verbatim,
  zero writes; inactive syncs, no status gate — E24-8),
  sync replace-all post-commit. E24-2 amended pin RATIFIED:
  no shared-tx atomicity (create sync-fail terminates the
  agent; update keeps new adapterConfig, declarations
  unchanged). E24-1 plain twin deferred loud; connection
  arm deferred loud (E24-8: no tool_connections substrate).
  B21-7 discharged for the agent arm.
- **S1 PASS local arm.** 0048 (source_type, source_locator,
  source_metadata_json; source_ref omitted loud E24-7) +
  upsert + projection widen; POST import local arm with
  upstream derivation + verbatim 422s; remote arms loud 422
  SSRF-deferred (E24-3/E24-10 RATIFIED); board-only gate
  (E24-4 RATIFIED); catalog 277/362 INT-exact (E24-5).
  DB lane BLOCKED correctly on unlisted ledger flips;
  SRV-S1 landed the pinned DB spec; E24-11 RATIFIED the
  three 47→48 ledger flips.
- **Gap-fix MEDIUMs fixed, mutation-proved:** fork summaries
  copy real source fields; import path dot-segment
  normalization (path.resolve parity); reserved
  paperclipai/paperclip/ key 422 verbatim.
- **Security MEDIUM-1 (E24-9 boundary gate) DEFERRED LOUD**
  as named hardening item below — not accepted-risk by
  silence. Coordinator ratifies E24-9 omission for 0.1.26;
  gate substrate is a future verify-first slice.

- E24-9 boundary gate (`assertLocalImportSourceAllowed`)
  stays a NAMED §13 hardening item (security review
  MEDIUM-1): local import has no approved-roots gate in
  0.1.26 per the E24-9 STOP pin — implementing it needs a
  managed-root/workspace-roots substrate verify lane, not
  a gap-fix improvisation. Mitigants standing: board-only
  gate before any FS touch; dir walk skips symlinks.
  Carried-LOWs left as-is per gap-fix scope: unbounded
  walk/read sizes (LOW-1), empty-env-key collision
  (LOW-2), collector order, resolve-before-validation on
  doubly-invalid bodies, HTTPS-credentials message,
  explicit-key precedence corner, scalar-parser YAML
  deltas, version-selector ≥2^53, missing activity logs,
  inventory §21 append (close-out).
