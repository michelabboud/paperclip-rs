# Phase 25 contract — import boundary gate + plain secret_ref twin sync (0.1.27)

Smaller chunk per owner direction (2 slices). G1 closes the
Phase-24 security MEDIUM-1 (E24-9): the skills local-import
arm currently reads any server-readable path. G2 lands the
plain `secret_ref` twin of the Phase-24 W1 writers (E24-1):
agent create/update sync company secret bindings alongside
user declarations.

Base: `checkpoint/0.1.26` (1236 tests enumerated, catalog 277
distinct paths / 362 ops — HANDOFF.md:3-9, opened). Migrations
through 0048. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- Boundary gate upstream: `assertLocalImportSourceAllowed`
  (`company-skills.ts:3039-3087`, opened this contract):
  realpath source (miss ⇒ 422 `Local skill source is not
  available`, code `skill_source_validation_failed`);
  `assertLocalImportOutsideSkillPackageCache` vs managed
  skills root; approved roots = managed skills root +
  project workspace cwds + project `codebase.managedFolder`,
  each realpathed; outside ⇒ 403 `Local skill source is
  outside approved company workspace roots`, code
  `skill_workspace_boundary_denied`, remediation string;
  provenance half: restricted skills (`accessSourceId` NOT
  NULL, local/catalog sourceType) — overlap ⇒ visibility
  assert then 422 `Project-derived skill files cannot be
  imported as a company-wide local source. Fork the
  installed skill to retain project access.`, code
  `skill_project_provenance_required`. Caller at `:6637` in
  `importFromSource` local arm (Phase-24 import reads there).
- Rust import local arm (Phase 24): `read_local_candidates`
  in `routes_skills.rs` reads any board-supplied path — the
  gap. Rust project substrate: projects/workspaces landed
  Phase 18 (import goals wave) + `codebase.managedFolder`
  equivalents — V-lane MUST pin which root fields exist in
  Rust rows (cwd / managed folder columns) before the
  architect bounds G1. Rust managed-skills-root resolution:
  V-lane pins from the skills-files substrate (Phase 12).
- Twin sync upstream: `syncSecretRefsForTarget`
  (`secrets.ts:5013+`, opened: ref normalization defaults
  versionSelector `latest`, required true, label null,
  projectionClass `unclassified`; `assertSecretBinding-
  ConfigPath` + `assertClass3StaticLeaseAllowed` validation;
  tx + company lock + replace/prefix delete + insert).
  Collector `collectSecretRefs` (agent-secret-bindings.ts,
  sibling of Phase-24 `collectUserSecretRefs`).
- Rust twin substrate: table `company_secret_bindings`
  (`0026_company_secret_bindings.sql:7`, opened this
  contract) + list ops (`list_agent_secret_bindings`
  db `lib.rs:18964`, `apply_secret_binding_approval:19801`)
  but NO sync-for-target op (grep opened). W1 writers in
  `routes_declaration_writers.rs` + `routes_core.rs` are the
  wiring site/order precedent (S7 → collect → resolve →
  write → sync; E24-2 amended atomicity).

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| G1 | L-SRV (verify-bounded; store reads only unless V-lane proves a gap) | Wire `assertLocalImportSourceAllowed` parity into import local arm BEFORE candidate reads: realpath + cache-exclusion + approved-roots gate (+ provenance half if substrate carries it) | skills-import-install — boundary gate (E24-9) | GO per §5.1 pins; infeasible halves deferred loud by §12 amendment, never silently dropped |
| G2 | L-DB then L-SRV (sequential) | New store op `sync_secret_refs_for_target` (replace-all tx mirroring declarations op) + `collectSecretRefs` parity wiring in agent create/update beside W1 | secrets-widening (remainder) — plain twin (E24-1) | GO per §5.2 pins |

## 3. Store ops

### 3.1 G1 — zero new ops expected

Gate reads projects/workspaces + restricted-skill rows via
existing list ops. If the V-lane proves a needed root field
is not projected by any existing op, ONE bounded read op may
be added by §12 amendment BEFORE L-SRV starts.

