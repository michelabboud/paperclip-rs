# Phase 10 contract — bounded cores, one ledger, loud deferrals

Status: ARCHITECT contract for implementation lanes. No code ships
under this document alone; lanes implement, INT integrates,
coordinator gates (section 11).

Base: `VERSION` 0.1.10 at HEAD `14d30c3` (691 workspace tests
green, `docs/reviews/2026-12-09-phase9-review.md:67-70`).
Migrations present: `0001`–`0020`
(`crates/paperclip-db/src/lib.rs:33-108` MIGRATIONS const).
Upstream reference READ-ONLY: `/home/michel/projects/paperclip`
(open bodies there; never edit it, never run its server/DB).

Scope source: `BACKLOG.md:29` (Phase 10 line) and residuals at
`docs/reviews/2026-12-09-phase9-review.md:72-81`. Phase 9
deferred register: `docs/plans/2026-12-09-phase9-contract.md:1099-1146`
(section 10); runner NO-GO: same file `:1060-1077` (section 9).

Research lanes R1–R6 (prior workflow results) supply the pinned
designs below. Where lanes disagreed on migration numbers, this
contract renumbers once (section 3) and every lane proposal
number is superseded. Where a lane left an owner decision open,
section 12 names it loud; no lane may silently resolve it.

## 0. Slice map, budgets, defaults

| Slice | Content | Migration | New routes | Est. added lines |
|---|---|---|---|---|
| S6 | Finance Tier B2 | 0021 | 5 | ~700 |
| S10 | sourceTrust substrate (fused 4-part, conditional) | 0022 | 0 new (writers via existing PATCH surfaces, see S10) | ~900 |
| S1 | Responsibilities core | 0023 | 11 | ~1,600 |
| S2 | Decisions bounded core | 0024 | 8 | ~1,400 |
| S3 | Cases bounded core | 0025 | 8 | ~1,300 |
| S4 | Import/export ONE slice (export-first) | none | 4 | ~800 |
| S5 | Plugin `secrets.resolve` + registry verdict slice | 0026 | 0 new (PUT widening + list fields) | ~900 |
| S8 | Webhook dedup; `none` mode conditional | 0027 (index) | 0 new | ~600 |
| S7 | Skills widening subset + teams preview/install-bounded | 0028 | ~12 | ~1,500 |
| S9 | Runner spike lane (fake-WS handshake only) | none | 1 (connect) | ~1,500 |

Budget meaning: a lane that will exceed its estimate by more
than ~50% stops and reports REDESIGN instead of growing a
bounded slice into a port. Estimates include tests.

Defaults (gates OFF / DENY): `enableResponsibilities` and
`enableCases` default false (section 2.3). Webhook `none`
stays rejected (422) unless section 12 decision D1 records
owner approval. Runner production coordinator stays NO-GO
(section S9.4) regardless of spike PASS. Every deferred
surface answers loud (404/403/422/`-32004`/429 per its
section) or stays absent; fake success is a gate failure.

## 1. Hard rules (owner, all lanes, no exceptions)

1. NEVER destructive commands (no rm/truncate/purge,
   no `git reset`/`clean`/history rewrite). Name blockers
   unresolved instead.
2. Ports: tests bind `127.0.0.1:0` ONLY. Never 3100/10000
   (troll-claimed), never lease a port. The runner spike
   fake WS binds `127.0.0.1:0` only.
3. DB: in-memory/temp SQLite created by the test itself
   ONLY. Never an existing Postgres/Redis/SQLite, never
   `DATABASE_URL`.
4. Tests never execute real vendor CLIs or call real
   model/cloud/provider APIs (quota-windows stays deferred
   loud). Fake executables + loopback stubs on port 0 only.
   No real grok/vendor runs in lanes.
5. Zero new dependencies by default. The single recorded
   exception is the S9 dev-dependency promotion (S9.1),
   live-verified on crates.io sparse index by R5. Any other
   need stops the lane loud; do not add silently.
6. `CARGO_HOME=/tmp/pl-cargo-home` for every cargo run.
7. Lanes do NOT commit / `git add`. Coordinator commits
   after gates (section 11).
8. Evidence: every claim cites `file:line`. Search locates;
   bodies decide.

## 2. Lane ownership and merge order

### 2.1 Exactly one DB lane

Lane L-DB is the ONLY lane editing
`crates/paperclip-db/src/lib.rs` (plus new migration files
`0021`–`0028` under `crates/paperclip-db/migrations/` and the
MIGRATIONS registration at `lib.rs:33-108`). L-DB implements
store ops slice-by-slice in ledger order (section 3) against
the EXACT signatures pinned per slice below. No other lane
touches that file, even for a one-line op. Domain policy
fields for S10 live in `crates/paperclip-db` consumers only;
`crates/paperclip-domain` Company/Project/Issue projections
gain fields only via L-DB-coordinated S10 rows (section S10).

### 2.2 INT exclusivity

Only INT edits: `crates/paperclip-server/src/lib.rs`
(`pub mod` declarations near `:20`, `AppState` at `:48-53`,
`AppState::new` at `:56-68`, `app()` merges at `:98-111`,
`is_auth_exempt` at `:196-240`, `ROUTE_CATALOG` at `:389`),
and `crates/paperclip-server/src/main.rs`. Adapters files
(`crates/paperclip-adapters/src/lib.rs`,
`crates/paperclip-server/src/routes_adapters.rs`) are NOT
edited this phase: the loud `paperclip_runner` arm
(`crates/paperclip-adapters/src/lib.rs:1410-1412`) and the
catalog exclusion (`routes_adapters.rs:29`) stand unchanged.

### 2.3 Shared-file pins (one owner each)

- `crates/paperclip-server/src/routes_environments.rs`
  experimental PATCH widening (`:864-895`, single-key today
  via `reject_only_keys :792`): owned by S1 lane, landed
  BEFORE S3. Pinned body: `{enableManagedSandboxOnly?,
  enableResponsibilities?, enableCases?}`, each bool, at
  least one present else 422, unknown key 422, instance-admin
  gate (`:152`) unchanged. Store
  `set_instance_experimental` (`lib.rs:4993-5041`) unchanged.
  Every IN route of S1/S3 checks its flag FIRST and answers
  404 (`Responsibilities are not enabled` /
  `cases_disabled`) when false. Rust `ApiError`
  (`crates/paperclip-server/src/error.rs:13-27`) has no
  code/remediation fields: message-only envelopes (Phase 9
  precedent), recorded divergence.
- `crates/paperclip-server/src/routes_issues.rs` B1 cost
  block (`:53-90`, helpers `:1113-1146`, gate `:1223`):
  owned by S6 lane only. No other lane edits this file.
- `crates/paperclip-server/src/routes_routines.rs` +
  `crates/paperclip-server/src/services/routines.rs`
  `fire_routine`: owned by S8 lane only.
- `crates/paperclip-server/src/plugin_host.rs`,
  `crates/paperclip-server/src/plugin_worker.rs`,
  `crates/paperclip-server/src/routes_plugins.rs`: owned by
  S5 lane only (dispatch/provider/manifest/PUT hunks).
- `crates/paperclip-server/src/routes_catalog.rs`: owned by
  S7 lane only (teams hunks). Skills list/detail stay as-is.
- S10 read-side edits (`routes_mcp4.rs` document reads,
  `routes_mcp5.rs` heartbeat-context `:76-170`): owned by
  S10 lane only. No other lane edits those read paths.

### 2.4 New files per lane (named; no lane-invented paths)

- S1: `crates/paperclip-server/src/routes_responsibility.rs`,
  `crates/paperclip-server/src/responsibility_bars.rs`.
- S2: `crates/paperclip-server/src/routes_decisions.rs`,
  `crates/paperclip-server/src/services/decision_signing.rs`.
- S3: `crates/paperclip-server/src/routes_cases.rs`.
- S4: `crates/paperclip-server/src/routes_portability.rs`.
- S5: `crates/paperclip-server/src/plugin_secrets.rs`.
- S7: `crates/paperclip-server/src/routes_skills.rs`.
- S9: `crates/paperclip-server/src/runner_proto.rs`,
  `crates/paperclip-server/src/routes_runner.rs`,
  `crates/paperclip-server/tests/runner_spike.rs`.
- S10: `crates/paperclip-server/src/services/trust_preset.rs`.

INT registers every new module (declarations, `app()`
merges, ROUTE_CATALOG rows) in one integration step.

### 2.5 Merge order

L-DB ops land in ledger order. Server lanes may write
handlers against pinned signatures before ops land, but the
workspace must compile green at INT integration; a lane
whose ops have not landed reports BLOCKED-BY-LDB, never
invents a local stub store. INT merges: S6 → S10 (if gated
in, section 12 D2) → S1 → S2 → S3 → S4 → S5 → S8 → S7 → S9.
S3 closes only after S10 lands OR after S10 is recorded
DEFER-LOUD under D2 (section S3.3); never both claims.

## 3. Migration ledger (pinned once; lanes never renumber)

Applied in order on fresh in-memory SQLite; registration in
`crates/paperclip-db/src/lib.rs:33-108` by L-DB only. Postgres
live proof for `0006`–`0028` stays DEFERRED loud (no owned
instance authorized; `BACKLOG.md:29` owned-instance scope).

| # | File | Slice | Content |
|---|---|---|---|
| 0021 | `0021_finance_events.sql` | S6 | `finance_events` table + indexes |
| 0022 | `0022_trust_policy_columns.sql` | S10 | `projects.execution_workspace_policy`, `issues.execution_policy` TEXT columns |
| 0023 | `0023_responsibilities.sql` | S1 | `responsibility_areas`, `responsibilities`, `responsibility_links` |
| 0024 | `0024_decisions.sql` | S2 | `decision_bundles`, `decisions`, `decision_target_issues` (no executions table) |
| 0025 | `0025_cases.sql` | S3 | `cases`, `case_issue_links`, `case_events`, `case_access_sources` |
| 0026 | `0026_company_secret_bindings.sql` | S5 | `company_secret_bindings` |
| 0027 | `0027_routine_run_idempotency.sql` | S8 | partial-unique index on `routine_runs` |
| 0028 | `0028_company_skill_widening.sql` | S7 | `company_skills` widening + `company_skill_stars`, `company_skill_comments`, `company_skill_versions` (slim) |

Superseded lane proposals (recorded so no lane re-derives
them): R1 proposed responsibilities=0022/decisions=0023;
R2 proposed cases=0022; R3 proposed bindings=0022/webhook
dedup=0023; R4 proposed skills=0022; R6 proposed
sourceTrust=0022. All are renumbered by this table. 0021
finance was reserved at
`docs/plans/2026-12-09-phase9-contract.md:212` and stays
first. If S10 defers loud under D2, 0022 is simply not
created this phase and 0023–0028 keep their numbers (gaps
in a landed ledger are forbidden; a skipped number with no
file and no registration row would mislead the gate at
`lib.rs:33` — INT then renumbers 0023+ down by one BEFORE
any lane starts, recording the change here; after any lane
starts, numbers are frozen).

House style: TEXT ids/timestamps, `*_json` TEXT payloads,
partial-unique precedent (`0017_environments_hardening.sql`,
`0020_issue_reference_mentions.sql`). Money is i64
sub-cents only (S6); responsibility metrics are the one
recorded REAL exception (S1.4).

---

## S6. Finance Tier B2 (0021, standalone lane)

