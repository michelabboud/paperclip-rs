# Phase 42 contract — worker publish swap-in: lease claim → authorize (out of tx) → budget reserve → scan+fallback → publish/link → guarded stamps, due-source arm with checkCommit fast path (DB → SVC → WIRE)

Status: PINNED for implementation. Blocked pins: E42-5 B1 grant substrate DEFERRED (fail-closed interim pinned); E41-8 faithful status fallthrough stays
BLOCKED on the `ScanError` carrier (interim predicate reused as-is). Inputs opened here (bodies, not summaries): upstream
`skill-source-import-budget.ts:1-32`, `skill-source-refresh-budget.ts:1-43`, `skill-source-import-queue.ts:1-49`, `skill-source-retry.ts:1-9`,
`skill-source-sync.ts:102-302`, `skill-sources.ts:222-354`, `skill-source-github-access.ts:42-91`, `tool-access.ts:716-742`,
`packages/db/.../company_skill_sources.ts:30-98`, `packages/db/.../tool_access.ts:180-299` (grant tables); Rust `skill_source_worker.rs:1-164`,
`main.rs:129-167`, `lib.rs:63-90,109-124` (AppState window), `auth.rs:62-118` (window), `authorization.rs:751-804` (`stored_setup_actor`/`http_actor`),
`skill_github_auth.rs:79-97,479,526,572-703,737`, `skill_publish.rs:117-145,393-450`, `skill_scan.rs:43-64,359-377` (ScanError/Scanned),
`skill_github_http.rs:297,350,588`, `secrets.rs:176-181`, `paperclip-db/lib.rs:7394-7410, 15356-15405,15520-15744,17923-17946,24728,24846-24901`,
migrations `0051_skill_source_columns.sql` (full), `0054:...:58-59`, phase41 contract `2026-12-09-phase41-contract.md:365-385` (E41-15) + §8. Research
R1–R4 evidence re-verified against the bodies above; where R-text and a body disagree, the body wins (noted inline). Standing: fake/local fixtures only;
zero external network (`127.0.0.1:0` stubs + temp local git allowed; never bind 3100/10000); `CARGO_HOME=/tmp/pl-cargo-home`, `CARGO_INCREMENTAL=0`;
targeted `-p` only inside lanes; each lane runs `cargo clippy -p paperclip-server -p paperclip-db --all-targets -- -D warnings` + `cargo fmt --check`.
No commit inside lanes. Parallel subscription hexe lanes run outside this workflow on committed HEAD: migration numbers are coordinator-confirmed at
landing (this contract reserves 0056 for §1; if taken, the budget table lands as the next free number and §8 records the deviation).

Landed state reused verbatim (no rework): scan core + publish tx incl. Existing `Some(token)` arm (`expected_lease_token: Some(token)` incl. expiry,
lease cleared on success, `lib.rs:24846-24860,25318-25345` per phase41/R3 — success stamp window not re-opened here, SVC verifies); grant resolution
`resolve_candidate_descriptors` / `scan_with_fallback` (`skill_github_auth.rs:572-622,737+`), `scan_caller` (`:79-97`), `publish_actor`
(`skill_publish.rs:117-145`); manual-create + managed-import routes. Today's worker is link-only: `tick_once(&Store)` + `spawn_ticker(store, 5s)` from
`main.rs:137-140` BEFORE `AppState::new` (`:142`), `process_pending_...` admits+links in-tx with the sync authorize closure inside the binding tx
(`lib.rs:15520-15525, 15785-15821` per R3 window), NO lease minting anywhere (only lease-free checks `lib.rs:15643-15644,15753-15754` +
`lease_token=NULL` clears), NO scan/publish, NO due-source arm. Phase 42 replaces that flow; queue-admit semantics already in RS (`lib.rs:15535-15613`,
caps 100/20 at `:15527-15528`) are reused, not re-ported.

## 1. Work budgets — PORT both buckets (PINNED)

Upstream bodies were never opened before this phase (E41-15(i)); they are now opened and complete enough to port faithfully. RS scan results already
carry the settle inputs (`download_bytes: Option<u64>`, `scan_bytes: u64`, `skill_scan.rs:361-362`), and the automatic bucket columns already exist
(`0051:48-49`: `automatic_budget_bytes INTEGER NOT NULL DEFAULT 536870912`, `automatic_budget_at TEXT` nullable — upstream NOT NULL defaultNow,
`company_skill_sources.ts:38-39`). Deferring would leave worker provider work unbounded except by sweep count, silently diverging from upstream's
drain-to-zero behavior (`project-skill-sources.test.ts: 258-285` per R1). PORT is therefore pinned; the only new table is the initial bucket.

### E42-1 Pure bucket math (PINNED, DB crate)

Constants verbatim (`skill-source-refresh-budget.ts:5-7`): `CAPACITY = 512*1024*1024`, `RESERVATION = 128*1024*1024`, `REFILL_WINDOW_MS = 60*60_000`.
Pure helpers in `paperclip-db` (shared by both buckets, unit-tested in DB lane):

- `available(bytes, updated_at, now)`: `elapsed = max(0, now-updated_at)`; `min(CAP, bytes + floor(min(elapsed, WINDOW)*CAP/WINDOW))` — linear per-hour
  refill, floor, capped (`:9-13`).
- `refund(download: Option<u64>, scan: Option<u64>) -> u64`: `RES - ceil(min(RES, max(download ?? RES, scan ?? RES, 0)))`, range `[0, RES]`; a missing
  field refunds 0 (`:14-17`). RS passes `Some(scan.scan_bytes)` always (field is non-Option, `skill_scan.rs:362`; the `0` arm at `:1969` therefore
  refunds fully — upstream `scanBytes` absent refunds 0. Recorded micro-divergence, accepted: RS scan always measures).
- Timestamps are RFC3339 TEXT (house style, `0051` header (e)); comparisons are lexicographic over `fmt_time` output. `effectiveNow = max(now,
  stored_stamp)` (monotonic stamp, both reserves) prevents double-refill when a slower sweep settles after a faster one (upstream test `:334-353` per
  R1).

### E42-2 Initial bucket: table + reserve/settle ops (PINNED)

Migration `0056_skill_import_budgets.sql` (number per header rule): ONE table, house TEXT style mirroring `company_skill_sources.ts:94-98` — `CREATE
TABLE company_skill_import_budgets (company_id TEXT PRIMARY KEY REFERENCES companies (id) ON DELETE CASCADE, available_bytes INTEGER NOT NULL DEFAULT
536870912, updated_at TEXT NOT NULL)`. No other schema change this phase (B1 deferred, E42-5; automatic columns exist).

Ops (signatures in E42-8; semantics verbatim from `skill-source-import-budget.ts`):

- `reserve_initial_skill_work(company_id, binding_id, lease_token, now)` — own tx: binding guard `company+id+lease_token+active=1+source_id IS NULL`
  else Conflict (`:10-13`, message `'Repository import changed. Retry from Skills.'` via the reserve-error enum, E42-8); insert budget row
  on-conflict-do-nothing `{company, updatedAt: now}` (`:14`, default 512MiB); read budget; `effectiveNow = max(now, updatedAt)` (`:16`); `available <
  RES` → limited, code `skill_source_initial_work_limited`, `retryAfterMs = ceil((RES-available) *WINDOW/CAP)`, NO charge (`:18-21`); else
  `available_bytes = available-RES, updated_at = effectiveNow` (`:22-23`). SQL `FOR UPDATE` → SQLite `BEGIN IMMEDIATE` worker tx discipline
  (`lib.rs:15356-15372`); no row-lock syntax.
