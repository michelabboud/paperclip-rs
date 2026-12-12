# Phase 32 contract — connection substrate/apply + skill-source sync worker op (0.1.34)

Smaller chunk per owner direction (2 slices, substrate-first
per house precedent). K1 lands the minimal `tool_connections`
substrate + the credential-bindings apply op (E24-8 arm
core). S3 lands the sync-worker store op that turns pending
adopt bindings into sources + access_source_id stamps
(E31-5 remainder core); trigger/worker loop deferred loud.

Base: `checkpoint/0.1.33` (1329 tests enumerated, catalog 283
distinct paths / 368 ops — HANDOFF.md:3-9, opened). Migrations
through 0051. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- Connection apply upstream (`connection-credential-
  bindings.ts:80-110` region, opened): user-secret refs →
  declarations via definitionKey resolution (skip
  unresolvable), dedup by `definitionKey:configPath`,
  `syncUserSecretDeclarationsForTarget` replaceAll in
  caller tx; company bindings (scope != user) inserted
  into company_secret_bindings for target
  {tool_connection, connection.id}. Caller(s) + connection
  row shape: V-lane pins from service head + schema.
- Rust: NO connections table (migrations grep opened);
  both sync ops accept arbitrary target_type TEXT
  (Phase-25/21 ops) — apply op composes them in one tx.
- Adopt queue (Phase 31): `project_skill_sources` rows
  with source_id NULL = pending (enqueue upsert,
  capacity, detach semantics E31-5). Stamp semantics
  upstream `skill-sources.ts:171` (scope=projects ⇒
  accessSourceId = source.id) + source creation in
  `sources.create` path of the sync service — V-lane pins
  the create+sweep bodies (`skill-source-sync.ts`).

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| K1 | L-DB then L-SRV-if-caller (sequential) | Migration 0052 minimal tool_connections + `apply_connection_credential_bindings` composed op (decls+company bindings, one tx); route wiring only if a credential-set route exists | access Tier C — connections substrate core (E24-8) | GO per §5.1 pins; CRUD/routes deferred loud absent substrate |
| S3 | L-DB then L-SRV-if-trigger (sequential) | `process_pending_project_skill_source_bindings(company_id)` op: pending binds → create source (scope=projects) → bind source_id → stamp skills; trigger route/worker loop deferred loud | skills-import-install — sync worker core (E31-5 remainder) | GO per §5.2 pins |

## 3. Store ops

### 3.1 K1 — 0052 + one composed op

- `0052_tool_connections.sql`: minimal upstream-faithful
  columns V-lane pins (id, company_id, provider/name fields
  the apply path reads, credentials binding JSON if the
  apply input reads it from the row, timestamps). ADD only
  what apply + reads need; full CRUD columns deferred loud
  in migration header.
- `apply_connection_credential_bindings(company_id,
  connection_id, bindings)`: ONE tx — resolve user refs
  (definitionKey by id, skip unresolvable upstream parity)
  → declarations replaceAll for {tool_connection,id} →
  company bindings replaceAll (delete+insert mirroring
  sync bodies). Reuse `_on` helpers from Phase-29/30
  extractions; lock discipline per §12 pin.

### 3.2 S3 — one worker op

`process_pending_project_skill_source_bindings`:
serialized begin → select pending binds (source_id NULL,
company scope) ordered pinned → per binding: create
company_skill_source (scope projects, repo fields from
bind/workspace per V-lane pin) → set bind.source_id →
stamp access_source_id on skills matched by upstream
sweep rule (V-lane pins: by source locator/workspace
match) → commit. Idempotent re-run (no pending ⇒ no-op).
Local-only: bindings whose workspace repo is a local path;
remote bindings stay pending loud (pin marker/status).

## 4. Routes

### 4.1 K1 — zero new routes unless a credential-set caller exists in Rust

V-lane checks Rust routes for connection credential writes;
absent ⇒ store-only slice, recorded loud (mirrors Phase-27
substrate precedent). No fake routes.

