# Phase 33 contract — worker-trigger slice + connection READ routes (0.1.35)

Base: `checkpoint/0.1.34` (1344 tests enumerated, catalog 283
distinct paths / 368 ops — `docs/reviews/2026-12-09-phase32-review.md:4-7`,
opened). Migrations through 0052. Zero new dependencies
(standing rule). Phase 32 landed store-only: migration
`0052_tool_connections.sql` + `apply_connection_credential_bindings`
(K1) and `process_pending_project_skill_source_bindings(company_id)`
(S3) with zero routes (`docs/plans/2026-12-09-phase32-contract.md:465-505`
§13; review `:18-43`). Review §Next orders the slices:
"Phase 33 — worker-trigger slice first (stamp scope-guard +
actor authorization + per-binding isolation), then connection
CRUD/routes; smaller chunk per BACKLOG" (review `:91-94`).
This contract takes W (worker trigger) whole and C as the
connection READ subset only (list/get over 0052); connection
writes stay deferred loud (§6).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

Rust landed state:

- 0052 exact DDL: `tool_connections(id TEXT PK, company_id
  TEXT NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
  credential_refs TEXT NOT NULL DEFAULT '[]',
  credential_secret_refs TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
  UNIQUE(company_id,id))` + `tool_connections_company_idx`
  (`crates/paperclip-db/migrations/0052_tool_connections.sql:16-26`);
  every other upstream column deferred loud in the header
  (`:8-15`, `application_id` MUST NOT without parent).
- Apply op: `apply_connection_credential_bindings(&self,
  company_id: Uuid, connection_id: Uuid, grant_refs:
  &[SecretRef]) -> StoreResult<Value>`
  (`crates/paperclip-db/src/lib.rs:10716-10721`): in-tx
  company-scoped row read else `NotFound` (`:10744-10754`),
  normalization credential_refs→credential_secret_refs→
  grant_refs dedup `secretId:configPath` (`:10756-10833`),
  writes delete company bindings → declarations replaceAll
  → manual company insert → commit, returns normalized
  JSON array (`:10930-11005`). No server caller exists.
- Worker op (to harden): `process_pending_project_skill_source_bindings(
  &self, company_id: Uuid) -> StoreResult<usize>`
  (`lib.rs:14274-14277`), ONE tx admit+selection+≤10
  (`:14284-14531`): admit caps 100/20 (`:14300-14357`),
  selection projection without `project_id`/`workspace_id`
  (`:14363-14401`), per-binding re-check (`:14408-14422`),
  non-GitHub skip (`:14423-14437`), reuse SELECT id-only
  by verbatim (company,url,tracking_ref) (`:14442-14455`),
  create projects-scope (`:14460-14489`), guarded link
  zero-rows ⇒ whole-tx `Conflict` (`:14496-14513`),
  unconditional exact-match stamp (`:14517-14528`).
  Pins E32-4a..d (`phase32-contract.md:318-436`).
- Binding setup identity already stored per binding:
  `ProjectSkillSourceSetup { refresh_user_id,
  refresh_agent_id, refresh_local_trusted, connection_id,
  refresh_grant_id }` (`lib.rs:7160-7166`), stamped at
  adopt (`adopt_project_skill_source` `lib.rs:13912+`).
- Visibility consequence of a wrong stamp: Phase-27
  bound reads visible iff a same-company source with
  `access_scope == 'company'` matches the skill's
  `access_source_id`; projects/orphan/cross-company ids
  are invisible fail-closed (`crates/paperclip-server/src/routes_skills.rs:2806-2813`).
- Server seams: `AppState { store, .. }`
  (`crates/paperclip-server/src/lib.rs:62-70`), `app()` merge
  chain (`:136-175`, skill-sources merge `:172`), catalog
  `ROUTE_CATALOG` (`:644-647`..`:2008`) consumed by
  `openapi_json()` (`:2010-2035`); skill-sources rows are
  the template (`:1631-1650`).
- Actor gates: `require_board` Board Ok / Agent 403 /
  None 401 (`crates/paperclip-server/src/auth.rs:134-140`);
  `require_company` scoped-board mismatch 404, member/
  admin/unscoped-board-key Ok, agent own-company only
  else 404, None 401 (`auth.rs:148-181`). House
  composition `require_company_board` = require_company
  then require_board (`routes_skill_sources.rs:67-72`);
  template file routes/handlers `parse_company`→404
  (`:37-72`, `:202-214`).
- Ticker precedent: `spawn_ticker(store, interval)` =
  tokio interval loop calling `tick_once`, log-not-stop
  (`crates/paperclip-server/src/services/routines.rs:673-686`;
  `tick_once` `:512`), spawned in main with a 30s literal
  and aborted after serve (`crates/paperclip-server/src/main.rs:129-132`,
  `:149-157`). No interval config field exists (cadences
  are main.rs literals). Fan-out primitive:
  `list_companies()` (`lib.rs:1067-1072`); `Company.status`
  is `CompanyStatus::Active|Paused|Archived`
  (`crates/paperclip-domain/src/lib.rs:178-182`, `:496-501`).
- Skill-policy evaluation exists server-side:
  `SkillPolicyPrincipal::board(id)` (`services/skill_policy.rs:634-640`),
  `evaluate(policy, principal, action, resource)` with
  no-row policy allowing `no_policy_default`
  (`:764-777`); policy load `get_skill_policy(company_id)`
  (`lib.rs:24149`). Module doc records NO gate wiring
  into skill mutations yet (`skill_policy.rs:18-20`) —
  the worker callback is its first mutation gate.