- `settle_initial_skill_work(company_id, download, scan)` — `available_bytes = least(CAP, available_bytes + refund)` where company; NO `updated_at`
  change, NO token guard (`:28-32`). Called by SVC only after a successful link (E42-12), with `{}` (refund 0) when the scan result mode is `skills` or
  `repository_subset` — upstream sync `:243` condition verbatim. Failures NEVER settle (`:7` doc + sync `:248-251` catch has no settle): a failed import
  retains its 128MiB charge. RS settle is a separate op after link commit, not inside the link tx (upstream settles inside, sync `:243`); a crash
  between loses only the refund (conservative direction). Recorded divergence.

### E42-3 Automatic bucket: reserve/settle on existing columns (PINNED)

Ops verbatim from `skill-source-refresh-budget.ts:20-43`, no migration:

- `reserve_automatic_skill_work(company_id, source_id, lease_token, now)` — NO separate tx/lock (the source lease serializes, `:19` comment; RS claim
  (E42-6) already minted it): `effectiveNow = max(now, automatic_budget_at)` (`:21`; RS NULL stamp treated as `now`, i.e. zero elapsed — `0051`
  nullability divergence, recorded); `available < RES` → limited, code `skill_source_automatic_work_limited`, `retryAfterSeconds =
  ceil((RES-available)*WINDOW/CAP/1000)` (`:23-27`); else UPDATE `automatic_budget_at=effectiveNow, automatic_budget_bytes=available-RES WHERE
  company+id+lease_token` (`:29-32`), zero rows → Conflict (`'Source refresh changed. Try again.'`, `:33`).
- `settle_automatic_skill_work(company_id, source_id, lease_token, download, scan)` — `automatic_budget_bytes = least(CAP, bytes+refund) WHERE
  company+source+ lease_token`; no stamp change; refund 0 → no-op (`:37-43`). SVC calls it after a successful scan and BEFORE publish (upstream
  `skill-sources.ts:308-309` certifies this order: settle precedes the publish tx at `:333`, so a later publish Conflict keeps the refund — RS mirrors
  exactly). `{}` when normalized package mode is `repository` and (result mode `skills` or subset) (`:308-309` verbatim).

Reserve error surface (PINNED shape, SVC may rename): DB ops return `Result<(), SkillWorkReserveError>` with variants `LimitedInitial{retry_after_ms:
i64}`, `LimitedAutomatic{retry_after_seconds: i64}`, `Conflict(String)`, `Store(#[from] StoreError)`. The HTTP-shaped codes above are carried for parity
in stamp messages only if SVC needs them; worker stamps use `error.message` equivalents — since DB has no HTTP errors, SVC maps Limited→ the upstream
message strings verbatim (`'Automatic repository import is temporarily limited. It will resume when work credits refill.'` import-budget `:18`;
`'Automatic refresh is temporarily limited. Use Refresh now, or wait for automatic updates to resume.'` refresh-budget `:24`) and Conflict→ its message.
Charge-before-provider is absolute: reserve runs after authorize, before ANY reader construction/scan (sync `:206-210` order; checkCommit fast path is
the sole exception, E42-13).

### E42-4 Retry scheduling pure fn + the retryAfterSeconds quirk (PINNED)

`skill_source_retry_at(provider_delay_ms: Option<i64>, pre_failure_count: i64, now) -> next_sync_rfc3339` in SVC (worker module), verbatim
`skill-source-retry.ts:2-9`: `backoff = min(3600000, 300000 * 2^min(fc,4))`; provider delay honored only when finite: `delay = max(backoff,
min(86400000, provider_delay))` else backoff. Callers pass PRE-increment `failureCount` (sync `:250,:292`; `skill-sources.ts:351`), so first failure
schedules +5min. Provider delay extraction PINNED: RS `ScanError::TooManyRequests{retry_after_seconds}` (`skill_scan.rs:49-53`, parsed at
`skill_github_http.rs:297,350`) → `Some(seconds*1000)`; budget `LimitedInitial{ retry_after_ms}` → `Some(ms)` (honored, exactly as upstream retry.ts
reads `retryAfterMs`, import-budget `:20`); budget `LimitedAutomatic{retry_after_seconds}` → `None` — REPRODUCE-UPSTREAM-QUIRK: `skillSourceRetryAt`
reads only `retryAfterMs` (retry.ts `:5`) while the automatic reserve throws `retryAfterSeconds` (refresh-budget `:26`), so automatic-budget failures
fall back to plain backoff upstream (`skill-sources.ts:351` catch). RS must NOT "fix" this; §7 pins it by test. All other errors → `None`. Pure fn
unit-tested row-by-row against `skill-source-retry.test.ts:8-17` values (R1: fc0=300k, fc2=1.2M, fc20+=3.6M, 7.2M honored, 100→backoff,
Infinity→backoff, 1e12→86.4M cap).

Queue admission stays budget-free (E42-6 reuses landed admit): upstream `admitDeferredSkillImports` (`skill-source-import-queue.ts:22-49`) has no budget
coupling — admitted bindings are still reserve-gated per import (sync `:208`). Sweep order PINNED verbatim: admit all companies → pending arm → due arm
→ admit again (sync `:260,266,284,300`). RS admit keeps its E33-9 GitHub-parse row filter (`lib.rs:15583-15589`) — recorded divergence from upstream
(non-GitHub waiting rows stay inactive here; upstream admits by workspace join `:31` only). Caps 100/20 and the WAIT string (`queue:4-6`) already match.

## 2. B1 connection-grants substrate — DEFERRED (PINNED deferral, fail-closed)

### E42-5 Decision: defer tables+resolver arm to Phase 43; worker fails closed honestly (PINNED)

Evidence FOR the table shape is complete (upstream schema re-opened: `connection_grants`/`connection_grant_members` in `tool_access.ts:180-299` — kind
CHECK org/user/agent, status CHECK, subject-XOR CHECK, default-org CHECK, composite FK `(company_id,connection_id)`, partial unique default index,
members `subject_type='user'` CHECK). R2's SQLite TEXT DDL translation is ready (recorded verbatim in §8 for Phase 43 as migration ≥0057: grants with
`provider_tenant TEXT NOT NULL DEFAULT '{}'`, `credential_secret_refs TEXT NOT NULL DEFAULT '[]'`, no `external_credential` column — matching `0054`'s
deferral of credential-source/external columns; members table with composite FK + uniques).

DEFERRED anyway, on this evidence: the substrate alone unblocks NO worker path. Credential use per grant (`gitHubReadGrantAccess`
`tool-access.ts:716-742` audience + ownership validation `:732-737`; `githubReadHeaders` grant arm `:4714-4727` incl. `github.code` OAuth refresh
`:4720-4722`) has no landed RS counterpart — `resolve_candidate_descriptors` returns ZERO candidates for any non-null pinned grant
(`skill_github_auth.rs:587-589`, B1 pin from Phase 41) and candidates carry no grant id (`CandidateDescriptor` `:479-482` stays `{Connection,
Anonymous}` this phase — NO triple extension). Landing empty tables in 0056 would also collide with the budget table's number for zero behavior gain.
Phase 42 therefore:

