# Phase 11 contract — fused sourceTrust, bounded cores, loud deferrals

Status: ARCHITECT contract for implementation lanes. No code ships
under this document alone; lanes implement, INT integrates,
coordinator gates (section 11).

Base: `VERSION` 0.1.11 at HEAD `8509c57` (774 workspace tests
green per coordinator handoff; gate 1 recounts). Migrations
present: `0001`–`0028`
(`crates/paperclip-db/src/lib.rs:34-136` MIGRATIONS const,
`0028` registered at `:106-107`).
Upstream reference READ-ONLY: `/home/michel/projects/paperclip`
(open bodies there; never edit it, never run its server/DB).

Scope source: `BACKLOG.md:30` (Phase 11 line);
`docs/reviews/2026-12-09-phase10-review.md:62-72` (S10 fused
deferral), `:90-99` (residuals);
`docs/plans/2026-12-09-phase10-contract.md:314-410` (S10 fused
4-part pin), `:1523-1563` (section 10 deferred register),
`:1631-1652` (decisions D1–D6);
`docs/plans/2026-12-09-phase11-inventory.md` (1282-route audit:
PRESENT 187, DIVERGENT-BOUNDED 28, ABSENT-DEFERRED-CLOUD 11,
ABSENT-DEFERRED 304, ABSENT-FEASIBLE 752; counting method
section 1, feasible slices section 6).

Research lanes (prior workflow results 1–6) supply the pinned
designs below: S10 fused design (result 4), cases/decisions
assessment (result 5), import/teams feasibility (result 1),
skills/plugin/runner design (result 3), adversarial scan
(result 2), inventory audit (result 6, written to
`docs/plans/2026-12-09-phase11-inventory.md`). Where lanes
disagreed on migration numbers, this contract renumbers once
(section 3) and every lane proposal number is superseded.
Where a lane left an owner decision open, section 12 names it
loud; no lane may silently resolve it.

Coordinator adjudications carried in (not re-litigated, not
silently widened): D2 pin = board-only executionPolicy writers;
D1 `none` mode stays 422; D5 = vendor catalog bodies read-only
like Phase 9 manifests (teams-install lane proved bodies exist);
D6 runner production stays NO-GO (fake spike only).

## 0. Slice map, budgets, defaults, tokens

| Slice | Content | Migration | New routes | Est. added lines |
|---|---|---|---|---|
| S1 | S10 FUSED sourceTrust (parts ii–iv + writers; part i columns landed 0022) | 0029 | 0 new (existing PATCH/checkout/document surfaces) | ~1,800 |
| S2 | Cases documents + labels bounded core | 0030, 0031 | 7 + 3 | ~1,350 |
| S3 | Decisions effects bounded core (2 of 6 types) | 0033 | 0 new (execute inside decide) | ~800 |
| S4 | Import apply bounded core (agent-safe, company+agents, single-tx) | none | 1 | ~700 |
| S5 | Teams install agents-only (vendored bodies) | none | 1 (+1 optional files read) | ~800 |
| S6 | Skills files READ + skill-policy store/evaluate (no gate wiring) | 0032 | 1 read + 4 policy | ~1,500 |
| S7 | Inventory closures: F1 CIMD static route; F2 responsibilities widening subset | none | 1 + ≤4 | ~600 |
| S8 | Tokens only: webhook `none` (D1), plugin-registry decisions, runner NO-GO gate checklist, PG proof | none | 0 | 0 (records) |

Budget meaning: a lane that will exceed its estimate by more
than ~50% stops and reports REDESIGN instead of growing a
bounded slice into a port. Estimates include tests.

Defaults (gates OFF / DENY): `enableCases` stays default-false
and every S2 case-document route checks it FIRST (404 when
false; labels routes are NOT behind it, section S2.2). Webhook
`none` stays rejected (422) — D1 unrecorded (section 12).
Runner production stays NO-GO (section S8.3). Every deferred
surface answers loud (404/403/422/`-32004`/429 per its section)
or stays absent; fake success is a gate failure.

Tokens used in this contract:

- `GO` — slice ships this phase under the pins below.
- `NO-GO` — slice must not ship; criteria to flip are listed
  (section 12 / slice re-entry).
- `DEFER-LOUD` — surface stays absent or answers an explicit
  error envelope recorded in section 10; never a stub success.
- `IN` / `OUT` — route or behavior inside / outside the slice.
- `PIN` — behavior fixed here; lanes implement exactly this,
  divergences recorded inline, never silently widened.
- `FUSED` (S1 only) — all four parts land together or the
  whole slice reports DEFER-LOUD; partial fuse is forbidden.

## 1. Hard rules (owner, all lanes, no exceptions)

1. NEVER destructive commands (no rm/truncate/purge,
   no `git reset`/`clean`/history rewrite, no moves of tracked
   files). Name blockers unresolved instead. The one permitted
   upstream read is non-destructive `cp` of catalog bodies
   INTO this repo (S5); upstream tree is never edited.
2. Ports: tests bind `127.0.0.1:0` ONLY. Never 3100/10000
   (troll-claimed), never lease a port.
3. DB: in-memory/temp SQLite created by the test itself ONLY.
   Never an existing Postgres/Redis/SQLite, never
   `DATABASE_URL`.
4. Tests never execute real vendor CLIs or call real
   model/cloud/provider APIs. Fake executables + loopback
   stubs on port 0 only. No real runnerd, no real GitHub.
5. Zero new dependencies by default (NONE this phase). Any
   need stops the lane loud; do not add silently. No crate is
   pre-verified here; a future need requires live crates.io
   verification recorded by amendment first.
6. `CARGO_HOME=/tmp/pl-cargo-home` for every cargo run.
7. Lanes do NOT commit / `git add`. Coordinator commits
   after gates (section 11).
8. Evidence: every claim cites `file:line`. Search locates;
   bodies decide. Every entry check in sections S4/S5/S7
   means: open the named body before coding that hunk.

## 2. Lane ownership and merge order

### 2.1 Exactly one DB lane

Lane L-DB is the ONLY lane editing
`crates/paperclip-db/src/lib.rs` (plus new migration files
`0029`–`0033` under `crates/paperclip-db/migrations/` and the
MIGRATIONS registration). L-DB implements store ops
slice-by-slice in ledger order (section 3) against the EXACT
signatures pinned per slice below. No other lane touches that
file, even for a one-line op.

### 2.2 INT exclusivity

Only INT edits: `crates/paperclip-server/src/lib.rs`
(`pub mod` declarations, `AppState`, `app()` merges,
`is_auth_exempt`, `ROUTE_CATALOG`) and
`crates/paperclip-server/src/main.rs`. Adapters files
(`crates/paperclip-adapters/src/lib.rs`,
`crates/paperclip-server/src/routes_adapters.rs`) are NOT
edited this phase: the loud `paperclip_runner` arm and the
catalog exclusion stand unchanged. INT also adds the two
missing ROUTE_CATALOG rows flagged by the inventory audit
(teams installed/preview wired at `routes_catalog.rs:54,58`
but absent from `lib.rs:450-1199` catalog) in the same step.

### 2.3 Shared-file pins (one owner each)

- `routes_mcp4.rs` (document writes/reads, annotations,
  restore): owned by S1 only. S2 does not edit it (case
  documents are a new file; the optional `insert_revision_row`
  lift is rejected — S2 duplicates the ~25-line insert inside
  its own tx op, house precedent).
- `routes_mcp5.rs` heartbeat-context (`:76-170`): owned by
  S1 only.
- `routes_issues.rs` (PATCH issue, comments, checkout):
  owned by S1 only. No other slice edits this file.
- `routes_core.rs` (PATCH project/agent): owned by S1 only;
  S1 changes the project PATCH hunk and adds tests only to
  the agent PATCH (no behavior change there, section S1.5).
- `services/heartbeat.rs` (`run_once`): owned by S1 only
  (retain call site).
- `routes_cases.rs`: owned by S2 only AFTER S1 lands its
  trust-gate hunks (S1.4 point 4) in the same file. Merge
  order (2.5) serializes this; neither lane edits it
  concurrently.
- `routes_decisions.rs`: owned by S3 only.
- `routes_portability.rs`: owned by S4 only.
- `routes_catalog.rs`: owned by S5 only.
- `routes_skills.rs`: owned by S6 only (files-read hunk).
- `routes_responsibility.rs`: owned by S7-F2 only.
- Rust `ApiError` (`crates/paperclip-server/src/error.rs`)
  has no code/remediation fields: message-only envelopes,
  recorded divergence (Phase 9/10 precedent). Several pins
  below (trust-deny 403, continuation 422-class) inherit it.

### 2.4 New files per lane (named; no lane-invented paths)

- S1: `crates/paperclip-server/src/services/trust_preset.rs`
  (INT registers `pub mod` in `services/mod.rs`).
- S2: `crates/paperclip-server/src/routes_case_documents.rs`.
- S6: `crates/paperclip-server/src/services/skill_policy.rs`,
  `crates/paperclip-server/src/routes_skill_policy.rs`.
- S7-F1: `crates/paperclip-server/src/routes_cimd.rs`.
- S5 assets (data files, not code):
  `crates/paperclip-server/assets/teams-catalog/catalog/**`
  (26 files copied read-only from upstream, section S5.1).

INT registers every new module (declarations, `app()`
merges, ROUTE_CATALOG rows, `is_auth_exempt` entries where
pinned) in one integration step per slice.

### 2.5 Merge order

L-DB ops land in ledger order. Server lanes may write
handlers against pinned signatures before ops land, but the
workspace must compile green at INT integration; a lane whose
ops have not landed reports BLOCKED-BY-LDB, never invents a
local stub store. INT merges: S1 → S2 → S6 → S3 → S4 → S5 →
S7. S1 lands BEFORE S2 (shared `routes_cases.rs`, section
2.3) and before S3 (effect activity provenance helper is
S1-independent, but S1's `create_comment` signature change
must settle first). S4 before S5 (shared atomic agent
materializer, section S5.2). S8 ships records only.

## 3. Migration ledger (pinned once; lanes never renumber)

Applied in order on fresh in-memory SQLite; registration in
`crates/paperclip-db/src/lib.rs` by L-DB only. Postgres live
proof for `0006`–`0033` stays DEFERRED loud (no owned instance
authorized; section S8.4).

| # | File | Slice | Content |
|---|---|---|---|
| 0029 | `0029_issue_comment_trust.sql` | S1 | `ALTER TABLE issue_comments ADD COLUMN source_trust TEXT` |
| 0030 | `0030_case_documents.sql` | S2 | `case_documents` link table (TEXT-style, FK cascades, uniques below) |
| 0031 | `0031_labels.sql` | S2 | `labels` + `case_labels` tables |
| 0032 | `0032_company_skill_policies.sql` | S6 | `company_skill_policies` one-row-per-company table |
| 0033 | `0033_decision_effect_executions.sql` | S3 | `decision_effect_executions` per-effect rows |