- Store→API errors: `NotFound`→404, `Conflict`→409,
  other `StoreError`→500 (`crates/paperclip-server/src/error.rs:74-83`).

Upstream (read-only `/home/michel/projects/paperclip`):

- Trigger: no HTTP tick endpoint. `skillSourceSync.start(
  deliveryWork)` registers queue `skill-source-sync`
  retryMs 5000 (`server/src/services/skill-source-sync.ts:333-341`);
  coordinator fires an initial run at registration
  (`delivery-work-coordinator.ts:150`), reschedules at
  retryMs while pending (`:80-82`) else at the DB-deadline
  `nextRunAt` (`skill-source-sync.ts:347-369`), wakes on
  settled DB-work notifications (`delivery-work-coordinator.ts:119-139`).
  `tick()` coalesces overlaps (`skill-source-sync.ts:322-332`).
- Sweep: ALL active companies, admit per company, then
  ONE global pending batch `ORDER BY nextSyncAt LIMIT 10`
  (`skill-source-sync.ts:256-266`); per-binding
  `importBinding` lease-claims, re-authorizes as the
  STORED setup actor, scans, reuse-or-creates, links in
  tx, per-binding error+backoff (`:195-254`).
- Adopt gates: `project:read` pre-tx + in-tx (denial ⇒
  404) and `skills.import` policy via route authorize
  before enqueue (`skill-source-sync.ts:54-100`, esp.
  `:58`, `:61`, `:74`); enqueue notifies the queue in-tx
  (prior-lane evidence). Worker authorize =
  `skill_config:update` platform (tolerated-legacy
  reasons) + policy evaluate (`:138-143`), principal =
  stored setup (`:102-106`, `:125-126`); missing setup
  ⇒ forbidden (`:108`).
- Reuse/stamp: lookup by `(company, scan.repositoryUrl,
  trackingRef, removedAt IS NULL)` with NO scope
  predicate — company-scope sources are reused+linked
  (`:211-216`). Stamp exists only in `publish()`:
  `accessSourceId = source.accessScope==='projects' ?
  source.id : current?.accessSourceId ?? null`
  (`server/src/services/skill-sources.ts:160-184`, value
  at `:171`); reuse stamps nothing. Visibility:
  `accessSourceId IS NULL OR IN visible ids`, visible =
  company-scope sources + projects-scope sources bound
  to readable projects (`server/src/services/skill-access.ts:35-47`).
  Rust's stamp sweep + verbatim-URL reuse are recorded
  divergences (E32-4b/E32-4c); Phase 33 narrows the
  stamp, it does not add scan/publish.
- Connection reads: single projection `toConnection`
  (`server/src/services/tool-access/connections/projection.ts:7-42`;
  type `ToolConnection` `packages/shared/src/types/tool-access.ts:169-209`),
  credential REFS returned, secret values never
  (refs `:89-108`; `hasSavedOAuthClientSecret` boolean
  only `:188-189`). List `GET /companies/:companyId/tools/connections`
  (`server/src/routes/tool-access.ts:2021-2046`): board
  `{connections, hiddenCount}`, non-board `{connections}`;
  draft-hiding + agent capability filter. Get
  `GET /tool-connections/:connectionId` (`:2073-2083`):
  bare connection object, missing/cross-company ⇒ 404
  `Tool connection not found`. Guard =
  `connections:read` management permission (platform
  `tools:manage_connections`) + personal self-service —
  no Rust substrate equivalent (see E33-11 divergence).

## 2. Slice map

| Slice | Lane | Change | Inventory slice id |
|---|---|---|---|
| W | L-DB (alone first), then L-SRV-W | Harden `process_pending_…`: stamp scope-guard (LOW-1), per-binding isolation (LOW-3), admit GitHub filter (LOW-2), actor callback (LOW-5); new budget param; server ticker service + main wiring | skills-import-install — sync worker core (E31-5 remainder), trigger arm |
| C | same L-DB, then L-SRV-C | Store read ops over 0052 (`list`/`get_by_id`/`count`); new `routes_tool_connections.rs` with list+get reads only; 2 catalog rows | access Tier C — connections read surface |

No migration (E33-13). Catalog 283/368 → 285/370 (E33-14).
W carries zero new routes (ticker is not HTTP; upstream
has no tick route either). C carries exactly 2 routes.

## 3. Pins (normative, Phase 33)

### E33-1 — W trigger mechanism: ticker service, no coordinator port

New `crates/paperclip-server/src/services/skill_source_worker.rs`
(registered in `services/mod.rs`) exposing:

- `pub async fn tick_once(store: &Store) -> Result<usize, SkillWorkerError>`
  (house error type mirroring `routines::RoutineError` style;
  returns total linked across companies this sweep);
- `pub fn spawn_ticker(store: Store, interval: Duration) -> JoinHandle<()>`
  mirroring `routines.rs:675-686` exactly (`interval.max(1ms)`,
  `tokio::time::interval` loop, log-and-continue, no stop
  branch inside the loop).

Wiring: `main.rs` spawns it beside the routines ticker
(`main.rs:129-132` pattern, Store-clone form bypassing
`AppState`) and aborts it after serve returns beside
`ticker.abort()` (`main.rs:156-157` pattern). No delivery-work
coordinator, no DB-work notification bus, no wake-on-adopt
substrate is ported (none exists in Rust): adopt enqueues a
pending binding and the next tick picks it up. Upstream
wake+deadline scheduling (`delivery-work-coordinator.ts:80-88,119-150`)
is a recorded divergence; worst-case pickup latency is one
interval (E33-2). Startup posture mirrors upstream initial
run: `tokio::time::interval` first tick fires immediately,
so a sweep runs at boot (upstream registration run,
`delivery-work-coordinator.ts:150`) — state this, do not
add a separate boot call.