- Does NOT create `connection_grants`/`connection_grant_members`; does NOT add grant list queries. `provider_tenant`/external-credential shapes stay
  unported.
- Worker behavior for grant-pinned rows (`refresh_grant_id IS NOT NULL` on binding or source): descriptors = empty vec → `scan_with_fallback` exhaustion
  → reconnect error (`skill_github_auth.rs:823` per R3 / `:90` upstream message `'Reconnect an active GitHub authorization to read this repository.'`).
  SVC stamps it as a NORMAL failure via N3/N6 (lease cleared, `failure_count+1`, `next_sync_at = retryAt`), NEVER a silent skip, NEVER success, NEVER
  downgrade to the shared/legacy credential. Zero provider requests occur (no reader built). §7 pins all three properties (stamp fields, zero stub hits,
  no publish/link).
- B2 (`per_user`/`per_agent` policies) and B3 (agent run credentials) stay BLOCKED exactly as Phase 41 E41-9/E41-10 pinned them; worker inherits:
  resolver gate filters non-`shared` policies (`skill_github_auth.rs:609`), agent setups follow E42-11. Phase 43 head = B1 tables (DDL in §8) +
  grant-arm resolution + OAuth refresh substrate decision, then worker grant pins become scannable unchanged (snapshot structs already carry
  `refresh_grant_id`, E42-6/E42-7).

## 3. DB ops (paperclip-db only; exact list, no others)

All ops `pub async fn ... -> StoreResult<...>` house style. Time args are RFC3339 TEXT stamps computed by SVC with the house `now()`/`fmt_time` helpers.
Lease TTL PINNED 10 minutes both arms (upstream sync `:197-199`, `skill-sources.ts:272-273`): SVC passes `lease_expires_at = now+10min`; DB ops never
compute TTL themselves. Boundary semantics are intentionally asymmetric upstream and PINNED verbatim: binding claim/selection use `<= now` (sync
`:199,:263`), source claim uses `< now` strict (`skill-sources.ts:273`) while source selection uses `<=` (sync `:269`); publish re-validates expiry at
publish time (RS guard `expires > now`, `lib.rs:24852` — upstream throws iff `expires < now`, `skill-sources.ts:337`, so RS is stricter at the exact
boundary instant; publish op UNCHANGED, recorded).

### E42-6 Lease claims: bindings + due sources (PINNED)

Struct changes first (DB lane): `WorkerBindingAuth` (`lib.rs:7394-7410`) gains `refresh_grant_id: Option<String>` and `failure_count: i64`
(pre-increment count for E42-4; snapshot at claim). Its two server-side test constructors (`authorization.rs:1498,1519` per R3) are fixed by SVC (DB
lane alone keeps `paperclip-db` green; server is red between lanes — accepted, §6). New snapshot structs (DB lane): `ClaimedSkillSourceBinding { auth:
WorkerBindingAuth, lease_token: String }` and `ClaimedCompanySkillSource { source_id, company_id, repository_url: String, tracking_ref: Option<String>,
connection_id: Option<String>, refresh_grant_id: Option<String>, refresh_user_id: Option<String>, refresh_agent_id: Option<String>,
refresh_local_trusted: bool, revision: i64, failure_count: i64, repository_id: Option<String>, full_name: Option<String>, last_scan_commit/tree:
Option<String>, excluded_folders: Vec<String> (parsed, malformed → `[]`), access_scope: String, package_mode: String, import_new_skills: bool,
automatic_budget_bytes: i64, automatic_budget_at: Option<String>, lease_token: String }`. No existing row type returns the refresh triple for sources
(`CompanySkillSourceDetailRow` `lib.rs:7051-7073` per R3) — new struct, detail row UNCHANGED (widening it would touch 4+ SELECT lists).

1. `claim_pending_skill_source_bindings(company_id, budget, now, lease_expires_at) -> Vec<ClaimedSkillSourceBinding>` — (a) admit: extract landed admit
   block (`lib.rs:15535-15613`) verbatim incl. E33-9 GitHub filter, own worker tx, runs even at `budget == 0`; (b) selection on pool: landed WHERE
   `company+active=1+source_id IS NULL+(next_sync_at IS NULL OR <=now)+(lease_token IS NULL OR lease_expires_at IS NULL OR <=now)` ORDER `(next_sync_at
   IS NULL) first, next_sync_at, created_at LIMIT budget` (`lib.rs:15636-15653`), extended projection already reads `refresh_grant_id` (`:15632,15666`)
   + `failure_count`; (c) per selected row, short worker tx: guarded UPDATE SET `lease_token= <fresh uuid>, lease_expires_at=?` WHERE
   `id+company+active=1+source_id IS NULL AND (lease_token IS NULL OR lease_expires_at IS NULL OR lease_expires_at<=now)` (upstream sync `:197-199`);
   only `rows_affected==1` rows are returned (minted token in snapshot); (d) `AuthorizationInputs` preloaded on pool per CLAIMED row only, landed shape
   (`lib.rs:15681-15708`, agent ⇒ responsible filtered `local-board`); loader error propagates (landed posture `:15678-15680`) — claimed leases then
   expire naturally (no release op, E42-7 proof).
2. `claim_due_company_skill_sources(company_id, budget, now, lease_expires_at) -> Vec<ClaimedCompanySkillSource>` — selection: `company+removed_at IS
   NULL+ enabled=1+automatic_updates=1+(next_sync_at IS NULL OR <=now)+(lease_token IS NULL OR lease_expires_at <=now) AND (access_scope='company' OR
   EXISTS (active binding with source_id = id))` (upstream sync `:267-271`), ORDER NULL-first/ `next_sync_at`/`created_at` mirroring binding selection
   (upstream has no NULL `next_sync_at` — `company_skill_sources.ts:31` NOT NULL — recorded divergence), `LIMIT budget`; per-row guarded claim UPDATE
   SET `lease_token, lease_expires_at, last_attempt_at=now` WHERE `company+id+revision={read} AND (lease_token IS NULL OR lease_expires_at < now)`
   (upstream `skill-sources.ts:272-273`); claimed only returned. No inputs preload here (E42-11: SVC loads per source via `load_authorization_inputs`
   after claim — double-load with decide acceptable). `budget` semantics PINNED by LIMIT: claims count toward the sweep budget, not links (upstream
   selects LIMIT 10 rows, sync `:264,271`, then counts successes).

Reuse-or-create is GONE from the worker path: publish `Insert` creates the source (`lib.rs:24863-24901`); the landed reuse SELECT (`lib.rs:15829-15842`
per R3) survives only as the E42-7 find op. No due-source selection exists today (R3 grep: `next_sync_at` on `company_skill_sources` only in settings
CAS + publish stamp) — op 2 is new. Queue lock key stays `process_pending_project_skill_sources:{cid}` (`lib.rs:15365-15367`); publish uses its own key
(`lib.rs:24817`) — no conflict.

### E42-7 Link + fail-stamps + unchanged-stamp + find-by-ref (PINNED)

Shorthand in §4: N2/N3/N6/N7 = ops 1 (link) / 2 (binding error) / 3 (source error) / 4 (unchanged-stamp) below.