Superseded lane proposals (recorded so no lane re-derives
them): S10 design proposed comment-trust as `0029` (kept);
cases/decisions lane proposed case_documents=`0029`,
labels=`0030`, annotations=`0031` conditional,
decisions=`0032` (all renumbered by this table);
skills lane proposed skill policies=`0029` (renumbered to
`0032`). Case annotations get NO number this phase (deferred,
section S2.3); if a future phase funds them, the
coordinator assigns the next free number by amendment BEFORE
the lane starts. No gaps: every number above ships a file +
registration row this phase.

House style: TEXT ids/timestamps, `*_json` TEXT payloads,
FK cascades mirroring upstream schemas cited per slice.
`case_events` CHECK already contains `document_revised`,
`label_added`, `label_removed`
(`crates/paperclip-db/migrations/0025_cases.sql:68-72`) —
no CHECK widening in 0030/0031.

---

## S1. S10 FUSED sourceTrust — all four parts or DEFER-LOUD (0029)

Verdict carried from Phase 10 (`2026-12-09-phase10-contract.md:
314-326`, review `:62-72`): ship ONLY as one fused slice —
(i) board-only policy writers, (ii) snapshot retain-writer
with overwrite, (iii) stamping at writes, (iv) reader-relative
redaction — or re-DEFER loudly. Columns alone are inert
(`0022_trust_policy_columns.sql:7-8` landed part (i) columns
last phase; store ops at `lib.rs:6608-6727` have zero server
callers today). Stamped-but-unredacted is an active leak.
Partial fuse is forbidden: if any part cannot land, the whole
slice reports DEFER-LOUD and 0029 is not created (next slices
renumber by coordinator amendment BEFORE lanes start, Phase 10
section 3 rule).

D2 ADOPTED (coordinator adjudication, recorded here): policy
writers are board-only — stricter than upstream's
host-command-paths-only PATCH guard
(`routes/projects.ts:533-548` via `workspace-command-authz.ts:
70-75`). An agent therefore cannot set, clear, or weaken its
own project/issue/agent policy anywhere (section S1.5). Owner
ratification of D2 remains a section-12 review flag; it does
not block this slice (coordinator pin governs).

IN-slice loud defers (each branch explicit; none silent):
`workspaceSourceProject` input always `None`; whole
`withHumanDirectedWork` exception absent (fails closed);
boundary-field consumers (allowedAgentIds/secrets/toolClasses/
promotion) carried not enforced; full executionPolicy schema
normalization (only trust subtree strict-validated); create-
surface policy keys ignored; `issues.source_trust` column and
promotion writer surface absent (nothing can create promoted
rows); `assertCaseTrustedForExecution` historical scan deferred
to the annotations-era cases work (write gate + denied-read
403 only, section S1.4); GET policy-projection parity (policies
surface via PATCH read-back only); runner muse-branch document
projection deferred under D6. Explicit-passthrough refusal
(`document-source-trust.ts:41-43`) is permanent, not a defer.

Upstream chain (opened by research): resolver
`trust-preset-resolver.ts:283-367`, validators
`validators/trust-policy.ts:9-72`, state resolver
`source-trust.ts:102-207`, retain-writer
`run-trust-preset.ts:17-70`, stamping
`document-source-trust.ts:29-136`, shared shapes
`packages/shared/src/trust-policy.ts:1-85`.

### S1.1 Resolver module (S1 lane, new `services/trust_preset.rs`)

Pure port of `trust-preset-resolver.ts:279-367` plus shapes:

```rust
pub struct PolicySource { pub company_id: Option<Uuid>, pub policy: Option<Value> }
pub struct ResolveCoreInput { pub company_id: Uuid, pub agent: Option<PolicySource>, pub project: Option<PolicySource>, pub workspace_source_project: Option<PolicySource>, pub issue: Option<PolicySource>, pub run: Option<PolicySource> }
pub enum TrustPresetResolution {
    Standard { source_presets: BTreeMap<&'static str, &'static str> },
    LowTrustReview { boundary: Value, source_presets: BTreeMap<&'static str, &'static str> },
    Denied { reason: &'static str, source: Option<&'static str>, detail: String, source_presets: BTreeMap<&'static str, &'static str> },
}
pub fn resolve_core_trust_preset(input: &ResolveCoreInput) -> TrustPresetResolution
pub fn is_issue_within_low_trust_boundary(boundary: &Value, company_id: Uuid, issue_id: Uuid, project_id: Option<Uuid>) -> bool
pub fn validate_trust_policy(policy: &Value) -> Result<(), String>
```

Semantics PIN upstream: parseSource order agent, project,
workspace_source, issue, run (`:283-307`); per source read top
`trustPreset`, top `reviewPreset`, `authorizationPolicy.
trustPreset`, `authorizationPolicy.reviewPreset`,
`authorizationPolicy.trustBoundary` (`:189-205`); implies-low =
preset `low_trust_review` or boundary present (`:217`);
cross-company source deny (`:309-318`); any-implies → low else
standard (`:320-331`); boundary merge in source order with
set-intersection + rootIssue conflict deny + cross-company
boundary deny (`:235-271`); no scoped boundary (rootIssueId |
projectIds | issueIds after intersection, `:273-277,341-348`)
→ `Denied` reason `missing_low_trust_boundary_scope`. Deny
reason strings verbatim from `trust-policy.ts:42-49`.
`LOW_TRUST_ISSUE_ANCESTRY_MAX_DEPTH = 12` defined for later
consumers (resolver never walks ancestry). NO
`human_directed` field on the enum (defer above).

Validator PIN (`validators/trust-policy.ts`): `trustPreset`
enum `{standard, low_trust_review}` else
`unsupported_trust_preset`; `reviewPreset` strict
`{id: low_trust_review, version: 1, rawOutputDisposition:
quarantine}` (`:28-32`); `authorizationPolicy` known keys
validated, unknown keys ALLOWED catchall (`:48-54`) — port
exactly, do not strictify the whole policy; `trustBoundary`
strict keys `{mode: low_trust_review literal, companyId,
projectIds, rootIssueId, issueIds, allowedAgentIds,
allowedSecretBindingIds (GUIDs via `Uuid::parse_str`),
allowedToolClasses (non-empty strings),
outputPromotionTarget {type: issue, issueId GUID} strict}`
(`:16-26`).

Source-trust helpers PIN (`source-trust.ts`):
`LOW_TRUST_QUARANTINED_BODY` exact string (`:12-13`);
`build_low_trust_source_trust(issue_id, run_id, agent_id) ->
Value` (`:60-72`); `is_low_trust_quarantined(&Value) -> bool`
(preset + disposition, `:29-31`); `redact_quarantined_body`
(body only, `:33-41`); `sanitize_quarantined_comment`
(body + presentation/metadata null, `:43-58`).

Async state resolver PIN:

```rust
pub enum ActorSourceTrustState { Standard, LowTrustReview { source_trust: Value }, UnverifiedRun { source_trust: Value } }
pub struct IssueTrustContext { pub issue_id: Uuid, pub company_id: Uuid, pub project_id: Option<Uuid> }
pub struct SourceTrustActor { pub agent_id: Option<Uuid>, pub run_id: Option<Uuid> }
pub async fn resolve_actor_source_trust_state(store: &Store, issue: &IssueTrustContext, actor: &SourceTrustActor) -> Result<ActorSourceTrustState, TrustDeny>
```

Port `:111-189`: agent via `get_agent` +
`get_agent_permissions` (`lib.rs:1502`; company mismatch →
agent source `None`); project via
`get_project_execution_policy` (`lib.rs:6608`); run row =
given `run_id` but missing/company/agent mismatch →
`UnverifiedRun` quarantined (`:143-154`); issue via
`get_issue_execution_policy` (`lib.rs:6622`); run policy =
snapshot `executionPolicy` via `get_run_context_snapshot`
(`lib.rs:6718`, non-object → `None`). Denied →
`Err(TrustDeny)` (handlers 403; upstream forbidden
`:175-177`). Low → `LowTrustReview{build_low_trust}`. Board /
non-agent caller handling stays caller-side (`Standard`,
`source-trust.ts:107-109`).

Input availability (closed by architect evidence): companyId
YES; agent.permissions YES read (`lib.rs:1502`, no writer
anywhere today — section S1.5); project/issue policies YES;
run snapshot YES; workspaceSourceProject ABSENT-DEFER
(field exists, every caller passes `None`; Rust `run_once`
has no workspace selection); humanDirectedIssueId
ABSENT-DEFER whole (`issues` has no conversation columns, no
`_paperclipWakeContext` writers).

### S1.2 Snapshot retain-writer with overwrite (parts ii)

Strip chokepoint (L-DB, no signature change):
`enqueue_wakeup_inner` (`lib.rs:1723-1827`) clones the payload,
removes the top-level `executionPolicy` key if object, binds
the stripped value to BOTH inserts (wakeup payload `:1781`,
`context_snapshot` `:1821`). Every current caller already
builds minimal server payloads (`routes_core.rs:841`,
`routines.rs:475`, `routes_mcp4.rs:3886`, `routes_issues.rs:
701`); the strip defends the pub Store API + future callers.
Strip completeness PIN (adversarial): only the top-level
`executionPolicy` key is stripped at enqueue; nested
`authorizationPolicy`/`reviewPreset` spellings cannot survive
separately because the resolver reads policy ONLY from typed
sources + snapshot `executionPolicy` — a forged top-level key
is the sole forge sink, and retain (below) overwrites it.

Retain service PIN (S1 lane):

```rust
pub async fn resolve_and_retain_run_trust_preset(store: &Store, company_id: Uuid, agent_id: Uuid, run_id: Uuid) -> Result<RetainOutcome, RetainError>
pub struct RetainOutcome { pub resolution: TrustPresetResolution, pub execution_policy: Option<Value> }
pub enum RetainError { Conflict(String), Denied { reason: String, detail: String }, Store(StoreError) }
```

Port `run-trust-preset.ts:17-70` minus tx/human-directed:
(1) `get_run` verify company+agent else `Conflict("Cannot
retain policy for an inactive execution")`; (2) existing =
snapshot `executionPolicy` (non-object → `None` for resolver,
`{}` for merge); (3) gather agent/project/issue inputs per
S1.1, `workspace_source = None`, run = `{company, existing}`;
(4) Standard → write NOTHING, return existing (upstream
`:45-47`); Denied → write nothing, `Err(Denied)` (caller
settles run Failed with `trust_preset_denied: {reason}:
{detail}`; upstream containment 422 code has no Rust
equivalent — recorded divergence); LowTrustReview → merged =
`{..existing_obj, trustPreset: "low_trust_review",
authorizationPolicy: {..existing.authorizationPolicy_obj,
trustPreset, trustBoundary: boundary}}` (`:49-57` exact),
persisted via the tightened stamp op (S1.6). Overwrite
guarantee: caller policy is never merged — only the
server-resolved merge above is written.