### 3.2 G2 — one new op

`sync_secret_refs_for_target(company_id, target_type,
target_id, refs, replace_all, path_prefix)` mirroring
`sync_user_secret_declarations_for_target` (:9360) shape:
`SecretRef` struct {secret_id, config_path, version_selector
Option, required Option, label Option, projection_class
Option, projection_allowlist_key Option} with upstream
defaults; serialized begin; (company, target, config_path)
Conflict ⇒ whole-tx rollback. Columns per 0026 table — if
projection columns are absent, STOP: second migration needs
§12 amendment naming it (default: NO new migration; assert
columns fit first).

## 4. Routes

### 4.1 G1 — zero new routes; gate inside existing import

Order in import handler: board gate (existing) → arm
detection → LOCAL arm: boundary gate → candidate reads.
Error surfaces verbatim from §1 (422 availability, 403
boundary w/ code+remediation, 422 provenance). Realpath
symlink resolution REQUIRED (gate semantics differ from
Phase-24 lexical normalization — lexical stays for the
missing-path echo). Roots: managed skills root + workspace
cwds + managed folders, realpathed, root-or-under test with
separator boundary. §12 amendment bounds any infeasible
half (e.g. provenance scan) LOUD with the exact upstream
body reference.

### 4.2 G2 — zero new routes; wiring beside W1

Agent create/update: after W1 collect/resolve, collect
plain refs (`collectSecretRefs` parity: env-record +
top-level `secret_ref` entries {secretId, versionSelector?,
required?, label?, projectionClass?, projectionAllowlistKey?}
— V-lane pins exact scan), validate configPath + class-3
lease rules server-side (upstream assert strings verbatim;
STOP-amend if a rule needs absent substrate), sync via §3.2
op with the SAME ordering/atomicity posture as W1 (E24-2
amended applies to both syncs; failure surfaces pinned).
Unknown secretId handling per V-lane pin (upstream sync does
not resolve existence? — pin from body; FK may enforce).

## 5. Tests

- G1 route tests (extend `routes_skills_import.rs`): source
  under managed root ⇒ allowed; under a registered project
  workspace cwd ⇒ allowed; outside all roots ⇒ 403 verbatim
  + code; nonexistent ⇒ 422 availability (pre-gate lexical
  echo unchanged for missing path — pin interplay);
  symlink escape (link inside root → outside) ⇒ 403;
  cache-dir source ⇒ pinned exclusion surface; provenance
  overlap case if §12 keeps that half.
- G2 store tests (new `phase25_store.rs` or pinned sibling):
  sync insert/replace-all netting, defaults, Conflict
  rollback, company isolation.
- G2 route tests (extend declaration-writers tests): agent
  create with env secret_ref ⇒ binding rows at `env.<KEY>`;
  update netting; invalid configPath/class-3 ⇒ pinned error
  with zero agent write (pre-commit validation); sync-fail
  posture mirrors W1 tests.
- Enumeration: 1236 + new − 0 flipped assertions outside
  §12-authorized pins (none expected).

## 6. Deferred loud / owner gates

- Skills remote arms (SSRF owner decision) — unchanged.
- Connection-credential sync arm (E24-8 substrate).
- Shared-tx agent+sync atomicity substrate (E24-2).
- Blockers A–D; D1; D6; OAuth-AS; PG proof 0006–0048.

## 7. Inventory block (verbatim append to phase11-inventory §22)

### 22. Phase 25 addendum (2026-12-09-phase25-contract)

| Slice id | Routes | Phase-25 classification |
|---|---|---|
| skills-import-install — boundary gate (G1) | 0 new (inside import local arm) | PRESENT DIVERGENT-BOUNDED (assertLocalImportSourceAllowed parity: realpath + package-cache exclusion + approved roots = managed skills root + project workspace cwds + managed folders, 403/422 upstream strings+codes verbatim; provenance half per §12 bound; E24-9 MEDIUM discharged for shipped halves) |
| secrets-widening (remainder) — plain twin (G2) | 0 new (rides agent create/update) | PRESENT DIVERGENT-BOUNDED (collectSecretRefs parity + sync_secret_refs_for_target replace-all on 0026 company_secret_bindings, upstream defaults + configPath/class-3 validation verbatim; same E24-2 post-commit atomicity posture as W1; E24-1 discharged) |