1. `link_claimed_skill_source_binding(company_id, binding_id, lease_token, source_id) -> bool` — worker tx; UPDATE project_skill_sources SET `source_id,
   status='ready', last_error=NULL, failure_count=0, lease_token=NULL, lease_expires_at=NULL` WHERE `id+company+active=1+source_id IS NULL+
   lease_token=?` (upstream sync `:240-242` verbatim — PINNED: NO expiry conjunct, contra R3's suggestion; token ownership is the guard, publish already
   landed). 0 rows → rollback, `false`, SILENT (concurrent owner won; upstream returns `false` with no stamp, sync `:244`). Else iff in-tx SELECT
   `access_scope='projects'` stamp `company_skills` (extract landed block `lib.rs:15913-15926`; company-scope reused sources link WITHOUT stamping,
   landed E33-5). Commit, `true`.
2. `write_claimed_skill_source_binding_error(company_id, binding_id, lease_token, message, next_sync_at) -> bool` — token-guarded generalization of
   private `write_skill_source_binding_error` (`lib.rs:15381-15405`): same SET (`status= 'error', last_error, failure_count+1, next_sync_at, lease
   NULL`) but WHERE = `id+company+lease_token=?` ONLY (upstream sync `:248-251`); returns affected==1. `next_sync_at` computed by SVC via E42-4 from the
   snapshot pre-count. This supersedes the landed fixed-+5min/no-token E33-8 shape on the worker path.
3. `write_skill_source_worker_error(company_id, source_id, lease_token, expected_revision, message, next_sync_at) -> bool` — UPDATE
   company_skill_sources SET `last_error, failure_count=failure_count+1, next_sync_at, lease_token=NULL, lease_expires_at=NULL` WHERE
   `company+id+revision=?+lease_token=?` (source analogue of upstream refresh catch `skill-sources.ts:351`; NO `source_id IS NULL` guard — that is
   binding-only). Covers authorize/reserve/scan/publish failures on the due arm. Upstream's pre-lease sweep stamp (sync `:291-296`,
   revision+failureCount+lastAttemptAt CAS) has no RS counterpart because RS claims first; net row effect converges (claim sets `last_attempt_at`).
4. `stamp_skill_source_scan_unchanged(company_id, source_id, lease_token, expected_revision, head_sha, tree_sha, connection_id, grant_id, now,
   next_sync_at) -> bool` — checkCommit fast path (PINNED as separate op: publish would `revision+1` at `lib.rs:25318-25345` and re-import packages,
   upstream instead stamps in place `skill-sources.ts:297-299`). UPDATE SET `last_scan_commit=head_sha, last_scan_tree_sha=<arg ?? stored handled by SVC
   passing effective value>, last_success_at=now, last_error=NULL, failure_count=0, next_sync_at, lease_token=NULL, lease_expires_at=NULL,
   connection_id=<arg ?? stored>, refresh_grant_id=<arg ?? stored>` WHERE `company+id+revision=? +lease_token=?` (upstream lock recheck token+revision,
   NO expiry, `:294-295`). SVC passes effective (reader ?? snapshot) values; `false` → SVC treats as conflict-class failure via op 3 (lease may already
   be gone — op 3 then also `false`, sweep continues; no further action).
5. `get_company_skill_source_by_repository_ref(company_id, repository_url, tracking_ref: Option<&str>) -> Option<CompanySkillSourceDetailRow>` —
   existing- source lookup (upstream sync `:211-212`): `company+repository_url=? exact+ tracking match NULL-safe (tracking_ref IS ?
   semantics)+removed_at IS NULL`. Used by E42-12 lookup/link-only arm and Insert-conflict fallback. NO other find or widening;
   `get_company_skill_source_any_scope` (`lib.rs:14466`) reused by publish service only.

No source/binding lease-RELEASE op: every terminal path clears its lease in-tx — publish success stamp (source, `lib.rs:25325`), link (binding, op 1),
checkCommit stamp (source, op 4), errors (ops 2–3). Process death mid-arm leaves a lease that expires in ≤10min and is reclaimable by E42-6 guards.
Abort-signal classes (upstream `shutdown.signal.aborted` arms, sync `:247-251`, `skill-sources.ts:351`): RS ticker has no abort sweep (task abort drops
mid-flight) — PINNED divergence, no aborted-shape stamps; §5.

### E42-8 Budget op signatures + deletions (PINNED)

New ops (semantics E42-2/E42-3): `reserve_initial_skill_work(company_id, binding_id, lease_token, now) -> Result<(), SkillWorkReserveError>`;
`settle_initial_skill_work(company_id, download: Option<u64>, scan: Option<u64>) -> StoreResult<()>`; `reserve_automatic_skill_work(company_id,
source_id, lease_token, now) -> Result<(), SkillWorkReserveError>` (reads current bytes/stamp from the row inside the op — snapshot copies may be stale
after claim; WHERE token re-validates); `settle_automatic_skill_work(company_id, source_id, lease_token, download, scan) -> StoreResult<()>`. Pure
helpers+consts per E42-1 (`SkillWorkReserveError` enum per E42-3). Reserve ops run in worker tx (initial) / single UPDATE (automatic, upstream has no
tx, refresh-budget `:29`).

DELETIONS (DB lane, same lane as additions): `process_pending_project_skill_source_ bindings` (`lib.rs:15520-15951`, sole caller worker `:82-84` per R3
grep) and the old private `write_skill_source_binding_error` (`:15381-15405`, generalized by E42-7 op 2). `begin_skill_source_worker_tx` (`:15356`)
stays (claim/link/stamps reuse it). DB tests calling the deleted op (phase32/33/34 worker-op tests, R4 list) are migrated in-lane to claim/link/stamp
equivalents (E42-6..E42-8 semantics); link-only reuse-or-create assertions become claim→publish-fixture→link (fixture source pre-published via
`publish_skill_source_scan` Insert in test setup). Admit/selection/load logic is EXTRACTED (private fns), claimed by ops 1–2 above — behavior preserved
byte-for-byte except E33-9 filter retention (E42-4 note).

## 4. Worker flow (SVC lane; WIRE lane threads deps)

### E42-9 Threading: deps struct, signatures, spawn-site reorder (PINNED)

New worker-owned deps (SVC defines in `skill_source_worker.rs`, `Clone`): `pub struct SkillWorkerDeps { pub shared: SharedGitHubDeps, pub base_url:
String, pub audit: Arc<dyn SkillAudit>, pub provider: Option<Arc<dyn SecretProvider>> }`. Whole-`AppState` clone REJECTED (drags plugins/runner/watch,
`lib.rs:63-87`). Signatures PINNED: `pub async fn tick_once(store: &Store, deps: &SkillWorkerDeps) -> Result<WorkerSweepOutcome, SkillWorkerError>` with
`pub struct WorkerSweepOutcome { pub imported: usize, pub checked: usize }` (mirrors upstream sweep return `{imported, checked}`, sync `:301`; today
returns linked count `worker:68-88` — superseded). `pub fn spawn_ticker(store: Store, deps: SkillWorkerDeps, interval: Duration) -> JoinHandle<()>`
(first tick immediate, log-and-continue, landed `:153-164` shape kept).