Call sites (exactly two, S1 lane): (i) `services/heartbeat.rs`
`run_once` after claim (`:474-483`) and runnable-agent gate,
BEFORE budget/checkout/adapter/token/execute. Denied → settle
Failed (pattern `:550-567`), adapter never executes, no token
minted. Prompt snapshot re-read picks retained policy
automatically. (ii) `routes_issues.rs` checkout no-runId arm
(`:696-715`): after `enqueue_and_checkout` returns the running
run, retain before responding; Denied → settle Failed then
403 loud. Explicit-runId arm does NOT re-retain (dispatch
already retained; recorded). Idempotent-replay runs
(`lib.rs:1736-1740` returns existing run) flow through the
same two sites because checkout re-reads the snapshot.

### S1.3 Stamping at writes (part iii)

Server-derived only (`document-source-trust.ts:29-58`);
explicit passthrough refused; body keys `sourceTrust` /
`source_trust` never read (stripped by omission/strictness).

```rust
pub struct WriteTrust { pub created_by_run_id: Option<Uuid>, pub source_trust: Option<Value> }
pub async fn resolve_document_write_source_trust(store: &Store, issue: &IssueTrustContext, actor: &Actor) -> Result<WriteTrust, TrustDeny>
```

Board → `{None, None}`. Agent → validated run = `actor.run_id`
(run-token only, `auth.rs:106-110`) validated exists+company
via `get_run` (invalid → `None`); state Low/Unverified →
`build_low_trust{issue, validated_run, agent}`; Standard →
`None`; Denied → `Err` (403). DIVERGENCE PINNED: upstream
accepts body `createdByRunId`; Rust authorship is server-
derived (`routes_mcp4.rs:181-187`) so the run comes ONLY from
the verified `Actor`.

Points PIN: (1) Document PUT `routes_mcp4.rs` upsert (`:897`):
compute WriteTrust after `require_write_access`; INSERT binds
`source_trust` (replaces NULL `:841`); UPDATE arm sets
`source_trust` (CAS preserved `:1026-1053`); revision insert
gains `created_by_run_id = validated_run` (replaces hardcoded
NULL `:1136`) at all call sites. (2) Restore (`:1166`): port
`document-source-trust.ts:60-136` — restorer trust via the
write path; board/standard restorer of an agent revision
resolves original-author state (original run validated
company-only `:92-94`); original Denied → quarantined
fail-closed (`:108-120`); preserve-original when actor trust
is `None` and restored stamp exists (`:123`); document stamp =
actorTrust ?? restored ?? NULL (`:125`). (3) Issue comments
`routes_issues.rs` create (`:777`): stored `created_by_run_id`
:= validated actor run (body `runId` `:789` ignored for
storage and trust — pinned behavior change); stamp via same
resolve; store gains the param (S1.6, migration 0029). (4)
Annotation comments `routes_mcp4.rs` add (`:1982`): stamp via
resolve; `annotation_comment_value` (`:1809`) sets
`sourceTrust` = stamp-or-null; store binds it (S1.6).
Case-document writes (S2) stamp NULL this phase — S1 owns
stamping semantics; S2 wiring follows in its slice if the
coordinator orders it (recorded, not silent).

### S1.4 Reader-relative redaction (part iv)

```rust
pub enum Exposure { Raw, Redact }
pub async fn reader_exposure(store: &Store, actor: &Actor, issue: &IssueTrustContext) -> Result<Exposure, TrustDeny>
```

Board → `Raw` (upstream trusted reviewers receive raw,
`routes/issues.ts:4501-4502` — correction to naive
standard-redacts). Agent → LowTrustReview `Raw`, Standard |
UnverifiedRun `Redact`, Denied → `Err` 403 (`:4509-4511`).
API-key agent (`run_id None`) resolves with `run = None`.
`is_positively_low_trust` = state == LowTrustReview only
(`source-trust.ts:200-207`). Redaction is server-side on every
read below; MCP forwards (`mcp.rs:964-1056`) inherit it.

Points PIN: (1) `routes_mcp5.rs` heartbeat-context (`:76`):
after `require_company` (`:88`) compute exposure; wakeComment
sanitize body-only if quarantined && Redact (Rust projection
has no presentation/metadata keys — recorded);
continuationSummary body-only, title KEPT (`task-context.ts:
119-125`); needs `sourceTrust` projection (S1.6). (2)
`routes_mcp4.rs` document list/get (`:684/:715`):
quarantined && Redact → body = `LOW_TRUST_QUARANTINED_BODY`,
title = `None` (runner non-muse shape
`paperclip-runner-tool-authority.ts:3180-3188`); revisions
list/get (`:726/:761`): latest follows document stamp;
non-latest re-derived per revision (writer permissions +
writer-run snapshot policy; workspace `None`; user-authored →
Raw `:3249-3251`; cannot-derive → withhold fail-closed
`:3246-3255`; Denied re-derive → withhold, not 403 mid-list).
Annotation reads sanitize each quarantined comment body if
Redact. (3) `routes_issues.rs` list/get comments (`:762/:832`)
sanitize bodies if Redact (needs S1.6 projection). (4) Cases
(`routes_cases.rs`, S1 hunks before S2): agent readers resolve
against the work-link issue (absent link → pseudo-context
`{company, projectId: case.projectId}` per `case-access.ts:
38`); Denied → 403 on get/list/list-for-issue; detail embeds
no bodies today (S2 owns embeds) so gate-only, no field
redaction. Agent case WRITES (patch `:630`, link route):
run mismatch or any non-null `sourceTrust` or Denied → 403
`Low-trust work must use its governed review path before
writing or executing case work` (`case-access.ts:14,19-42`
bounded port). Board unaffected. (5) Runner muse projection
DEFERRED loud under D6. No document search route exists in
Rust (verified by research grep); any future search must gate
snippets through this same exposure rule before shipping.

### S1.5 Board-only writers (part i writes; D2 adopted)

No new routes. `LocalImplicit` board counts as board
(`auth.rs:134-140`).

- `routes_core.rs` `patch_project` (`:1080`): key
  `executionWorkspacePolicy` — absent = unchanged, `null` =
  clear, object = validate+set, other = 422. Agent actor +
  key PRESENT (any value incl. `null`) → 403
  `executionWorkspacePolicy can only be set by board users`
  immediately after load + `require_company` (`:1087-1088`),
  before `update_project`. Board validate via
  `trust_preset::validate_trust_policy` (trust subtree only;
  remainder opaque-preserved — full
  `projectExecutionWorkspacePolicySchema` port DEFERRED
  recorded). Apply widened setter (S1.6); response =
  `to_json(updated)` + `executionWorkspacePolicy` read-back.
- `routes_issues.rs` `patch_issue` (`:491`): `PatchIssueBody`
  gains `execution_policy: Option<Option<Value>>`
  (`#[serde(default)]`: absent `None` / null `Some(None)` /
  value `Some(Some)`). Agent + `Some(_)` → 403 before
  `require_assignee_actor` (`:515`), after `load_issue`.
  Board: same trust-subtree validate (stages/monitor opaque-
  preserved; `normalizeIssueExecutionPolicy` full port
  DEFERRED recorded divergence vs upstream 422-on-stages);
  `null` → clear via widened setter after
  `update_issue`/`set_issue_status` (`:558-585`); response
  inserts `executionPolicy` read-back for this handler only.
  Create surfaces: `executionPolicy` on POST create IGNORED
  this slice (typed bodies drop it) — policy settable only
  via PATCH, recorded divergence (upstream create normalizes
  `routes/issues.ts:15991`).
- Agent PATCH (`routes_core.rs:603-656`) CLOSED by architect
  evidence: self-patch allowlist is exactly
  `{name, title, capabilities}` (`:615-624`); `AgentUpdate`
  (`lib.rs:3389-3399`) has no `permissions` field and
  `update_agent` (`lib.rs:3452+`) never writes the
  `permissions` column — the column has NO writer in Rust
  today (only reader `lib.rs:1502`). An agent therefore
  cannot set its own `authorizationPolicy.trustPreset`
  (resolver source 1, `trust-preset-resolver.ts:283-286`)
  through any surface this phase. S1 adds a regression test
  pinning this; adding a permissions writer is OUT (needs
  its own board-only design).
- MCP generic forward (`mcp.rs:1117,1467-1501`): architect
  opened `normalize_api_path` — path-traversal/scheme guard
  only, then forwards any verb to `/api...` with the caller's
  own credentials. It cannot exceed server-side authz: the
  board-only checks above run in the PATCH handlers
  regardless of ingress. Recorded confirmed; no MCP change.

### S1.6 Store ops (L-DB only)

Landed reused: `get_project_execution_policy` (`lib.rs:6608`),
`get_issue_execution_policy` (`:6622`), `get_agent_permissions`
(`:1502`), `get_run_context_snapshot` (`:6718`),
`get_run`/`get_issue`/`get_project`/`get_agent`.

1. NEW migration `0029_issue_comment_trust.sql`:
   `ALTER TABLE issue_comments ADD COLUMN source_trust TEXT;`
   registered last in MIGRATIONS. `documents.source_trust`
   (`0010_issue_documents.sql:17`) exists; NO other schema
   change. `issues.source_trust` stays deferred (S1 header).
2. Widen `set_project_execution_policy` (`lib.rs:6633`) /
   `set_issue_execution_policy` (`:6659`): `Value::Null` →
   `SET col = NULL` (clear); object unchanged; else
   InvalidData (existing `p10_invalid`). Signatures unchanged.
3. Tighten `stamp_run_execution_policy` (`lib.rs:6685`) to
   `(&self, company_id: Uuid, agent_id: Uuid, run_id: Uuid, policy: &Value) -> StoreResult<()>`:
   single tx SELECT `context_snapshot` WHERE
   id+company+agent+status=`running` (absent → NotFound /
   Conflict `Cannot retain policy for an inactive execution`);
   parse-or-`{}`, set `executionPolicy`, UPDATE same scoped
   predicates, rows != 1 → Conflict. Completes the Phase 10
   "scoped run+company" pin the landed body omitted
   (agent+status added; FOR UPDATE serialization divergence
   recorded — optimistic single-writer claim makes the race
   unreachable). Zero callers today (research grep); INT
   compile gate confirms.
4. `enqueue_wakeup_inner` strip (S1.2) — no signature change.
5. `create_comment` (`lib.rs:1094`) gains trailing
   `source_trust: Option<&Value>` param; INSERT column;
   `list_comments` (`:1132`) + `get_issue_comment` (`:1170`)
   projections += `sourceTrust` parsed-or-null (credential
   `redact_value` wrapper order unchanged; trust redaction
   handler-side). Mechanical caller flip: issue-comment
   handler passes the stamp; all other callers pass `None`.
6. `get_issue_document_by_key` (`lib.rs:1328`) projection +=
   `sourceTrust` for heartbeat-context.