### 4.2 S3 — zero new routes

Worker trigger (job loop/route) deferred loud; op is
invoke-ready for a future worker slice. decideReads
visibility unchanged (Phase-27 bound stands; stamps now
exist but visibility still fail-closed — recorded).

## 5. Tests

- K1 store tests (new `phase32_store.rs`): 0052 round-trip;
  apply syncs declarations (resolvable only) + company
  bindings atomically; failure ⇒ rollback both; company
  isolation; replace-all netting on re-apply.
- K1 route tests only if §12 admits a caller route.
- S3 store tests: pending bind → source created + bound +
  skills stamped; re-run no-op; company isolation; remote
  binding stays pending (pinned fixture shape).
- Enumeration: 1329 + new − 0052 ledger flips (4 files,
  authorized class named in §8.1).

## 6. Deferred loud / owner gates

- Connections CRUD/routes/runtime; sync worker loop +
  trigger; discover/branches/repositories network arms;
  decideReads. Standing: Blockers A–D, D1, D6, OAuth-AS,
  PG proof 0006–0052, skills remote arms, chat remainder.

## 7. Inventory block (verbatim append to phase11-inventory §29)

### 29. Phase 32 addendum (2026-12-09-phase32-contract)

| Slice id | Routes | Phase-32 classification |
|---|---|---|
| access Tier C — connections substrate core (K1) | 0 new (unless §12 admits a caller) | PRESENT DIVERGENT-BOUNDED (0052 minimal tool_connections + apply_connection_credential_bindings composed op: user-declaration resolution skip-unresolvable + company replace-all in one tx; connections CRUD/routes/runtime ABSENT-FEASIBLE deferred loud — no Rust caller substrate) |
| skills-import-install — sync worker core (S3) | 0 new | PRESENT DIVERGENT-BOUNDED (process_pending_project_skill_source_bindings: pending binds → projects-scope source create → bind → access_source_id stamp sweep, one tx, idempotent; remote bindings stay pending loud; worker loop/trigger + decideReads ABSENT-FEASIBLE deferred loud) |

## 8. Acceptance gates (normative, Phase 32)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1329 tests enumerated, 0
   failed**. Final = 1329 + new (§5) − 0052 ledger flips.
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes; audit 1 allowed chrono.
5. Both smokes PASS; scenarios 10/10 at 0.1.34.
6. Catalog unchanged 283/368 unless §12 admits a route
   (INT recount exact either way).

### 8.1 Pins

0052 ledger flips (51→52: phase13_store, phase19_store,
phase27_store, store) authorized by this contract; anything
else = BLOCKED → §12 amendment first.

## 9. Coordinator defaults (stand unless §12 amends)

- E32-1: K1 minimal columns — only what apply reads.
- E32-2: no routes invented for either slice.
- E32-3: S3 local bindings only; remote stays pending loud.
- E32-4: decideReads unchanged this phase.

## 10. Research-lane obligations

V1 (K1): upstream schema for tool_connections (exact
columns apply reads), apply fn full body + callers, Rust
route check for credential writes. V2 (S3): sync service
create+sweep bodies (skill-source-sync.ts), pending-bind
selection semantics, stamp match rule, failure/retry
semantics. Contradiction = BLOCKED → amendment.

## 11. Amendment protocol (binding until close-out)

As Phase-31 §11.

## 12. Coordinator amendment (recorded pre-lane, 0.1.34)

Amended 2026-12-09 (architect lane) from V1/V2 diffs
against opened upstream + Rust bodies. §9 defaults stand
except E32-1 and E32-3, superseded below. E32-2 stands
with the SRV verdicts in E32-5/E32-8; E32-4 stands.

### E32-1 SUPERSEDED — K1 0052 exact DDL (V1 pin C1)

