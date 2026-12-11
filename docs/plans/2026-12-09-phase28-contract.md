# Phase 28 contract — provenance consumers + sync compensation (0.1.30)

Smaller chunk per owner direction (2 slices). P2 wires the
Phase-27 provenance consumers that need no new substrate:
fork inheritance, public_link sharing guards, import
metadata carry. T1 narrows the E24-2/E25-11 partial-write
window by compensation (cleanup/restore on second-sync
failure) without the deferred shared-tx refactor.

Base: `checkpoint/0.1.29` (1298 tests enumerated, catalog 279
distinct paths / 364 ops — HANDOFF.md:3-9, opened). Migrations
through 0050. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- Fork: upstream inherits + retains provenance on editable
  copies (`company-skills.ts:4720-4725`, opened: re-reads
  current accessSourceId in-tx, CAS-ish compare, `values.
  accessSourceId = retainProjectSkillAccess(...)`).
  Rust `fork_skill_db_only` INSERT omits the column
  (Phase-27 correctness LOW-3, `lib.rs:21618` region).
  `retainProjectSkillAccess` (`skill-access.ts:78`): V-lane
  opens body (source re-scope/retain semantics).
- Public-link guards upstream: `company-skills.ts:4202`
  (create?), `:4624` (update), `:4679` (fork) — `source.
  accessSourceId && sharingScope === "public_link"` ⇒
  forbidden `Project skills cannot be published through a
  public link.` V-lane opens each site + Rust route
  equivalents (skills create/PATCH/fork in
  `routes_skills.rs`).
- Import carry upstream: `company-skills.ts:6514` —
  `accessSourceId: metadata.accessSourceId (string) ??
  existing?.accessSourceId ?? null` on the materialize/
  persist path. Rust import upsert = Phase-24
  `import_legacy_company_skill` + Phase-27 projection.
- Producers proper (`skill-sources.ts:171` scope=projects
  stamp) stay deferred with the skill-sources family.
- T1 sites: create path plain→user sync then terminate on
  failure (`routes_core.rs:1234` region, Phase-25);
  patch path (`:1400` region). Compensation primitives:
  both sync ops accept empty refs + replace_all ⇒
  delete-all-target (declarations doc `lib.rs:9336+`;
  plain op E25-8 3-branch); prior-row reads via
  `list_agent_secret_bindings` + declarations list op
  (V-lane pins exact names). Upstream atomicity shape:
  V-lane opens `syncAgentAdapterEnvBindings` callers
  (agent-credentials.ts) — upstream persists agent and
  syncs sequentially too? Pin parity claim either way.

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| P2 | L-DB (fork insert column) then L-SRV | Fork inherit access_source_id (+retain bound); public_link guards on create/update/fork; import metadata.accessSourceId carry | skills-import-install — provenance consumers | GO per §5.1 pins |
| T1 | L-SRV | Compensation: create sync-fail ⇒ purge both binding sets for terminated agent; patch second-sync-fail ⇒ restore prior plain+user bindings snapshot | secrets-widening (remainder) — atomicity narrowing (E24-2/E25-11) | GO per §5.2 pins; shared-tx stays deferred loud |

## 3. Store ops

### 3.1 P2 — fork op widening only

`fork_skill_db_only` INSERT gains access_source_id copied
from the source row (retain semantics per §12 pin from
`skill-access.ts:78`). No new ops/migrations. If retain
needs a source-table read, ONE bounded read op by §12
amendment pre-lane.

### 3.2 T1 — zero new ops expected

Compensation reuses both sync ops (empty-refs delete-all)
+ existing list ops for patch snapshot. V-lane confirms.

## 4. Routes

### 4.1 P2 — guards on existing routes, zero new routes