7. `add_annotation_comment` (`lib.rs:9586`): bind
   `sourceTrust` from the comment Value (object → JSON text;
   null/absent → NULL) replacing hardcoded NULL (`:9605`).
   No signature change.

Tests PIN (fused-slice gate; any part red → whole slice
DEFER-LOUD): resolver matrix (standard / low-via-issue-
boundary / missing-scope deny / cross-company deny /
conflicting-root deny / reviewPreset-object / invalid-preset
reasons); forge-strip at enqueue + standard `run_once` stays
clean + low snapshot equals server merge; retain-denied
settles Failed, fake adapter execute-count 0, no token env;
writers (agent 403 incl. null-clear attempt, board set/clear,
422s on bad trustPreset + bad-GUID boundary, PATCH-without-
key unchanged); agent-PATCH permissions regression (S1.5);
stamping+redaction matrix (low run-token PUT → quarantined
stored w/ sourceRunId; board GET raw; standard agent GET
placeholder+title-null; low agent GET raw; API-key agent
placeholder; forged body sourceTrust ignored; board restore
preserves quarantine+original authorship; low comment →
heartbeat-context standard redacted/board raw; cases low
agent PATCH 403, denied agent GET 403); unverified-run unit
test at service layer (HTTP path 401-guarded by live-status
check `auth.rs:423-428` — recorded).

---

## S2. Cases documents + labels bounded core (0030, 0031) — GO

Base: cases core shipped Phase 10 (`0025`, 8 routes behind
`enableCases`, D3 company-gate divergence). Today detail
embeds `documents: []` / `labels: []`
(`routes_cases.rs:161-163`), PATCH `labels` → 422
(`:638-642`), label list filters loud-422 (`:464-466,505-511`;
store `lib.rs:8304`). S2 closes documents (7 routes) + labels
(3 routes + PATCH set + list filter + detail embeds).
Case annotations and handoffs are DEFERRED (S2.3).

Shared order PIN: `assert_enabled` FIRST (`routes_cases.rs:
67-79` pattern) then `load_case` D3 company gate
(`:118-155`). Writes company-gated only — NO board-only
lock/delete, NO CORE-lite assignee rule (cases have no
assignee); recorded divergence vs issue-doc gates, consistent
with shipped cases authz. SQL tenancy PIN (adversarial):
company equality across case, link, and document in every
query (upstream `case-task-documents.ts:39-42`). S1 trust
gate (S1.4 point 4) applies to case reads/writes unchanged;
case-document bodies stamp `source_trust` NULL (S1.3).

### S2.1 Case documents (0030; new `routes_case_documents.rs`)

Migration `0030_case_documents.sql` mirrors upstream
`packages/db/src/schema/cases.ts:132-148` TEXT-style:
`case_documents(id, company_id FK cascade, case_id FK
cascade, document_id FK cascade, key, created_at,
updated_at; UNIQUE(company,case,key), UNIQUE(document),
idx(company,case,updated))`. Reuses `documents` /
`document_revisions` verbatim (`0010_issue_documents.sql:
8-41`).

PINNED routes (7): `GET|PUT|DELETE
/api/cases/{id}/documents/{key}`; `POST
.../documents/{key}/lock`; `POST .../unlock`; `GET
.../documents/{key}/revisions`; `POST
.../documents/{key}/revisions/{revisionId}/restore`
(upstream `routes/cases.ts:881-888,1086-1396,1549-1601`).
Parity order: load → key validate → body validate →
locked 409 → baseRevision rules.

Key validator PIN = upstream `documentKeySchema` on the RAW
segment (no trim/lowercase): 1..120 chars
`^[A-Za-z0-9_.:-]+$` else 422 (upstream 400 — recorded
divergence, house 422 precedent `routes_mcp4.rs:268-271`).
Body PIN = upstream `upsertCaseDocumentSchema`: title
trim ≤200 opt, format trim 1..80 default `markdown` (stored
verbatim, NOT forced markdown — differs from issue PUT),
body required ≤200000 chars with NO multiline normalization
(upstream case path has none — differs from issue PUT),
changeSummary trim ≤1000 opt-null, `baseRevisionId` uuid
opt-null; unknown keys 422 strict.

Semantics PIN upstream: create title defaults to key; update
title absent keeps existing title; format always overwritten
from body; revision +1; PUT existing+missing base → 409,
mismatch → 409, missing+supplied base → 409 (message-only
envelopes, no code field — recorded); locked checked before
base; NO agent locked-redirect (issue-only Phase 8 feature);
DELETE missing → 200 `{ok:true}`, locked → 409, else tx
delete revisions+link+document; lock/unlock idempotent;
restore: source must belong to document else 404,
already-latest → 409, new revision changeSummary `Restored
from revision {n}`; CAS on `latest_revision_id` in tx
(`routes_mcp4.rs:1026-1053` precedent) + unique arbiter →
409 on concurrent create (replaces PG advisory lock,
recorded). `document_revised` case event in same tx;
activity `case.document_revised` best-effort post-commit
(ids only). `autoLinkRunIssue` DEFERRED loud.
`flip_stale_targets`/reference remap NOT called (issue-thread
specific). Case PUT does NOT remap annotations (none can
exist — S2.3 loud gap).

Response shapes PIN upstream verbatim: GET/lock/unlock = flat
document row camelCase incl. BOTH `latestBody` and `body` +
`key` (`cases.ts:579-585`); PUT = `{document:{...row,
latestBody}, revision:{...row}}` (no key/body alias);
restore = `{document:flat, revision, restoredFromRevisionId,
restoredFromRevisionNumber}`; DELETE `{ok:true}`; revisions
GET = `{key, document:{id,title,format,latestRevisionId,
latestRevisionNumber}, revisions:[...]}` DESC with
`actorAgentName:null`, `issue:null` enrichment DEFERRED
(honest nulls, recorded). Detail embed (S2 lane edits
`routes_cases.rs` `case_detail`): `documents [{key,
document}]` ordered key ASC; `?includeDocumentBodies=false`
on GET+PATCH detail omits `latestBody`, default true
(upstream `:446-466,500-514`).

Store ops PIN (L-DB only):

```rust
pub async fn get_case_document(&self, company_id: Uuid, case_id: Uuid, key: &str) -> StoreResult<Option<Value>>
pub async fn list_case_documents(&self, company_id: Uuid, case_id: Uuid, include_bodies: bool) -> StoreResult<Vec<Value>>
pub async fn put_case_document(&self, company_id: Uuid, case_id: Uuid, key: &str, title: Option<&str>, format: &str, body: &str, change_summary: Option<&str>, base_revision_id: Option<Uuid>, actor_type: &str, actor_user_id: Option<&str>, actor_agent_id: Option<Uuid>) -> StoreResult<Value> // {document,revision}; Conflict = locked/stale/concurrent-create
pub async fn set_case_document_lock(&self, company_id: Uuid, case_id: Uuid, key: &str, locked: bool, actor_agent_id: Option<Uuid>, actor_user_id: Option<&str>) -> StoreResult<Value>
pub async fn list_case_document_revisions(&self, company_id: Uuid, case_id: Uuid, key: &str) -> StoreResult<Option<Value>>
pub async fn restore_case_document(&self, company_id: Uuid, case_id: Uuid, key: &str, revision_id: Uuid, actor_type: &str, actor_user_id: Option<&str>, actor_agent_id: Option<Uuid>) -> StoreResult<Value> // Conflict locked/already-latest, NotFound doc/revision
pub async fn delete_case_document(&self, company_id: Uuid, case_id: Uuid, key: &str) -> StoreResult<bool> // false = missing; Conflict locked
```

### S2.2 Labels (0031; `routes_cases.rs` hunk, S2 lane)

Migration `0031_labels.sql` mirrors upstream
`labels.ts:4-18` + `cases.ts:150-165`: `labels(id,
company_id FK cascade, name, color, created_at, updated_at,
UNIQUE(company_id,name))`; `case_labels(id, company_id,
case_id FK cascade, label_id FK cascade, created_at,
updated_at, UNIQUE(case_id,label_id))`.

Store ops PIN (L-DB only):

```rust
pub async fn list_labels(&self, company_id: Uuid) -> StoreResult<Vec<Value>> // ORDER name ASC, id ASC
pub async fn create_label(&self, company_id: Uuid, name: &str, color: &str) -> StoreResult<Value> // Conflict on unique name
pub async fn delete_label(&self, company_id: Uuid, id: Uuid) -> StoreResult<Option<Value>> // company-scoped; FK cascade clears case_labels
pub async fn list_case_labels(&self, company_id: Uuid, case_id: Uuid) -> StoreResult<Vec<Value>>
```

Label set handling inside `patch_case` tx PIN (atomicity):
optional `labelIds` (uuid strings ≤100) performs belong-check
(all rows in company else InvalidData → 422 `One or more
labels do not belong to company`, whole patch rolls back),
deletes removed + `label_removed` events, inserts added
(existing kept) + `label_added` events, ALL before the main
updated/status_changed/fields_changed event (upstream
`cases.ts:1692-1739`). Handler accepts `labels`/`labelIds`,
`labelIds` wins if both (upstream `:1658`); remove the
`routes_cases.rs:638-642` 422 rejection; each entry must be a
UUID string else 422.

Routes PIN (3, NOT behind `enableCases` — upstream labels
router is ungated; company gate only): `GET
/api/companies/{cid}/labels`; `POST` same → 201 (name trim
1..48 chars, color `^#[0-9a-fA-F]{6}$` else 422; unique
violation 409 recorded stricter vs upstream 500); `DELETE
/api/labels/{id}` (load company → `require_company` → delete;
missing/cross 404; returns removed row). Validator upstream
`validators/issue.ts:1062-1067`; service order
`services/issues.ts:13453-13458`. Activity
`label.created`/`label.deleted` best-effort.

List filter PIN: add `label,labelId` to LIST_KEYS
(`routes_cases.rs:464`); precedence `labelId ?? label`
(upstream `:826`); store `list_cases` removes
label/labelIds from the loud-unsupported set (`lib.rs:8304`)
and filters via `case_labels` subquery keyed by
`filters.labelId`; unknown label id → empty list (upstream
parity, not 422); non-UUID → 422. Detail `labels` embed
populated (full rows, name ASC, upstream `:448-454,500`)
replacing `[]`.

Tests PIN: flag-off 404 first (documents only); create→GET
flat shape incl. `latestBody`+`body`; PUT missing/mismatched
base 409s; locked PUT/lock-idempotent/unlock; restore
round-trip + already-latest 409; DELETE missing ok + locked
409; revisions envelope; detail embed ordered +
`includeDocumentBodies=false`; cross-company 404;
`document_revised` events; concurrent-create 409; label CRUD
+ validation matrix (name/color caps, dup name 409, cross-
company DELETE 404); PATCH labels replace+events+rollback-
on-foreign-label; empty array clears; labelIds precedence;
list `?labelId=` filter; detail labels order.