## 8. Acceptance gates (normative, Phase 25)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1236 tests enumerated, 0
   failed**. Final = 1236 + new (§5) − 0 flips outside
   §12 pins. Known flakes isolated-green per HANDOFF.
2. Clippy `-D warnings` clean. 3. `cargo fmt --all --check`
   clean. 4. Zero dependency changes; audit 1 allowed
   chrono. 5. Both smokes PASS; scenarios 10/10 at 0.1.27.
6. Catalog unchanged 277/362 (INT recount).

### 8.1 Pins

Any through-0048 pin flip (0026-shape asserts) = BLOCKED →
§12 amendment first. None authorized pre-lane.

## 9. Coordinator defaults (stand unless §12 amends)

- E25-1: G1 gate order = board → arms → gate → reads;
  lexical missing-path echo preserved, realpath only inside
  gate.
- E25-2: provenance half ships only if Rust substrate
  carries accessSourceId-equivalent + visibility assert;
  else deferred loud in §12/§13 with body reference.
- E25-3: G2 no new migration (0026 columns must fit).
- E25-4: G2 validation pre-commit; sync posture = W1/E24-2.
- E25-5: catalog unchanged; INT recounts.

## 10. Research-lane obligations

V1 (gate): upstream gate body (opened §1 — re-verify),
`assertLocalImportOutsideSkillPackageCache` body, Rust
project/workspace/managed-folder fields + list ops, Rust
managed-skills-root resolution, restricted-skill substrate
(accessSourceId equivalent?). V2 (twin): `collectSecretRefs`
body, sync body rest (lock/delete/insert/error surfaces),
`assertSecretBindingConfigPath` +
`assertClass3StaticLeaseAllowed` bodies, 0026 columns vs ref
fields. Contradiction with §1 = BLOCKED → amendment.

## 11. Amendment protocol (binding until close-out)

As Phase-24 §11. BLOCKED triggers: G1 roots substrate absent
beyond amendment-bounded subset; G2 needs migration beyond
0026 fit; class-3 rule needs absent substrate with no loud
deferral shape; any unlisted pin flip.

## 12. Coordinator amendment (recorded pre-lane, 0.1.27)

Architect amendment (2026-12-09, V1+V2 diff; where §§1/3.1/4/5
conflict with this block, this block governs):

- E25-1 AMENDED (G1 missing path): gate order board →
  classify → gate → reads stands (upstream
  `company-skills.ts:6636-6639`, opened), but the Phase-24
  lexical echo is NOT preserved on the import path: realpath
  miss in gate step 1 ⇒ 422 availability verbatim (E25-7).
  Upstream has no lexical echo — its gate pre-empts its
  reader (`:3040-3045`, opened). `read_local_candidates`
  lexical code (`routes_skills.rs:2424-2428`, opened) stays
  untouched below the gate. Authorized flip (§8.1-listed
  here): the missing-path assertion in
  `missing_path_and_no_skill_md_are_verbatim_422`
  (`routes_skills_import.rs:276-291`, opened) flips to the
  availability body; its no-SKILL.md half is unchanged. No
  other existing assertion flips.