WIRE lane (`main.rs` ONLY, plus `lib.rs` only if a re-export proves necessary): move the spawn to AFTER `AppState::new` (`main.rs:142`); build deps from
state — `shared: state.skill_scan_shared.clone()` (built once, `lib.rs:109-123` window), `base_url: state.config.github_api_base_url.clone()`, `audit:
Arc::clone(&state.skill_scan.audit)`, `provider: global_provider(&state.config).ok().map(Arc::clone)` (`secrets.rs:176-181` OnceLock-cheap; `.ok()`
precedent `lib.rs:95` window). Interval stays the `5s` literal at the spawn site (`main.rs:137-140`), `skill_source_ticker.abort()` at `:166` unchanged.
Provider posture PINNED: `provider: None` (init Err) → every claimed row stamps N3/N6 with the static message `'Skill source worker is unavailable.'` +
`retryAt(None, pre_fc)` and the sweep CONTINUES (per-row honest stamp with natural backoff beats R3's abort-sweep, which would hot-retry every 5s
logging `:160`); `SkillScanFallback.provider` is non-optional `&Arc<dyn SecretProvider>` (`skill_github_auth.rs:698`), so the per-row branch lives in
SVC before any scan. Tests inject `LocalEncryptedProvider::from_master_key` (precedent `tests/skill_github_auth.rs: 119-120` per R4), never
`global_provider`. Sweep company loop preserved: `list_companies` order, Active only, policy loaded once/company (`worker:69-79`) and shared by both
arms; company-order starvation divergence (file header `:12-15`) stands. Budgets: pending claims ≤ remaining `SWEEP_BUDGET` (10, `:40`); due claims ≤ a
FRESH 10 (upstream `LIMIT 10` per arm, sync `:264,271` — up to 20 ops/sweep).

### E42-10 Stored actor synthesis (PINNED)

No stored→`auth::Actor` converter exists (R3: `stored_setup_actor` yields `DecideActor`, `authorization.rs:751-772`; `http_actor` is the inverse
`:777-804`). PINNED additions in `authorization.rs` beside `:751`:

- `pub fn stored_http_actor(refresh_user_id: Option<&str>, refresh_local_trusted: bool) -> Actor` — ALWAYS the board reader projection (upstream
  `readerActor` sync `:121-122`: board even for agent setups): `Board{user_id: Uuid::parse(refresh_user_id).unwrap_or(Uuid::nil()), source:
  LocalImplicit if trusted else Session, company_scope: None, instance_admin: false, memberships: vec![], read_only: false}` (fields `auth.rs:82-118`
  window).
- Generalized `stored_setup_decide_actor(company_id, refresh_user_id, refresh_agent_id, refresh_local_trusted) -> DecideActor` (landed
  `stored_setup_actor` at `:751` becomes a wrapper over `WorkerBindingAuth` fields; existing callers/tests unmodified).

Consumers unchanged: `scan_caller(&actor, cid)` (`skill_github_auth.rs:79-97`: nil board → `board:local_implicit|session`, else `board:{uuid}` /
`agent:{id}`) and `publish_actor` (E42-14). Recorded quirk: non-UUID stored user ids (fixture `'board-user-1'`, `worker:184`) parse-fail to nil ⇒
limiter key `board:local_implicit` while `DecideActor` keeps the string id (`:762` window) — limiter-only divergence, flagged not fixed; grant-route
tests use UUID principals.

### E42-11 Authorize generalization (PINNED; agent arm split by arm)

`authorize_binding` (`worker:95-146`) generalizes to `authorize_worker_setup(policy, snapshot...) -> Result<(), String>` with params `(company_id,
refresh_user_id, refresh_agent_id, refresh_local_trusted, inputs, project: Option<Uuid>, action, locator)`; binding arm passes the LANDED call
shape/values exactly (rules 1–4, verbatim strings `:43-53`, unchanged test assertions §7). Differences, PINNED:

- Rule 1 agent-deny applies ONLY on the binding arm (`project.is_some()`). Source arm: agent setups are ALLOWED for authorize (upstream `setupActor`
  agent arm + policy principal, sync `:103-106,125`), but an agent setup without `connection_id` or without `refresh_grant_id` denies verbatim
  (`AGENT_SETUP_DENY`, upstream sync `:120`). PINNED interaction: grant-less agent sources therefore deny at authorize (stamp N6) even though B1
  fail-closed would also block them at resolve — authorize-first mirrors upstream order (`contextFor` guards precede `refresh`, sync `:276,284`).
- Missing-setup deny (no user && !trusted) both arms (sync `:108`).
- `project:read` decide binding-arm only (`worker:103-114`). Source arm has no project; upstream `assertSource` (sync `:278-282`, 404→403 message) is
  SUBSTITUTED by claim company-scope (E42-6 op 2 WHERE `company_id=?`) + platform decide below — recorded divergence (no distinct assertSource op;
  cross-company reach is impossible by construction since SVC only sees claimed rows).
- Platform `skill_config:update` fatal-except set both arms (sync `:139-140`; landed `worker:115-130`). Policy evaluate: binding `skills.import` board
  principal (landed `:131-145`); source `skills.update` (`skill-sources.ts:266`) with board principal, or agent principal for agent setups (sync `:125`;
  SVC uses the landed `load_authorization_inputs` agent shape — verify `SkillPolicyPrincipal::agent` exists at landing, record in §8; if absent, BLOCKED
  sub-pin, do not invent).
- Timing: AFTER claim, NO tx held (claim tx committed in DB op; authorize is a pure sync closure over snapshot inputs — binding preload E42-6 op 1(d),
  source load E42-11 via `store.load_authorization_inputs` post-claim). This replaces in-tx authorize (`lib.rs:15791-15821` landed, deleted with op).
- Denials stamp via N3/N6 with message verbatim + `retryAt(None, pre_fc)`; PINNED: NO `active=false` on 403-class denials (upstream sync `:249` needs a
  status carrier RS denial strings lack; E34-16 deferral stands, §5 BLOCKED item).

### E42-12 Binding flow (PINNED; mirrors sync `:195-253`)

Per claimed binding (snapshot incl. `lease_token`, pre `failure_count`):

1. Authorize (E42-11, `skills.import`, locator `repository_url`). Deny → N3.
2. `reserve_initial_skill_work` (E42-2). Limited/Conflict → N3 (E42-4 delay: limited-initial ms honored; conflict → `None`).
3. Actors: `caller = scan_caller(&stored_http_actor)` (E42-10); `descriptors = resolve_candidate_descriptors(store, &caller, &actor, pinned =
   parse(connection_id), pinned_grant = refresh_grant_id.as_deref())` errors (None-actor/agent-pinned/viewer-pinned, `:579-600`) → N3 with the error
   message. Grant-pinned → empty vec → step 4 exhaustion (E42-5).
4. `scan_with_fallback(ctx, descriptors, closure)` — closure builds `ScanInput{package_mode: Repository, repository_url, tracking_ref:
   snapshot.tracking_ref (Option passthrough; `0051` nullable divergence stands), commit_sha: None, only_skill_path: None}` + `scan_github_skills(...,
   &*reader, &*deps.audit, &ScanOptions::default())` mirroring routes (`routes_skill_sources. rs:945-960` per R3). Fallback predicate/probe rules =
   Phase 41 E41-8 interim (unchanged). NO ref-probe loop on this arm (tracking_ref is stored, may be None → scan resolves default branch; probe
   fallthrough is managed-import only).
5. Existing-source lookup (E42-7 op 5) by `(scan.repository_url, snapshot.tracking_ref)`: FOUND → re-authorize `skills.import` on existing URL (sync
   `:215`; deny → N3) → link-only via N2 (provenance: snapshot/scan url+ tracking already matched by lookup; `repositoryId` compare SVC-side against
   op-5 row when both present, mismatch → N3 with sync `:236-239` conflict message). NOT FOUND → publish Insert (step 6).