### S2.3 DEFERRED inside cases (loud; section 10)

- Case annotations (7 routes, upstream `cases.ts:890-1084`):
  ABSENT (404) until an owner-rebuild slice lands
  (`document_annotation_threads` issue_id NOT NULL today,
  `0019_document_annotations.sql:13`). Re-entry criteria:
  rebuild with exactly-one-owner CHECK (upstream
  `document_annotation_threads.ts:84-87`), widened store
  signatures, `pub(crate)` helper lifts from `routes_mcp4.rs`
  under INT coordination, S1 historical trust scan
  (`assertCaseTrustedForExecution`) wired then. FIRM PIN
  recorded by research (widened signatures, gates, remap);
  this contract funds none of it this phase.
- Case handoffs (4 routes, `case-handoffs.ts:15-36`):
  DEFERRED. Architect-opened service body
  (`services/case-handoffs.ts`, 679 lines) calls the
  authorization `decide` substrate (`:89-98,110-151`) that
  does not exist in Rust — same blocker class as decisions
  `assign_issue`. Re-entry: authorization decide substrate
  (Phase 12 candidate, shared with S3 re-entry).
- Attachments (`cases.ts:1449`): DEFERRED (binary substrate
  undesigned this phase).

---

## S3. Decisions effects bounded core (0033) — GO 2/6; full parity NO-GO

Assessment verdict (research result 5, architect-confirmed):
a safe subset EXISTS — `comment_on_issue` and
`update_issue_status` execute on complete Rust substrate;
the other four types have named missing substrates and are
firm-DEFERRED per-effect loud. Full six-type parity stays
NO-GO (criteria below). This slice closes the Phase 10
`effectsDeferred` + NULL `execution_status` deferral for the
two executed types only.

Upstream evidence: types `packages/shared/src/types/
decision.ts:19-80`; executions schema
`packages/db/src/schema/decisions.ts:100-121`; lifecycle
`services/decisions.ts:411-585,688-734,772`; continuations
`services/decision-continuations.ts:10-39`. Rust today:
effects deferred loud (`routes_decisions.rs:1-10`),
`outcome()` hardcodes `executions: []` (`:169-174`), six
types validated at create (`:344-535`), snapshots carry
status/assignee/updatedAt only (`:847-873`), store claims
leave `execution_status` NULL (`lib.rs:7769-7930`), no
executions table (`0024_decisions.sql:1-5`).

### S3.1 Execute PIN (synchronous, sequential effect-index order)

Times when: inside decide, upstream `:688` order. Authz PIN
(recorded divergence): origin-intersection + agent-
interaction policy DEFERRED — no Rust decide/policy substrate
exists (`auth.rs:82-181` company gate only; adversarial scan
demanded the port, research proved the substrate absent, so
the bounded substitutes are the contract): signed-spec only
(HMAC verify already gates decide; `decision-spec-v1`),
every referenced issue exists in the decision company else
failed/`invalid_effect_reference`, strict staleness vs signed
snapshot else skipped/`target_changed` (lenient skips check).
`{{input.X}}` interpolation ported pure (`decisions.ts:
73-75`) applied ONLY to visible texts (bodyMarkdown/comment);
upstream full-effect-JSON interaction scan deferred with the
policy. Strict-compare PIN: normalize snapshot `updatedAt`
AND issue `updated_at` via parse→fmt before compare (snapshot
strings are seconds-form, stored form is millisecond-form —
raw compare would false-skip).

Per-effect atomicity PIN: ONE store tx per effect
(claim-insert + checks + mutation + activity + finish
update); crash rolls back cleanly to unclaimed. Stranded-
claimed recovery sweep DEFERRED loud (recorded gap; row
stays `claimed` visible). Aggregate settle CAS
`running → succeeded (all executed) / partial (some) /
failed (none)` (zero effects → succeeded); skipped counts
as not-executed (upstream `:689-693`).

### S3.2 Defer PIN (per-effect loud rows, never fake executed)

Each deferred effect records an execution row `failed`,
`error='deferred_effect_type'`, result `{reason:
'deferred_effect_type', effectType}`:

- `assign_issue` — needs `tasks:assign` decide with scope +
  interaction assign op; assignment also drives wakeup
  routing. Re-entry: authorization substrate.
- `create_issue` — Rust `create_issue` has NO idempotency key
  (`lib.rs:429-438`); replay would duplicate. Re-entry:
  idempotent create + `blockedBy` writes (bundled with next).
- `resolve_blocker` — NO `issue_relations` write op in prod
  Rust (read-only `lib.rs:1268-1323`). Re-entry: relation-
  writes slice (with create_issue above).
- `cancel_issue_tree` FIRM DEFER — destructive; Rust signed
  snapshots lack `descendantIds` (`routes_decisions.rs:
  847-873` vs upstream `:190-203`), so upstream semantics
  fail every current decision closed. Re-entry needs snapshot
  change at create (immutable for existing open decisions) +
  descendant authz. Archive proposals remain NO-GO.

Full-parity NO-GO criteria (all required to flip): decide
substrate exists; interaction policy exists; relation writes
+ idempotent create exist; snapshot carries descendantIds
for new decisions. Until then this section stands.

### S3.3 Continuation delivery (bounded, included)

PIN deliver attempt after settle/dismiss/cancel/lazy-expire
when policy = `wake_origin_agent` AND
`metadata.continuationPending = true` (upstream
`decision-continuations.ts:22-39`): `enqueue_wakeup(company,
origin_agent, Some(origin_issue), source=
'decision_continuation', payload={decisionId,outcome,
chosenOptionId,executionStatus}, idempotency_key=
'decision-continuation:{id}', requested_by=('system',
'decision-executor'))`; on Ok CAS-flip pending→false +
`continuationDeliveredAt`; on Conflict leave pending=true +
`tracing::warn` (sweep DEFERRED loud). Outcome map:
expired/cancelled/decided (`:28-30`).

Lifecycle PIN: `claim_decision_decide` SET
`execution_status='running'`; `claim_decision_dismiss` SET
`'succeeded'` (upstream `:772`, today NULL);
cancel/dismiss/decide ops merge `continuationPending=true`
when wake policy (replaces `effectsDeferred`/
`continuationDeferred` metadata — handler `claim_metadata`
`routes_decisions.rs:1258-1269` deleted); replay path
returns existing rows + deliver attempt, NO re-execution.

Migration `0033_decision_effect_executions.sql` mirrors
`decisions.ts:100-121`: `decision_effect_executions(id,
decision_id FK cascade, effect_index, effect_type,
target_issue_id FK, status CHECK(claimed,executed,failed,
skipped) DEFAULT claimed, result_json, error,
activity_log_id FK SET NULL, executed_at;
UNIQUE(decision_id,effect_index); idx target)`. No
`created_at` (upstream parity).

Store ops PIN (L-DB only):

```rust
pub async fn execute_decision_comment_effect(&self, decision_id: Uuid, effect_index: i64, company_id: Uuid, issue_id: Uuid, body: &str, decided_by_user_id: &str, origin_run_id: Uuid, client_request_id: &str, expected_updated_at: Option<&str>, activity_details: &Value) -> StoreResult<Value>
pub async fn execute_decision_status_effect(&self, decision_id: Uuid, effect_index: i64, company_id: Uuid, issue_id: Uuid, status: &str, comment: Option<&str>, decided_by_user_id: &str, origin_run_id: Uuid, client_request_id: &str, expected_updated_at: Option<&str>, activity_details: &Value) -> StoreResult<Value>
pub async fn record_deferred_decision_effect(&self, decision_id: Uuid, effect_index: i64, effect_type: &str, target_issue_id: Uuid, activity_details: &Value) -> StoreResult<Value>
pub async fn list_decision_effect_executions(&self, decision_id: Uuid) -> StoreResult<Vec<Value>>
pub async fn settle_decision_execution(&self, decision_id: Uuid, execution_status: &str, metadata: &Value) -> StoreResult<Value> // CAS WHERE execution_status='running'
pub async fn mark_decision_continuation_delivered(&self, decision_id: Uuid, delivered_at_rfc3339: &str) -> StoreResult<bool>
```

Semantics: comment op tx = claim-or-return-terminal;
missing/cross-company issue → failed/
`invalid_effect_reference` (activity `decision.effect_failed`);
`Some(expected) != current(normalized)` →
skipped/`target_changed`; insert comment via the S1-shaped
`create_comment` (unique `client_request_id`: Conflict →
fetch existing id → executed `{commentId}`); finish
executed. Status op same shape; status UPDATE replicates
`set_issue_status` stamps (`lib.rs:1067-1091`) in-tx;
optional comment insert; result `{issueId,status}`.
Deferred op idempotent claim-or-return → failed/
`deferred_effect_type`.

Provenance PIN (architect-closed): `get_run_provenance`
(`lib.rs:7534-7542`) reads `heartbeat_runs.issue_id` +
`responsible_user_id` scoped by run+company+agent — the
COLUMN, never caller/snapshot `issueId` (upstream
`decisions.ts:149` trusts the snapshot; Rust diverges
stricter, recorded). Handler flow PIN: verify → replay
(terminal return + deliver) → open/expiry/option/inputs
(unchanged) → claim running → log `decision.decided`
(unchanged) → origin responsible via `get_run_provenance` →
per-effect match `{comment_on_issue, update_issue_status →
ops; _ → record_deferred}` with
`client_request_id='decision-effect:{id}:{idx}'` (upstream
lockKey `decisions.ts:413`) → settle → deliver continuation
→ reload outcome+executions 200. Activity inside effect tx:
actor system/decision-executor, agent=origin, run=originRun,
action `decision.effect_executed|failed|skipped`, details
incl. `decidedByUserId` + `originResponsibleUserId`
(responsible-override column absent in `log_activity`
`lib.rs:2642-2653` — divergence recorded, details carry it);
activity row id linked before finish. `outcome()` + get/
decide/dismiss/cancel + decided-list rows carry executions
ordered by effectIndex (widen `routes_decisions.rs:169-174`);
stats unchanged.

Tests PIN: comment executes (author=decider, run=origin,
clientRequestId; executed `{commentId}`); replay same
key/user = no dup comment/row; strict-stale →
skipped/`target_changed` + aggregate failed; lenient-stale
executes; deleted target → failed/`invalid_effect_reference`;
assign effect → failed/`deferred_effect_type` + NO mutation
+ aggregate failed; mixed comment+assign → partial; status
done stamps `completed_at` + optional comment; zero-effect
option → succeeded `executions: []` legitimately; dismiss →
succeeded; continuation wake written idempotently, pending
flipped, replay no re-wake; cross-company target impossible
(snapshot existence at create, existing check).

---

## S4. Import apply bounded core — GO (agent-safe only; no migration)