- E25-2 APPLIED (provenance DEFERRED LOUD): ships =
  realpath availability + `__packages__` cache exclusion +
  approved roots. Deferred = provenance half
  (`company-skills.ts:3068-3086`, opened): no
  `access_source_id` column exists (0048 adds only
  `source_*`, `migrations/0048:5-7`, opened; grep
  `access_source|accessSourceId` over `paperclip-db` hits
  only unrelated `case_access_sources`, `0025:86-96`), no
  `company_skill_sources`/`project_skill_sources` tables
  (upstream `skill-access.ts:5,38-39`, opened), no
  visibility assert equivalent (`skill-access.ts:43-53`,
  opened). Projection confirms no accessSourceId is emitted
  (`company_skill_from`, `db lib.rs:22828-22854`, opened).
  Do NOT ship a partial scan (e.g. all `local_path` skills
  protected — semantics upstream does not have). Carry the
  deferral with refs `:3068-3086` + `skill-access.ts:43-53`
  into §13.
- E25-6 NEW (G1 roots; §3.1 escape exercised — ONE read
  op): cwd is a column (`0001:139-156`, opened) projected
  by NO op (`project_from` `db lib.rs:956-968` +
  `list_projects` `:2989-2996`, opened; domain `Project`
  has no workspaces/codebase field, `domain lib.rs:584-599`,
  opened); `managedFolder` is stored nowhere (derived
  upstream, `projects.ts:291-318`, opened). L-DB adds
  exactly `list_project_workspace_roots(company_id: Uuid)
  -> StoreResult<Vec<ProjectWorkspaceRootRow>>`, row =
  {project_id, cwd: Option<String>, repo_url:
  Option<String>}, SQL over `project_workspaces WHERE
  company_id = ? ORDER BY project_id, is_primary DESC,
  created_at ASC, id ASC` (mirrors `projects.ts:356-360`,
  opened). Route derives: cwds = every non-blank row cwd;
  per project first row = primary (`pickPrimaryWorkspace`
  `:320-328`, opened) ⇒ repoName
  (`deriveRepoNameFromRepoUrl` `:278-289`, opened;
  URL-parse failure ⇒ null) ⇒ managedFolder =
  `<instanceRoot>/projects/<san company>/<san project>/
  <san repoName|"_default">` (`server home-paths.ts:77-94`
  + sanitize `:58-65` over `[^a-zA-Z0-9._-]+` `:3`, opened),
  enumerated for EVERY project from `list_projects`
  (incl. zero-workspace ⇒ `_default`). Managed skills
  root is NEW derivation, no existing helper:
  `<paperclip_home>/instances/<instance_id>/skills/
  <company_id>` from Config (`config.rs:80-82,100-101,
  190-193`, opened; Rust home default is the server's own,
  doc `:80-81`) mirroring `shared/home-paths.ts:30-35` +
  `company-skills.ts:2478-2480` (opened). §1's
  "skills-files substrate" pin is superseded: no such
  resolution exists (Phase-12 substrate is DB-only). No
  `pool()` SQL in the route; SQL stays in L-DB.
- E25-7 NEW (G1 gate pins, L-SRV): inside LOCAL arm after
  `classify_import_source` (Remote ⇒ existing 422 deferred
  unchanged, `routes_skills.rs:2504-2507`, opened), BEFORE
  `read_local_candidates` (`:2513`, opened):
  1. `canonicalize(absolute_lexical(resolved))`
     (`:2358-2388`, opened) failure ⇒ 422 availability
     (E25-1).
  2. Cache exclusion ported verbatim from
     `skill-local-import-boundary.ts:5-22` (opened whole):
     no-op if managed root fails realpath (`:12-13`); deny
     if either direction contains vs
     `<managed>/__packages__` (lexical + canonical roots,
     `:14-18`) — ancestor imports denied too.
  3. Roots (E25-6 + managed root) each canonicalized,
     failures dropped (`company-skills.ts:3056-3058`,
     opened); allowed iff equal-or-under (`:3059-3061`,
     opened; Rust pin: component-wise `Path::starts_with`).
     Outside ⇒ 403 boundary (below).
  Error wire: bespoke gate `Response` (handler already
  returns `Response`, `:2487`, opened) matching upstream
  hoisting (`error-handler.ts:234-277`, opened); NO
  `ApiError` change (`error.rs:86-103`, opened, stays
  `{error}`-only elsewhere). Bodies EXACT: availability
  422 `{error: "Local skill source is not available",
  code: "skill_source_validation_failed", details: {code:
  "skill_source_validation_failed"}}`; cache 422 `{error:
  "Skill package caches cannot be imported as local
  sources. Fork the installed skill to retain its access
  restrictions.", code: "skill_package_cache_import_denied",
  details: {code: same}}`; boundary 403 `{error: "Local
  skill source is outside approved company workspace
  roots", code: "skill_workspace_boundary_denied",
  remediation: "Import from a configured Paperclip
  workspace or the company managed-skill directory.",
  details: {code: same, remediation: same}}` (statuses
  `errors.ts:20-22,40-42`, opened). Tests MUST inject
  `PAPERCLIP_HOME` via Config getter (today `|_| None`,
  `routes_skills.rs:2584`, opened) and CREATE root dirs —
  nonexistent roots are dropped/no-op'd upstream, so
  managed-root/cache tests without created dirs prove
  nothing.