Upstream apply reads ONLY `id`, `companyId`,
`credentialRefs`, `credentialSecretRefs` from the
`toolConnections` row (`connection-credential-
bindings.ts:6-112`, opened; fn name is
`syncConnectionCredentialBindings`, NOT §1/§3.1's
`applyConnectionCredentialBindings`). `0052_tool_
connections.sql` is exactly:

```sql
CREATE TABLE tool_connections (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  credential_refs TEXT NOT NULL DEFAULT '[]',
  credential_secret_refs TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id)
);
CREATE INDEX tool_connections_company_idx
  ON tool_connections (company_id);
```

House TEXT style; PG mirror sealed deferred (standing
§6, PG proof 0006–0052). DEFERRED LOUD in the migration
header: every other upstream column (`application_id`
FK impossible — no `tool_applications` table in Rust —
`name`/`uid`/`transport`/`authKind`/`config`/health…).
No `tool_connections`/`connection_grants`/
`tool_applications` substrate exists in Rust today
(migrations + routes grep, V1); `application_id` MUST
NOT be added without its parent table.

### E32-1a — K1 apply-op signature + resolution (V1 C2/C3)

`apply_connection_credential_bindings(company_id:
Uuid, connection_id: Uuid, grant_refs: &[SecretRef]
= [])` on the store (open `connection_id` param name
acceptable if house style prefers). It reads BOTH
JSON columns in-tx from the 0052 row (company-scoped
SELECT; unknown or cross-company id ⇒ `NotFound`).
§3.1's `bindings` param is REPLACED by this row-read
+ `grant_refs` (upstream `grantSecretRefs` param;
active-grant arm DEFERRED LOUD — no `connection_
grants` substrate; `grant_refs` is the only grant
source, default `[]`).

Input normalization (upstream `:30-55`, opened):
(a) `credential_refs` entries `{name, secretId}` →
`{secretId, configPath:
connectionCredentialConfigPath(name), required:
true, label: null, projectionClass: 'unclassified',
projectionAllowlistKey: null}` where the helper
(`app-definitions.ts:260-264`) keeps `name` iff it
matches `^(credentials|headers|oauth|remote)\.`,
else prefixes `credentials.`. (b)
`credential_secret_refs` + `grant_refs` entries
(`SecretRef` shape; `versionSelector`/`keyScope`/
`expiresAt` dropped like upstream) → configPath as
stored, `required ?? true`, `label ?? null`,
`projectionClass ?? 'unclassified'`,
`projectionAllowlistKey ?? null`. (c) Malformed
JSON / entry missing `name` or `secretId` ⇒ error,
whole tx rolls back. (d) Dedup `secretId:
configPath`, LAST wins (upstream `:52-55`).

Resolution in-tx (upstream `:56-92`): company-
scoped maps ONLY — `company_secrets` by id
(`scope`, `user_secret_definition_id`; NO
deleted/status filter, upstream parity) and
`user_secret_definitions` by id (`key`; NO
deleted filter for the map build). Declarations:
ONLY `scope == 'user'` refs whose
`user_secret_definition_id` resolves in the map ⇒
`UserSecretDeclarationRef {definition_id, configPath,
envKey: configPath, versionSelector: 'latest',
required, label}`; dedup `definitionId:configPath`
(second dedup key `definitionKey:configPath`
upstream — same identity, Rust keys ids). User-
scope refs with missing/cross-company/null
definition ⇒ dropped entirely (upstream parity).
Deleted definitions are NOT pre-skipped: they
resolve in the map, enter the declaration list,
and `sync_user_secret_declarations_on` (lib.rs:
10193-10301, opened) raises `NotFound` ⇒ rollback
(upstream resolver-404 equivalent, bounded
divergence recorded).