Base evidence: Phase 9 B2 design
`docs/plans/2026-12-09-phase9-contract.md:1043-1052`; B1
money pin same file `:968-974` (i64 sub-cents at 10^-7,
`amountCentsExact` 7-fraction-digit string authoritative,
`amountCents` f64 display only). Upstream schema
`/home/michel/projects/paperclip/packages/db/src/schema/finance_events.ts:13-41`;
service `.../server/src/services/finance.ts:40-181`.

### S6.1 Migration 0021

`finance_events`: `id TEXT PK, company_id TEXT NOT NULL
REFERENCES companies(id) ON DELETE CASCADE, agent_id TEXT
NULL REFERENCES agents(id), issue_id TEXT NULL REFERENCES
issues(id) ON DELETE SET NULL, project_id TEXT NULL
REFERENCES projects(id), goal_id TEXT NULL REFERENCES
goals(id), heartbeat_run_id TEXT NULL REFERENCES
heartbeat_runs(id), cost_event_id TEXT NULL REFERENCES
cost_events(id), idempotency_key TEXT NULL, receipt_hash
TEXT NULL, billing_code TEXT NULL, description TEXT NULL,
event_kind TEXT NOT NULL, direction TEXT NOT NULL DEFAULT
'debit', biller TEXT NOT NULL, provider TEXT NULL,
execution_adapter_type TEXT NULL, pricing_tier TEXT NULL,
region TEXT NULL, model TEXT NULL, quantity INTEGER NULL,
unit TEXT NULL, amount_sub_cents BIGINT NOT NULL
CHECK(amount_sub_cents>=0)` (precedent
`crates/paperclip-db/migrations/0001_phase1.sql:405,409`),
`currency TEXT NOT NULL DEFAULT 'USD', estimated INTEGER
NOT NULL DEFAULT 0` (encoding PINNED here: INTEGER 0/1;
closes R4 unresolved (4)), `external_invoice_id TEXT NULL,
metadata_json TEXT NULL, occurred_at TEXT NOT NULL,
created_at TEXT NOT NULL`. Indexes: UNIQUE
`(company_id,idempotency_key)`; `(company_id,occurred_at)`;
`(company_id,biller,occurred_at)`;
`(company_id,event_kind,occurred_at)`;
`(company_id,direction,occurred_at)`;
`(company_id,heartbeat_run_id)`;
`(company_id,cost_event_id)` (upstream `:44-68`).

### S6.2 Store ops (L-DB, beside B1 ops `lib.rs:2309+`)

```rust
pub async fn record_finance_event(&self, company_id: Uuid, input: &Value) -> StoreResult<Value>
pub async fn finance_summary(&self, company_id: Uuid, from_rfc3339: &str, to_rfc3339: &str) -> StoreResult<Value>
pub async fn finance_by_biller(&self, company_id: Uuid, from_rfc3339: &str, to_rfc3339: &str) -> StoreResult<Value>
pub async fn finance_by_kind(&self, company_id: Uuid, from_rfc3339: &str, to_rfc3339: &str) -> StoreResult<Value>
pub async fn list_finance_events(&self, company_id: Uuid, from_rfc3339: &str, to_rfc3339: &str, limit: i64) -> StoreResult<Value>
```

`record_finance_event` ports `finance.ts:40-77`: enums
(14 kinds `packages/shared/src/constants.ts:1020-1035`,
directions `:1038`, units `:1041-1053`);
`execution_adapter_type` validated against the Rust
built-in adapter list (`crates/paperclip-domain/src/lib.rs:355`
BUILT_IN_ADAPTER_TYPES) else 422 (closes R4 unresolved
(5)); money via B1 scaler (`lib.rs:413`), negative rejected
(`packages/shared/src/accounting.ts:4`), above `i64::MAX`
loud-rejected 422 (recorded divergence vs upstream
`numeric(24,7)`; closes R4 unresolved (7) as contract pin,
owner-visible in review); `receipt_hash` =
sha256 over recursively key-sorted canonical JSON
(`server/src/services/receipt-fingerprint.ts:3,10`) via
existing `sha2` (`Cargo.toml:38`); idempotency: same
`(company,key)` + same hash returns existing row, different
hash `StoreError::Conflict` (`finance.ts:48-55`); unique-
violation race re-reads and compares (no PG row lock;
`accounting-transaction.ts:11-22` divergence recorded);
belongs-to-company checks for agent/issue/project/goal/
heartbeat_run/cost_event (`finance.ts:56-61`), cross-company
`NotFound`; INSERT + `log_activity` (`lib.rs:2612`)
`finance_event.reported` (`finance.ts:71-75`). Client-set
`metadata.source='provider_cost_report'` is REJECTED 422
on POST (server-forced source; hiding vector closed, R6
finance pin). Summary/by-biller/by-kind exclude
provider_cost_report rows via
`json_extract(metadata_json,'$.source') IS NOT
'provider_cost_report'` and surface them only in the signed
`providerReported` bucket (`finance.ts:80-82,87-171`).

### S6.3 Routes (S6 lane, `routes_issues.rs` B1 block)

- `POST /api/companies/{cid}/finance-events` — gate
  `require_board_company` (`routes_issues.rs:1223`),
  board-only (upstream `assertBoard`,
  `server/src/routes/costs.ts:210-213`); strict body port
  of `packages/shared/src/validators/finance.ts:5-34`
  (`occurredAt` RFC3339 required); 201.
- `GET /api/companies/{cid}/costs/finance-summary`,
  `.../finance-by-biller`, `.../finance-by-kind`,
  `.../finance-events?period&from&to&limit` — reuse
  `parse_cost_range`/`parse_cost_limit` (`:1113-1146`).
  Gate PINNED board-only for all reads. Recorded stricter
  divergence: upstream reads use `access.decide
  company_scope:read` (`costs.ts:152-160`); Rust has no
  access-decide substrate and B1 precedent is board-only
  (`routes_issues.rs:1228+`).

Money out: `amountCentsExact` string + `amountCents` f64
(B1 pin). CLI finance verbs DEFER loud (Phase 9 deferral
stands). Tests: idempotent replay same/diff hash,
provider_cost_report exclusion + bucket, multi-currency
pivot, belongs 422s, agent POST/GET 403, negative/overflow
422, client-set source 422 — in-memory SQLite only.

---

## S10. sourceTrust substrate — fused 4-part slice ONLY (0022, conditional)

Verdict carried from R6: ship ONLY as one fused slice
(columns+writers, snapshot retain-writer with overwrite,
stamping, reader-relative redaction) or re-DEFER loudly.
Columns or writers alone are INERT-DEAD-CODE claiming
quarantine (`docs/reviews/2026-12-09-phase9-review.md:28-30`
fear) and worse: stamped-but-unredacted is an active leak.
This slice starts only if decision D2 (section 12) records
the writer-authz pin below; otherwise 0022 is not created
(section 3 renumber rule) and S3 proceeds on its recorded
company-gate divergence. Never split the four parts across
lanes or phases.

Upstream chain (opened by R6): policy columns
`packages/db/src/schema/projects.ts:36`,
`packages/db/src/schema/issues.ts:92`; five-source resolver
`server/src/services/trust-preset-resolver.ts:283-348`;
retain-writer `server/src/services/run-trust-preset.ts:17-70`;
state resolver `server/src/services/source-trust.ts:102-189`;
stamping `server/src/services/document-source-trust.ts:29-136`;
reader-relative projections
`server/src/services/heartbeat/task-context.ts:110-118`,
runner tool authority `:3181-3190`, case context `:135`.

### S10.1 Part (i): columns + board-gated writers (0022)

`ALTER TABLE projects ADD COLUMN execution_workspace_policy
TEXT NULL; ALTER TABLE issues ADD COLUMN execution_policy
TEXT NULL;` Rust today has neither (zero-hit grep
`executionPolicy` in `crates/`; DDL
`crates/paperclip-db/migrations/0001_phase1.sql:109-126,160-207`).
`issues.source_trust` (upstream `issues.ts:107`) is
EXPLICITLY DEFERRED loud (closes R6 unresolved (2) as
defer: column without issue-stamping writers is inert;
documents already carry `source_trust`,
`0010_issue_documents.sql:17`).
Writers: execution-policy keys accepted ONLY on board
actor writes to projects/issues through existing PATCH
surfaces; agent actors setting either key → 403 (closes
R6 unresolved (1) as contract pin: policy-writer authz =
board-only, owner ratification via D2). No new route.

Store ops (L-DB):
`pub async fn get_project_execution_policy(&self, project_id: Uuid) -> StoreResult<Option<Value>>`
`pub async fn get_issue_execution_policy(&self, issue_id: Uuid) -> StoreResult<Option<Value>>`
`pub async fn set_project_execution_policy(&self, company_id: Uuid, project_id: Uuid, policy: &Value) -> StoreResult<Value>`
`pub async fn set_issue_execution_policy(&self, company_id: Uuid, issue_id: Uuid, policy: &Value) -> StoreResult<Value>`

### S10.2 Part (ii): snapshot retain-writer with overwrite

Rust hazard (R6 verified): run creation binds CALLER
payload verbatim into `context_snapshot`
(`crates/paperclip-db/src/lib.rs:1777-1795` via
`enqueue_wakeup_inner :1693-1797`). New server-side writer
(S10 lane pure resolver in `services/trust_preset.rs`,
persistence via L-DB op below) runs at run creation/
dispatch: resolves preset from the five sources, merges
EXISTING snapshot policy (`run-trust-preset.ts:40-44`),
persists via overwrite semantics (server sets
`contextSnapshot.executionPolicy`; any caller-supplied
`executionPolicy` key in the wakeup payload is STRIPPED
before persist, never merged). Standard-preset runs write
nothing extra (upstream `:49-64`).

Store op (L-DB):
`pub async fn stamp_run_execution_policy(&self, run_id: Uuid, policy: &Value) -> StoreResult<()>` // UPDATE heartbeat_runs SET context_snapshot = json overwrite of executionPolicy key, scoped run+company
`pub async fn get_run_context_snapshot(&self, run_id: Uuid) -> StoreResult<Option<Value>>`

### S10.3 Part (iii): stamping at writes

Document/comment writes stamp `source_trust` server-side
from the run snapshot (never body-supplied key; body key
→ stripped). Today Rust writes always NULL
(`routes_mcp4.rs:839-841`) and reads pass through
unredacted (`:385-406,684-780`) — safe only because NULL.
Stamping lands in the same slice as redaction (S10.4);
neither ships alone.

### S10.4 Part (iv): reader-relative redaction

Heartbeat-context read (`routes_mcp5.rs:76-170`, today raw
behind company gate `:88`) and document reads
(`routes_mcp4.rs:385-406`) redact body/title for readers
whose preset is not `low_trust_review`, mirroring upstream
projections above. Reader identity plumbing (run/agent
trust context on the read) is part of this slice; a
company-gate-only read does not satisfy it. Upstream
explicit-passthrough self-trust
(`source-trust.ts:41-43`) is REFUSED (Phase 9 contract
`:632-635` stands).

Tests: caller-forged `executionPolicy` stripped; agent
policy-write 403; stamped document invisible (redacted)
to standard reader, visible to low_trust_review reader;
unverified run fail-closed. If any part cannot land, the
whole slice reports DEFER-LOUD and 0022 is not created.

---

## S1. Responsibilities core (0023)

Upstream: schema
`/home/michel/projects/paperclip/packages/db/src/schema/responsibilities.ts:23-172`;
routes `server/src/routes/responsibilities.ts:76-603`, areas
`server/src/routes/responsibility-areas.ts:87-188`; service
`server/src/services/responsibilities.ts:153-1785`; bars
`packages/shared/src/responsibility-bars.ts:82-802`;
validators `packages/shared/src/validators/responsibility.ts:42-220`;
flag default `packages/shared/src/validators/instance.ts:88`,
disabled envelope `server/src/services/responsibilities-disabled.ts:18-19`.