- E25-3 STANDS (G2 columns): every ref field fits 0026
  (`0026:7-22`, opened: FK `secret_id`, UNIQUE(company,
  target, config_path) `:21`, version_selector/required/
  label + projection pair, defaults latest/1/unclassified);
  read side live (`secret_binding_from`, `db lib.rs:
  13844-13860`, opened). NO migration. `0026:3-5`
  "enforcement deferred loud" is superseded for the agent
  path by E25-9.
- E25-8 NEW (G2 op signature; §3.2 corrected — NO
  `path_prefix` param: upstream derives delete prefixes
  from refs, `secrets.ts:5057`, opened): L-DB adds
  `sync_secret_refs_for_target(&self, company_id: Uuid,
  target_type: &str, target_id: &str, refs: &[SecretRef],
  replace_all: bool) -> StoreResult<Value>` with
  `SecretRef { secret_id: Uuid, config_path: String,
  version_selector: Option<String>, required: Option<bool>,
  label: Option<String>, projection_class: Option<String>,
  projection_allowlist_key: Option<String> }` (mirrors
  declarations ref `db lib.rs:6430-6438`, opened). Tx
  mirrors `sync_user_secret_declarations_for_target`
  (`:9364-9495`, opened): `BEGIN IMMEDIATE` SQLite /
  `pg_advisory_xact_lock("sync_secret_refs:{company}")`
  PG (`:9384-9393` precedent); IN-TX FIRST sorted-dedup
  secret asserts (`secrets.ts:1279-1283`, opened) —
  missing/deleted (`status='deleted'` OR `deleted_at`
  set; live-check precedent `db lib.rs:19887-19899`,
  opened; non-deleted inactive PASSES, upstream
  `:1271-1275`, opened) ⇒ `StoreError::NotFound("Secret
  not found")`; cross-company ⇒ InvalidData `"Secret must
  belong to same company"`; `scope != "company"` ⇒
  InvalidData `"Secret references require company-scoped
  secrets"` (InvalidData = backstop-only; route pre-check
  owns the wire, E25-9); `systemPurpose` 403
  OMITTED-vacuous (column NOT adopted, `0036:14-16`,
  opened). Then upstream 3-branch delete
  (`secrets.ts:5061-5097`, opened): replaceAll ⇒ all
  target rows; else per first-segment prefix `= prefix
  OR prefix.%` via substr equality NOT LIKE (`db lib.rs:
  9425-9440` precedent, opened); else (empty refs, no
  replaceAll) ⇒ delete ALL. Then insert normalized
  (`secrets.ts:5099-5112`, opened; version via String
  render `:5106`): defaults latest/true/null/unclassified/
  null (`:5036-5055`, opened); UNIQUE conflict ⇒ whole-tx
  rollback (`0026:21`; conflict-map precedent `db lib.rs:
  9474-9482`, opened). NO blank-configPath rejection
  (upstream has none; declarations-only check `:9374-9382`
  does NOT carry over). Returns normalized `Value::Array`
  (`secrets.ts:5114`, opened).