Company arm (upstream `:99-111`): refs whose
secret is NOT user-scope (missing secret row
classifies company-side upstream). Rust pin:
MANUAL delete+insert in-tx (NOT
`sync_secret_refs_on`, whose not-deleted/
scope==company asserts at lib.rs:10387-10525 are
stricter than upstream), requiring the secret to
exist in the company-scoped map, else `NotFound`
⇒ rollback (bounded divergence: upstream attempts
the insert and fails on FK; same net tx outcome).
Insert `{companyId, secretId, 'tool_connection',
connectionId, configPath, required, label,
projectionClass, projectionAllowlistKey}`,
`version_selector` unset ⇒ column DEFAULT
`'latest'` (0026). Order in-tx: delete company
bindings for target → declarations replaceAll →
insert company bindings (upstream order `:13-21,
93-98, 101-111`). §1 "caller tx" corrected:
upstream callers are mostly transactional but NOT
universal (one non-tx caller, V1); Rust op is
always one tx regardless.

### E32-1b — K1 tx/lock pin (V1 C4)

ONE tx. Blank `configPath`/`envKey` validation
pre-tx (`InvalidData`, mirroring `_on` wrappers /
`create_agent_with_bindings` lib.rs:1240-1250).
SQLite `BEGIN IMMEDIATE`; PG
`pg_advisory_xact_lock('sync_secret_refs:{cid}')`
then `('sync_user_secret_declarations:{cid}')`
(`create_agent_with_bindings` order, lib.rs:
1260-1273, opened). Upstream apply itself takes
no lock (V1) — advisory locks are the Rust
house-serialization divergence, recorded. Any
error ⇒ rollback both arms; no partial state.

### E32-5 — K1 SRV verdict: STORE-ONLY, zero routes

§4.1 verdict STANDS. No Rust connection/
credential-set routes exist (allowlist constants
only, `routes_core.rs:700,707`); `sync_secret_
refs_for_target` has zero server callers in Rust
(V1). No L-SRV lane for K1. Upstream callers
(credential-store wrapper, tool-access, ai-
connections, slack-search-oauth) have no Rust
substrate this phase; CRUD/routes/runtime
DEFERRED LOUD (§6).

### E32-3 SUPERSEDED — S3 corrected reading (V2 C1)

§3.2/§5/§7 "local-only; remote stays pending" has
NO referent in either system (V2, opened bodies):
upstream `importBinding` (`skill-source-
sync.ts:195-254`) always scans a remote GitHub
repo; upstream "local" = `local_implicit` actor,
still GitHub API. Bindings exist only for GitHub
URLs (`projectSkillRepository` null otherwise;
Rust `project_skill_repository` lib.rs:7194-7213
+ `adopt_project_skill_source` lib.rs:13451-13456
accept only `https://github.com/...`). Corrected
pin: process ALL pending GitHub bindings with NO
network scan. The §5 stays-pending fixture keeps
its shape with words inverted (E32-4a).

### E32-4a — S3 selection + admit pin (V2 G1)

One tx (below). PRE-STEP admit (upstream
`admitDeferredSkillImports`,
`skill-source-import-queue.ts:22-49`, opened):
in-tx, activate up to the caps — rows with
`active=0 AND source_id IS NULL AND status=
'pending' AND last_error='Waiting for earlier
repository imports to finish.'` (same marker
Rust adopt writes, lib.rs:13438) AND
`workspace_id IS NOT NULL`, `ORDER BY created_at
ASC`, company cap 100 active source-less rows,
per-project cap 20 (full projects skipped) ⇒
`active=1, last_error=NULL, next_sync_at=now`.
Without this step Rust capacity-waiting bindings
(lib.rs:13607-13611) would never process.
POST-admit selection (upstream `sweep`
`skill-source-sync.ts:256-266`, opened), scoped
to `company_id`: `active=1 AND source_id IS NULL
AND (next_sync_at IS NULL OR next_sync_at <= now)
AND (lease_token IS NULL OR lease_expires_at IS
NULL OR lease_expires_at <= now)` — NULL
`next_sync_at` admitted (0051 nullable divergence
(a); upstream PG NOT NULL) — `ORDER BY
(next_sync_at IS NULL), next_sync_at ASC,
created_at ASC LIMIT 10`. Per row, re-check
`active=1 AND source_id IS NULL AND lease free`
in-tx (concurrent run no-ops that row).
Non-GitHub `repository_url` rows (raw-SQL seeds
only; `parse_github_skill_repository_url` fails)
are SKIPPED individually, row byte-identical —
this is the ONLY stays-pending behavior; NO
marker column exists or is invented (pending =
`source_id IS NULL` + predicates above; `status
∈ {pending,ready,error}` per 0051 CHECK). §7 S3
row phrase "remote bindings stay pending loud"
is superseded by this ruling (coordinator fixes
§7 wording at close-out).