Verdict: scrub/rollback design CLOSED by research result 1
for the agent-safe core. Upstream reality (opened):
`importBundle` (`company-portability.ts:5276-6612`) is NOT
single-tx except the agent-actor wrapper (`:5290-5303`);
preview-errors abort (`:5320-5323`); sequential writes with
catch deleting ONLY created secret ids (`:6606-6611`) —
partial rows persist upstream. Rust bounded core is
STRONGER (single tx, recorded divergence): preview errors →
422 with zero writes, so no partial state and no
secret-cleanup path is reachable.

Entry check (S4 lane, before coding): open the `strictMode`
call sites + `collectAgentSafeImportPolicyErrors` in
`company-portability.ts` (research sampled only the
secret-mint/`materializeImportEnvInputValues` site,
`:3720-3770`). If strictMode semantics contradict any PIN
below, STOP and report REDESIGN; do not improvise. Rust
preview's own error collection is reused verbatim regardless
(recorded divergence).

### S4.1 Route + gates PIN

NEW `POST /api/companies/{cid}/imports/apply` (agent_safe
only; upstream `routes/companies.ts:1162-1212` shape):
existing_company == route company, inline source only,
`include` = company+agents only. Re-run the FULL preview
validation (`routes_portability.rs:1112-1283`: target/
collision pins, credential walker `:1234-1259`, `secret_ref`
reject `:1260-1269`, plain-sensitive reject `:1270-1283`) at
apply time — preview errors>0 → 422, zero writes (adversarial
TOCTOU pin). Collision strategy `rename|skip` only; `replace`
→ 422 loud. BOARD-ONLY writes: CEO-agent apply → 403 loud
(no `access.decide/agents:create` substrate; upstream
`:1181-1184` — re-entry = decide substrate). Secret minting
is therefore board-only by construction (adversarial pin;
upstream mints at `company-portability.ts:3751-3777`).

Unknown `AgentRole` (domain `lib.rs:200-214`) → preview error
abort (never silent fallback). Adapter `process`/`http`
forbidden agent_safe (upstream `:219,3691`) → preview error
unless `adapterOverrides` supplies a safe type (no silent
`claude_local` default on the import path). Company row NEVER
updated in agent_safe (upstream `:5481` board_full-only; Rust
`companyAction: none` stands, `routes_portability.rs:1380`).
Honor `requireBoardApproval`
(`routes_core.rs:554-572` pattern): pending + `HireAgent`
approval per agent when set. D1 `none` mode untouched (422).

### S4.2 Materializer PIN (ONE new L-DB tx op, shared with S5)

```rust
pub async fn import_agents_atomic(&self, company_id: Uuid, inputs: &[Value], secret_ciphertexts: &BTreeMap<String, String>) -> StoreResult<Vec<Value>>
```

Exact input element shape is lane-internal but MUST carry:
name, role, title, capabilities, adapter_type, adapter_config,
env bindings (plain values + secret-ref names), reportsTo slug
or null, pending_approval bool. Semantics PIN (single
`pool.begin()` tx; `create_agent` `lib.rs:683-717` seams):
agent inserts + env-binding sync (NEW op inside the same tx —
no env-binding sync op exists today; plugin bindings
`lib.rs:8755ff` are the pattern) + reportsTo second pass
(upstream `:5882-5913` mirror) + secret rows (ciphertexts
computed server-side PRE-tx via `routes_secrets.rs:253`
encrypt pattern + `create_secret` `lib.rs:4109-4140` inside
tx). Plain envInputs → plain bindings (sensitive-plain already
preview-rejected). `AGENTS.md` body → `capabilities` verbatim
(recorded divergence vs upstream managed bundle `:5799-5806,
5851-5855`; no FS writes in bounded core, so tx honesty holds).
Name collisions: deterministic slug-suffix dedupe (architect-
verified: NO unique index on `agents.name` — only
`agents_company_status_idx`/`reports_to_idx`,
`0001_phase1.sql:92-93`; plain INSERT at `lib.rs:700-715`).
Any insert failure → whole tx rolls back (zero partial rows,
zero orphan secrets). Returns created agent rows
`[{id,name,action}]`-shaped list for the response.

Response PIN: `{companyId, agents:[{id,name,action:
created|skipped}], warnings:[]}` (action from final
collision resolution inside tx). Preview route unchanged.

DEFER loud (section 10): board_full + new_company import,
`replace`, projects/issues/skills apply, zip/multipart/
GitHub/chunked/jobs, blobs/logo/embedded assets,
instructions FS bundles, permission grants/memberships,
`pauseAutomations`, `paperclip_runner` imports (D6 NO-GO),
CEO hiring-denial scrub (no substrate).

Tests PIN: preview-error bundle → 422 + zero agent/secret
rows; clean bundle → agents created with bindings resolved
(plain + secret-ref decryptable, no plaintext secret in DB);
rename dedupe + skip actions; pending-approval honored;
board-only (CEO agent 403, board 200); second apply with same
bundle → rename-deduped names, no tx failure, no secret
duplication on skipped agents; forced mid-tx failure (bad
FK in second agent) → zero rows from the whole apply.

---

## S5. Teams install agents-only — GO (D5 resolved-feasible; no migration)

D5 verdict (research result 1, architect-confirmed): bodies
EXIST upstream — `packages/teams-catalog/catalog` = 26 files,
19601 bytes; vendored manifest
`crates/paperclip-server/assets/teams-catalog.json` is
BYTE-IDENTICAL to upstream `generated/catalog.json` and every
`files[]` entry's sizeBytes+sha256 matches disk bodies;
license MIT (`packages/teams-catalog/package.json`, speko
LICENSE body). Coordinator leaning adopted as contract pin:
vendor bodies read-only like Phase 9 manifests.

### S5.1 Vendoring PIN (S5 lane, data only)

Non-destructive `cp -r` of upstream
`packages/teams-catalog/catalog/{bundled,optional}` (19601 B)
into `crates/paperclip-server/assets/teams-catalog/catalog/`
preserving manifest `path` fields (e.g.
`catalog/bundled/company-defaults/core-exec-team`). Zero new
deps via `include_str!` table (precedent
`routes_catalog.rs:34-35`). Boot/test integrity PIN: every
vendored body's sha256+sizeBytes MUST equal its manifest
entry; mismatch aborts loud (mirrors upstream membership
guard `teams-catalog.ts:316-330`). Path PIN: manifest
membership + prefix check; reject `../`, absolute, backslash
(adversarial pin — do NOT copy upstream clamp-style
`portable-path.ts:1-11`). Never execute script bodies:
manifest `trustLevel: scripts_executables` → install abort
(S5.2 gates). Frontmatter agent config passes the export
scrub (absolute-command drop, `routes_portability.rs:
583-591`); emit JSON structs, never hand-render YAML from
body strings (adversarial pin).

### S5.2 Install PIN (S5 lane, `routes_catalog.rs` hunk)

Entry check (before coding): open `catalogTeamInstallSchema`/
preview schema bodies in upstream `packages/shared`
validators (research did not). Route body fields
(`collisionStrategy`, `adapterOverrides` shape,
targetManager*) must be pinned from those bodies; if a field
needs substrate Rust lacks, it joins the DEFER list below —
never guessed.

NEW `POST /api/companies/{cid}/teams/catalog/{catalogId}/
install`, board-only (upstream `agents:create`
`routes/teams-catalog.ts:36-63` has no Rust substrate —
recorded, same pin as S4). Flow PIN (upstream
`installCatalogTeam` `teams-catalog.ts:905-976` bounded):
verify sha256+sizeBytes for all team files pre-write (abort
422 zero writes) → trust gates (compatibility ≠ compatible /
scripts_executables / external_sources abort, mirror
`routes_catalog.rs:502-513`) → blocked skill preparations
abort (upstream `:913-915`); catalog/local skills → warnings
only deferred (upstream `:877-891` warning posture) →
materialize AGENTS ONLY via the SAME `import_agents_atomic`
op (S4.2): frontmatter parse (hand-rolled `---` subset
parser, zero deps, loud error on unparseable), name/title from
frontmatter, role-map (roles outside Rust `AgentRole`,
e.g. `engineering-manager`/`content-strategist` → warn +
`General` fallback, NEVER silent Ceo — research-verified
against bodies), body → capabilities, adapterType =
override ?? `claude_local` (BUILT_IN
`crates/paperclip-domain/src/lib.rs:350-367`; emit
defaulted-slugs warning mirror `teams-catalog.ts:940-945`),
reportsTo slug second pass, provenance stamped at create:
`adapter_config.paperclip.catalogTeam = {catalogId,
catalogKey, originHash=contentHash, catalogKind,
catalogCategory, catalogSlug, packageName, packageVersion}`
(upstream `:440-452`; existing reader `routes_catalog.rs:
622-648` reads the first three, extras forward-compatible).
Collision `rename` (suffix-dedupe) | `skip` only. Response
201 `{team, agents[{slug,id,action,name}], skillPreparations,
warnings}`. Installed list (`routes_catalog.rs:653-733`)
works unmodified once stamped.

DEFER loud per slug (warnings, never silent): projects/
tasks/routines/skills materialization, `.paperclip.yaml`
grant semantics (no grant substrate), targetManager
reparenting (upstream `:748-770`). Optional GET files route
from vendored bodies with manifest-membership check
(upstream `routes/teams-catalog.ts:75-80`) — ship only if
budget holds; its absence is not a failure.

Tests PIN: sha mismatch (tampered asset in test via temp
copy) → abort zero writes; happy path per bundled team →
agents created with provenance stamp + capabilities = body;
installed list then shows the team; collision rename/skip;
scripts_executables team (fixture manifest entry) → abort;
unknown-role team → General + warning; board-only (agent
403); projects/skills warnings present, zero project rows.

---

## S6. Skills files READ + skill-policy store/evaluate (0032) — GO bounded

Research verdict (result 3): files are dual-mode upstream
(managed version inventories vs `local_path` disk); Rust rows
are implicitly single-file managed equivalents (`0014`
markdown-only; `0028` slim versions; snapshot inventory is
exactly `[{SKILL.md, markdown}]`). This phase ships the READ
side over that DB inventory plus the policy store+evaluate
core. Files PATCH/DELETE and all FS branches are DEFERRED
loud; policy is NOT wired into any mutation gate (existing
board-only pins unchanged — wiring needs decision D7).

### S6.1 Files READ PIN (`routes_skills.rs` hunk, S6 lane; no migration)

`GET /api/companies/{cid}/skills/{skillId}/files?path=`
(default `SKILL.md`) behind `require_company` (upstream
`routes/company-skills.ts:1267-1278`). Read = current version
inventory (`company_skill_versions.file_inventory_json`,
`0028:41-60`), falling back to `[{SKILL.md, skill.markdown}]`
for pre-version rows (upstream fallback `:4564-4565`). Path
validation ports `assertSkillSnapshotPath`
(`skill-snapshot.ts:23-28`: reject empty, leading `/`,
backslash, NUL, drive prefix, empty/`.`/`..` segments) as
422. Response shape mirrors `CompanySkillFileDetail`
`{skillId, versionId, path, kind, content, encoding?,
executable?, language, markdown, editable:true for utf8}`.
Version pin: `?versionId=` when present selects that version's
inventory (404 if absent); absent = current pointer. Read
needs NO new store op (get skill + get/list versions exist,
`lib.rs` skills section).