- E25-9 NEW (G2 collector + route validation/order; §4.2
  brace list corrected): collector =
  `collectSecretRefs` (`agent-secret-bindings.ts:44-92`,
  opened): site A `env` record ⇒ `env.<key>`, site B
  top-level (skip `env`) ⇒ `<key>` verbatim, one level,
  A-then-B order, parse failures silently skipped. Row =
  {secretId, configPath, versionSelector, projectionClass,
  projectionAllowlistKey} — NO required/label (hard-set
  `None` route→store; store defaults fire). Parse is
  COLLECTOR-CORRECT zod (`validators/secret.ts:67-73`,
  opened), NOT `parse_secret_ref_binding` reuse (trims
  secretId `:70`, null-version⇒Latest `:76`,
  null-projectionClass⇒None `:88` — all diverge,
  `plugin_secrets.rs:65-111`, opened): secretId untrimmed
  GUID (`:69`); version absent⇒Latest, `"latest"`/positive
  int⇒value (integral float per `routes_core.rs:527-540`
  precedent, opened), null/other⇒SKIP; projectionClass
  absent⇒None, enum⇒Some, null/other⇒SKIP;
  allowlistKey absent/null⇒None else trimmed 1..=160 else
  SKIP (`:72`, opened); unknown keys ignored. Route
  validates BOTH create (beside `routes_core.rs:701-707`,
  opened) and patch (`:847-858`, opened) PRE-WRITE:
  (a) configPath assert (`secrets.ts:917-927` + prefix
  const `:108`, opened): only `access.*` checked;
  non-agent ⇒ 422 `"API-only secret access bindings must
  target an agent"`; credential-shaped alias ⇒ 422
  verbatim `SECRET_SHAPED_ACCESS_ALIAS_ERROR` (port all
  16 patterns `validators/secret.ts:31-48` + trim
  semantics `:50-54`, opened); alias must match
  `^[A-Za-z_][A-Za-z0-9_]*$` (`:15`, opened) else 422
  `` `Invalid agent secret access alias: {alias|(empty)}` ``.
  (b) class-3 assert (`secrets.ts:826-854`, opened):
  blank-after-trim allowlistKey ⇒ 422 `"Class-3 static
  lease bindings require an allowlist key"`; no exact
  (key, targetType, configPath) in the 6-entry allowlist
  (`constants.ts:958-1001`, opened; untrimmed key
  equality `:841-845`) ⇒ 422 `"Class-3 static lease
  binding is outside the approved allowlist"`. (c)
  secret existence via existing `get_secret` (`db lib.rs:
  8118-8127`, opened; row `company_id/scope/status/
  deleted_at` `:6107-6129`, opened): none/deleted ⇒ 404
  `"Secret not found"`; cross-company ⇒ 422 `"Secret must
  belong to same company"`; scope ⇒ 422 `"Secret
  references require company-scoped secrets"`. Wire =
  message-only `ApiError` (no code channel,
  `error.rs:86-103`, opened; details.code DROPPED
  divergent-bounded — contrast E25-7 bespoke G1 bodies);
  store asserts re-run defensively in-tx (E25-8). Sync
  order plain→user (`agent-secret-bindings.ts:154-166`,
  opened): create = S7 reject (`routes_core.rs:695`,
  opened) → W1 resolve + G2 collect/validate/resolve →
  create → PLAIN sync → user sync (either failure ⇒
  terminate agent, precedent `:729-734`, opened); patch =
  both resolves pre-write → update → plain → user
  (failure ⇒ agent row keeps new config, both sync txs
  rolled back per-sync, E24-2 precedent `:871-877`,
  opened). Collector-skip ≠ error: an invalid binding
  yields no ref and the agent is still written — tests
  pin this.