### S1.1 Routes IN (board-write pin; flag check FIRST, section 2.3)

`GET/POST /api/companies/{cid}/responsibility-areas`
(routes `:87,:95`), `PATCH/DELETE /api/responsibility-areas/{id}`
(`:128,:149`), `GET /api/companies/{cid}/responsibilities`
(`:275`, bounded shape S1.3), `POST` same (`:287`, board-only),
`GET /api/responsibilities/{id}` (`:331`), `PATCH` same
(`:338`, board-only), `DELETE` same (`:386`, board-only),
`POST /api/responsibilities/{id}/links` (`:417`),
`DELETE /api/responsibilities/{id}/links/{linkId}` (`:442`).

DEFER-LOUD (no route/table/success): `POST .../file` (`:471`),
`POST .../unfile` (`:515`), `POST .../delegate` (`:533`;
needs `tasks:assign` decide + wakeup `:542-592`),
`GET .../responsibility-links/lookup` (`:596`), overview
totals/looseWork (`services/responsibilities.ts:1204-1255`),
detail embeds (`:1257-1371`), `computeRollups` (`:723-862`),
metric history, agent dashboard versioning, agent
confirmation-card deletes, ALL agent writes incl.
metric-report-only PATCH (`:1520-1534`). Reason: Rust
`Actor::Agent` has no `onBehalfOfUserId`
(`crates/paperclip-server/src/auth.rs:82-118`) and no
directed-run proof (`agent-person-authz.ts:18-52` needs
`contextSnapshot` wakeCommentIds; domain `HeartbeatRun`
`crates/paperclip-domain/src/lib.rs:679-704` lacks the
field). Re-entry: Actor onBehalf fields + directed-run
resolver + agent-changes versioning (own contract).

### S1.2 Authz pins

`owner_user_id := Actor::Board.user_id.to_string()`;
LocalImplicit nil-UUID string (`auth.rs:321-328`) pinned
deterministic (recorded divergence). Requested
`ownerUserId` mismatch → 404 (`responsibility-owner.ts:7-15`).
Board writes require row owner == actor else 403
`Only the person who owns this responsibility can change it`
(`routes/responsibilities.ts:140-144`; helper `:76-78`).
Agent reads: company-scoped via `require_company`
(`auth.rs:134-181`) with explicit ownerUserId (list) or any
owner row in own company (get/link-list) — DELIBERATE
bounded divergence (upstream `dashboardOwner` would 403
non-directed agents), flagged for owner ratification
(section 12 D3). Agent writes → 403 loud before store.
No `company_scope:read` access-service check exists in
Rust; recorded divergence.

### S1.3 Bodies, pure port, response shapes

Strict bodies (unknown key → 422, house `reject_only_keys`
`routes_environments.rs:792` precedent): area create
`{title 1..200, description?, sortOrder, status
proposed|active, source manual|onboarding}`
(`validators:203-211`); area update (`:215-220`);
responsibility create (`validators:42-86`) MINUS
`areaTitle` (present → 422 deferred; upstream atomic
inline-create `routes:296-314` deferred to avoid non-
atomic two-step) MINUS `ownerUserId` (present-and-mismatch
→ 404); whole-bar refine when any metric key present
(`validators:91-104`); update (`validators:125-164`) MINUS
`areaTitle`; link exactly-one target (`validators:174-177`).

NEW `responsibility_bars.rs` pure port (S1 lane):
`RESPONSIBILITY_BAR_TEMPLATES` (`bars:82-146`),
`resolveResponsibilityMetricKind` (`:160-163`),
`responsibilityBarIssues` (`:473-509`),
`normalizeResponsibilityBar` (`:780-802`),
`normalizeResponsibilityReading` (`:463-467`),
`responsibilityBarMissingForActive` (`:541-552`),
attainment/health (`:184-231`, threshold 0.75 `:687`),
`mergeBarPatch` board semantics (`svc:590-661`),
`assertCanBeActive` (`svc:1554-1558,564-575`). PATCH also
sets `confirmed_at` on first active (`svc:1572`),
`metric_updated_at` on reading (`svc:1568-1571`); older-
reading branch (`svc:1582-1589`) unreachable bounded
(readingAt always now) — noted in code.

Shapes (recorded divergences vs upstream rollup/detail):
rows = camelCase `toResponsibility` (`svc:153-166`,
effective metricKind resolved) PLUS additive `health` +
`attainment`; list `{ownerUserId, areas, responsibilities,
proposed}` NO totals/loose/rollup; detail row +
`area:{id,title,status}|null` + `links` NO embeds;
create/update row (201/200) NO rollup; link POST
`{link}` 201 created / 200 existing (`routes:434-439`);
unlink returns removed row; area DELETE
`{...area, movedResponsibilities:n}` (`areas:187`);
activity via `log_activity` (`lib.rs:2612`), upstream
action strings (`routes:226-256`).

### S1.4 Migration 0023 + store ops (L-DB)

Tables per `schema:23-172`: areas (partial title-unique
`(company,owner,lower(title)) WHERE status<>'archived'`),
responsibilities (single-col area FK ON DELETE SET NULL;
composite owned-area FK `:106-110` NOT declared — owner
invariant enforced in store, recorded divergence; metric
REAL columns pinned portable f64 — money-float ban does
not apply), links (exactly-one CHECK `:167-170`, 4 partial
uniques `:151-162`). FK targets exist: companies/agents/
projects/issues/routines `0001_phase1.sql:29,63,109,160,468`,
skills `0014_company_skills.sql:6`.

```rust
pub async fn list_responsibility_areas(&self, company_id: Uuid, owner_user_id: &str, include_archived: bool) -> StoreResult<Vec<Value>>
pub async fn get_responsibility_area_in_company(&self, company_id: Uuid, owner_user_id: &str, area_id: Uuid) -> StoreResult<Option<Value>>
pub async fn create_responsibility_area(&self, company_id: Uuid, owner_user_id: &str, title: &str, description: Option<&str>, sort_order: i64, status: &str, source: &str, proposed_by_agent_id: Option<Uuid>) -> StoreResult<(Value, bool)>
pub async fn update_responsibility_area(&self, company_id: Uuid, area_id: Uuid, patch: &Value) -> StoreResult<Value>
pub async fn remove_responsibility_area(&self, company_id: Uuid, area_id: Uuid, move_to: Option<Uuid>) -> StoreResult<Option<Value>>
pub async fn activate_responsibility_area_if_proposed(&self, company_id: Uuid, owner_user_id: &str, area_id: Uuid) -> StoreResult<Option<Value>>
pub async fn list_responsibilities(&self, company_id: Uuid, owner_user_id: &str, include_let_go: bool) -> StoreResult<Vec<Value>>
pub async fn get_responsibility(&self, id: Uuid) -> StoreResult<Value>
pub async fn create_responsibility(&self, company_id: Uuid, owner_user_id: &str, input: &Value) -> StoreResult<Value>
pub async fn update_responsibility(&self, company_id: Uuid, id: Uuid, set: &Value) -> StoreResult<Value>
pub async fn remove_responsibility(&self, company_id: Uuid, id: Uuid) -> StoreResult<Option<Value>>
pub async fn list_responsibility_links(&self, responsibility_id: Uuid) -> StoreResult<Vec<Value>>
pub async fn link_responsibility(&self, company_id: Uuid, responsibility_id: Uuid, target_kind: &str, target_id: Uuid) -> StoreResult<(Value, bool)>
pub async fn unlink_responsibility(&self, responsibility_id: Uuid, link_id: Uuid) -> StoreResult<Option<Value>>
```

Tests: flag-off 404 default + setter round-trip; board
owner CRUD matrix (cross-owner 403, cross-company 404);
agent write 403 / agent company-read; bar matrix (kind-
change clears, percentage 0–100, range bounds, yes_no
bool reading, active-completeness 422s); link exactly-one
+ idempotent relink 201/200 + unlink 404.

---

## S2. Decisions bounded core (0024)

Upstream: schema
`/home/michel/projects/paperclip/packages/db/src/schema/decisions.ts:20-121`;
routes `server/src/routes/decisions.ts:23-207`; service
`server/src/services/decisions.ts:64-789`; signing
`server/src/services/decision-signing.ts:6-165`; expiry
`server/src/services/decision-expiry.ts:12-26`;
continuations `server/src/services/decision-continuations.ts:10-13`;
effect union `packages/shared/src/types/decision.ts:14-88`.

Honesty verdict (R1): core = create (HMAC-signed spec +
provenance + snapshots-existence) + verify-on-decide/
dismiss + stats + lazy-expire-on-decide. Effects
execution, continuations delivery, expiry sweep, archive
proposals DEFERRED LOUD. Decide records the board choice
honestly: status decided, chosen/inputValues/decidedBy
stored, `execution_status` stays NULL (never fake
running/succeeded), `metadata.effectsDeferred=true`,
response `executions=[]`. Upstream execution lifecycle
(`svc:691-693,729-734`) divergence recorded.
`continuationPolicy` accepted+stored but
`continuationPending` NEVER set bounded (ready predicate
`continuations:10-13` can never fire without terminal
execution) + `metadata.continuationDeferred=true` recorded.

### S2.1 Routes IN / OUT

IN: `POST /api/companies/{cid}/decisions` (`routes:139`),
`POST /api/companies/{cid}/decision-bundles` (`:144`),
`GET /api/companies/{cid}/decisions` (`:149`, board-only,
limit max 100 `:151`), `GET .../decisions/stats` (`:165`),
`GET /api/decisions/{id}` (`:175` → row + `executions[]`),
`POST /api/decisions/{id}/decide` (`:182`),
`POST /api/decisions/{id}/dismiss` (`:191`),
`POST /api/decisions/{id}/cancel` (`:197`).
OUT loud: `POST .../decision-archive-proposals` (`:56-138`;
needs attentionService + retention — no Rust substrate).

Authz: create/bundle `require_company` (404 cross-company,
`auth.rs:148-181`) THEN Agent with `run_id Some` else 403
`Agent run context required` (`routes:43-46,:141`; API-key
agents `run_id None` `auth.rs:102-116` correctly 403).
List board-only (`routes:150`). Stats board|agent, agent
forced own origin (`:169-173`). Get-one board|agent,
agent origin-only else 403 (`:179`). Decide/dismiss
board-only; `decided_by` = Board user_id string,
LocalImplicit → literal `local-implicit-board`
(`routes:50` mirror pin). Cancel board|agent, agent
origin-only (`svc:747`).

### S2.2 Create/decide/dismiss/cancel pins (handler order)

Create: strict bodies (`routes:23-41`: title 1..500, body
≤100k, options/inputs validated to DecisionOption/Effect
shapes bounded subset — effect type enum + required fields
per type, unknown type 422; `types:14-88`) → provenance
`get_run_provenance` (run exists, company+agent match else
403 `Decision provenance requires the origin run`
`svc:148`; `issue_id NULL` → 422 `Origin run is not issue-scoped`
`svc:150`) → open-cap `count_open_decisions < env
PAPERCLIP_DECISIONS_OPEN_CAP` (default 50) else 429
(`svc:230-232`) → `expiresAt` default now+7d, must be in
(now, now+30d] else 422 (`svc:233-234`) → target existence
via `get_issue` (`lib.rs:901`) else 422 (`svc:181`);
per-action `authz.decide` intersection (`svc:184-189`)
DEFERRED recorded divergence (no Rust authorizationService;
effects deferred so no authority is exercised) → snapshots
`{status,assigneeAgentId,assigneeUserId,updatedAt}`
(`svc:201-203`; descendant fields deferred with
cancel_tree effects) → idempotency equivalence
(`svc:218-227`; clash different payload → 409) → sign spec
`{decisionId,options,targetSnapshots}` (`svc:64-66,:248`)
→ insert (+target rows; bundles loop `svc:783-789`, max 50
`routes:34`) in one tx; PG advisory lock (`svc:210-212`)
replaced by partial-unique arbiter (`schema:80-82`), recorded.