6. Insert publish via service (`skill_publish.rs:393+`): pre-minted `source_id` (uuid, service mints — routes precedent `routes_skill_sources.rs:984`
   per R3), `access_scope='projects'` (sync create arm `skill-sources.ts:249`; landed create `lib.rs:15860` per R3), `connection_id = chosen ??
   validated snapshot pin` (E41-14 rule, phase41 §3), `refresh_*` from snapshot, `refresh_grant_id = chosen.grant` (NULL until B1), `selected_paths =
   scan.candidates[].path` ALL candidates (sync `:220` verbatim), `excluded_folders=[]`, `selection_reviewed=true`, audit from `publish_actor` (E42-14).
   Insert Conflict (dup repo+ref, `lib.rs:24892-24897`) → re-lookup op 5 (sync `:223-228` fallback): found → provenance check as step 5 → link-only;
   absent → N3 with the conflict message. (Upstream link tx rechecks provenance under row lock, sync `:233-239`; RS check is SVC read-then-link —
   atomicity gap recorded, link token guard still atomic.)
7. Link: `link_claimed_skill_source_binding` (E42-7 op 1). `true` → `settle_initial_skill_work` iff NOT (result mode `skills` || `repository_subset`)
   with `(scan.download_bytes, Some(scan.scan_bytes))`, `{}`/skip otherwise (sync `:243`); `imported++`. `false` → silent, no settle (sync `:244`).
8. Any other error → N3: message = ScanError/publish message when present else `'Skill import failed. Retry from Skills.'` (sync `:247`);
   `retryAt(delay, pre_fc)` per E42-4 (ScanError TMR → seconds×1000; reserve limited-initial → ms; else `None`). Store errors → generic message
   (upstream sanitizes, `skill-sources.ts:347` posture adopted) + `tracing::error` detail server-side.

### E42-13 Due-source flow + checkCommit fast path (PINNED; mirrors sync `:267-302`, `skill-sources.ts:263-354`)

Per claimed source, in order (recovery deferred §5: NO `recoverSetup` activity-log repair, sync `:167-193` — missing-setup sources deny at E42-11 and
stamp N6):

1. Authorize (E42-11, `skills.update`, locator `repository_url`): setup-shape + platform + policy over post-claim loaded inputs. Deny → N6. (Upstream
   also `assertSource`s, sync `:277-283` — substituted per E42-11.)
2. checkCommit gate: only when `repository_id` AND `last_scan_commit` present (skill-sources `:280`). Descriptors via E42-12 step 3 with snapshot pins.
   Probe loop (SVC): iterate descriptors, `resolve_descriptor` per attempt (`skill_github_auth.rs:628-653`); probe `GET /repos/{full_name}` — response
   `id` ≠ stored `repository_id` → conflict-class: N6 stamp (generic identity message `'The repository at this URL has changed identity. Add it as a new
   source.'`, `:282`) + continue sweep WITHOUT `checked++` (net effect mirrors refresh-catch stamp `:351` + sweep 409-skip sync `:287`; RS stamps once).
   Fallthrough-class probe errors (E41-8 interim predicate, extracted shared — SVC single-sources the predicate in `skill_github_auth.rs`, used by
   `scan_with_fallback` and this loop; abort-class → N6 + continue) → next descriptor; exhaustion → N6 reconnect message. Ref = `HEAD ? default_branch :
   tracking_ref` (`:283`); `GET /commits/{ref}` → `sha`, tree iff 40-hex lowercased (`:285-286`). Legacy-dependency disable: any
   `list_skill_source_entries` row with `error` prefix `'This skill depends on files that its imported package cannot provide.'` (`:287-290` LIKE) →
   skip fast path entirely.
3. Unchanged (`sha == last_scan_commit || tree == last_scan_tree`) → audit `company.skill_source_checked {commit, unchangedTree}` via `deps.audit`, then
   `stamp_skill_source_scan_unchanged` with effective `(tree ?? snapshot tree, reader.connection ?? snapshot connection, reader.grant ?? snapshot
   grant)` (`:297-299`); `true` → `checked++`, done (NO reserve, NO scan, NO settle — fast path precedes reserve `:280<306`). `false` → N6 conflict
   stamp attempt (E42-7 op 4), continue.
4. Changed / no fast path → `reserve_automatic_skill_work` (E42-3; limited- automatic delay → `None` per quirk E42-4; conflict → N6) → scan:
   `ScanInput{package_mode: access_scope=='projects' ? Repository : snapshot package_mode (`:305`), repository_url, tracking_ref, commit_sha: None,
   only_skill_path: None}` via `scan_with_fallback` over the SAME descriptors, probe-chosen descriptor rotated first (`rotate_candidate_first`,
   `skill_github_auth.rs:499-514` per R3) so probe+scan share the credential (Phase 41 E41-4 parity).
5. `settle_automatic_skill_work` (E42-3 `{}` rule) BEFORE publish; repositoryId mismatch vs snapshot → N6 (`:310` message). Selected paths PINNED
   (`:323-329`): previous `selected` entry paths present in scan, PLUS every scanned candidate when `import_new_skills` (minus `excluded_folders` prefix
   matches), mirroring managed union (`routes_skills.rs:3408-3422` per R3).
6. Publish Existing `{source_id, expected_revision: snapshot.revision, expected_lease_token: Some(lease_token)}` via service (db guard
   `lib.rs:24846-24860` authoritative; success stamp clears lease +5min). `excluded_folders = snapshot.excluded_folders`, `selection_reviewed=false`.
   `checked++` only on success. Any error → N6 (step 8 messages; source generic `'Refresh failed. The installed skills were kept. Try again.'`,
   `skill-sources.ts:348`).

### E42-14 Publish actor + audit identity (PINNED divergence)

Upstream worker publishes as System (`actorType:'system', actorId: 'skill-source-sync'` + `refreshUserId` detail, sync `:130,145-150`) inside the
publish tx. RS has NO `PublishActor::System` and `publish_actor` (`skill_publish.rs:117-145`) stays UNCHANGED: worker passes
`publish_actor(&stored_http_actor, company_id)` → `User(uuid)` / nil-board `User('local-board')` / agent arm unreachable (board projection, E42-10).
Audit rows from publish carry that user identity (service-owned, in-tx as landed); worker-only audits (scan via `deps.audit`, checkCommit step 3) go to
the `SkillAudit` sink OUTSIDE any tx — recorded divergence (upstream `persistActivity` is transactional, sync `:146-151`). Stamp rule E41-14 applies
unchanged (chosen ?? validated pin; grant null until B1). No `decide()` action added (Phase 41 E41-10 stands); no `ScanError` shape change (E41-8
blocked stands).

## 5. Non-goals (explicit)

B1 tables/resolver grant arm + OAuth grant refresh (E42-5, Phase 43); B2 per-user/ per-agent resolution; B3 agent run credentials; `recoverSetup`
activity-log repair (sync `:167-193`); delivery-coordinator/deadline scheduling + wake-on-adopt (5s poll stands, header divergence); enqueue-on-attach
deferred rows creation path (queue ADMIT only reuses landed admit — upstream `project-skill-source-bindings` enqueue unported); manual
refresh/reserve-free paths (routes unchanged); 403-deactivation `active=false` (E42-11 BLOCKED sub-item: needs denial status carrier); abort-signal
stamp classes (E42-7); branches/discovery/preview/ disconnect routes; UI; new `decide()` actions; `ScanError` extension; publish op changes (guard/stamp
reused as-is); new dependencies (std + landed reqwest/tokio/ sqlx only).