DEFER loud: `PATCH`/`DELETE files` (upstream `:1397-1403,
1553-1559`) stay ABSENT (404) this phase — write semantics
interact with the unwired policy gate and OCC publish flow
(`managed-skill-content.ts:40-136`); re-entry after D7 with
the research-pinned board-only write design (new-version-per-
change, SKILL.md delete 422, OCC 409, caps 10000 files/16MiB
recorded divergence). All `local_path`/catalog/github/url FS
branches stay unreachable (rows carry no source columns).

### S6.2 Skill-policy store+evaluate PIN (0032; new files)

Migration `0032_company_skill_policies.sql`:
`company_skill_policies(company_id PK FK cascade,
schema_version INTEGER DEFAULT 1, revision INTEGER,
default_effect TEXT (allow|deny), rules_json TEXT DEFAULT
'[]', created_at, updated_at)`. No-row effective document =
`{schemaVersion:1, revision:0, defaultEffect:allow,
rules:[], materialized:false}` (upstream open default,
`company-skill-policy.ts:24-30`) — REPORTED honestly by
GET/evaluate; gates unchanged (D7).

Store ops PIN (L-DB only):

```rust
pub async fn get_skill_policy(&self, company_id: Uuid) -> StoreResult<Value>
pub async fn replace_skill_policy(&self, company_id: Uuid, expected_revision: i64, document: &Value) -> StoreResult<Value> // one tx; revision mismatch -> Conflict 409; insert-if-absent when expected 0
pub async fn reset_skill_policy(&self, company_id: Uuid) -> StoreResult<bool>
```

Pure module `services/skill_policy.rs` PIN: document
validation port (strict keys, unique rule ids, caps —
500 subjects / 1000 rules upstream `validators/skill-
policy.ts:76-112`, locator credential refusal + normalize
`:48-74`), `subjectMatches`/`resourceMatches`/`evaluate`
ports incl. both-sides locator normalization, priority+id
tiebreak (`company-skill-policy.ts:156-188`), NO legacy-grant
fallback (no grants table in Rust — recorded divergence,
branch unreachable). Eight actions verbatim
(`validators/skill-policy.ts:3-12`).

Routes PIN (`routes_skill_policy.rs`): `GET
/companies/{cid}/skill-policy` (`require_company`); `PUT`
replace + `DELETE` reset — admin pin: Board AND
(`instance_admin` OR local-implicit source) else 403
(`auth.rs:82-118` carries `instance_admin`; upstream also
allows `users:manage_permissions` grants — no Rust substrate,
recorded stricter); `POST .../evaluate` (`require_company`;
evaluating ANOTHER agent requires the same admin pin,
upstream `routes/company-skill-policy.ts:121-124`). Agent
principal resolution reads the agent row's role; company
mismatch → 403. Existing gates (version-create/fork board-
only, D4) UNCHANGED.

Skill-sources FIRM DEFER (13 routes ABSENT): network system
(live `api.github.com` reader `skill-source-github-access.ts:
96,134`, lease refresh, package store — none exists; hard
rules forbid real network in tests). Entry criteria recorded
in section 10. Test-runs/templates/inputs DEFERRED (own
harness lane).

Tests PIN: OCC stale 409; reset returns open default
revision 0; evaluator matrix (all_agents deny, agents list,
roles, resource selectors skillId/key/sourceType, locator
normalization denial, priority+id tiebreak, default-deny
fallthrough); PUT agent 403, PUT board non-admin 403,
evaluate-other-agent agent 403; strict-body 422s; files GET:
default SKILL.md, pre-version fallback, traversal 422s,
versionId pin 404, cross-company 404.

---

## S7. Inventory-driven feasible closures — max 2 (no migration)

Inventory totals (`2026-12-09-phase11-inventory.md` section 2):
1282 method-paths = PRESENT 187 + DIVERGENT-BOUNDED 28 +
ABSENT-DEFERRED-CLOUD 11 + ABSENT-DEFERRED 304 +
ABSENT-FEASIBLE 752 (102 slices, section 6). This contract
funds exactly two closures; all other feasible slices stay
ABSENT-DEFERRED-by-budget this phase (recorded in section 10,
not silently dropped — the inventory remains the oracle).

### S7-F1. Tool-access CIMD static document — GO (1 route)

`GET /api/tools/oauth/client-metadata` (upstream
`tool-access.ts:1030`, path const
`client-metadata.ts:9-10`) — the sole ABSENT-FEASIBLE
exception inside the 107-route TOOLACCESS-OAUTH-AS deferred
group (inventory section 4). Public, unauthenticated,
server-to-server fetch by authorization servers; contains
only this deployment's callback/CIMD identifiers, no company
or secret data. PIN (new `routes_cimd.rs`, INT wires +
`is_auth_exempt`): port `oauthClientIdMetadataDocument`
builder + `oauthRedirectUri` helper bodies EXACTLY (S7 lane
opens `client-metadata.ts` + call-site helpers before
coding); response `application/json`; no DB access. Entry
condition: if the builder needs AS/deployment config Rust
lacks, STOP and report DEFER-LOUD with the missing config
named — route stays absent, never a guessed document.
Tests: fixture Host/origin → byte-pinned JSON shape; no
auth header required; wrong path 404.

### S7-F2. Responsibilities-widening subset — GO bounded (≤4 routes)

Slice `responsibilities-widening` is 35 routes (inventory
section 6) — too large whole. Funded subset = the Phase 10
deferred core with existing substrate (`0023` tables shipped
in Phase 10 S1): file-read/list widenings + `lookup` read =
at most 4 routes. PIN (entry audit): S7 lane opens upstream
responsibility route/service bodies first and ships ONLY
routes whose bodies open clean on `0023` substrate under the
Phase 10 authz pins (board-owner writes, agent writes 403
loud). Delegate/write routes whose bodies need absent
substrate (Actor onBehalf / directed-run proof, Phase 10
register) are DEFERRED loud per route with the blocker named
in the lane report. If the audit shows even the read subset
needs a new table: STOP, REDESIGN (coordinator amendment
assigns a number; lanes never invent one). Tests: flag-first
404s (`enableResponsibilities` false), board-read/agent-write
403 matrix per shipped route.

Explicitly NOT funded (budget): chat-channels-management-
core (58), access (40), secrets-widening (34), issues-long-
tail (29), headless queues/events (20), costs (19 — mixed
external substrates: subscription refresh, accounting
repair/retry, provider import; revisit Phase 12 with a
per-route audit), tool-gateway (18), ai-connections (17).
Handoffs/annotations: section S2.3. Skills-sources/test-runs:
S6.2.

---

## S8. Tokens only — records, NO-GO stands, zero code

### S8.1 Webhook `none` (D1 open) + test receipts

`none` mode stays 422 (owner decision not recorded; Phase 10
gap-fix reverted the shipped lane). No route, table, or gate
change this phase. Test-receipts table stays DEFERRED loud
(no design in research lanes; re-entry needs a receipt
schema + retention pin by amendment). D1 flip criteria:
recorded owner approval, then Phase 10 S8.2 design ships
(board success / agent 403 matrix) by amendment.

### S8.2 Plugin registry prerequisites — decisions recorded, execution FIRM DEFER

Research pins adopted as RECORDS (no tables/routes this
phase; building the table before the install decision repeats
the Phase 10 S5.3 dead-schema error):

- Install model: discovery-only stands. Phase-12 candidate =
  LOCAL-PATH-ONLY install (`POST /plugins/install
  {localPath}`, instance-admin pin, realpath canonicalize,
  manifest validation port); npm/registry install DEFER
  (network fetch of executable code). Entry criteria: owner
  approves local-path-only + instance-admin gate; bundled-
  catalog root answered; manifest validator scope pinned;
  status lifecycle writers pinned; uninstall semantics pinned
  (destruction needs owner OK). → decision D8.
- Tool company-context: PIN option C1 recorded for any future
  execution — server-derived `ToolRunContext.companyId` from
  the run row/agent actor, NEVER from tool parameters; route
  to per-(plugin,company) incarnation; missing company = loud
  error, never instance fallback. Execution itself DEFERRED
  (needs run-context plumbing + per-tool authz + fake-worker
  e2e design). Optional zero-risk read widening (full declared
  tool objects on `GET /api/plugins`) may ship only if INT
  rules it free; absence is not a failure.
- `db.*` SQLite isolation: FIRM DEFER. Recommendation recorded:
  per-plugin SQLite file (isolation by construction) preferred
  over table-prefix rewriting; entry criteria = install model
  decided + migration runner pinned + runtime surface pinned
  whole (query+execute or neither).

### S8.3 Runner production NO-GO + Phase-12 gate checklist

Production coordinator stays NO-GO (D6). The Phase 10
fake-only spike (`routes_runner.rs:1-6,152-232`, in-memory
registry) stands untouched; `paperclip_runner` loud arm
unchanged. Phase 11 delivers ONLY this checklist (research
result 3, adopted verbatim as the gate). ALL must be green to
flip NO-GO; partial credit flips nothing:

- G1 OWNER DISTRIBUTION DECISION (D6, blocking): binary
  provenance, platform matrix, release-manifest sha256 +
  target-header verification (`native-codex-runner.ts:
  298-306`), version pin, upgrade/rollback story. No spawn
  code before G1.
- G2 DB PERSISTENCE (future migrations): completion_contracts;
  `heartbeat_runs` native/source/driver/contract columns;
  `heartbeat_run_events` source columns + partial uniques;
  `native_run_results`. Store ops port
  `NativeRunCoordinatorStore` (appendEvent/completeRun/
  reconcileTerminalEvent). SQLite BEGIN IMMEDIATE replaces
  SELECT FOR UPDATE; PG proof separately deferred.
- G3 PREPARE BINDING + TICKET: coordinator prepare validates
  run/issue/agent/contract join (upstream `:166-227`),
  driverKind codex only; ticket stays INTERNAL (env/bootstrap
  channel, never argv/logs/DB plaintext); no public HTTP
  ticket route assumed.
- G4 RUNNERD SPAWN: resolve+digest verify, 0700 state dirs,
  argv port (minus argv ticket), env ticket delivery,
  process-group terminate ladder, maxRuntime enforcement.
  Tests use fake `codex` executable only.
- G5 REAL INTEROP TEST (owner-approved binary per G1): Rust
  server ↔ REAL runnerd on `127.0.0.1:0` with fake `codex`
  app-server stub; happy path prepare→welcome→commands→
  events→proposed→terminal to DB + negatives (digest mismatch,
  contract sha mismatch, terminal-without-proposed leaves no
  result row, restart resume per G6).