Decide (`svc:705-742` order): load 404 → verify else 403
`Decision signature verification failed` (`:711`) → replay
(same key+same user OR same option+inputValues+same user
→ return row + `executions[]`, no effects; `:712-720`) →
status≠open 409 `decision_already_resolved` → expired →
`expire_decision_if_due` + 409 `decision_expired`
(`:722-725`; `expiry.ts:15-20` minus continuation) →
unknown option 422 → inputs required/maxLength 422 →
conditional claim `WHERE status='open'` setting decided
fields + metadata (`effectsDeferred`, `continuationDeferred`
when wake policy) → activity `decision.decided`
(`svc:737-740`). Dismiss: verify (`:769`) → empty-effect
option → decide path dismissed (`:770-771`) else claim
`chosen=dismissed` + metadata (`:772-774`, execution NULL).
Cancel: NO verify (upstream-correct `svc:744-765`),
already-cancelled idempotent return (`:748-751`), open→
cancelled claim + reason; board cancellers stamp
decidedBy/At (`:755`).

List: filters status|bundleId|targetIssueId(via join)|
originAgentId, limit default 50 max 100 (`routes:151`;
id tiebreak recorded); rows + `targetChanged{id:bool}`
direct-targets only (`svc:333-343` bounded); NO executions
enrichment. Stats full port (`svc:349-401`; dismissed =
`chosen='dismissed'` OR metadata dismissed `:377`).

Signing-key storage PINNED: env
`PAPERCLIP_DECISION_SIGNING_SECRET` (trimmed, ≥32 chars
else BOOT FAIL; unset/empty → file) else
`<Config.paperclip_home>/secrets/decision-signing.key`
(`crates/paperclip-server/src/config.rs:82,190`; sibling of
`master.key` `services/secrets.rs:90-97`, mirroring upstream
`decision-signing.ts:9-11`). File: 32 random bytes base64
(upstream `:97`), 0600 tmp + hardlink publish (reuse
`secrets.rs:229-281` helper; S2 lane extracts shared helper,
INT-coordinated), dir 0700-attempt. HMAC key = secret UTF-8
string (upstream `:158`). Permissions posture: Rust
best-effort tighten (`secrets.rs:292-306`) vs upstream
fail-loud owner/mode (`decision-signing.ts:13-64`) —
recorded divergence, consistent with Rust precedent. Boot:
resolve once fail-fast (mirror `:144-146`), store `String`
on `AppState` (`lib.rs:48-64` via INT, section 2.2), NEVER
OnceLock (`BACKLOG.md:19`). Canonicalizer: manual recursive
key-sorted serializer (`decision-signing.ts:148-155`) +
`decision-spec-v1.<hex>` (`:157-159`), verify length-check
+ `subtle` ct_eq (`:161-165`; precedent `auth.rs:430`).
Zero new deps: `hmac`/`sha2`/`subtle`/`getrandom`/`dirs`
already in tree (`Cargo.toml:38-44`,
`crates/paperclip-server/Cargo.toml:21-39`). Float parity:
signed keys carry strings/ints/bools only
(`types/decision.ts:14-88`); metadata outside spec —
manual sort, never `serde_json` Map order (R1 unresolved
2/3 closed as pins; golden vectors proven by in-lane
round-trip/tamper tests, upstream test `:16-30` has none).

### S2.3 Migration 0024 + store ops (L-DB)

`decision_bundles` (`schema:20-35`); `decisions`
(`schema:40-64` TEXT house style: options/inputs/
input_values/target_snapshots/metadata `_json`;
`signed_spec TEXT NOT NULL`; `expires_at TEXT NOT NULL`;
indexes company_status_expires, bundle, origin_issue;
partial unique `(company_id,idempotency_key) WHERE NOT
NULL`; running/open-expiry/continuation partial indexes
`schema:72-77` OMITTED bounded — workers deferred,
recorded); `decision_target_issues` (`schema:89-92`
PK(decision,issue)). NO `decision_effect_executions`
table (Phase 9 deferred-table precedent).

```rust
pub async fn get_run_provenance(&self, run_id: Uuid, company_id: Uuid, agent_id: Uuid) -> StoreResult<Option<(Option<Uuid>, Option<String>)>>
pub async fn create_decision_bundle(&self, company_id: Uuid, origin_agent_id: Uuid, origin_issue_id: Uuid, origin_run_id: Uuid, title: &str, summary: &str) -> StoreResult<Value>
pub async fn create_decision(&self, id: Uuid, company_id: Uuid, bundle_id: Option<Uuid>, origin_agent_id: Uuid, origin_issue_id: Uuid, origin_run_id: Uuid, rule_key: Option<&str>, title: &str, body: &str, options: &Value, inputs: Option<&Value>, expires_at: &str, idempotency_key: Option<&str>, signed_spec: &str, target_snapshots: &Value, continuation_policy: &str, metadata: &Value, target_issue_ids: &[Uuid]) -> StoreResult<Value> // `id` first: Phase 10 gap-fix amendment — caller generates the id and signs the spec over it before insert (upstream order), so the signed decisionId matches the row id
pub async fn get_decision(&self, id: Uuid) -> StoreResult<Value>
pub async fn get_decision_by_idempotency_key(&self, company_id: Uuid, key: &str) -> StoreResult<Option<Value>>
pub async fn count_open_decisions(&self, company_id: Uuid, origin_agent_id: Uuid) -> StoreResult<i64>
pub async fn list_decisions(&self, company_id: Uuid, status: Option<&str>, bundle_id: Option<Uuid>, target_issue_id: Option<Uuid>, origin_agent_id: Option<Uuid>, limit: i64) -> StoreResult<Vec<Value>>
pub async fn claim_decision_decide(&self, id: Uuid, option_id: &str, input_values: &Value, decided_by_user_id: &str, decide_idempotency_key: Option<&str>, dismissed: bool, dismiss_reason: Option<&str>, metadata: &Value) -> StoreResult<Value>
pub async fn claim_decision_dismiss(&self, id: Uuid, decided_by_user_id: &str, dismiss_reason: Option<&str>, metadata: &Value) -> StoreResult<Value>
pub async fn claim_decision_cancel(&self, id: Uuid, decided_by_user_id: Option<&str>, cancel_reason: Option<&str>, metadata: &Value) -> StoreResult<Value>
pub async fn expire_decision_if_due(&self, id: Uuid, now_rfc3339: &str, metadata: &Value) -> StoreResult<bool>
pub async fn decision_stats(&self, company_id: Uuid, origin_agent_id: Option<Uuid>, since: Option<&str>) -> StoreResult<Value>
```

Tests: provenance 403/422, cap 429, expiry window 422,
idempotency replay/conflict 409, tampered signedSpec →
decide/dismiss 403 (direct DB tamper), decide replay
same-user idempotent + different-user 403, lazy-expire
409, stats buckets incl. dismissed/expired, cancel
origin-only + idempotent re-cancel; signing: short-env
boot fail, file 0600 + hardlink race reuse, env-after-file
verify continuity, canonical key-order invariance.

---

## S3. Cases bounded core (0025)

Upstream: schema
`/home/michel/projects/paperclip/packages/db/src/schema/cases.ts:25-247`;
routes `server/src/routes/cases.ts:82-1744`; schemas
`server/src/routes/cases-schemas.ts:4-95`; access
`server/src/services/case-access.ts:20-179`; gate error
`server/src/services/cases-disabled.ts:4,23-28`, flag default
`server/src/services/instance-settings.ts:275,339`.

Rust gap (R2 verified): zero cases substrate; shared
`documents` table exists (`0010_issue_documents.sql:8-41`)
with issue links only; annotations issue-owner-only
(`0019_document_annotations.sql:13`); NO labels table, NO
assets/storage service, NO workflows/handoffs tables.

### S3.1 Migration 0025 + routes IN (exactly 8)

Tables: `cases` (cols `schema:25-67` MINUS
`work_issue_id/workflow_id/phase/handoff_version`),
`case_issue_links` (`:69-87`), `case_events` (`:89-130`,
16-kind CHECK `:107-127` kept whole — kinds are data, not
surface), `case_access_sources` (`:184-195`, table only,
see S3.2). DEFER tables loud: `case_documents`,
`case_labels`, `case_attachments`, `case_handoffs`
(no labels/assets/workflows substrate).

Routes (all flag-gated FIRST, section 2.3;
`enableCases` widening is a hard prerequisite — without
it every case route 404s `cases_disabled`):
`POST /api/companies/{cid}/cases` upsert-by-
`(company,caseType,key)` (`cases.ts:677-768`; existing →
update+`updated` event+200 `:704-731`, else insert with
identity `max(caseNumber)+1`, prefix from
`company.issuePrefix` (`:403-420,733-764`) → 201; PG
advisory lock (`:89-92`) replaced by UNIQUE arbiters +
identity retry inside tx, recorded);
`GET /api/companies/{cid}/cases/types` (`:770-785`);
`GET /api/companies/{cid}/cases` bounded subset
(type/status/project/q/parent/limit/offset/sort
updated|created|title; label filter, includeAncestors,
groupBy DEFER loud — PIN: present-unsupported query keys
→ 422 loud, never silent-empty; `:787-879`);
`GET /api/cases/{id}` (`:1636-1650` minus deferred embeds:
documents/attachments/taskRollup/workIssue/workflow/
pendingHandoff emitted absent/null — recorded divergence
vs `loadCaseDetail :446-522`);
`PATCH /api/cases/{id}` (`:1652-1744`; `labels`/`labelIds`
in body → 422 loud until labels table exists; completedAt
on done|cancelled `:422-425`);
`POST /api/cases/{id}/links` (`:1398-1447`; company issue
check 422, retain source unless role=reference
`:1415-1417`, onConflictDoNothing, `issue_linked` event,
201); `GET /api/cases/{id}/events` (`:1522-1547` verbatim
limit default 100 max 500); `GET /api/issues/{issueId}/cases`
(`:1603-1634`).

DEFER loud (no route): all document surface
(GET/PUT/DELETE `documents/:key`, lock/unlock, revisions,
restore, case annotations — needs owner-column ALTER,
out of slice), attachments POST (`:1449-1520`; multer+
storage+assets absent), agentRead detail variant
(`:1639-1646`), auto-link run issue (`:371-401`), handoff
status-write authority (`case-handoffs.ts` body unopened
by R2 — bounded PATCH claims no parity there).

### S3.2 Authz bounded divergence (recorded, D3)

Upstream `assertCaseAccess` (`cases.ts:177-186`) +
retained-boundary SQL pushdown (`case-access.ts:104-163`)
+ `assertActorCanWriteCase` sourceTrust gate (`:20-48`)
DEFER loud. Rust `Actor` is Board|Agent|None
(`crates/paperclip-server/src/auth.rs:82-118`) and issue
reads are company-gated only (`routes_issues.rs:151`).
PINNED bounded authz: `require_company(cid)`
(`auth.rs:148`) + company-scoped SQL everywhere +
cross-company 404. Company members see all company cases
this phase, matching the Rust issue model. If S10 lands
(0022), the retained-source + sourceTrust write gate is
re-entry terms on top of this slice — S3 does not claim
it. `case_access_sources` rows are still written on link
(retain semantics) so the substrate is not re-migrated
later; reads do not filter on them this phase (recorded).