### E33-2 — W cadence: fixed 5000 ms poll literal

`Duration::from_secs(5)` literal at the `main.rs` spawn
site (house rule: cadences are main literals, no config
field). 5 s mirrors upstream `retryMs: 5_000`
(`skill-source-sync.ts:337`, the pending/error retry arm)
and bounds both enqueue pickup and error-retry pickup.
Deadline-driven sleeping (upstream `nextRunAt` from
`MIN(next_sync_at/lease_expires_at)`, `skill-source-sync.ts:347-369`)
is DEFERRED LOUD: fixed polling trades idle SELECTs for
simplicity; revisit only with measured cost. Overlap
coalescing upstream (`tick()` single-flight,
`skill-source-sync.ts:322-332`) is structural here: one
ticker task awaits each `tick_once` sequentially, and
tokio interval coalesces missed ticks — overlapping
sweeps from this ticker are impossible by construction.
`SKILL_SOURCE_REFRESH_MS` (5 min) is NOT the cadence
(prior-lane negative check: no other reference).

### E33-3 — W global budget: 10 linked per sweep, company order

Upstream selects ≤10 pending GLOBALLY across active
companies ordered by `nextSyncAt` (`skill-source-sync.ts:257-264`).
Rust pin (bounded divergence, landed op preserved):
`ticker tick_once` iterates `list_companies()` filtered to
`status == CompanyStatus::Active` (upstream active-only,
`:257`), in `list_companies` order (`created_at, id`,
`lib.rs:1068`), calling the per-company op with
`budget = 10 - linked_so_far`, stopping when the budget
is exhausted (no further company calls that sweep).
Consequences, all recorded loud: (a) ordering is
company-creation order, NOT global `nextSyncAt` — a
busy early company can starve later ones until its queue
drains (bounded: ≤10/sweep drain, 5 s sweeps); (b) admit
interleaves per company (admit+process company N before
admitting N+1) vs upstream admit-all-then-select
(`:260`); if budget exhausts on company 1, company 2's
admit waits one sweep; (c) upstream post-import admit
(`:300`) stays unported (E32-4a pre-admit only stands).
A global-selection op rewrite is explicitly NOT this
phase (would obsolete the landed per-company op+tests).

### E33-4 — W signature: budget + authorize callback, return stands

```rust
pub async fn process_pending_project_skill_source_bindings(
    &self,
    company_id: Uuid,
    budget: usize,
    authorize: &mut (dyn FnMut(&WorkerBindingAuth) -> Result<(), String> + Send),
) -> StoreResult<usize>
```

Return = bindings LINKED this call (stamp-skipped links
count, E33-5 guard). Selection `LIMIT` becomes `budget`
(E32-4a query otherwise unchanged); `budget == 0` runs
the admit pre-step only and links 0 (ticker never passes
0 — it stops at exhaustion, E33-3 — but direct callers
may). `WorkerBindingAuth` (pub struct in paperclip-db,
built from the extended selection projection, E33-7):
`binding_id: Uuid, company_id: Uuid, project_id: Uuid,
workspace_id: Option<Uuid>, repository_url: String`
(post-parse, GitHub-validated), `tracking_ref: Option<String>,
connection_id: Option<String>, refresh_user_id: Option<String>,
refresh_agent_id: Option<String>, refresh_local_trusted: bool`.
No `refresh_grant_id` (reader-only upstream; no scan here).
Callback `Err(String)` = denial message written verbatim
to the binding row (E33-6). Callback is synchronous CPU
work only (policy pre-loaded by the server per sweep,
E33-6) — the store never awaits inside the callback.
Existing 8 worker tests update mechanically (budget 10 +
allow-all closure); the reuse test changes expectation
per E33-5. No other caller exists (zero server/CLI hits,
E32-8), so no wider churn.

### E33-5 — W stamp scope-guard (LOW-1, REQUIRED): exact predicate

Reuse SELECT returns `(id, access_scope)` (today id-only,
`lib.rs:14442-14455`). Stamp rule:

- created source: `access_scope='projects'` by
  construction ⇒ stamp runs (E32-4c query verbatim).
- reused source with `access_scope='projects'` ⇒ stamp runs.
- reused source with `access_scope='company'` ⇒ link
  still happens (upstream reuse+link parity,
  `skill-source-sync.ts:211-216,240-244`), stamp is
  SKIPPED: skills keep whatever `access_source_id` they
  already had (possibly NULL, possibly another projects
  source). Binding still counts as linked/returned.

Rationale pinned to upstream values: `publish()` writes
`source.id` only when scope is projects, else preserves
current (`skill-sources.ts:171`); a company-scope stamp
would make restricted skills board-visible under the
Phase-27 bound (`routes_skills.rs:2806-2813`) that were
fail-closed — exactly LOW-1 (contract §13 item 1,
`phase32-contract.md:490-495`; review `:56-60`).
Rejected alternatives: (a) exclude company sources from
reuse (deviates from upstream reuse+link; would create a
second same-(url,ref) source Rust's missing partial
unique cannot adjudicate); (b) drop stamp on ALL reuse
(upstream parity, but deletes the E32-4c linkage the
Rust visibility story relies on for projects reuse;
guard (a)-style scope predicate is the minimal fix).
The E32-4c stamp query text is unchanged; only its
execution condition narrows. `decideReads` itself is
unchanged this phase (E32-4 stands).