### E32-4b — S3 create/reuse/link pins (V2 G3/G4)

Per selected GitHub binding, in-tx SELECT-then-
INSERT (no company partial uniques in Rust,
0051(b) — constraint-driven idempotency NOT
available): existing source by `(company_id,
repository_url = binding.repository_url verbatim,
tracking_ref = binding.tracking_ref, removed_at
IS NULL)` ⇒ reuse its id (no insert; stamp still
runs, E32-4c). Else INSERT `company_skill_
sources` with: `id`=new UUID, `company_id`,
`repository_url`←binding, `tracking_ref`←binding
verbatim ('HEAD' stays 'HEAD'),
`connection_id`←binding, `refresh_user_id/
refresh_agent_id/refresh_local_trusted/
refresh_grant_id`←binding, `access_scope=
'projects'`, `import_new_skills=1`,
`package_mode='repository'` (upstream
importBinding scan mode — explicit override of
the 0051 `'skills'` default), `full_name` =
`owner/repo` derived from the URL path,
`repository_id=NULL`, `last_scan_commit=NULL`,
`last_scan_tree_sha=NULL`, `repository_package=
NULL`, `excluded_folders='[]'`, `enabled=1`,
`automatic_updates=1`, `revision=0` (explicit;
divergence from upstream post-publish 1 recorded
— no scan/publish occurs), `failure_count=0`,
`last_error=NULL`, `last_attempt_at=now`,
`last_success_at=NULL`, `next_sync_at=now+5min`,
`automatic_budget_at=now`, `created_at=now`.
Budget reserve/settle DEFERRED LOUD (no budget
tables in Rust, 0051(c)). Then link:
`UPDATE project_skill_sources SET source_id=?,
status='ready', last_error=NULL, failure_count=0,
lease_token=NULL, lease_expires_at=NULL WHERE
id=? AND company_id=? AND active=1 AND
source_id IS NULL`; zero rows ⇒ rollback.
Worker SELECT projection must carry binding
fields beyond `ProjectSkillSourceRow` (lib.rs:
6980-6993 lacks `refresh_*`/`connection_id`/
`next_sync_at`/`failure_count`) — own projection.

### E32-4c — S3 stamp pin: bounded divergence (V2 C2)

There is NO upstream stamp sweep over existing
skills: the stamp (`skill-sources.ts:171`,
opened in `publish()` `:127-228`) fires only for
scan-selected, error-free candidates the scan
creates/updates, writing `sourceType:'github'`,
`sourceLocator`, and `metadata.skillSource*`
together; the existing-source reuse path stamps
nothing. Rust pin (new matcher, NO upstream
parity claimed): for the new/reused projects-
scope source, `UPDATE company_skills SET
access_source_id=?, updated_at=now WHERE
company_id=? AND source_type='github' AND
source_locator=?` with `?` = binding
`repository_url` verbatim (exact match; legacy
non-canonical-case rows unmatched — `LOWER()`
is the recorded alternative, NOT taken). Touch
nothing else; never stamp NULL/local-path
`source_locator` rows. §3.2 "matched by upstream
sweep rule" is superseded by this pin.

### E32-4d — S3 tx/lock + failure pin (V2 G2)