### S3.3 Store ops (L-DB, signatures pinned here)

```rust
pub async fn create_case_upsert(&self, company_id: Uuid, input: &Value) -> StoreResult<(Value, bool)>
pub async fn list_cases(&self, company_id: Uuid, filters: &Value, limit: i64, offset: i64) -> StoreResult<Vec<Value>>
pub async fn list_case_types(&self, company_id: Uuid) -> StoreResult<Vec<String>>
pub async fn get_case_by_ref(&self, company_id: Uuid, case_ref: &str) -> StoreResult<Option<Value>>
pub async fn patch_case(&self, company_id: Uuid, case_id: Uuid, set: &Value) -> StoreResult<Value>
pub async fn insert_case_event(&self, company_id: Uuid, case_id: Uuid, kind: &str, actor_type: &str, actor_agent_id: Option<Uuid>, payload: &Value) -> StoreResult<Value>
pub async fn list_case_events(&self, case_id: Uuid, limit: i64) -> StoreResult<Vec<Value>>
pub async fn create_case_link(&self, company_id: Uuid, case_id: Uuid, issue_id: Uuid, role: &str, retain_source: bool) -> StoreResult<Value>
pub async fn list_cases_for_issue(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<Vec<Value>>
```

`get_case_by_ref` resolves UUID id OR identifier scoped
to company (`cases.ts:138-148`). Events written:
created|updated|status_changed|fields_changed|
child_linked|issue_linked only. Tests: flag-off 404 +
setter; upsert 200/201 + identity monotonicity under
retry; types distinct-sorted; filters incl. unsupported-
key 422; detail shape minus embeds; patch completed_at +
events; link idempotent + cross-company issue 422; events
order/limit; issue→cases list.

---

## S4. Import/export — ONE bounded slice, export-first (no migration)

Upstream: routes
`/home/michel/projects/paperclip/server/src/routes/companies.ts:292,365-379,531-545,563-712,771-1212`;
manifest `packages/shared/src/types/company-portability.ts:8-389`;
service `server/src/services/company-portability.ts:198-4841`
(6620 lines); fidelity `packages/shared/src/portability-fidelity.ts:11-52`,
`server/src/services/export-fidelity.ts:22-79`.
BACKLOG scope (`BACKLOG.md:29`): export bundle + fidelity
counts FIRST; import preview/apply only if scrubbing
design closes. R2 design closes export + preview;
apply does NOT close (strictMode unverified, tx/rollback
+ filesystem side-effects uninventoried). PINNED: export
+ fidelity + agent-safe import PREVIEW (dry, error-
collecting) ship; APPLY deferred loud.

### S4.1 Routes IN (gate: board OR same-company CEO agent)

New helper mirrors `assertSameCompanyCeoAgentOrBoard`
(`companies.ts:365-379`): Board via `require_company_board`
pattern (`routes_core.rs:138-140`); Agent via `get_agent`
role==CEO for the route company else 403.

- `GET /api/companies/{cid}/export/fidelity` — counts over
  EXISTING Rust tables only: issueBlockerRelations
  (`issue_relations`, `0001_phase1.sql:218`), issueDocuments
  (`0010:32`), approvals (`0001:350`), costEvents
  (`0001:385`), activityLogEntries (`0001:366`). Label/
  workProduct/attachment/monitor counts = 0 PINNED as
  recorded divergence (tables/columns absent; monitor
  columns unverified by R2 — count 0, never invent).
  Warnings verbatim per `portability-fidelity.ts:34-52`
  (approvals/costEvents/activityLogEntries > 0 only);
  report schema `paperclip-export-fidelity-v1`.
- `POST /api/companies/{cid}/export` +
  `POST /api/companies/{cid}/exports` (upstream duplicate
  mounts `companies.ts:531-538,1136-1143` — keep both) +
  `POST /api/companies/{cid}/exports/preview` (`:1127-1134`).
  `include` PINNED company+agents ONLY (upstream
  DEFAULT_INCLUDE `company-portability.ts:198-204`);
  `projects|issues|skills=true` → loud 422 deferred,
  never silent-empty. Manifest emitted directly as structs
  (`schemaVersion 7`, `types:258-276` subset:
  source/includes/company/agents; labels/blobs/skills/
  projects/issues/envInputs absent-or-empty recorded);
  `files = {.paperclip.yaml, README.md minimal}` (org-chart
  PNG + instruction bodies DEFER — Rust agents have none).
- `POST /api/companies/{cid}/imports/preview` agent-safe
  shape only (`companies.ts:1145-1160`): source inline-files
  ONLY (github source DEFER loud — fetch SSRF surface,
  `company-portability.ts:3796-3888`); `target.mode` must be
  existing_company == route cid; collisionStrategy
  rename|skip only (replace → 403 `companies.ts:1152-1154`);
  response preview shape (`types:372-389`) with `errors[]`
  populated, never throw on bundle defects. Preview MUST
  run: expectedFileCount completeness (`:238-250`),
  recursive credential rejection on every agent
  adapterConfig + adapterOverrides (walker below, NO
  allowlist), reject ANY `secret_ref`/`user_secret_ref`
  binding anywhere (ids are instance-local; upstream
  in-company assert `secrets.ts:2031` analogue), reject
  `envInputs kind=plain` with sensitive key name, reject
  non-inline encodings beyond string|base64
  (`validators:32-39`).

### S4.2 Scrubbing (stricter than upstream — recorded)

Upstream export scrubs env only (`isSensitiveEnvKey
company-portability.ts:568-598`; extraction `:609-684`)
and NEVER normalizes adapterConfig on export
(`normalizePortableConfig :2273-2296` strips top-level
keys only; schema-secret fields travel plaintext
`:4325-4329`) — R2 enumerated 10 bypass paths (nested
keys, `extraArgs`, runtimeConfig, metadata blobs,
file bodies, innocuous-key secrets, import strictMode
gap, foreign secret_ref, overrides). Export MUST NOT
copy that posture. PINNED export scrub: drop
`adapterConfig.env` whole (envInputs extracted via
sensitive port = upstream list UNION Rust list
`routes_core.rs:407-426`: password/passwd/secret/token/
api_key/apikey/api-key/authorization/credential/
private_key/access_key/client_secret/cookie/master_key/
encryption_key/session/pwd/passphrase); recursive
default-deny walker over adapterConfig+runtimeConfig+
permissions+metadata replacing credential-keyed material
with null + warning — the write-side allowlist
(`routes_core.rs:438-449`: apikey/token/password/…
pass) is NOT honored on export or preview-reject;
top-level drops per `:2281-2291,4298-4302` (cwd,
instructions*, promptTemplate, bootstrap,
paperclipSkillSync, absolute command). Walker reuse:
`credential_adapter_config_key` (`routes_core.rs:456-480`)
recursive; errors name keys, never values (`:487-494`).

Substrate notes: Company/Agent/Project domain projections
lack manifest fields (emit nulls/absent, recorded);
`company`+`agents` only because projects export needs
absent columns (`env/executionWorkspacePolicy/...`) and
Rust has NO zip crate (only tower-http gzip), NO
secret_ref/env-binding normalize (`routes_secrets.rs:35-40`
plain CRUD; `create_secret lib.rs:4071`). No new ops
except one read op (L-DB):
`pub async fn portability_fidelity_counts(&self, company_id: Uuid) -> StoreResult<Value>`
Export reads via existing `get_company` (`lib.rs:604`),
`list_agents` (`:698`), `get_agent_permissions` (`:1472`).

DEFER loud (no routes/tables/stubs): import apply +
agent-safe apply, zip/multipart + PORTABLE_ZIP limits,
GitHub source, chunked transfers (`companies.ts:771-1125`),
async import jobs (`:292,589-603`), board import
preview/jobs/apply (`:581-712`), projects/issues/skills
export+materialization, blobs/embedded-assets, org-chart
PNG, external instruction bundles (`:324-363`),
cloud-managed importFloor equivalent (no substrate —
record, do not fake). Re-entry for apply: strictMode
verification at `company-portability.ts:5028,5938` call
sites + `envInputValue` unknown-key behavior (`:3724-3740`
region) + single-tx apply + created-secret cleanup parity
(`:6606-6611`) + parser port (`buildManifestFromPackageFiles`
`:4780-4841` internals unopened by R2).

Tests: fidelity counts on seeded temp DB incl. zero-
divergences; export include-matrix 422s; scrub matrix
(nested Authorization, apiKey field, extraArgs token,
env secret/plain/PATH, session-key) proving no credential
material in output; preview error-collecting (bad bundle
→ errors[], 200-shaped preview, no writes); foreign
secret_ref rejected; CEO-agent gate (board ok, CEO agent
ok, worker agent 403, cross-company 404).

---

## S5. Plugin `secrets.resolve` + registry verdict (0026)

Rust today: dispatch falls to `-32004` catch-all
(`crates/paperclip-server/src/plugin_host.rs:453`;
`METHOD_NOT_IMPLEMENTED :52`; pin test `:2001` lists
`secrets.resolve`); `PluginHost` has no provider field
(`:292`); `required_capability` lacks `secrets.read-ref`
(`:1384`). Substrate: `SecretProvider` trait
(`services/secrets.rs:59`, AAD decrypt `:124`, OnceLock
`:171` — residual untouched this phase); `SecretRow`
(`crates/paperclip-db/src/lib.rs:3666`); `get_secret :4104`;
in-place version bump `update_secret_ciphertext :4148`.
Upstream: extractor/handler
`server/src/services/plugin-secrets-handler.ts:81-239`
(30/60s limiter `:153,173`); bindings schema
`packages/db/src/schema/company_secret_bindings.ts:5-33`;
PUT validate+sync `server/src/routes/plugins.ts:796,2442`;
capability map `plugin-capability-validator.ts:133`,
`packages/plugins/sdk/src/host-client-factory.ts:427,714,803`;
ref shape `packages/shared/src/validators/secret.ts:67`.

### S5.1 Migration 0026 + store ops (L-DB)

`company_secret_bindings(id TEXT PK, company_id FK CASCADE,
secret_id FK company_secrets CASCADE, target_type TEXT,
target_id TEXT, config_path TEXT, version_selector TEXT
DEFAULT 'latest', required INTEGER DEFAULT 1, label TEXT,
projection_class TEXT DEFAULT 'unclassified',
projection_allowlist_key TEXT, created_at/updated_at TEXT)`
+ UNIQUE `(company_id,target_type,target_id,config_path)`
+ indexes company/secret/(company,target,type,id).

```rust
pub async fn sync_and_set_plugin_config(&self, plugin_id: &str, company_id: Uuid, config: &Value, refs: &[Value]) -> StoreResult<()>
pub async fn list_plugin_secret_bindings(&self, company_id: Uuid, plugin_id: &str, secret_id: Uuid, config_path: Option<&str>) -> StoreResult<Vec<Value>>
```

Refs carry `{secretId, configPath, versionSelector,
required, label, projectionClass, projectionAllowlistKey}`
(projection fields stored/carried only — enforcement
DEFERRED loud). `sync_and_set_plugin_config` is ONE tx
(delete bindings for company+target_type='plugin'+
target_id, insert refs, upsert `plugin_configs` — atomic,
stronger than upstream sync-then-upsert, recorded).
Existing `get/set_plugin_config` (`lib.rs:5045,5064`)
otherwise unchanged.