### E33-6 — W actor threading (LOW-5): callback rules + BLOCKED platform arm

The DB op invokes `authorize` per selected GitHub
binding INSIDE that binding's tx, after the still-pending
re-check and GitHub parse, before reuse/create/link/stamp
(mirrors upstream `importBinding` order: claim →
authorize → scan/reuse/create → link,
`skill-source-sync.ts:195-245`, minus claim/scan).
Server closure (built per company per sweep in
`tick_once`): loads the policy ONCE via
`store.get_skill_policy(company_id)` (no-row ⇒
`materialized:false` ⇒ evaluate allows,
`skill_policy.rs:775-777`; `lib.rs:24149`), then per
binding, in order:

1. `refresh_agent_id.is_some()` ⇒ deny
   `"Choose a GitHub connection to authorize this agent-created repository."`
   (upstream setup-context agent arm verbatim,
   `skill-source-sync.ts:120`). Agent-setup bindings
   are unreachable via HTTP today (adopt stamps board
   setup only, `lib.rs:7155-7166` doc) — deny-loud,
   revisit when the agent adopt path lands. Agent
   principal resolution (`resolveAgentPrincipal`,
   upstream `:125`) is NOT ported into the sync closure.
2. `refresh_user_id.is_none() && !refresh_local_trusted`
   ⇒ deny `"Choose a GitHub connection to enable automatic updates."`
   (upstream `:108` verbatim).
3. Policy: principal =
   `SkillPolicyPrincipal::board(refresh_user_id.clone().unwrap_or("board".to_owned()))`
   (upstream board principal `{type:'board', id:
   refreshUserId ?? 'board'}`, `:125-126`; local-trusted
   rows carry `local-board` from the adopt route stamp).
   Resource = `{"sourceType":"git","sourceLocator":<binding repository_url>}`
   (upstream `skills.import` resource shape, `:207`).
   `evaluate(...)` allowed ⇒ Ok; denied ⇒ Err
   `"Automatic skill updates are denied by company policy."`
   (upstream `:143` verbatim).

Denied ⇒ per-binding error row (E33-8 shape), sweep
continues. BLOCKED (named, not guessed): upstream
platform re-decides `project:read` for the stored setup
actor (`skill-source-sync.ts:202-205`) and
`skill_config:update` inside authorize (`:139-140`).
Rust has NO platform authorization `decide()` substrate
(no equivalent service exists in paperclip-server;
adopt-time board gate E31-8 is the standing Rust
proxy for project access). Missing fact that unblocks:
an authorization-decide substrate with `project:read` /
`skill_config:update` actions over stored setup actors.
Until then the worker gate = setup-shape checks (1)(2)
+ `skills.import` policy (3) ONLY — recorded divergence,
adopt board gate unchanged. Membership-liveness
re-checks (upstream `:109-119`) likewise deferred loud
(snapshot-at-adopt stands).

### E33-7 — W isolation (LOW-3): admit tx + per-binding txs

Whole-tx pin E32-4d is SUPERSEDED for the worker op
(LOW-3 REQUIRED fix, contract §13 item 3
`phase32-contract.md:498-500`; review `:62-64`). New
shape, three phases per call:

1. Admit tx (own tx): `BEGIN IMMEDIATE` / PG
   `pg_advisory_xact_lock('process_pending_project_skill_sources:{cid}')`
   (key unchanged), E32-4a admit loop verbatim PLUS the
   E33-9 GitHub filter; commit. Runs even when
   `budget == 0` (E33-4).
2. Selection read (no tx): E32-4a query on the pool with
   `LIMIT budget`; projection EXTENDED with `project_id`,
   `workspace_id` (needed by `WorkerBindingAuth`, E33-4;
   today absent at `lib.rs:14363-14401`). Selection
   failure propagates (sweep aborts, ticker logs).
3. Per binding (own tx each, ≤ budget txs): same
   lock/begin discipline; in-tx still-pending re-check
   (today `:14408-14422`, now authoritative — selection
   is a snapshot); GitHub parse (fail ⇒ rollback,
   continue, row byte-identical — E32-4a stands);
   `authorize` callback (deny ⇒ error row in THIS tx:
   `status='error', last_error=<msg verbatim>,
   failure_count=failure_count+1, next_sync_at=now+5min,
   lease_token=NULL, lease_expires_at=NULL` guarded by
   `id+company+active=1+source_id IS NULL`; commit;
   continue); reuse-or-create (E32-4b verbatim, reuse
   SELECT widened per E33-5); guarded link (E32-4b
   WHERE verbatim; zero rows ⇒ rollback binding tx,
   continue SILENTLY — concurrent link already landed,
   no error row, matches re-check no-op semantics;
   the E32-4d whole-tx `Conflict` return is deleted);
   stamp iff E33-5 predicate; commit; `processed+=1`.