ONE serialized tx for the whole op (admit +
selection + all ≤10 bindings): SQLite
`BEGIN IMMEDIATE`; PG
`pg_advisory_xact_lock('process_pending_project_
skill_sources:{cid}')` (house name; upstream
queue lock not mirrored — Rust adopt takes no
queue lock today, existing divergence). FAILURE
PIN: whole-tx rollback on any conflict (link
zero-rows); NO per-binding error rows.
Upstream per-binding retry/backoff
(`skillSourceRetryAt`), 403-deactivation, and
lease-claim sequence DEFERRED LOUD with the
worker loop/trigger (§6). Re-run ⇒ no GitHub
pending rows ⇒ no-op (idempotent).

### E32-8 — S3 SRV verdict: STORE-ONLY, zero routes

§4.2 STANDS. `process_pending_project_skill_
source_bindings(company_id)` is invoke-ready
store op only; no route, no worker loop, no
trigger this phase. decideReads unchanged
(E32-4). No L-SRV lane for S3 either.

### V-diff outcomes (recorded)

K1 contradictions vs §1/§3.1 — fn name/signature
(row-read, not param), second dedup key, manual
company insert (not `_on` reuse), imprecise skip
rule, non-universal caller tx, missing grants
arm — ALL resolved above; none blocks substrate.
S3 falsified premises (§3.2 local-only; upstream
stamp sweep) resolved by E32-3/E32-4c corrected
pins within existing substrate; no §11 chain
trigger fires. LANE-READY: L-DB K1 (0052 +
apply op per E32-1/1a/1b) and L-DB S3 (worker op
per E32-4a–4d) are both unblocked; DB lane runs
ALONE FIRST (both slices), no SRV lane admitted
for either slice. §5 tests stand with the E32-3
fixture inversion (non-GitHub seed stays
byte-identical; GitHub bindings in same company
still process).

## 13. Close-out dispositions (coordinator, 0.1.34)

- **E32-9 RATIFIED (coordinator):** `phase31_store.rs`
  recorded as the FIFTH authorized 51→52 ledger file
  (correctness MEDIUM, process-only; flip necessary and
  verified, same class as Phase-31's fourth file).
- **K1 PASS store-only (E32-1/E32-1a/E32-1b/E32-5).** 0052
  minimal tool_connections (application_id MUST NOT —
  no parent) + apply op: in-tx row read, normalization
  (prefix helper, dedup last-wins), user-only declarations
  (missing definition dropped; deleted ⇒ rollback),
  manual company delete+insert, pinned order, both PG
  keys. Zero routes (no Rust caller substrate — verified).
- **S3 PASS store-only (E32-3/E32-4a–d/E32-8).** Corrected
  reading ratified: every adoptable binding is a GitHub
  URL; worker processes ALL pending GitHub bindings (no
  network scan), non-GitHub rows skipped. One tx: admit
  caps → selection (own projection, limit 10) → verbatim
  reuse-or-create (projects scope) → guarded link →
  exact-match stamp (Rust divergence, no upstream sweep —
  E32-4c). Zero routes; decideReads unchanged.
- **Reviews:** security LOW-only (no bleed found);
  correctness MEDIUM = the E32-9 process item above.
  Gap-fix zero edits (MEDIUM §12-bound deferred to this
  ratification; mutation evidence recorded).
- **Carried LOWs loud (5):** (1) stamp reuse can re-point
  skills via a reused non-projects source, flipping
  Phase-27 gate visibility fail-closed→visible —
  same-company only, unreachable via HTTP today (worker
  op has no caller); named REQUIRED guard for the
  worker-trigger slice (scope-guard reuse/stamp).
  (2) capacity-admit mutates waiting non-GitHub rows
  (cap-slot poisoning; raw-seed reachable only).
  (3) whole-tx poison pill: one malformed pending row
  stalls ≤10 bindings+admits (E32-4d pinned; per-binding
  isolation rides worker slice). (4) lease predicate
  3-disjunct pin (informational). (5) worker op has no
  actor — upstream authorizes skills.import/project:read;
  trigger slice MUST add it. Standing: connections
  CRUD/routes/runtime, worker loop/trigger, decideReads,
  Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0052.