### S5.2 Pure module + PUT + handler (S5 lane)

NEW `plugin_secrets.rs`: `parse_secret_ref_binding(&Value)
-> Option<...>` (port `validators/secret.ts:67`: guid
secretId, version `'latest'`|positive int);
`extract_secret_ref_bindings(config, schema) -> Result<...>`
(port `plugin-secrets-handler.ts:81-125` walk +
`json-schema-secret-refs.ts:33` format:secret-ref paths;
legacy bare-UUID at schema path → Err; malformed
secret_ref anywhere → Err; dedup by config_path).
Manifest widening (only field (a) needs):
`PluginManifest += instance_config_schema` (`plugin_host.rs:248`,
serde default rename `instanceConfigSchema`).

PUT `set_plugin_config` (`routes_plugins.rs:197`): after
`require_company` (`:220`), BEFORE persist: extract refs
(config + discovered manifest schema); validate each
distinct secret_id via `get_secret` (`lib.rs:4104`) —
missing/cross-company → 422 `Plugin config references a
secret outside the selected company`, config NOT persisted,
bindings unchanged; then ONE `sync_and_set_plugin_config`
call replaces `:224`; spawn/notify branch (`:238`) unchanged.

Handler order PINNED (capability-first, upstream gated
`:714`; Rust precedents `:501,:588,:594,:1259`):
1. capability `secrets.read-ref` else CAPABILITY_DENIED
   `-32001` (`plugin_host.rs:970` pattern);
2. ctx company None → UNKNOWN_ERROR `secrets.resolve
   requires a company-bound incarnation` (`:594` precedent);
3. `params.companyId` mismatch → UNKNOWN_ERROR (`:1259`);
4. `params.secretRef` string/malformed → UNKNOWN_ERROR
   InvalidSecretRef;
5. rate limit (30 / 60s sliding per `(company,plugin)`,
   std Mutex+VecDeque<Instant>, prune + clear-all >4096
   keys) fail → UNKNOWN_ERROR `Rate limit exceeded...`;
6. no provider injected → `-32004` METHOD_NOT_IMPLEMENTED
   (`http.fetch` precedent `:507`);
7. bindings lookup filtered by requested version selector:
   0 → `binding_missing: ...`, >1 → `binding_ambiguous:
   ... pass configPath`;
8. secret load: missing/cross-company/scope≠company →
   UNKNOWN_ERROR loud; numeric version ≠ stored version →
   UNKNOWN_ERROR `secret version {n} is not available:
   only latest version {v} is stored (version history
   deferred)` (DEFER-LOUD, Phase 9 §3.3 carry;
   `lib.rs:4148` bumps in place);
9. decrypt via provider AAD (`secrets.rs:68,124`); result =
   bare string value (upstream parity; envelope documented).
Audit: `tracing::info!` (plugin/company/secretId/
configPath, NEVER value). Access-event table parity
DEFERRED loud. Wiring: `PluginHost += secrets:
Option<Arc<dyn SecretProvider>>` (`:292`) via
`with_secrets(...)` ctor (`with_fetcher` delegates None);
`PluginManager::new_with_store_and_secrets`; AppState
(`lib.rs:58`) passes `global_provider(&config).ok()`
(OnceLock residual untouched, `BACKLOG.md:19` direction
stands for a later slice).

FLIP (section 11): pin test `plugin_host.rs:2001` removes
`secrets.resolve` from deferred set only (`http.fetch`/
`db.query` stay). Tests: host matrix (no-cap even instance
ctx; instance ctx+cap; params mismatch; string ref;
malformed; 31st rate-limited; missing/ambiguous/
configPath disambiguation; numeric-version loud vs latest
ok; cross-company row; no-provider -32004; happy decrypt
roundtrip `LocalEncryptedProvider::from_master_key` on
temp SQLite migrated `0001`–`0026`); PUT integration
(same-company persists+syncs; cross-company 422 + no
persist; legacy UUID 422; nested malformed 422; re-PUT
replaceAll drops stale; non-secret config untouched);
fake-worker e2e (company-bound incarnation resolves own
binding).

### S5.3 Registry VERDICT: prerequisite assessment, bounded first slice only

Full registry is NOT one bounded slice — do not build
table-first (R3). Upstream couples five things Rust lacks:
`plugins` row+status lifecycle (`plugins.ts:18`; Rust
install is NO-GO, Phase 9 §10 — a table without install
path is dead schema), loader activation sequencing
(`plugin-loader.ts:2331`), job store+scheduler
(`plugin_jobs.ts:30`), tool registry+executeTool routing
(`plugin-tool-registry.ts:103,301`; Rust per-(plugin,
company) `WorkerKey` `plugin_worker.rs:1101` needs a NEW
company-context decision), `db.*` namespaces (PG schemas
`plugin-database.ts:376`; SQLite has no schemas —
isolation model is an owner decision). Rust today:
stateless dir discovery (`plugin_worker.rs:375,437`),
manifest drops tools/jobs (`plugin_host.rs:248`).

BOUNDED SHIP (zero migration, with S5): manifest +=
`tools: Vec<Value>` + `jobs: Vec<Value>` passthrough
(serde default); `GET /api/plugins` (`routes_plugins.rs:70`)
entries gain `declaredTools:[names]`, `declaredJobs:[keys]`
from parsed manifest + existing worker state. Execution/
scheduling stay `-32004` loud (pin unchanged for
tool/job/db methods). NO registry table, NO fabricated
status field. Re-entry criteria (all required, none met):
owner install-model decision, tool company-ctx rule,
SQLite namespace isolation model, PG live proof.

---

## S8. Webhook `none` (conditional) + idempotency dedup (0027)

Rust today: modes bearer/github_hmac/app_webhook/
hmac_sha256 shipped; `none`+`fireflies` 422 at create
(`crates/paperclip-server/src/routes_routines.rs:351`);
receipt-before-fire (`:768`). `insert_routine_run` has no
idempotency param (`crates/paperclip-db/src/lib.rs:3048`)
though column + non-unique index exist (`0001_phase1.sql:534`).
Upstream: modes incl. `none`
(`packages/shared/src/constants.ts:831`); agent-forbidden
(`server/src/services/routines.ts:175,177`, create `:2794`,
patch `:2898`); hmac replay key (`:3370`), delivery key
(`:3392`); dedup select-then-insert (`:1515,1882`);
receipts table (`packages/db/src/schema/routines.ts:144`).

### S8.1 Dedup (ships unconditionally)

Migration 0027: `CREATE UNIQUE INDEX
routine_runs_delivery_uq ON routine_runs(trigger_id,
idempotency_key) WHERE idempotency_key IS NOT NULL AND
trigger_id IS NOT NULL` (stronger than upstream non-unique
index; recorded; SQLite+PG partial-unique both support).

Store ops (L-DB):
`pub async fn find_routine_run_by_delivery(&self, company_id: Uuid, routine_id: Uuid, trigger_id: Uuid, source: &str, idempotency_key: &str) -> StoreResult<Option<Value>>`
`pub async fn count_routine_runs_since(&self, trigger_id: Uuid, since_rfc3339: &str) -> StoreResult<i64>`
`insert_routine_run` EXTENDED `+= idempotency_key:
Option<&str>` (callers enumerated: `fire_routine` x2
`services/routines.rs:290`, manual `routes_routines.rs:255`
pass None — compile flip, section 11). Pure fn
`routine_scoped_run_id(routine_id, source, key) -> Uuid`
ports `routines.ts:546` shape but with SHA-256-truncated
digest PINNED (sha1 absent from tree; ids opaque internal
PKs — recorded divergence, zero deps).

`fire_routine` EXTENDED `+= delivery: Option<&WebhookDelivery>`
(manual/schedule callers None): find-existing FIRST
(before create_issue) — hit+reject_replay(hmac) → 409
`Webhook replay detected` (rejected receipt written first);
hit+joinable (linked_issue_id Some) → return existing
(issue,run), no new issue/wakeup; hit+failed (no linked
issue) → 409 `previous delivery failed`; miss → create
issue → insert run (unique backstop; conflict → re-find +
same handling; orphan-issue PG race documented — SQLite
serializes) → wakeup. Key derivation in
`fire_webhook_trigger` after verify, before receipt:
scope header `x-paperclip-idempotency-scope` validate
trigger|routine else 422 (upstream 400; Rust validation=
422 house mapping, recorded); hmac_sha256:
`webhook-hmac:sha256(trigger:ts:expected)` reusing
`expected_webhook_signature` (`routes_routines.rs:464`,
refactored to return expected hex), reject_replay=true,
scope==routine → 422 (`routines.ts:3376`); app_webhook
signed path: `Idempotency-Key ?? X-GitHub-Delivery ??
app-webhook:sha256(publicId:rawBody)` (`app-webhook.ts:28`;
derivation ONLY on signature-verified path); github/
bearer: header key; none: header key if present.
Reuse answers 202 with original `{issueId,routineRunId}`.

DEFER loud: `routine_webhook_test_receipts` table +
setupPending lifecycle (coupled upstream `:3396` — defer
together; Rust `setup_pending` column exists `0001` but
fire ignores it today), pre-auth 415/400 gates,
sourceRunToken header, suppressed-automatic-run path.

### S8.2 `none` mode (design PINNED; ships only on D1)

Phase 9 §6.3 re-entry (`phase9-contract.md:1125-1128`):
owner decision + rate limit + audit. PINNED design:
create accepts `none` ONLY for `Actor::Board`
(`require_board_or_assignee :99` admits assignee agent for
other modes; none requires Board else 403 with upstream
text `routines.ts:175`); `secretId` present with none →
422 (stricter than upstream auto-secret `:2796`, recorded);
`replayWindowSec` present → accept+ignore stored NULL
(recorded); response `{id,kind:webhook,publicId,
signingMode:none}` no secretId. Fire: `none` branch BEFORE
secret resolution (`:663` split) — verified=true, NO
get_secret/decrypt; then payload-422, rate limit,
receipt, fire as today. Rate limit PINNED store-backed
(restart-safe, no AppState field): trailing-60s
`count_routine_runs_since >= 60` → rejected receipt + NEW
`ApiError::TooManyRequests` 429 variant (`error.rs:11`
additive; `status()` 429, `From<StoreError>` unaffected).
Residual risk stated: publicId leak = permanent
unauthenticated fire until disabled/archived; board-only
creation + receipt audit are the controls. UNTIL D1
records owner approval, `none` creation stays 422 (today's
behavior) and S8.1 alone ships. Fireflies_hmac stays
deferred loud. Rust has no trigger PATCH route today —
agent-gate on patch is a noted gap, not claimed.

---

## S7. Skills widening subset + teams preview/install-bounded (0028)

Rust today: `company_skills` minimal
(`0014_company_skills.sql:6-19`); ops `list/insert/get/
by_ref` (`crates/paperclip-db/src/lib.rs:4227-4349`,
projection `:6331`); NO public skills write route
(`routes_catalog.rs:35-50` six reads; list at
`routes_mcp5.rs:43`); teams manifest metadata-only, NO
bodies (`assets/teams-catalog.json` teams[0] verified by
R4: files[] path/kind/sizeBytes/sha256, 5 teams). Upstream:
schema `packages/db/src/schema/company_skills.ts:19-341`;
routes `server/src/routes/company-skills.ts:182-1280`;
service `server/src/services/company-skills.ts:3574-6899`;
teams `server/src/routes/teams-catalog.ts:36-122`,
`server/src/services/teams-catalog.ts:248-1038`.