- Skill create/update with `sharingScope: "public_link"`
  while the skill (update) / fork-source (fork) carries
  access_source_id ⇒ 403 verbatim `Project skills cannot
  be published through a public link.` (status per upstream
  `forbidden` = 403 — V-lane confirms each site's surface).
  Create site `:4202` context pinned by V-lane (which Rust
  route, if any, corresponds — create has no prior skill,
  so guard may apply only when source-linked create; ship
  only real correspondences, record the rest loud).
- Import: metadata.accessSourceId (string) on the local
  import path stamps the column via the upsert op (widen
  op signature if needed — L-DB amendment-free if Phase-24
  op shape admits; else §12).
- Fork route: inherited value flows through existing
  fork response projection (Phase-27 widened).

### 4.2 T1 — ordering preserved; failure paths gain compensation

- Create: plain sync OK → user sync FAIL → terminate agent
  (existing) → purge plain bindings (empty sync) → fail
  request. Terminate-then-purge order pinned; purge failure
  logged-and-loud? (pin: purge error surfaces as 500 chain?
  V-lane/architect pins; never silently swallow).
- Patch: snapshot prior plain+user bindings BEFORE update;
  plain OK → user FAIL ⇒ restore BOTH snapshots (re-sync
  prior sets), fail request, agent row keeps new config
  (E24-2 posture unchanged). Restore failure ⇒ loud 500
  surface pin.
- Compensation is best-effort convergence, NOT atomicity:
  recorded divergence vs shared-tx stays loud in §13.

## 5. Tests

- P2 route tests: fork of restricted skill inherits
  accessSourceId (store read-back + response); public_link
  PATCH on restricted skill ⇒ 403 verbatim; on unrestricted
  ⇒ proceeds; fork with public_link target on restricted
  source ⇒ 403; import with metadata.accessSourceId stamps
  column (seeded via frontmatter metadata fixture).
- P2 store test: fork insert column round-trip.
- T1 route tests: fault-inject second-sync failure on
  create (harness pattern from Phase-25 tests if present;
  else seed state making user sync fail deterministically —
  e.g. declaration configPath conflict) ⇒ terminated agent
  has ZERO plain+user bindings; patch variant ⇒ prior
  bindings byte-identical after failure, agent config new.
- Enumeration: 1298 + new − 0 flips outside §12 pins.

## 6. Deferred loud / owner gates

- Shared-tx substrate; skill-sources family + producers;
  decideReads visibility. Standing: connection arm
  (E24-8), Blockers A–D, D1, D6, OAuth-AS, PG proof
  0006–0050, skills remote arms (SSRF), chat remainder.

## 7. Inventory block (verbatim append to phase11-inventory §25)

### 25. Phase 28 addendum (2026-12-09-phase28-contract)

| Slice id | Routes | Phase-28 classification |
|---|---|---|
| skills-import-install — provenance consumers (P2) | 0 new | PRESENT DIVERGENT-BOUNDED (fork inherits access_source_id w/ retain; public_link sharing guards 403 verbatim on corresponded routes; import metadata.accessSourceId carry stamps column; producers + decideReads ABSENT-FEASIBLE deferred loud unchanged (E27-2/E27-3)) |
| secrets-widening (remainder) — compensation (T1) | 0 new | PRESENT DIVERGENT-BOUNDED (create sync-fail purges both binding sets post-terminate; patch second-sync-fail restores prior plain+user snapshots; convergence not atomicity — shared-tx ABSENT-FEASIBLE deferred loud, E24-2/E25-11 narrowed not discharged) |

## 8. Acceptance gates (normative, Phase 28)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1298 tests enumerated, 0
   failed**. Final = 1298 + new (§5) − 0 flips outside §12.
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes; audit 1 allowed chrono.
5. Both smokes PASS; scenarios 10/10 at 0.1.30.
6. Catalog unchanged 279/364 (INT recount).

### 8.1 Pins

Any flip = BLOCKED → §12 amendment first.

## 9. Coordinator defaults (stand unless §12 amends)

- E28-1: compensation failures surface loud (never swallow);
  exact status pinned by architect.
- E28-2: retain semantics = copy source value unless
  `skill-access.ts:78` body proves a re-scope read is
  bounded (then §12 pins it).
- E28-3: public_link guard ships only on real Rust route
  correspondences; non-correspondences recorded loud.
- E28-4: no new ops beyond §3.1 escape.

## 10. Research-lane obligations

V1 (P2): open `retainProjectSkillAccess`, the three guard
sites' contexts, `:6514` persist path, Rust fork/create/
PATCH route bodies + fork_skill_db_only. V2 (T1): upstream
agent-write+sync tx shape (agent-credentials.ts caller),
Rust create/patch failure paths exact sites, list-op names
for snapshots, fault-injection options in existing tests.
Contradiction = BLOCKED → amendment.

## 11. Amendment protocol (binding until close-out)

As Phase-27 §11.

## 12. Coordinator amendment (recorded pre-lane, 0.1.30)

Dated 2026-12-09, pre-lane architect amendment after the
V1 (P2) + V2 (T1) verification diffs, before any impl
lane. NOT blocked: no irreconcilable contradiction. One
§1/§3.2 premise is falsified (E28-9 below) and is
resolved by this pre-lane amendment per §11 (Phase-25/
27 precedent), including an explicit extension of the
E28-4 escape. Where a pin below supersedes §1/§3.2/§4.2/
§5 wording, this block governs. Net delta: 0 routes,
0 migrations, 0 dependencies, 1 new bounded read op;
enumeration stays 1298 + new − 0 flips outside §12.

- E28-5 retain (P2 fork; E28-2 default stands). The
  fork INSERT binds `access_source_id` VERBATIM from
  the source row read in the same tx (copy-through,
  NULL included). No retain clone: upstream
  `retainProjectSkillAccess` re-scope (new source row
  + snapshot `project_skill_sources` binds) needs
  source columns absent from migration 0050 plus
  write ops beyond the §3.1 escape, so the full form
  is deferred loud with the skill-sources producer
  family (§1/§6 unchanged). Divergence recorded:
  a live projects-scope fork shares the live id, so
  later attachments would grant access upstream
  forbids; inert today (producers deferred,
  `project_skill_sources` unread). Upstream 409
  fork-source CAS is NOT ported (Rust has a single
  in-tx read, no pre-tx snapshot; §5 does not test
  the race). DB lane: bind only, inside
  `fork_skill_db_only`; no signature/route change.
- E28-6 public_link guards (E28-3 applied; §1 site
  labels corrected: :4202 is `forkSkill`, :4679 is
  `createLocalSkill`'s fork-source branch). Ship
  exactly two, both 403 verbatim `Project skills
  cannot be published through a public link.` when
  raw `sharingScope === "public_link"` AND the
  relevant `accessSourceId` is non-null/non-empty
  (JS truthiness): (a) PATCH `update_skill_subset`
  ← upstream :4624, checked BEFORE
  `parse_sharing_scope_field` against the resolved
  skill row, else unreachable behind the standing
  422; (b) POST fork `fork_skill` ← upstream :4202,
  checked BEFORE the generic non-company 422
  against the bound source row. Record loud, ship
  nothing: (c) upstream :4679 ← Rust create has NO
  correspondence (no `forkedFromSkillId` allowlist,
  creates land NULL); do not add the allowlist
  field in P2 — the guard rides with any future
  source-linked create. Unrestricted +
  `public_link` falls through to the standing 422
  on both shipped routes (upstream parity:
  `normalizeMutableSharingScope` 422s everyone);
  §5 "on unrestricted ⇒ proceeds" reads as proceeds
  PAST the 403 guard into that 422, never success
  (public_link substrate stays deferred). Fork's
  pre-existing copy-source-`sharing_scope` lineage
  is untouched.
- E28-7 import carry. `import_legacy_company_skill`
  is widened by one param
  `access_source_id: Option<&str>`: INSERT binds it;
  ON CONFLICT sets
  `access_source_id = COALESCE(excluded.access_source_id, company_skills.access_source_id)`
  (metadata string wins, else preserve existing,
  else NULL — upstream :6514 else-branch parity).
  Server side: `LocalSkillCandidate` gains the
  field via `fm_scalar(&frontmatter.metadata,
  "accessSourceId")`; missing/blank ⇒ `None`
  (micro-divergence recorded: upstream stamps `""`
  verbatim, Rust preserves). No existence
  validation of the claimed id (upstream parity;
  orphans fail closed downstream). `metadata_json`
  carriage unchanged; managed-content publish
  branch has no Rust analogue, untouched. Callers
  to update: the routes_skills import call site
  (passes the candidate value) and store tests
  (`phase24_store.rs` 7 calls, `phase27_store.rs:342`
  pass `None`).
- E28-8 compensation order + surfaces (E28-1
  resolved). Create (either sync-failure branch,
  plain or user): terminate FIRST, then purge plain
  bindings (`&[]`), then purge user declarations
  (`&[]`) — BOTH sets on BOTH branches (§2 stands;
  §4.2 plain-only wording superseded; first-branch
  purge is a no-op-safe delete-all). Every chain
  step is attempted even if an earlier compensation
  step fails; the swallowed terminate `let _ =` on
  this path is removed (terminate failure counts
  as compensation failure). Patch: snapshot BOTH
  prior sets after pre-write resolves and BEFORE
  `update_agent` commits, gated on `adapterConfig`
  present (plain: existing
  `list_agent_secret_bindings`; declarations:
  E28-9); snapshot failure aborts pre-write with
  the existing `?` posture (no update, no syncs).
  Restore triggers ONLY on second (user) sync
  failure: re-sync plain snapshot, then user
  snapshot (row→ref conversion), both replace-all;
  first-sync failure restores nothing (per-sync tx
  rollback already leaves both old). Agent row
  keeps the NEW config (E24-2 unchanged). Surfaces,
  both paths: compensation chain fully succeeds ⇒
  the ORIGINAL sync error returns unchanged
  (duplicate-configPath ⇒ 409 as today); any
  compensation step fails ⇒ explicit
  `ApiError::internal` 500 after the chain is
  attempted — never propagate the raw
  `StoreError::Conflict` (would mis-map to 409),
  never swallow. §5 "byte-identical" reads as
  tuple-identical ignoring store-generated
  id/created_at/updated_at (plain: secretId,
  configPath, versionSelector, required, label,
  projectionClass, projectionAllowlistKey;
  declarations: definitionId, configPath, envKey,
  versionSelector, required, allowMissingOverride,
  label). §5 fault recipe pinned per V2: duplicate
  configPath (`env.GREETING` + literal
  `"env.GREETING"` key) — create case must ALSO
  carry a plain ref so sync #1 commits observably;
  patch case must fail the SECOND sync (existing
  first-sync-fail test does not cover restore).
- E28-9 snapshot op (T1 DB prerequisite; §1/§3.2
  declarations-list premise FALSIFIED — no
  for-target declarations list op exists). One new
  bounded read op, the §3.1 escape shape extended
  to T1 by this amendment (E28-4 amended
  accordingly): `list_agent_user_secret_declarations(&self, company_id: Uuid, agent_id: Uuid) -> StoreResult<Vec<UserSecretDeclarationRow>>`
  — company-scoped, `target_type = 'agent'`,
  `target_id = agent_id`, `user_secret_declarations`,
  ordered config_path/created_at/id ASC, mirroring
  `list_agent_secret_bindings` (lib.rs:19311).
  Zero writes/migrations/routes. Config-derived
  snapshot alternative REJECTED (pre-write resolve
  can fail on dangling prior refs, blocking a
  remedial patch; misses direct-seeded rows).
  DB lane adds a store round-trip test (seed via
  sync op, list, assert tuples). Lane order: DB
  lands E28-9 + E28-7 widen + E28-5 bind before
  SRV-T1; SRV-P2 rides the same DB batch.
- E28-10 parity record (V2 outcome; §1 question
  answered). Upstream `syncAgentAdapterEnvBindings`
  is sequential but ATOMIC via caller transactions
  (create/patch/hire-approval all wrap row + both
  syncs in one tx; failure leaves no new agent /
  old config intact). Rust is post-commit
  sequential and divergent; E28-8 compensation
  narrows the E25-11 window to best-effort
  convergence and does NOT claim atomicity —
  §4.2 last bullet + §6 shared-tx deferral stand
  loud.

## 13. Close-out dispositions (coordinator, 0.1.30)

- **P2 PASS as pinned (E28-5/E28-6/E28-7).** Fork inherits
  access_source_id verbatim (retain clone + 409 CAS NOT
  ported, deferred with producers); exactly two public_link
  403 guards shipped (PATCH, fork) — create-side guard has
  no Rust correspondence, recorded loud; unrestricted
  public_link still 422s per upstream parity; import
  metadata carry stamps via COALESCE upsert widening.
- **T1 PASS via gap-fix (E28-8/E28-9/E28-10).** T1 lane
  BLOCKED correctly (E28-9 op missing when it ran — lane
  ordering: DB and T1 started in parallel); DB landed the
  op; reviews caught the absence (correctness BLOCKER +
  security MEDIUM); gap-fix implemented compensation with
  both regression tests mutation-proved. Create: terminate
  → purge plain → purge user, both branches; patch:
  dual snapshot pre-write, restore-both only on second-sync
  failure; chain success ⇒ original error, any step
  failure ⇒ loud 500. Upstream is atomic via caller tx
  (E28-10) — Rust compensation is best-effort convergence,
  shared-tx stays deferred loud; hire-approval path out of
  scope (still swallowed terminate, recorded).
- **Carried LOWs loud:** fork guard tests requested scope
  only (effective-scope guard rides public_link substrate);
  verbatim inherit (E28-5 accepted); unvalidated claimed
  accessSourceId on import (upstream parity, fail-closed);
  store subset op unguarded (sole caller guarded);
  guard-vs-validation precedence on doubly-invalid input;
  non-string sharingScope laxity (pre-existing); `''`
  retain micro-divergence. Evidence gap recorded:
  compensation-failure⇒500 has no runtime test (no
  in-request fault seam; inspection coverage only).
  Standing: shared-tx, producers/decideReads, connection
  arm, Blockers A–D, D1, D6, OAuth-AS, PG proof.