Any other `StoreError` inside a binding tx ⇒ rollback
that tx, then best-effort error-row write in a FRESH tx
(`last_error='Skill import failed. Retry from Skills.'`
— upstream fallback verbatim, `skill-source-sync.ts:247`;
same UPDATE guard/shape as denial), continue. Sweep
returns `Ok(linked)`; only admit-tx or selection
failures propagate. Observability contract: per-binding
failure is durably visible on the binding row
(status/last_error/failure_count/next_sync_at — the
same surface project-repositories reads expose
upstream, `skill-source-sync.ts:46-49`); the op adds
no tracing (paperclip-db logging stays out of scope)
and the ticker logs sweep-level errors only. Retry
backoff is the constant `now+5min` (source-refresh
precedent `lib.rs:14283`); upstream exponential
`skillSourceRetryAt` (`skill-source-sync.ts:250`) and
403-deactivation (`:249`) and lease-claim sequence
(`:197-200`) stay DEFERRED LOUD (no claim in Rust —
error UPDATE has no token guard by construction).
One poison binding now stalls nothing: admits before
it commit, bindings after it still process, and its
error row parks it 5 min (E33-2 cadence interplay:
errored rows re-select only when due, E32-4a
`next_sync_at` predicate).

### E33-8 — W error-row shape (single definition)

Status/last_error/failure_count/next_sync_at/lease
fields exactly as E33-7 step 3. `status='error'` is in
the 0051 CHECK set `{pending,ready,error}` (E32-4a).
`failure_count` increments from the row (SQL
`failure_count = failure_count + 1`, never a
read-modify-write value). Success path still resets
`failure_count=0, last_error=NULL` via the E32-4b link.
Denied/failed bindings do NOT count toward the return
value; the ticker budget (E33-3) charges only LINKED
bindings (upstream `imported` counting,
`skill-source-sync.ts:265-266`).

### E33-9 — W admit GitHub filter (LOW-2, rides this lane)

Admit waiting-row SELECT gains `repository_url`; the
loop skips rows failing `parse_github_skill_repository_url`
(NULL included) WITHOUT activating or counting them
(row byte-identical, cap slots unconsumed). Justification
for including LOW-2 (contract §13 item 2, review
`:60-61`): with an unattended 5 s ticker the poison
recurs every sweep and can starve real admits — no
longer raw-seed-only in effect. Fix is local to the
admit loop already being restructured (E33-7 phase 1).
Selection-side skip (E32-4a) unchanged.

### E33-10 — C store reads over 0052 (DB lane, with W)

New pub row + ops in paperclip-db (house explicit-column
style, cf. `CompanySkillSourceDetailRow` `lib.rs:7039-7061`):

```rust
pub struct ToolConnectionRow {
    pub id: Uuid, pub company_id: Uuid,
    pub credential_refs: String, pub credential_secret_refs: String,
    pub created_at: String, pub updated_at: String,
}
list_tool_connections(company_id) -> StoreResult<Vec<ToolConnectionRow>>
  // WHERE company_id=? ORDER BY created_at ASC, id ASC
get_tool_connection_by_id(id) -> StoreResult<Option<ToolConnectionRow>>
  // WHERE id=? (company resolved by caller gate, E33-11)
count_tool_connections(company_id) -> StoreResult<i64>
```

No `tool_connections` read ops exist today (0052 is
write-by-apply-only). Timestamps stay TEXT verbatim
(0052 house style; route echoes them unchanged).
Order `created_at,id` is the Rust-defined pin
(`list_companies` precedent `lib.rs:1068`); upstream
list order was not opened (service body not traced) —
recorded assumption, revisit at CRUD slice.

### E33-11 — C routes + gates: board-only reads (bounded divergence)

New `crates/paperclip-server/src/routes_tool_connections.rs`
(`pub mod` + `.merge(...)` in `lib.rs` per `:39`/`:172`
pattern), exactly two routes:

- `GET /api/companies/{companyId}/tools/connections` —
  `parse_company` (malformed ⇒ 404 `company not found`,
  `routes_skill_sources.rs:61-65` verbatim) →
  `require_company_board` (`:67-72` composition:
  cross-company 404 first, same-company agent 403
  `board access required`, None 401) → store list+count
  → envelope E33-12.
- `GET /api/tool-connections/{connectionId}` —
  parse Uuid (malformed ⇒ 404 `Tool connection not found`,
  upstream message `:2079` verbatim; uid-form ids
  upstream accepts (`tool-access.ts:1059-1065` per
  prior lane) are a recorded divergence — UUID only,
  no uid column in 0052) → `get_tool_connection_by_id`
  (None ⇒ same 404) → `require_company_board(row.company_id)`
  → bare projection object (E33-12). Row-load-before-gate
  is unavoidable (company unknown until read; upstream
  guard binds the same way); existence oracle preserved
  (missing and cross-company both 404; only a
  same-company agent learns existence via 403, house
  composition semantics).

Gate divergence recorded loud: upstream allows agents
capability-filtered reads under `connections:read`
(platform `tools:manage_connections`) + personal
self-service (`tool-access.ts:2021-2035`; prior-lane
evidence). Rust has no connection-capability substrate,
no draft/ownership columns, and no platform permission
service — unfiltered agent reads would fail OPEN vs
upstream hiding. Pin: board-only reads (fail-closed,
house mutation posture E31-8) until capability substrate
lands. No route test may claim upstream agent parity.

### E33-12 — C projection + envelope (bounded over 0052)