### S7.1 Migration 0028 + ops (L-DB)

Widen `company_skills`: `ADD star_count INTEGER NOT NULL
DEFAULT 0, fork_count INTEGER NOT NULL DEFAULT 0,
current_version_id TEXT NULL, forked_from_skill_id TEXT
REFERENCES company_skills(id) ON DELETE SET NULL,
forked_from_company_id TEXT NULL` (upstream `:46-51`).
New slim tables: `company_skill_stars` (`:198-217`;
UNIQUE(skill,agent); UNIQUE(skill,user));
`company_skill_comments` (`:219-241`; parent self-FK,
deleted_at soft-delete); `company_skill_versions` SLIM
(`:158-196` WITHOUT repository/package snapshot cols
`:164-167`: revision_number, label, release_id/release_name/
released_at, file_inventory_json `'[]'`, author_agent_id,
author_user_id; UNIQUE(skill,revision); partial UNIQUE
(skill,release_id) WHERE NOT NULL).

```rust
pub async fn set_skill_star(&self, company_id: Uuid, skill_id: Uuid, actor_kind: &str, actor_id: &str, present: bool) -> StoreResult<Value>
pub async fn list_skill_comments(&self, company_id: Uuid, skill_id: Uuid) -> StoreResult<Vec<Value>>
pub async fn create_skill_comment(&self, company_id: Uuid, skill_id: Uuid, author_kind: &str, author_id: &str, body: &str, parent_comment_id: Option<Uuid>) -> StoreResult<Value>
pub async fn update_skill_comment(&self, company_id: Uuid, skill_id: Uuid, comment_id: Uuid, body: &str) -> StoreResult<Value>
pub async fn delete_skill_comment(&self, company_id: Uuid, skill_id: Uuid, comment_id: Uuid) -> StoreResult<Value>
pub async fn list_skill_versions(&self, company_id: Uuid, skill_id: Uuid) -> StoreResult<Vec<Value>>
pub async fn get_skill_version(&self, company_id: Uuid, skill_id: Uuid, version_id: Uuid) -> StoreResult<Value>
pub async fn create_skill_version_snapshot(&self, company_id: Uuid, skill_id: Uuid, label: Option<&str>, author_kind: &str, author_id: &str) -> StoreResult<Value>
pub async fn fork_skill_db_only(&self, company_id: Uuid, source_skill_id: Uuid, name: &str, slug: &str) -> StoreResult<Value>
```

### S7.2 Routes IN (NEW `routes_skills.rs` + teams hunk)

(i) STARS full parity: `set_skill_star` ports service
`:3929-3974` (idempotent, recount into `star_count`);
`POST+DELETE /api/companies/{cid}/skills/{skillId}/star`
(`routes:998,1019`), gate `require_company`
(`auth.rs:148`). Actor map: Board→user_id TEXT (nil-UUID
local board `auth.rs:84-86` stored as nil string = single
shared local identity, divergence recorded), Agent→
agent_id. Returns `{skillId,starred,starCount}`.
(ii) COMMENTS full parity: 4 routes (`routes:1128-1206`),
gate `require_company`; ops port service `:3976-4101`
(parent exists same company/skill/not-deleted `:3999-4011`;
mutate author-or-any-board `:4028-4032`; soft delete);
body `min1` (`validators:171-178`).
(iii) VERSIONS bounded: list (`service:3796`) + get
(`:3574` minus packageReader) gate `require_company`
(`routes:562,569`); create SNAPSHOT-ONLY core:
revision=max+1 (`:3888-3914`), inventory
`[{SKILL.md, content=skill.markdown}]`, author from actor,
set `current_version_id` (`:3916-3921`); `POST
.../versions` (`routes:965`) gate PINNED board-only via
`require_board_company` — upstream `skills.create` policy
(`company-skill-policy.ts`, 293 lines) has NO Rust
substrate; divergence recorded (D4 ratification).
DEFER inside versions loud: managed publish (`:3819-3839`),
package snapshot store/receipts (`schema:85-156`),
sourceVersionId restore (`:3840`), expectedVersionId OCC,
FS inventory collection (`:3769-3794`).
(iv) FORK-PRECHECK bounded read: `GET .../fork-precheck`
(`routes:550`) ports `service:3751-3767` minus
`ensureSkillInventoryCurrent` FS refresh (DB row is truth,
recorded); existingForks = rows WHERE
`forked_from_skill_id=source`; usedByAgents scan of
`agents.adapter_config` (`list_agents lib.rs:698`) —
PIN: exact entry shape verified against Rust agent configs
by S7 lane before coding; if shape cannot be pinned from
opened bodies, usage count DEFERRED loud (field errored,
never guessed).
(v) FORK DB-only core (only if lane holds budget after
i–iii): `POST .../fork` (`routes:1040`) board-only pin;
clone row unique slug (lowercase-dash+suffix,
`service:4205-4206`), key `company/{cid}/{slug}`
(`:4676`), copy markdown/categories/description,
`forked_from_*` set, source `fork_count+1`, initial
version rev 1 snapshot; `reassignAgentIds` non-empty →
422 loud (adapter rewrites `:4103,4192-4218` deferred,
recorded divergence).

### S7.3 Teams: preview-plan + installed IN; install DEFER loud

Full upstream preview reads every team file BODY from
catalog package FS + 6620-line portability preview
(`teams-catalog.ts:772,664-682,844-868`); Rust manifest
has NO bodies — full preview parity is NOT bounded.
BOUNDED PREVIEW IN: `POST /api/companies/{cid}/teams/
catalog/{catalogId}/preview` gate `require_company`
(`routes:94-107`) returning pinned dry plan `{team,
plan:{agentSlugs,projectSlugs,counts,files[{path,kind,
sizeBytes,sha256}],rootAgentSlugs}, skillPreparations,
collisions:{agents,projects}, warnings, errors}` —
skillPreparations pure port of `:594-661`; collisions via
`list_agents` (`lib.rs:698`) + existing projects; errors
incl. compatibility≠compatible + trustLevel
scripts_executables/external_sources (`:781-789`).
Recorded divergence: upstream returns portabilityPreview
shape; Rust returns plan shape (contract pins it).
INSTALLED list IN: `GET .../teams/catalog/installed`
ports `:984-1038` + provenance `:248-263`, gate
`require_company` (`routes:88-92`); returns `[]` until
install ships (honest). Provenance PIN: into
`adapter_config['paperclip']['catalogTeam']` (`create_agent`
`lib.rs:653-683` has no metadata param — divergence
recorded; no migration).

INSTALL write-side NO — defer loud pending D5 body-
vendoring decision: `installCatalogTeam` (`:905-976`)
needs bodies parsed into agents/projects/tasks/routines;
slug-stub agents would fake-install semantics — refused.
`POST .../install` and catalog `files` GET (`routes:75`)
must NOT exist this phase. When shipped: board-only pin
(upstream `agents:create` `routes:36-63` has no Rust
substrate, recorded).

DEFER loud (no routes/tables): test-inputs/templates/
test-runs (`schema:243-341`; heartbeat harness own lane),
files CRUD (`routes:1267+`, FS locks `service:4745+`),
skill-sources 13 routes (`routes:375-482`), skill-policy,
create/import/install-catalog/browse/scan/audit/reset/
rename (`routes:1079,1280` FS moves), update-status/diff,
catalog files. Tests: star idempotent recount + actor
matrix; comment parent/mutate/soft-delete; version
snapshot revision+current pointer; precheck forks;
fork DB-only + reassign 422; teams preview-plan collisions
+ trust errors; installed `[]`.

---

## S9. Runner SPIKE lane — fake-WS handshake ONLY (no migration)

Phase 9 reaffirmed `RUNNER=NO-GO` (criteria (a)(b)(c) unmet,
`docs/plans/2026-12-09-phase9-contract.md:1060-1077`); the
fallback fix landed (loud arm
`crates/paperclip-adapters/src/lib.rs:1410-1412`, catalog
exclusion `crates/paperclip-server/src/routes_adapters.rs:29`).
Phase 10 spike targets criterion (b) only: prove the
handshake/version/fixtures on `127.0.0.1:0` with ONE fake
provider. Production coordinator remains NO-GO (S9.4).

### S9.1 Dependency verdict: ZERO new crates (one dev promotion)

Server side uses ONLY existing deps: axum 0.8.9 `ws`
(`crates/paperclip-server/Cargo.toml:26`; pattern
`routes_live.rs:26,68`), `aes-gcm 0.11.1` (already
`services/secrets.rs:18`), `hmac 0.13.0`, `sha2 0.11.3`,
`subtle 2.6.1`, `base64`, `getrandom`, `uuid`, `tokio`,
`serde_json` (workspace `Cargo.toml:17-46`). Test fake WS
client: dev-dependency PROMOTION `tokio-tungstenite =
0.30.0` in `crates/paperclip-server/Cargo.toml`
`[dev-dependencies]` — crate ALREADY in Cargo.lock tree
(`=0.30.0` direct `crates/paperclip-adapters/Cargo.toml:23`,
transitive `0.29.0` via axum-ws) and live-verified latest
stable `0.30.0` via crates.io sparse index by R5 (API 403;
index last entries 0.28.0/0.29.0/0.30.0). This promotion is
the ONLY dependency change this phase (recorded here per
owner rule; no new crate enters the tree). If coordinator
refuses promotion, fallback is hand-rolled WsClient copied
from `crates/paperclip-server/tests/live_events.rs:187`.
No `jsonschema` crate: structural event validation only,
full PRP JSON-schema validation DEFERRED loud.

### S9.2 Design (new files only; INT wires mounts)

1. NEW `runner_proto.rs` (pure): constants
   `PROTOCOL=paperclip.runner MIN=1 MAX=3
   SECURE_FRAME_SCHEMA=paperclip.runner.secure-frame.v1
   MAX_FRAME=1MiB CHALLENGE_TTL=5s` (upstream
   `durable-prp-control-plane.ts:57-96`; mirror
   `runner-core/src/durable/mod.rs:28-30`);
   `credential_material(token)` (domain digests,
   `transport.rs:716-728,1736,1747`); hex; canonical JSON
   sorted-keys with depth/node caps loud-fail
   (`transport.rs:1393`); `SecureChannel` both directions
   (AES-256-GCM, nonce `P3S1||BE64(counter)` server /
   `P3C1` client, AAD `{schema}\0{sessionId}\0{direction}
   \0{counter}`, ct||tag hex; sequential-counter decrypt
   else loud close; `durable:1710-1810`,
   `transport.rs:786-940`).