## 6. Lanes (disjoint files, sequenced DB → SVC → WIRE)

- DB (first; `paperclip-db` crate ONLY): NEW `migrations/0056_skill_import_budgets.sql` (E42-2 table; number per header rule), `src/lib.rs` (E42-6
  structs/fields, E42-6 claims with extracted admit/selection/load, E42-7 link/stamps/find, E42-8 budget ops + pure helpers + deletions), NEW
  `tests/phase42_store.rs`, migrated worker-op tests in `tests/phase32_store.rs` + `tests/phase34_store.rs` (grep at landing for any other deletion
  caller; each migrated test keeps its assertion intent under E42-6..E42-8 semantics). Server crate is RED between DB and SVC (deleted op + new
  `WorkerBindingAuth` fields) — accepted sequencing fact, recorded here so no lane "fixes" it out of file ownership.
- SVC (after DB; `paperclip-server` services): `src/services/skill_source_worker.rs` (E42-9 deps/signatures, E42-4 `skill_source_retry_at`, E42-11
  generalized authorize, E42-12/E42-13 flows, in-module test rig rewrite §7), `src/services/authorization.rs` (E42-10 additions + wrapper + 2 test-ctor
  fixes), `src/services/skill_github_auth.rs` (ONLY: extract shared fallthrough predicate for E42-13 probe loop; `scan_with_fallback` behavior
  byte-identical), `src/services/mod.rs` only if a new module proves necessary, NEW `tests/phase42_worker.rs` (true e2e, §7). NO `main.rs`, NO route
  edits, NO `AppState` shape change, NO `skill_publish.rs` change.
- WIRE (after SVC): `src/main.rs` ONLY (E42-9 spawn-after-AppState + deps build). `src/lib.rs` touched ONLY if SVC's deps type needs re-export (record
  deviation; fully-qualified path precedent `main.rs:137` preferred). Sequence strictly DB → SVC → WIRE (SVC compiles against DB ops; WIRE against SVC
  signatures).

## 7. Test plan (per lane; local fixtures only, zero external network)

Fixtures (R4-mirrored): `127.0.0.1:0` recording stub (`phase41_grant_routes` `spawn_stub`/`github_responder` shape: `/repos/{owner}/{repo}` → `{id:4242,
default_branch:main}`, `/commits/{ref}` → head sha/tree, else 404); temp-git fixture + PATH shim rewriting `https://github.com/owner/repo.git` → local
path (`git -c protocol.file.allow=always`); `SCAN_SERIAL` mutex around snapshot tests; secrets via injected `LocalEncryptedProvider::from_master_key` +
`provider. encrypt` + materialized `tool_connection` bindings (never `"fake-ciphertext"`, never `global_provider`); header assertions on RECORDED stub
`authorization`. In-module worker rig (SVC): `tick_once(&store)` call sites become `tick_once(&store, &deps)` with stub `base_url` + test provider +
`LocalSkillAudit` (or fake audit counting rows); `seed_binding` (`worker:208-238`) gains a connection/grant/tracking variant fn (landed helper signature
kept compiling for deny-only tests, which never reach scan — stub unused there). Happy/seeding tests needing scan (paused-then-active, budget-fill,
policy-flip allow arm, viewer-tolerated, private-project, instance-admin) run against stub+shim; deny tests
(agent/missing/revoked/non-member/scoped-grant) assert stamps without stub hits. Return-value assertions migrate `linked: usize` → `WorkerSweepOutcome`
(row-level assertions — status/last_error verbatim/source_id/source_count/active — PRESERVED; next_sync assertions added per E42-4 where landed tests
re-tick).

- DB (`tests/phase42_store.rs`): pure math rows (refill floor/cap/elapsed>window, refund ceil/missing→0/0-download, effectiveNow monotonic); initial
  reserve (default row insert, charge 512→384MiB, limited at <128MiB AVAILABLE with exact `retry_after_ms` ceil, NO charge on limited, binding-guard
  Conflict on token mismatch/inactive/linked); settle cap at CAP + no-stamp-change; automatic reserve (charge, `retry_after_seconds` ceil,
  token-mismatch Conflict, NULL stamp → now), settle token-guarded cap; claims (binding: future lease skipped, expired reclaimed, due NULL-first order,
  budget LIMIT; due: disabled/non-auto/ unfunded-scope excluded, company-scope + bound-projects-scope included, revision-CAS loser unclaimed,
  `last_attempt_at` set); link (wrong token → `false` row untouched, projects stamp iff scope projects, failure_count reset); stamps (N3/N6 wrong
  token/revision → `false`, lease cleared + count+1 on hit); unchanged stamp (guard + field effects, revision UNCHANGED); find-by-ref (exact/NULL
  tracking, removed excluded, cross-company invisible); admit caps regression (100/1 + 20/project leapfrog, WAIT stamp fields only).
- SVC unit (`skill_source_worker.rs` in-module + `tests/phase42_worker.rs`): E42-4 table row-by-row (incl. automatic-seconds quirk: limited-automatic →
  plain backoff; limited-initial ms honored incl. 1e12→24h cap clamp); E42-10 actor table (UUID board, nil/local-board, trusted/session; limiter keys
  incl. nil divergence pinned); E42-11 precedence verbatim on BOTH arms (agent binding deny, agent source allowed-with-grant / denied-without,
  missing-setup, platform fatal-except tolerated set, policy flip reloads per sweep). True e2e (stub+shim, `phase42_worker.rs`): (1) pinned-secret
  binding happy: Bearer at stub == connection secret, `access_event_lines == 1`, binding ready+source_id+lease NULL, source published (entries ≥1),
  stamp connection=pin/grant NULL, initial bucket charged then settled (refund >0 for small fixture); (2) existing-source link-only: second binding same
  repo → no new revision, linked, projects stamp behavior; (3) Insert-conflict fallback: pre-create source between claim… (simulate via pre-seeded
  source + lookup miss race double — SVC pins lookup arm; conflict arm unit-level if race unseedable, record); (4) due changed head: revision+1, new
  entry/version, lease NULL, `checked==1`; (5) checkCommit unchanged: SAME head → revision + versions unchanged, `next_sync≈now+5min`, failure_count=0,
  audit checked recorded, reserve NOT charged (automatic bytes unchanged), stub saw ONLY `/repos` + `/commits` probes (no download); (6) identity
  mismatch → N6 stamp, `checked==0`, no publish; (7) lease contention: future lease pre-set → second tick claims 0 (both arms); (8) grant-pinned binding
  AND source: error stamp verbatim reconnect, lease NULL, failure+1, next_sync=retryAt, ZERO stub hits with any Authorization, no publish/link (E42-5
  pin); (9) budget drain (mirrors upstream `:258-285`): 4 provider-failing imports drain initial bucket to 0, 5th limited BEFORE provider (stub hit
  count frozen), bindings stamped with honored `retry_after_ms`; (10) provider-None deps: claimed rows stamped `'Skill source worker is unavailable.'`,
  sweep continues to next company.