Single route-layer projection `connection_json(&ToolConnectionRow)`
(mirrors `detail_json` precedent `routes_skill_sources.rs:151-200`),
keys EXACTLY: `id`, `companyId`, `credentialRefs`,
`credentialSecretRefs`, `createdAt`, `updatedAt`.
`credentialRefs`/`credentialSecretRefs` = parsed JSON
from the TEXT columns (upstream returns refs verbatim,
`projection.ts:29-30`; types
`packages/shared/src/types/tool-access.ts:89-108`);
malformed/non-array stored JSON ⇒ `[]` (lenient fallback
precedent `routes_skill_sources.rs:165-173`; fail-closed
direction: fewer refs shown, never invented; unreachable
via API — apply validates on write, raw seeds only in
tests). Every other upstream `ToolConnection` field
(`name`/`uid`/`applicationId`/`transport`/`status`/
`enabled`/`config`/`transportConfig`/`health*`/`installs`/
annotations incl. `hasSavedOAuthClientSecret`,
`projection.ts:7-42`) is ABSENT — 0052 has no such
columns (deferred loud `0052…sql:8-15` stands); no
null-stuffing, no fake defaults. Secret VALUES never
appear (refs only, upstream invariant holds trivially).
List envelope mirrors upstream shape
(`tool-access.ts:2036-2045`): board ⇒
`{"connections":[...],"hiddenCount":<count_total - connections.len()>}`
with `count_total` from `count_tool_connections` (the
upstream formula `:2044-2045`; value 0 today because
no hiding filter exists — computed, never hardcoded);
get ⇒ bare projection object (upstream `:2082`).
Installs/lastUsedAt enrichment (upstream service-side)
has no substrate — deferred with CRUD (§6).

### E33-13 — Migration: NONE (explicit)

No 0053. W needs no columns (error-row fields exist on
`project_skill_sources` since 0051; callback data rides
the extended SELECT). C reads exactly the 0052 columns
(E33-10/E33-12). Latest migration stays
`0052_tool_connections`; ZERO ledger-flip files are
authorized this phase (any 0052-ledger test failure is a
lane bug, not a flip candidate — contrast E32-9). New
connection columns (`name`/`uid`/`application_id`/
`transport`/`auth_kind`/`config`/`transport_config`/
health/ownership/…) arrive only WITH their parent
substrates (`tool_applications`, grants, installs) in
the CRUD slice (§6) — `application_id` MUST NOT be
added without its parent (E32-1 stands).

### E33-14 — Catalog: exactly +2 paths / +2 ops (285/370)

Rows appended near the skill-sources block (`lib.rs:1631-1660`
neighbourhood), house `(path, methods, summary)` form:

- `("/api/companies/{companyId}/tools/connections", ["get"], "List tool connections in a company (read subset)")`
- `("/api/tool-connections/{connectionId}", ["get"], "Get one tool connection (read subset)")`

Counts are DERIVED from rows, never literals (Phase-32
review `:6-7` method): 283+2 paths, 368+2 ops. INT lane
recounts by enumeration and fails the phase on any
other delta. W adds no rows (no HTTP surface, E33-1).

## 4. Lanes (disjoint ownership; DB alone first)

| Lane | Runs | Owns (only these files) |
|---|---|---|
| L-DB | FIRST, alone (W hardening + C store reads; server lanes depend on E33-4 signature + E33-10 ops) | `crates/paperclip-db/src/lib.rs` (worker op restructure E33-4..E33-9 + C read ops E33-10; doc pins updated in place), `crates/paperclip-db/tests/phase32_store.rs` (mechanical signature updates + reuse-expectation change E33-5 + new W/C-store tests §5) |
| L-SRV-W | after L-DB | NEW `crates/paperclip-server/src/services/skill_source_worker.rs`, `crates/paperclip-server/src/services/mod.rs` (one `pub mod` line), `crates/paperclip-server/src/main.rs` (spawn + abort lines only). Does NOT touch `lib.rs`, `routines.rs`, `auth.rs`. |
| L-SRV-C | after L-DB; parallel-safe with L-SRV-W (disjoint files) | NEW `crates/paperclip-server/src/routes_tool_connections.rs`, `crates/paperclip-server/tests/routes_tool_connections.rs`, `crates/paperclip-server/src/lib.rs` (`pub mod` + `.merge()` + 2 catalog rows ONLY). Does NOT touch `main.rs` or `services/`. |
| L-INT | last | No source edits; verification only (gates §8, catalog recount E33-14, enumeration). Any fix it finds goes back to the owning lane. |

Sequencing rationale: Phase-28/29 lesson (DB alone
first) applies — both server lanes compile against
L-DB's new signature/types. L-SRV-W and L-SRV-C touch
disjoint file sets (W: main/mod/service; C: lib/routes)
so they may run in parallel; neither edits `lib.rs`
merge/catalog except C, neither edits the other's
files. Lanes do NOT commit (coordinator close-out).

## 5. Test plan (per slice; fake fixtures, in-memory SQLite only)

Counts: base 1344 (`checkpoint/0.1.34`). Final =
1344 + new − 0 (no migration ledger flips, E33-13).
Every store test uses `Store::connect_memory()` +
sync `run()` wrapper (phase32 pattern,
`crates/paperclip-db/tests/phase32_store.rs:25-32`);
every server test uses the sub-router + oneshot pattern
(`crates/paperclip-server/tests/routes_skill_sources.rs:48-82`:
`connect_memory`, `Config::from_getter(|_| None)`,
bearer + `ConnectInfo(127.0.0.1:49152)`). No ports, no
network, no sleeps (ticker logic tested via direct
`tick_once` calls mirroring routines in-module tests
`routines.rs:833+`, never by sleeping `spawn_ticker`).

W-DB (`phase32_store.rs`; reuse helpers `board_setup`
`:712-720`, `seed_binding_raw` `:815-853`, `setup_adopted`
`:855-875`, `binding_snapshot` `:787-797`, `skill_stamp`
`:807-813` verbatim):