2. NEW `routes_runner.rs`: in-memory
   `RunnerRegistry = Arc<Mutex<HashMap<Uuid, RunnerSession>>>`
   (identity x6, version/digest, contractRevision/Sha,
   tickets, leases, commands, committedEvents,
   ackedSourceSeq, proposedResult, completed, waiters).
   `prepare_session(...)` Rust-API only (mirrors
   `runner-prp-coordinator.ts:149-164,211-227`: TTL clamp
   1s..60s default 30s; digest `sha256:<64hex>`; driverKind
   fixed `codex` label — fake provider, no Codex process):
   issues one-use ticket `bootstrap_{uuid}`
   (`durable:3075`), returns connect path. `queue_command`
   (controllerSeq=max+1; schema-by-type rule
   `durable:3214`; spike queues ONLY run.prepare/
   session.open/turn.start). WS `GET
   /api/runner/v1/connect/{runId}` via `WebSocketUpgrade`:
   non-UUID 400, unknown runId 404 (`runner-prp-ws.ts:90-98`).
   State machine: plaintext `auth_hello` → authorize
   (`durable:3844`: ticket unused+unexpired OR lease
   unrevoked+unexpired; identity/version/digest exact;
   `protocolMin<=3 && protocolMax>=1`) → plaintext
   `auth_challenge` (`selectedVersion=min(3,protocolMax)`;
   `serverProof` HMAC `paperclip-runner-server-proof-v1`
   `durable:4108`; deadline min(credExpiry, now+5s)) →
   plaintext `auth_response` (verify clientProof HMAC
   `paperclip-runner-client-proof-v1` `durable:4162`,
   constant-time) → consume ticket, mint lease, build
   SecureChannel → ENCRYPTED `welcome` (pendingCommands
   queued pre-connect; `durable:4346` — welcome is NOT
   plaintext) → encrypted `command`/`command_result`
   (`durable:4490,4515`) → encrypted `event` (identity/
   seq-contiguity checks `durable:4790,4859`; structural
   PrpEvent validation vs `event-v3.schema.json`) → ack
   after each committed event (`durable:4726-4742`,
   spike simplification recorded) → `run.result.proposed`
   stored (`native-run-coordinator-store.ts:497`) →
   `run.terminal` REQUIRES prior proposed else loud close
   (`:461` mirror) → terminal commit in-memory:
   `canonicalSha256` + `serverFingerprint` (`:356-365`),
   duplicate-disposition idempotent, CompletedRun +
   waiter notify (`coordinator.ts:367`). `lease_renew`
   accepted-or-close; pong ignored; unknown kind or any
   decrypt/counter failure → close. Plaintext frames
   after secureChannel → close.
3. NEW `tests/runner_spike.rs` fake runnerd: serve `app()`
   on `TcpListener::bind("127.0.0.1:0")` (pattern
   `tests/live_events.rs:356`); prepare fixture (fixed
   version `paperclip-runner-v1` mirroring
   `native-codex-runner.ts:29`, fixed digest/contract);
   queue run.prepare/session.open/turn.start BEFORE
   connect (`:458,466,489`); client handshake proving
   per-step serverProof (reconstruct challenge signing
   bytes `transport.rs:1359`); decrypt welcome, assert
   pendingCommands order/seqs; command_result x3; events
   seq1 session.started, seq2 turn.started, seq3
   run.result.proposed, seq4 run.terminal
   (`happy-path.json` analog); assert acks + registry
   completed (disposition, summary, succeeded/done,
   contractRevision bound). Negatives: wrong clientProof
   → close no welcome; expired ticket → close at hello;
   protocolMax=0 → close; replayed secure counter →
   close; duplicate terminal resend → no double commit;
   terminal without proposed → close, no commit.
4. INT wiring (additive only): `AppState += runner:
   Arc<RunnerRegistry>` (`lib.rs:48-68`); `pub mod
   runner_proto + routes_runner`; `app()` merge after
   `routes_live` (`:100`); `is_auth_exempt` (`:196`) adds
   shape-exact `GET /api/runner/v1/connect/{uuid}` —
   runner authenticates in-band by ticket proofs, handler
   IS the auth boundary, host-origin guard still above;
   ROUTE_CATALOG (`:389`) row. UNCHANGED: adapters loud
   arm, catalog exclusion, domain BUILT_IN list.

Exact sequence: WS GET → plaintext auth_hello →
plaintext auth_challenge{serverProof} → plaintext
auth_response{clientProof} → ticket consumed + lease →
ENCRYPTED welcome{pendingCommands} → encrypted
command/command_result → encrypted event+ack →
proposed then terminal → in-memory terminal commit.
Lease token only inside encrypted welcome. Reconnect-
resume beyond ackedSourceSeq in welcome may defer loud.

### S9.3 PASS criteria (all pinned, binary)

PASS requires: (1) full happy-path handshake above green
on loopback port 0; (2) all six negatives behave as
pinned; (3) zero new production deps (dev promotion only,
S9.1); (4) no migration, no DB persistence, no real
binary downloaded/executed, no provider CLI invoked.
Honesty limit recorded: PASS proves Rust-fake ↔
Rust-server byte self-consistency transcribed from
upstream TS+Rust source text. Interop vs real TS control
plane or real runnerd is NOT proven (both out of lane
scope; Phase 11 gate with owner distribution decision).

### S9.4 NO-GO triggers + production stays NO-GO

Any → stop lane, keep loud NO-GO, report unresolved:
canonical-JSON byte mismatch unresolvable from source;
AAD/nonce/counter ambiguity TS↔Rust unresolvable;
aes-gcm API cannot express ct||tag layout; any crate
need outside S9.1. Even on PASS: production coordinator
is NO-GO after this phase. Adapter arm flips only in a
future phase with an execution path. PASS unlocks Phase 11
contract candidacy only: DB-backed registry (migration
0029+ candidate), completionContract binding vs run row,
HTTP ticket issuance behind board+company authz, runnerd
spawn with digest pinning (owner distribution decision),
criterion (c) per-provider matrix (spike = fake only).

DEFER loud (not spike): durable journal/checkpoint
(`durable-prp-control-plane.ts`, 5542 lines), warm
transitions, lease replay beyond ack, semantic tools,
session goals, `runtime.request.resolve`, full PRP
JSON-schema validation, DB persistence, HTTP ticket
route, `wss`/TLS (ws loopback only), real provider.

---

## 10. Deferred register (explicit; never stubbed)

Nothing here gets a route, tool, table, or success path
this phase. Each stays absent or loud-error exactly as
pinned in its section.

- S1: file/unfile/delegate/lookup routes; overview totals;
  detail embeds; rollups; metric history; ALL agent writes
  (re-entry: Actor onBehalf + directed-run proof).
- S2: effects execution (6 types) + `decision_effect_executions`
  table; continuations delivery; expiry sweep; archive
  proposals; per-action authz intersection.
- S3: case documents/annotations/attachments/labels/
  handoffs; retained-source read filtering; sourceTrust
  write gate; auto-link run issue; label filter/
  includeAncestors/groupBy.
- S4: import apply (board + agent-safe); zip/multipart;
  GitHub source; chunked transfers; async import jobs;
  projects/issues/skills export; blobs; org-chart PNG;
  importFloor equivalent.
- S5: plugin registry table/lifecycle; tool dispatch;
  job scheduler; `db.*` namespaces; version history;
  access-event audit table; projectionClass enforcement;
  `user_secret_ref`; whole-config schema validation.
- S6: CLI finance verbs; subscriptions/accounting suite;
  PG accounting lock parity.
- S7: teams install + catalog files (D5); test-runs
  harness; files CRUD; skill-sources; skill-policy;
  managed publish/package snapshots; fork reassignments.
- S8: test-receipts table + setupPending; pre-auth gates;
  `fireflies_hmac`; trigger PATCH route. `none` mode
  itself deferred until D1 (S8.2).
- S9: production coordinator; DB persistence; HTTP ticket
  issuance; runnerd spawn/distribution; per-provider
  matrix; durable journal; `wss`.
- S10: `issues.source_trust`; anything if D2 unanswered
  (whole slice deferred, 0022 uncreated).
- Carry-overs: Postgres live proof `0006`–`0028`
  (owned instance only, never a lane); quota-windows;
  secrets-provider OnceLock construction (`BACKLOG.md:19`,
  S5 touches wiring only).

## 11. Acceptance gates (normative)

Coordinator runs gates at close-out; lanes keep tests
green and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base 691 passed / 0 failed.
   Final = 691 + new tests − flipped assertions (flips
   change expectations, never delete coverage). Zero
   failures. Report `cargo test --workspace -- --list |
   grep -c ': test$'` alongside.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies
   fmt at close-out if needed).
4. Smokes IF PRESENT (coordinator runs; lanes must not
   break APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py`
   if present at close-out. Smoke edits are
   coordinator-owned, never lane-owned.
5. Migrations: fresh in-memory migrate applies `0001`–
   `0028` (or `0027` if S10 deferred per section 3 rule)
   in order on SQLite; no existing DB touched; no
   `DATABASE_URL` used anywhere.
6. Dependency audit: `git diff` on Cargo files shows ONLY
   the S9.1 dev-promotion (server `[dev-dependencies]`);
   zero new production deps; `cargo audit` no new
   vulnerabilities.
7. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only;
   server `lib.rs`/`main.rs` by INT only; adapters files
   untouched.

### 11.1 Allowed test flips (exhaustive; anything else red = fail)

- Plugin pin (`plugin_host.rs:2001`): `secrets.resolve`
  leaves the deferred `-32004` set (S5). `http.fetch`/
  `db.query`/tools/jobs pins UNCHANGED green.
- Webhook create (`routes_routines.rs:1201`): `none`-422
  test flips ONLY if D1 approves (board success / agent
  403 matrix, S8.2); if D1 unanswered the test stays green
  unchanged. HMAC-replay-within-window now 409s on second
  fire (S8.1; Phase 9 recorded divergence closed — new
  test, plus any existing test asserting double-fire 202
  flips to 409/reuse per S8.1 table).
- Signature compile flips (expectations unchanged):
  `insert_routine_run`/`fire_routine` callers (S8);
  `expected_webhook_signature` refactor (S8).
- Experimental PATCH (`routes_environments.rs` tests):
  single-key cases stay green byte-identical; new keys
  additive-only (S1/S3). Any existing test asserting
  `enableResponsibilities`/`enableCases` rejection flips
  to acceptance — enumerated here.
- Everything else (documents/interactions suites, legacy
  cost routes, skills list/detail-lite, catalog reads,
  environments CRUD, heartbeat/grok fake suites, WS
  suites, runner loud-arm test flipped in Phase 9) stays
  green byte-identical. NEW tests required per slice:
  S1 (flag/owner/bar/link matrix), S2 (provenance/signing/
  replay/expiry), S3 (upsert/filters/events/links), S4
  (fidelity/scrub/preview/gate), S5 (host+PUT+fake-worker),
  S6 (replay/pivot/belongs/gates), S7 (star/comment/
  version/fork/preview), S8 (dedup matrix + replay 409),
  S9 (handshake + 6 negatives), S10 if shipped (forge-
  strip/redaction matrix). A flip not listed here fails
  the gate even if intended — amend this contract first.

## 12. Open owner decisions (loud; lanes never resolve)

- D1 — Webhook `none` ship-or-not (Phase 9 §6.3 re-entry).
  Design pinned at S8.2. Unanswered ⇒ `none` stays 422,
  S8.1 ships alone.
- D2 — sourceTrust writer authz: board-only policy writers
  + server-overwrite snapshot (S10.1/S10.2 pins). Unanswered
  ⇒ S10 whole-slice DEFER-LOUD, 0022 uncreated (section 3
  renumber rule), S3 on recorded divergence.
- D3 — Bounded authz divergences ratification: S1 agent
  company-reads, S3 company-gate cases (retained-source
  deferred). Shipped as pinned, flagged here for review.
- D4 — Skills policy substitution: board-only versions-
  create/fork stand in for upstream `skills.create` policy
  (S7.2). Review may widen/narrow.
- D5 — Catalog BODY vendoring (embed bodies read-only vs
  disk package-root config). Blocks teams install + files
  routes + full preview parity (S7.3). Unanswered ⇒
  install stays absent (no stub success).
- D6 — Runner distribution (Phase 11): in-process control
  plane + external runnerd binary distribution/digest
  pinning. Spike PASS does not decide it (S9.4).

Close-out: after section 11 green, coordinator commits,
tags `checkpoint/0.1.11`, pushes; BACKLOG Phase 10 line
moves to done with partials carried forward explicitly.