- E25-4/E25-5 STAND as clarified by E25-6/E25-8/E25-9.
- §11 assessment: NO BLOCKED trigger fires. G1 roots are
  bounded by E25-6 (one read op + derivations; §3.1
  escape) and provenance deferral is E25-2's
  pre-authorized loud shape (§2), not absence "beyond"
  the bound. G2 needs no migration (E25-3). Class-3 /
  configPath rules port as constants/data (E25-9); the
  sole absent substrate (`system_purpose`) degrades to
  omitted-vacuous loud (E25-8). The one pin flip
  (missing-path echo) is listed + authorized above;
  §8.1 otherwise stands (no 0026-shape flip). §5 pins
  superseded where they conflict: G1 missing ⇒
  availability bespoke body; managed/cache tests create
  dirs under injected home; G2 skip/zero-write cases
  per E25-9.

- E25-10 (coordinator, close-out): S7 non-GUID `secretId`
  exception RATIFIED. Gap-fix found the S7 credential-shape
  exemption accepted any `secret_ref`-typed object including
  a non-GUID `secretId` stashing a credential (security
  MEDIUM-1). Both exemptions now require GUID-shaped
  `secretId`; non-GUID rejects 422 pre-collect on
  create+patch. This narrows E25-9's collector-skip: GUID-
  shaped invalid bindings still skip silently; non-GUID
  secretIds never reach the collector. Mutation-proved.
- E25-11 (coordinator, close-out): correctness MEDIUM-2
  partial writes DISPOSITIONED under E24-2. Plain sync
  commits before user sync; a user-sync failure leaves
  plain rows on a terminated (create) or updated (patch)
  agent — mixed-generation bindings. Root fix needs the
  deferred shared-tx substrate; E24-2's amended posture
  (per-sync rollback, divergence recorded) is extended to
  the two-sync sequence. Carried loud, not papered over.

## 13. Close-out dispositions (coordinator, 0.1.27)

- **G1 PASS shipped halves; provenance ABSENT-FEASIBLE.**
  Gate = realpath availability 422 + `__packages__` cache
  exclusion 422 (ancestor denied) + approved roots
  (managed skills root, workspace cwds, per-project managed
  folders incl. zero-workspace `_default`) 403 verbatim,
  bespoke bodies, component-wise containment. One read op
  (`list_project_workspace_roots`, E25-6) — landed by
  gap-fix after INT's compile RED (DB lane had not landed
  it); mutation-proved ordering. E24-9 MEDIUM discharged
  for shipped halves. Provenance half DEFERRED LOUD
  (E25-2): no `access_source_id` substrate; recorded in-code
  with upstream refs; not partially scanned.
- **G2 PASS.** `sync_secret_refs_for_target` on 0026 (no
  migration, E25-3): in-tx secret asserts first, 3-branch
  delete, upstream defaults, whole-tx rollback; systemPurpose
  403 omitted-vacuous (E25-8). Collector + pre-write
  validation (access-alias, credential-shaped alias, 6-entry
  class-3 allowlist, existence/scope) verbatim; details.code
  dropped on the G2 wire (E25-9 divergent-bounded); sync
  order plain→user; E24-1 discharged. E25-10 S7 GUID gate
  and E25-11 partial-write disposition above.
- **Reviews:** security 1 BLOCKER (missing read op —
  gap-fixed) + 1 MEDIUM (S7 bypass — gap-fixed, E25-10);
  correctness 1 BLOCKER (same op) + 1 MEDIUM (E25-11
  disposition). All fixable findings fixed at root with
  regression tests; LOWs carried below.
- **Carried LOWs loud:** dot-segment repo-name derivation
  vs WHATWG; TOCTOU gate-canonicalize→lexical re-read
  (upstream-parity shape); blank class-3 key collector-skip
  (upstream-identical); cross-company existence oracle
  (byte-parity); bearer-pattern single-whitespace edge;
  root `/` cwd allows-all (E25-7 pin-accepted); collector
  numeric edges (>2^53, char-vs-UTF16 length) and
  existence-error precedence. Plus standing carries:
  provenance half, systemPurpose, shared-tx atomicity,
  PG branches of both new ops (owned-instance proof
  deferred), connection arm (E24-8).