- Mechanical: 8 existing worker tests pass budget 10 +
  allow-all closure unchanged (assertions intact)
  EXCEPT reuse test: `process_reuses_existing_source_and_still_stamps`
  (`:1015-1082`, company-scope seed `:1022-1024`, stamp
  assert `:1077-1080`) splits per E33-5 —
  company-reuse links WITHOUT stamp (skill stamp stays
  NULL and, seeded-stamp variant, a pre-existing stamp
  is preserved untouched).
- NEW: projects-reuse stamps (scope projects seed ⇒
  stamp == source id); poison isolation — denied
  binding (authorize Err) + good binding same sweep ⇒
  good links+stamps, denied row `status='error'`,
  `last_error` verbatim, `failure_count=1`,
  `next_sync_at` future, return 1, and a SECOND sweep
  with allow-all still processes later bindings;
  authorize-all-deny ⇒ return 0, 0 sources created,
  all rows error; budget — 3 pending, budget 1 ⇒
  exactly 1 linked (selection order), 2 byte-identical
  pending; admit LOW-2 — waiting non-GitHub raw seed
  byte-identical after sweep while waiting GitHub row
  admits+processes and cap accounting excludes the
  poison row; errored-row re-selection — denial parks
  `next_sync_at` (immediate re-sweep selects 0 for it,
  due-time re-sweep retries). K1 apply tests (7) must
  stay green untouched (regression guard).

W-SRV (in-module tests in `skill_source_worker.rs`,
`tokio::test`, direct `tick_once` on in-memory store):

- Empty/active filter: paused-company pending binding
  untouched; active processed; return counts linked.
- Global budget: two active companies × pending ⇒
  total linked ≤10/sweep, company-order fill, remainder
  next sweep.
- Closure rules (E33-6): seeded policy deny
  (`skills.import` deny rule via `replace_skill_policy`)
  ⇒ binding error row verbatim policy message, no
  source; no-policy default ⇒ allow; agent-setup raw
  binding ⇒ verbatim agent message; missing-setup raw
  binding (user NULL, local_trusted 0) ⇒ verbatim
  `:108` message. Policy doc loaded per sweep must be
  proven by deny→allow flip across two sweeps.
- `spawn_ticker` NOT sleep-tested (routines precedent).