- WIRE: `main.rs` compiles with spawn after `AppState::new`; smoke = existing boot tests green (no new boot harness invented). MUST STAY GREEN (R4
  counts): worker 11 in-module (rewritten rig, assertions preserved per above), phase38_store 15, phase41_store 2, phase41_grant_routes 6,
  skill_github_auth 20, skill_publish 14, skill_scan_wiring
3. Every lane: `CARGO_HOME=/tmp/pl-cargo-home CARGO_INCREMENTAL=0 cargo clippy -p paperclip-server -p paperclip-db --all-targets -- -D warnings` +
   `cargo fmt --check`; targeted `-p` tests only. Enumeration/catalog unchanged (1616 + new cases; catalog 286/375 — no route added).

## 8. Close-out (coordinator fills at landing)

Outcomes per lane: DB landed (migration 0056 as reserved — the parallel
hexe lane took no migration number; ops `reserve/settle_initial_skill_work`,
`reserve/settle_automatic_skill_work`, `claim_pending_skill_source_bindings`,
`claim_due_company_skill_sources`, `link_claimed_skill_source_binding`,
`write_claimed_skill_source_binding_error`, `write_skill_source_worker_error`,
`stamp_skill_source_scan_unchanged`, `get_company_skill_source_by_repository_ref`;
deletion `process_pending_project_skill_source_bindings`; phase42_store 21
tests; migrated phase32/34 suites green). SVC landed (`SkillWorkerDeps`,
`tick_once(store,&deps)`, generalized stored-actor authorize incl. viewer
deny + empty-id normalization, binding package-fallback flow with HEAD
tracking stamp, due flow with checkCommit probe (identity/sha arms),
oversized guard, per-skill authorize loops, unchanged stamp; phase42_worker
17 tests; worker lib 17). WIRE landed (`main.rs` spawn moved after
`AppState::new`, deps from state, `provider = global_provider(...).ok()`).
Reviews: security 0 HIGH/CRITICAL, F1 MEDIUM (re-pend lease fence) + F2-F4
LOW; correctness F1 MEDIUM (HEAD tracking) + F2/F3 MEDIUM-LOW (oversized
guard, per-skill authorize) + F4-F8 LOW — all fixed at root cause with
mutation-proven tests by the gap-fix lane (incl. the publish-layer
chosen-credential stamp C-F6 reaching worker+routes). Carried from reviews:
S-F4 tick-deadline half LOW (global budget bounds claims; per-scan reader
timeouts bound each scan), C-F2 predicate-level test depth, C-F3
binding-arm loop without a dedicated integrated deny test.
Hexe subscription auth harvest (coordinator-merged per-hunk; lane terminal
exit 20 ESCALATE on sandbox socket binds, patch reviewed hunk-by-hunk):
limiter permit acquired before decrypt per candidate attempt (scan +
probe), fresh credential per attempt, permit matching tightened to
limiter+company+caller, managed-import stamps chosen credentials only
(pref-connection fallback removed), `SecretRow` Debug redaction,
access-event foreign-metadata drop, descriptor-level viewer fence recheck.
Recorded coordinator divergence: the publish stamp keeps an existing
(connection, grant) pin paired (`connection_id` stamped only when the
stored grant is NULL) where upstream `:339` stamps the connection
unconditionally — adopted from the hexe lane as the safe reading; the
gap-fix C-F6 grant-NULL path is unaffected. Socket suites the hexe sandbox
could not run are green here (skill_github_auth 26, skill_github_http 17,
skill_scan_wiring 3, phase41_grant_routes 7, routes_skills_import 33).
Deviations confirmed as landed: (§1 migration 0056, RS `scan_bytes`
always-Some micro-divergence, settle non-atomicity (reserve/settle are
separate short txs, upstream-shaped), E42-12 SVC-side provenance atomicity
gap (link is its own guarded tx), E42-11 assertSource substitution (setup
authorize stands in for the upstream source assert), E42-13
identity-stamp-once shape, E42-14 System-audit divergence (checkCommit
activity logged after the unchanged stamp commits) — plus SVC-recorded:
binding scan package-fallback vs due plain scan per arm bodies, sweep
per-company pending->due->admit-again approximation, Insert
`import_new_skills=true`, conflict-fallback provenance-only, provider-None
branch precedes authorize (E42-9), generic collapsed stamp messages.
BLOCKED carried: E41-8 faithful status (ScanError carrier), E42-11
403-deactivation (denial carrier), B1/B2/B3 (E42-5; Phase 43 head below).
Confirmations: migrations through 0056, catalog 286/375, enumeration 1671
(full suite 1670 passed + 1 runner_spike timing flake isolated-green),
fmt clean, clippy `-p paperclip-server -p paperclip-db` clean, audit 0
vulns (1 allowed chrono RUSTSEC-2026-0543), smokes PASS, scenarios 10/10
at 0.1.44, zero external network.

Phase 43 head = B1 substrate with this ready DDL (SQLite TEXT, `0054` precedent; upstream `tool_access.ts:180-299`): `connection_grants(id TEXT PK,
company_id TEXT NOT NULL REFERENCES companies(id) ON DELETE CASCADE, connection_id TEXT NOT NULL, kind TEXT NOT NULL CHECK(kind
IN('organization','user','agent')), subject_user_id TEXT, subject_agent_id TEXT REFERENCES agents(id) ON DELETE CASCADE, provider_tenant TEXT NOT NULL
DEFAULT '{}', credential_secret_refs TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT 'active' CHECK(status IN('active',
'revoked','expired','needs_reauthorization')), is_default INTEGER NOT NULL DEFAULT 0 CHECK(is_default IN(0,1)), created_by_agent_id TEXT REFERENCES
agents(id) ON DELETE SET NULL, created_by_user_id TEXT, revoked_at TEXT, revoked_by_agent_id TEXT REFERENCES agents(id) ON DELETE SET NULL,
revoked_by_user_id TEXT, last_used_at TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, CHECK((kind='user' AND subject_user_id IS NOT NULL AND
subject_agent_id IS NULL) OR (kind='agent' AND subject_agent_id IS NOT NULL AND subject_user_id IS NULL) OR (kind='organization' AND subject_user_id IS
NULL AND subject_agent_id IS NULL)), CHECK(is_default=0 OR kind='organization'), FOREIGN KEY(company_id,connection_id) REFERENCES
tool_connections(company_id,id) ON DELETE CASCADE, UNIQUE(company_id,id), UNIQUE(connection_id,subject_user_id),
UNIQUE(connection_id,subject_agent_id))`; indexes `(company_id,connection_id)`, `(company_id,subject_user_id)`, `(company_id,subject_agent_id)`; partial
`UNIQUE(connection_id) WHERE is_default=1 AND kind='organization'`. `connection_grant_members(id TEXT PK, company_id TEXT NOT NULL REFERENCES
companies(id) ON DELETE CASCADE, grant_id TEXT NOT NULL, subject_type TEXT NOT NULL CHECK(subject_type='user'), subject_id TEXT NOT NULL, created_at
TEXT NOT NULL, FOREIGN KEY(company_id,grant_id) REFERENCES connection_grants(company_id,id) ON DELETE CASCADE,
UNIQUE(grant_id,subject_type,subject_id))`; index `(company_id,subject_type, subject_id)`. Phase 43 must still open: ownership validation + per-grant
header selection + `github.code` OAuth refresh bodies before pinning the resolver arm.