- G6 DURABILITY DECISION: file journal vs DB-event replay as
  resume source of truth — pick one, pin reconnect semantics.
- G7 SEMANTIC TOOLS: tool-authority scope decision (default
  assumption INCLUDE minimal read tools; deferral must be
  explicit with loud tool failures).
- G8 ADAPTER FLIP: `paperclip_runner` loud arm flips only
  after G1–G6 (+G7 decision) green in review.

### S8.4 Postgres live proof

DEFERRED loud for `0006`–`0033`: no owned PG instance
authorized by the owner. All SQLite tx semantics pinned this
phase; PG parity claims are explicitly NOT made. Re-entry:
owner authorizes an owned instance (never `DATABASE_URL` from
environment defaults in lanes).

---

## 10. Deferred register (explicit; never stubbed)

Nothing here gets a route, tool, table, or success path this
phase. Each stays absent or loud-errors exactly as pinned.

- S1 branches: `workspaceSourceProject` (always `None`);
  `withHumanDirectedWork` whole + containment exceptions;
  boundary consumers (toolClasses/secrets/agents/promotion);
  full policy schema normalization; create-surface policy
  keys; `issues.source_trust` + promotion writers;
  `assertCaseTrustedForExecution` historical scan; GET policy
  parity; runner muse document projection (D6).
- S2 remainders: case annotations (7); case handoffs (4,
  decide substrate); attachments; `autoLinkRunIssue`;
  revision actor enrichment nulls.
- S3 remainders: `assign_issue`, `create_issue`,
  `resolve_blocker`, `cancel_issue_tree` effects (loud
  failed rows); origin-intersection + interaction policy;
  stranded-claim + continuation sweeps; archive proposals.
- S4 remainders: board_full/new_company apply; `replace`;
  projects/issues/skills apply; zip/multipart/GitHub/
  chunked/jobs; blobs/assets; FS instruction bundles;
  grants/memberships; `paperclip_runner` imports.
- S5 remainders: projects/tasks/routines/skills
  materialization; yaml grants; targetManager reparenting;
  optional files GET (budget-conditional).
- S6 remainders: skills files PATCH/DELETE + all FS branches;
  policy gate wiring (D7); skill-sources (13; entry criteria:
  GitHub auth model + token storage, loopback API-base seam,
  package storage, project-scoped access, refresh design);
  test-runs/templates/inputs.
- S7 remainders: every other ABSENT-FEASIBLE slice by budget
  (chat 58, access 40, secrets-widening 34, issues-long-tail
  29, headless 20, costs 19, tool-gateway 18, ai-connections
  17, remainder responsibilities-widening 31, skills-sources/
  test-runs slices, etc. — inventory section 6 is the oracle);
  TOOLACCESS-OAUTH-AS 107 (minus CIMD), MUSE-PROTOCOL 59,
  PUBLIC-MCP 31, PLUGIN-REGISTRY 27, D6-RUNNER 25, DEV-ONLY
  16, PTY-LOGIN 13, CLOUD 11, BROWSER 9, ENV-IMAGE 9,
  CONDITIONAL-SUBSTRATE 2, GATEWAY-PROTOCOL 2, WORKLOAD-OIDC 2
  (inventory section 4).
- S8: webhook `none` (D1) + test receipts; plugin registry
  table/lifecycle/tool dispatch/jobs/db.* (D8); runner
  production (D6/G1–G8); PG live proof `0006`–`0033`.
- Extra-door (inventory 7.2): Better Auth wildcard endpoints
  beyond Rust's explicit subset stay DIVERGENT-BOUNDED
  (endpoint bodies live in the better-auth library; enumerate
  only under an auth-widening slice); chat-github callbacks,
  runner attachment, MCP file transfers, cloud-principal
  control stay deferred per inventory.
- Research residuals carried loud: handler-level shape parity
  inside PRESENT rows was not re-audited (method+path only) —
  per-slice contracts own deeper drift; import `strictMode`
  bodies + teams install schema bodies are S4/S5 entry
  checks; MCP guard scope CONFIRMED closed (S1.5); agent
  permissions writer CONFIRMED absent (S1.5); provenance
  column CONFIRMED (S3.3).

Gap-fix adjudication (post-review, 2026-12-09; security +
correctness BLOCKERs/HIGHs closed in owning files):

- S7-F1 CIMD ships env-base + loopback-Host legs only. DEFERRED
  loud: `trustedBrowserBaseUrl` (trusted board-mutation origin
  substrate absent), `enrolledConnectorBaseUrl` (cloud-connector
  identity substrate absent), `runtimeCanonicalOrigin`
  (managed-runtime config absent); loopback scheme is `http` (no
  trusted-proxy protocol substrate). No base available -> loud
  422 `oauth_redirect_origin_unsupported` message, never a
  guessed document.
- S7-F2 entry audit ships `lookup` read only (board leg; agent
  leg 403 loud — directed-run/person substrate absent, Phase 10
  D3). DEFERRED loud per route, no route registered: `file` /
  `unfile` need `agentActsForResponsibilityOwner` + dashboard-
  version recording; `delegate` needs `access.decide` +
  issue-create/wakeup wiring. All three absent substrate, named
  in `routes_responsibility.rs` header.
- S1 redaction gaps closed: denied revision readers 403 (list +
  get), restore response redacted reader-relatively, annotation
  excerpts (quote/prefix/suffix/anchorSelector) nulled for
  redacted readers of quarantined documents.
- S4 import hardening closed: bundle `permissions` never travel
  (dropped to `{}` with key-named warnings in preview + apply;
  `authorizationPolicy` additionally aborts 422 as
  credential-shaped); manifest `adapterConfig` gets export-parity
  drops (env/cwd/absolute command) + recursive scrub at apply.
- Cases gates closed: `list_case_events` read gate, agent
  `create_case` write gate. Teams `.paperclip.yaml` grants now
  warn loud per install (still never applied).

## 11. Acceptance gates (normative)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base 774 passed / 0 failed.
   Final = 774 + new tests − flipped assertions (flips change
   expectations, never delete coverage). Zero failures.
   Report `cargo test --workspace -- --list | grep -c ': test$'`
   alongside.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies
   fmt at close-out if needed).
4. Smokes IF PRESENT (coordinator runs; lanes must not break
   APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py` if
   present at close-out. Smoke edits are coordinator-owned,
   never lane-owned.
5. Migrations: fresh in-memory migrate applies `0001`–`0033`
   in order on SQLite; no existing DB touched; no
   `DATABASE_URL` used anywhere. (If S1 reports DEFER-LOUD,
   0029 is not created and 0030–0033 renumber by amendment
   BEFORE lanes start — gate text amended then, never after.)
6. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions);
   `cargo audit` no new vulnerabilities.
7. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only;
   server `lib.rs`/`main.rs` by INT only; adapters files
   untouched; upstream tree untouched (S5 `cp` reads only).
8. Vendoring audit (S5): sha256+sizeBytes of every file under
   `assets/teams-catalog/catalog/**` equals its manifest
   entry; upstream tree shows no diff.

### 11.1 Allowed test flips (exhaustive; anything else red = fail)

- Decisions (S3): `effectsDeferred` assertions
  (`routes_decisions.rs:2365,2514`); `execution_status` NULL
  expectations (`:2098` and claim-op tests in `lib.rs`);
  `outcome()` executions-always-`[]` assertions (`:169-174`
  consumers) — replaced by ordered-execution assertions.
  Zero-effect decisions legitimately keep `executions: []`.
- Cases (S2): labels-422 rejection test (`routes_cases.rs:
  1316` area, handler at `:638-642` deleted); label-filter-422
  tests (`:1222` area); detail `documents: []` / `labels: []`
  assertions (`:1077` area) — replaced by embedded-content
  assertions.
- S1 signature/expectation flips (expectations change only
  where pinned): `create_comment` callers (new
  `source_trust` param; other callers pass `None`); document
  create/update tests asserting `sourceTrust: null` from a
  low-trust run context (now quarantined stamp); issue-comment
  body-`runId` storage test (now server-derived);
  `stamp_run_execution_policy` callers (none exist — compile
  flip only, verified by grep at INT).
- Everything else (responsibilities/decisions-create/cases-
  core/portability-preview/plugin-secrets/finance/skills-
  subset/webhook-dedup/runner-spike suites, documents/
  interactions suites, heartbeat fake suites, WS suites) stays
  green byte-identical. NEW tests required per slice: S1
  (forge-strip/retain/writers/stamping/redaction matrix),
  S2 (documents matrix + label matrix), S3 (effects matrix +
  continuation), S4 (apply matrix + rollback), S5 (vendoring
  sha + install matrix), S6 (files-read + evaluator matrix),
  S7 (CIMD shape; F2 flag/authz matrix). A flip not listed
  here fails the gate even if intended — amend this contract
  first.

## 12. Open owner decisions (loud; lanes never resolve)

- D1 — Webhook `none` ship-or-not. UNRECORDED ⇒ stays 422
  (S8.1). Flip: recorded owner approval.
- D2 — sourceTrust writer authz. COORDINATOR-ADOPTED pin
  (board-only writers + server-overwrite snapshot, S1).
  Owner ratification remains a review flag; slice proceeds
  under the pin. (Supersedes Phase 10 block: unanswered ⇒
  DEFER-LOUD no longer applies.)
- D3 — Bounded authz divergences: S1 agent company-reads, S3
  company-gate cases, S2 case documents/labels company gate +
  S1.4 case trust write-gate port. Stand as pinned; review
  may widen/narrow.
- D4 — Skills policy substitution: board-only version-create/
  fork stand in for upstream `skills.create`; S6.2 policy is
  store+evaluate only, gates unchanged. Review may widen.
- D5 — Catalog BODY vendoring. RESOLVED-FEASIBLE: bodies exist
  upstream, hashes match the vendored manifest, MIT (S5.1).
  Pin adopted: vendor read-only into `assets/`, sha-verified.
  Owner review flag only.
- D6 — Runner distribution (binary provenance/digest pinning/
  platform matrix). NO-GO stands; Phase-12 gate G1–G8 (S8.3).
  Spike PASS does not decide it.
- D7 — NEW: skill-policy gate default. Ratify upstream
  open-default (no row = agents allowed) vs Rust fail-closed
  default (no row = preserve board-only). Blocks ONLY S6
  gate-wiring + files-write re-entry; store/evaluate ship.
- D8 — NEW: plugin install model. Owner decision needed for
  any Phase-12 registry work (local-path-only + instance-
  admin recommended; npm deferred). Blocks S8.2 execution;
  decision records ship now.

Close-out: after section 11 green, coordinator commits,
tags `checkpoint/0.1.12`, pushes; BACKLOG Phase 11 line moves
to done with partials carried forward explicitly.