C-DB (`phase32_store.rs`, raw `seed_connection` helper
`:102-142` reuse): list round-trip (refs JSON verbatim,
company isolation, empty ⇒ `[]`); get_by_id hit/miss;
count matches list length across 2 companies; malformed
stored JSON reads back raw (route-layer `[]` fallback
is C-SRV's pin, store never parses).

C-SRV (`tests/routes_tool_connections.rs`, mirror
skill-sources setup/`seed_agent` pattern; board default
actor + agent actor): list empty ⇒
`{"connections":[],"hiddenCount":0}`; populated list ⇒
envelope + EXACT key set (6 keys, absent-key asserts
for `name`/`config`/`status`/`installs`/
`hasSavedOAuthClientSecret`); refs parsed equal seeded
JSON; malformed stored JSON ⇒ `[]` both arms; get ⇒
bare object same keys; get malformed id ⇒ 404
`Tool connection not found`; get unknown ⇒ same 404;
cross-company list ⇒ 404, cross-company get ⇒ 404;
same-company agent list+get ⇒ 403 `board access required`;
order `created_at,id` proven with out-of-order seeds.
No scenario added (S8 is an unrelated name collision;
end-to-end HTTP coverage is the route tests above —
scenario S11 only if coordinator asks at close-out).

## 6. Non-goals / deferred loud (explicit)

- Connection WRITES and every other tool-access route:
  create/update/delete, grants+delegations+members,
  installs, test-calls/test-agents, health/catalog/
  activity/usage/review-counts, gallery/apps/preflight,
  profiles/runtime/trust/tool-icons reads, OAuth
  callbacks, machine-sign-in/aws-setup/stored-content,
  aggregator/composio — ALL deferred (substrates:
  `tool_applications`, `connection_grants`, installs,
  gateway absent). C = list+get reads ONLY.
- Connection platform permission substrate
  (`connections:read`→`tools:manage_connections`,
  per-row capability filter, draft hiding, personal
  ownership) — deferred; board-only divergence E33-11.
- Worker platform re-decides `project:read` /
  `skill_config:update` — BLOCKED on authorization
  substrate (E33-6 missing fact named). Membership
  liveness re-checks deferred.
- Worker network arms: GitHub scan/reader, publish/
  stamp-from-scan, budget reserve/settle, lease-claim
  sequence, exponential retry, 403-deactivation,
  due-source refresh sweep half, manual `refreshSource`
  route — all deferred loud (E32-4b/4d deferrals stand
  except isolation/guard/actor landed here).
- Delivery-work coordinator / wake-on-enqueue /
  deadline scheduling / global-`nextSyncAt` ordering /
  post-import admit — divergences recorded E33-1..E33-3.
- `decideReads` visibility port — unchanged (E32-4);
  LOW-4 lease-predicate informational — unchanged.
- Standing: Blockers A–D, D1, D6, OAuth-AS, PG proof
  0006–0052, skills remote arms, chat remainder (§13
  list verbatim, `phase32-contract.md:503-505`).

## 7. Inventory block (verbatim append to phase11-inventory §30)

### 30. Phase 33 addendum (2026-12-09-phase33-contract)

| Slice id | Routes | Phase-33 classification |
|---|---|---|
| skills-import-install — worker trigger (W) | 0 new | PRESENT DIVERGENT-BOUNDED (process_pending hardened: projects-only stamp guard + per-binding tx isolation + skills.import actor callback over stored setup; 5s ticker, global-10 company-order budget; platform project:read/skill_config re-decide ABSENT-BLOCKED on authorization substrate; scan/publish/lease/backoff ABSENT-FEASIBLE deferred loud) |
| access Tier C — connection reads (C) | 2 new (GET list, GET one) | PRESENT DIVERGENT-BOUNDED (bounded 6-key projection over 0052, board-only gates; CRUD/grants/writes/platform-capability ABSENT-FEASIBLE deferred loud — parent substrates absent) |

## 8. Acceptance gates (normative, Phase 33)

Coordinator runs gates at close-out; lanes keep tests
green and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1344 enumerated, 0
   failed**. Final = 1344 + new (§5), ZERO ledger flips.
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes; audit 1 allowed chrono.
5. Both smokes PASS; scenarios 10/10 (no new scenario).
6. Catalog exactly 285 paths / 370 ops (E33-14 recount).

## 9. Blocked / unresolved register (exact missing facts)

- BLOCKED (E33-6 platform arm only): Rust authorization
  `decide()` substrate for `project:read` /
  `skill_config:update` over stored setup actors does
  not exist in paperclip-server. Unblocks: substrate
  lane. Worker gate ships without it (divergence loud);
  no pin in W/C depends on it beyond this arm.
- UNRESOLVED FACT (non-blocking): whether upstream
  `scanGitHubSkills` canonicalizes `repositoryUrl`
  (prior-lane gap; reuse key verified as
  `scan.repositoryUrl` regardless,
  `skill-source-sync.ts:211-212`). Rust verbatim-URL
  pin (E32-4b) stands either way — no scan exists here.
- UNRESOLVED FACT (non-blocking): upstream
  `listConnections` ordering + service enrichment
  bodies not traced (routes opened, service not).
  E33-10 order is Rust-defined; enrichment deferred
  with CRUD. Revisit when CRUD slice opens the service.
- All other contested decisions are pinned above
  (E33-1..E33-14); none is left to lane discretion.
  Contradiction found by a lane against an opened body
  ⇒ stop, name it, coordinator amendment first
  (Phase-32 §11 protocol stands).

## 13. Close-out dispositions (coordinator, 0.1.35)

- **W PASS as bounded (E33-1..E33-9).** 5s ticker (no
  coordinator port; wake/deadline divergence loud),
  global-10-per-sweep budget in company order,
  authorize callback (agent deny, missing-setup deny,
  skills.import board-principal evaluate, verbatim
  messages), stamp guard projects-only (Phase-32 LOW-1
  discharged), admit-tx + per-binding txs with E33-8
  error rows (LOW-3 discharged; E32-4d superseded),
  admit GitHub filter (LOW-2 discharged). Platform
  `project:read`/`skill_config:update` re-decide arm
  BLOCKED (no `decide()` substrate): security rated
  MEDIUM with bounds (company-scoped work, projects-
  only stamp, no cross-company bleed, no Phase-27
  visibility escalation); correctness rated the same
  item no-MEDIUM as contracted divergence. Split
  resolved: MEDIUM stands as carried risk until the
  authorization-substrate lane lands; no upstream
  worker-parity claim until then.
- **C PASS as bounded (E33-10..E33-12/E33-14).** Store
  reads over 0052 (list/get_by_id/count), board-only
  list+get routes, bounded 6-key projection,
  `hiddenCount` computed from count query. Divergences
  loud: board-only vs upstream agent capability reads,
  UUID-only get ids (no uid column), Rust-defined
  ordering pending the untraced service bodies.
  Catalog recounted exact: 285 paths / 370 ops.
- **Reviews:** security no BLOCKER, 1 MEDIUM (above) +
  2 LOW; correctness COMPLIANT E33-1..E33-14, 1 LOW.
  Gap-fix lane was skipped by a workflow-script
  data-read miss (review evidence arrived via result
  notes; the script's filtered finding arrays read
  empty). Coordinator dispositioned inline: the
  MEDIUM is the pre-accepted BLOCKED arm, not fixable
  within pins; LOWs deferred below. Recorded loud.
- **Carried LOWs loud (3):** (1) GET
  `/api/tool-connections/{id}` is a pre-auth existence
  oracle for already-known UUIDs (401/403 vs 404;
  contract-accepted house composition). (2) Worker
  authorizes on the selection snapshot, not in-tx
  setup fields (board re-pend race; same-company
  only). (3) E33-7 generic StoreError fallback arm
  has no direct test (no fault-injection seam in
  in-memory SQLite; same UPDATE shape as the tested
  denial arm; code verified by inspection).
- **Coordinator gates (0.1.35):** fmt clean;
  enumeration exactly 1363; full workspace 1363
  passed / 0 failed; clippy `-D warnings` clean;
  audit 1 allowed chrono; catalog 285/370 exact;
  both smokes PASS; scenarios 10/10. Disk note:
  workflow builds filled the disk to 422M free
  mid-gates (SRV-W clippy ENOSPC); a pre-gate
  `cargo clean` freed 34.5G and all gates ran green
  after (test build with `CARGO_INCREMENTAL=0`).
- Standing: authorization substrate lane (unblocks
  E33-6 arm + decideReads family), connection
  CRUD/routes/grants, worker scan/publish/lease/
  backoff + coordinator wake/deadline semantics,
  Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0052.
