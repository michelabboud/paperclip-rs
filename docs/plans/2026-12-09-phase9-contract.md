# Phase 9 Contract

Status: normative for implementation lanes. Date: 2026-12-09.
Base: Rust HEAD `015e3c7` on `checkpoint/0.1.9` (Phase 8 merged,
`VERSION=0.1.9`, 624 tests green per Phase 8 review close-out
`docs/reviews/2026-12-09-phase8-review.md:78`).
Upstream reference (READ-ONLY, never edit, never run its server/DB):
`/home/michel/projects/paperclip`.
Contracts inherited: `docs/plans/2026-12-09-phase8-contract.md`
(section 10 deferred register — every row below is either landed
bounded here or carried forward explicitly in section 10),
`docs/plans/2026-12-09-phase6-contract.md` section 8 (runner/PRP
NO-GO criteria a–c, reaffirmed in section 9 below).
BACKLOG Phase 9 line (`BACKLOG.md:28`) is the scope source; this
contract narrows it to slices S1–S6 plus the runner verdict
(section 9). Everything in that line not named here stays
deferred (section 10).

Global constraints (every lane, non-negotiable owner rules):
(1) NEVER run destructive commands — no `rm`/`rm -rf`/truncate/
purge/`git reset`/`clean`/history rewrites at all; if something
blocks you, stop and name it unresolved. (2) Ports: tests bind
`127.0.0.1:0` ONLY; never use 3100/10000 (troll-claimed for
paperclip-rs); never lease ports. (3) DB: in-memory/temp SQLite
created by the test itself ONLY; never touch any existing
Postgres/Redis/SQLite instance; never use `DATABASE_URL`.
Tests never execute real vendor CLIs and never call real
model/cloud APIs: fake executable scripts + loopback stubs bound
to port 0 only. No real `grok`/vendor runs in lanes.
`CARGO_HOME=/tmp/pl-cargo-home` for every cargo command.
Do NOT commit, do NOT `git add` anything.
Never touch untracked `.claude`/`.envrc`/`.gemini`/`.mcp.json`.
Bypass/permission gates default OFF/DENY; no fake/stub success
paths — deferred items stay loud error envelopes, recorded in
section 10. Zero new dependencies (section 2.4); default NONE.

## 0. Decisions (normative tokens — exactly one per slice)

- S1 plugin production spawn trigger (section 3):
  `PLUGIN_SPAWN=YES-EXPLICIT` (boot seed + explicit per-company
  HTTP start/stop/restart + config-PUT auto-start on absent
  record only; `call_api` never auto-starts);
  `SECRETS_RESOLVE=DEFER-LOUD` (R1 audit proves no
  `company_secret_bindings` substrate exists — handler stays
  `-32004`, section 3.3); `db.*`/tools/jobs/webhooks likewise
  stay `-32004` (section 3.4).
- S2 evaluator widening (section 4): `EVALUATOR_E1=YES-PUREFN`
  (pure-function parity branches only, zero HTTP behavior
  change; system-actor / relayed-minting / review-restriction
  PRODUCERS deferred loud, section 4.3).
- S3 documents (section 5): `DOC_ANNOT_REF=BOUNDED-AV1+RS1`
  (issue-owner annotation vertical + reference-sync IN;
  `sourceTrust` resolver DEFER loud, section 5.4).
- S4 environments + webhooks (section 6):
  `ENV_SETTERS=YES` (4 routes IN; agents-ready 409 assertion
  deferred divergence, section 6.1);
  `WEBHOOK_MODES=YES-3` (`bearer`, `github_hmac`, `app_webhook`
  IN on top of existing `hmac_sha256`; `none` DEFER loud —
  never shipped unauthenticated this phase, section 6.3;
  `fireflies_hmac` DEFER loud).
- S5 UI parity batch 1 (section 7): `UI_CATALOG_READS=YES-1`
  (ONE lane-sized read slice: skill detail-lite + categories +
  skills/teams catalog list/detail reads; everything else in
  the batch-1 line deferred, section 10).
- S6 CLI + budget (section 8): `CLI_SERVICE_CORE=YES-BOUNDED`
  (service render/write/runner core + JSON config compat IN;
  install/update payload machinery + hot-restart DEFER loud;
  TOML premise corrected — no upstream TOML config exists,
  section 8.2); `BUDGET_B1=YES` (Tier B1 breakdowns IN;
  Tier B2 `finance_events` DEFER, migration 0021 reserved,
  section 8.4).
- Runner (section 9): `RUNNER=NO-GO` (Phase 6 section 8
  criteria a–c ALL unmet with R6 evidence; no arm, no catalog
  entry); `RUNNER_FALLBACK_FIX=YES-INT` (the `ProcessAdapter`
  fallback that silently executes `paperclip_runner` configs
  becomes a loud coordinator-required error, INT lane).

## 1. Authority and evidence base

Research lanes R1–R6 (prior workflow results 1–6) are the
evidence base. Every load-bearing Rust claim below was
re-inspected in this contract lane at base `015e3c7`; upstream
claims rest on R1–R6 opened upstream bodies (file:line cited
per slice). Where research lanes independently proposed the
same migration number for different tables (0019 was claimed
by bindings/annotations/finance, 0020 by reference-sync), this
contract pins the ledger in section 2.3 and the research
numbers are superseded. Test pass claim (624) rests on the
Phase 8 review coordinator record
(`docs/reviews/2026-12-09-phase8-review.md:78`–`:79`:
624 workspace tests pass; clippy `-D warnings` clean;
fmt clean), not a fresh run in this lane.

Counts at base (re-derive, do not trust prose):

| Count | Method | Observed |
|---|---|---|
| Server route modules | `ls crates/paperclip-server/src/routes_*.rs` | 13 files |
| Migrations | `ls crates/paperclip-db/migrations/`; `MIGRATIONS` const `crates/paperclip-db/src/lib.rs:33` | 18 (`0001`–`0018`) |
| DB store `pub async fn` | `grep -c "pub async fn" crates/paperclip-db/src/lib.rs` | 154 |
| Tests | Phase 8 review record (above) | 624 |
| Built-in adapter types | `BUILT_IN_ADAPTER_TYPES` `crates/paperclip-domain/src/lib.rs:350` | 16 (incl. `paperclip_runner` `:355`) |

Rust substrate (inspected at `015e3c7`):

- Server wiring: `pub mod` ×13 + `app()` merges
  `crates/paperclip-server/src/lib.rs:12`–`:24`, `:94`–`:106`;
  `ROUTE_CATALOG` at `:373`; `AppState::new` owns the plugin
  manager (`:52`–`:64`); `is_auth_exempt` at `:191`–`:224`
  (public webhook fire NOT exempt — section 6.4 is
  load-bearing). Server binary loads `Config::from_env()`
  only and never reads `config.json`
  (`crates/paperclip-server/src/main.rs:19`).
- DB: single-file `Store`; `MIGRATIONS` const
  `crates/paperclip-db/src/lib.rs:33`–`:99` registers
  `0001`–`0018`; next free number is `0019`.
- Evaluator: `evaluate_resolver_audience(actor, row,
  governed_action)` at `routes_mcp4.rs:2591`; header `:2585`
  explicitly excludes system/review/relayed; all 5 HTTP call
  sites pass `false` (`:2976`, `:3028`, `:3134`, `:3315`,
  `:3359`). `Actor` has only `Board`/`Agent`/`None`
  (`auth.rs:80`–`:113`); `BoardSource` =
  `LocalImplicit|Session|BoardKey` (`auth.rs:62`–`:69`).
- Plugin: `WorkerKey(plugin, Option<company>)`;
  `start_for_company`/`stop_for_company`/`state_for_company`
  exist (`plugin_worker.rs:1101`, `:1129`, `:1155`) with no
  production callers; HTTP lifecycle drives the instance
  incarnation only (`routes_plugins.rs:34`–`:36`, `:78`–`:96`);
  `secrets.resolve`/`db.*` fall to `-32004`
  (`plugin_host.rs:417`–`:457`). No
  `company_secret_bindings` table or op anywhere in `crates/`.
- Environments: `require_instance_admin`
  (`routes_environments.rs:138`), `require_read_access`
  (`:149`); `get_instance_settings`
  (`crates/paperclip-db/src/lib.rs:4316`),
  `set_instance_default_environment` (`:4357`, doc comment
  "no route exposes this op"); NO experimental setter op.
- Webhooks: `signing_mode` column exists
  (`migrations/0001_phase1.sql:514`), projected read-only
  (`crates/paperclip-db/src/lib.rs:2588`), never written;
  `set_routine_trigger_webhook_secret` (`:2602`) writes only
  secret + window. Fire is timestamped HMAC only
  (`routes_routines.rs:435`–`:477`).
- Costs: legacy routes only (`routes_issues.rs:53`–`:56`);
  `cost_summary` (`crates/paperclip-db/src/lib.rs:2173`)
  emits `{totalAmountSubCents, byAgent:[{agentId,
  amountSubCents}]}`; `record_cost` drops
  biller/billing/tokens/goal columns that exist in DDL
  (`0001_phase1.sql:392`–`:404`); domain `CostEvent` carries
  no such fields (`crates/paperclip-domain/src/lib.rs:744`).
  `upsert_budget_policy` (`:2689`) / `list_budget_policies`
  (`:2741`) exist with zero route callers.
- CLI: 13 top-level commands, no Service/Cost/Budget verbs
  (`crates/paperclip-cli/src/main.rs:53`–`:123`); home
  defaults `~/.paperclip-rs` (`config.rs:13`–`:23`);
  `read_config_file` JSON-only (`config.rs:72`–`:83`);
  quickstart writes a 2-key stub with
  `database.mode="sqlite"` (`config.rs:86`–`:96`); no `toml`
  crate anywhere.
- Adapters: `paperclip_runner` has NO concrete arm; the
  built-in fallback arm builds a `ProcessAdapter` from any
  config (`crates/paperclip-adapters/src/lib.rs:1412`–`:1422`,
  doc `:1388`) — today `{command:"/bin/true"}` executes.
  All 15 other built-ins have concrete arms (`:1400`–`:1411`).

## 2. Cross-lane constraints, ownership, pinned signatures

### 2.1 Ownership (exactly one editor per file; parallel-safe)

Four implementation lanes run in parallel against the pinned
signatures below; INT integrates sequentially last (Phase 8
precedent). Additive edits only on shared files.

| Lane | Owns (only editor) | Slices |
|---|---|---|
| L1 DB | `crates/paperclip-db/src/lib.rs`, `crates/paperclip-db/migrations/0019_*.sql`, `0020_*.sql`, `crates/paperclip-domain/src/lib.rs` (CostEvent widening ONLY, section 8.3) | S1 op, S3 tables+ops, S4 ops, S5 ops, S6 ops |
| L2 SRV-DOC | `crates/paperclip-server/src/routes_mcp4.rs`, NEW `document_anchors.rs` + NEW `issue_references.rs` (server crate root), `crates/paperclip-server/src/auth.rs` (Agent-field addition ONLY, section 4.2) | S2, S3 handlers/hooks |
| L3 SRV-PLUG | `crates/paperclip-server/src/plugin_worker.rs`, `plugin_host.rs` (no-op pin test only, section 3.3), `routes_plugins.rs`, `routes_environments.rs`, `routes_routines.rs`, NEW `routes_catalog.rs`, NEW `assets/skills-catalog.json` + `assets/teams-catalog.json` | S1, S4 handlers, S5 |
| L4 CLI-BUDGET | `crates/paperclip-cli/src/**` (incl. NEW `service.rs`), `crates/paperclip-server/src/routes_issues.rs`, `routes_core.rs` (budget handlers ONLY), `crates/paperclip-server/src/config.rs` (file-merge ONLY, section 8.2) | S3 issue/comment sync hooks, S6 |
| INT (sequential) | `crates/paperclip-server/src/lib.rs`, `crates/paperclip-server/src/main.rs`, `crates/paperclip-adapters/src/lib.rs` | wiring, boot seed, auth exemption, runner fallback fix |

Route registration wiring (`pub mod`, `app()` merge,
`ROUTE_CATALOG` rows, `is_auth_exempt` shape) belongs to INT.
L2/L3 new files compile as orphan modules until INT wires
them — lanes verify with `cargo test -p paperclip-server`
on their module tests plus `cargo check` acknowledging the
INT wiring is pending; INT lands the wiring in the same
integration step as its own edits. No lane edits another
lane's file to "help" — signature mismatches are resolved
by amending this contract, never by silent drift.

### 2.2 Serialization rules

- Only L1 edits `paperclip-db/src/lib.rs` and registers
  migrations. Other lanes code against section 2.5
  signatures verbatim.
- Only INT edits server `lib.rs`/`main.rs` and adapters
  `lib.rs`. L3's boot-seed call site is an INT `main.rs`
  edit calling L3's pinned `PluginManager` methods.
- `set_routine_trigger_webhook_secret` gains a parameter
  (section 2.5): L1 changes the signature and every caller
  in the same step is L3's (`routes_routines.rs` create
  path + its in-module tests). Coordinate the signature
  freeze at lane start; INT does not patch callers.

### 2.3 Migration ledger (pinned; no lane improvises numbers)

| Number | File | Owner | Contents |
|---|---|---|---|
| 0019 | `0019_document_annotations.sql` | L1 | 3 annotation tables (section 5.1) |
| 0020 | `0020_issue_reference_mentions.sql` | L1 | issue_reference_mentions (section 5.2) |
| 0021 | RESERVED — Tier B2 `finance_events` | — | not created this phase (section 8.4) |

`secrets.resolve` bindings would have taken 0019; deferred
loud (section 3.3), so 0019 goes to annotations. Fresh
in-memory migrate applies `0001`–`0020` in order (gate 11.5).

### 2.4 Zero new dependencies

Default NONE. No lane adds a crate. Concretely: no `toml`
crate (section 8.2 — upstream has no TOML instance config);
no crypto crate for the runner (section 9 — no spike this
phase); no tz crate. `reqwest`, `hmac`/`sha2` (already in
tree via the Phase 8 webhook slice), `serde_json`, `sqlx`
are reused as-is. Any lane believing a new dep is required
stops and records it unresolved for the owner — it does not
add the dep.

### 2.5 Pinned store-op signatures (L1 implements; others call)

Existing ops reused UNCHANGED except where marked EXTENDED:

- `get_plugin_config(&self, plugin_id: &str, company_id: Uuid)
  -> StoreResult<Option<Value>>` (`lib.rs:4385`);
  `set_plugin_config(&self, plugin_id: &str, company_id: Uuid,
  config: &Value) -> StoreResult<()>` (`:4404`).
- `get_instance_settings(&self) -> StoreResult<Value>`
  (`:4316`) → `{defaultEnvironmentId, general, experimental}`;
  `set_instance_default_environment(&self,
  environment_id: Option<Uuid>) -> StoreResult<()>` (`:4357`,
  `NotFound` on unknown id).
- `list_company_skills(&self, company_id: Uuid, q: Option<&str>)
  -> StoreResult<Vec<Value>>` (`:3694`);
  `get_company_skill(&self, company_id: Uuid, skill_id: Uuid)
  -> StoreResult<Value>` (`:3766`, `NotFound` cross-company).
- `cost_summary(&self, company_id: Uuid) -> StoreResult<Value>`
  (`:2173`) LEGACY — legacy routes keep its exact shape.
- `upsert_budget_policy(&self, company_id: Uuid,
  scope_type: &str, scope_id: &str, window_kind: &str,
  amount_cents: i64, warn_percent: i64,
  hard_stop_enabled: bool) -> StoreResult<Value>` (`:2689`);
  `list_budget_policies(&self, company_id: Uuid)
  -> StoreResult<Vec<Value>>` (`:2741`); existing
  `open_budget_incident` (`:2765`) reused as-is.
- `record_cost(&self, event: &CostEvent) -> StoreResult<Uuid>`
  — signature unchanged; INSERT extended same-step (8.3).

New ops (L1, `crates/paperclip-db/src/lib.rs`):

```rust
// S1 (section 3.1)
pub async fn list_plugin_config_companies(&self, plugin_id: &str) -> StoreResult<Vec<Uuid>>
// S4 (sections 6.1/6.3)
pub async fn set_instance_experimental(&self, patch: &Value) -> StoreResult<Value> // returns merged experimental object
pub async fn set_trigger_last_webhook_delivery(&self, trigger_id: Uuid, delivery: &Value) -> StoreResult<()>
// S5 (section 7)
pub async fn skill_category_counts(&self, company_id: Uuid) -> StoreResult<Vec<Value>> // [{slug,count}] count DESC, slug ASC
pub async fn get_company_skill_by_ref(&self, company_id: Uuid, reference: &str) -> StoreResult<Option<Value>> // id-UUID OR key OR slug, company-scoped
// S3 annotations AV1 (section 5.1) — row shapes are Value JSON
pub async fn create_annotation_thread(&self, thread: &Value) -> StoreResult<Value>
pub async fn list_annotation_threads(&self, company_id: Uuid, issue_id: Uuid, document_id: Uuid, status: Option<&str>, include_comments: bool) -> StoreResult<Vec<Value>>
pub async fn get_annotation_thread(&self, company_id: Uuid, thread_id: Uuid) -> StoreResult<Value> // NotFound cross-company/absent
pub async fn add_annotation_comment(&self, comment: &Value) -> StoreResult<Value>
pub async fn set_annotation_reaction(&self, company_id: Uuid, comment_id: Uuid, reaction: &str, actor_type: &str, actor_id: &str, present: bool) -> StoreResult<()>
pub async fn update_annotation_thread_status(&self, company_id: Uuid, thread_id: Uuid, status: &str, actor_id: &str) -> StoreResult<Value>
pub async fn list_open_annotation_threads(&self, company_id: Uuid, issue_id: Uuid, document_id: Uuid) -> StoreResult<Vec<Value>> // feeds L2 remap (5.1)
pub async fn remap_open_annotation_threads(&self, company_id: Uuid, updates: &[(Uuid, Value)]) -> StoreResult<Vec<Value>> // Value = {threadId, anchor, anchorState, anchorConfidence, anchorReason} from L2 pure module
// S3 reference-sync RS1 (section 5.2)
pub async fn replace_issue_reference_mentions(&self, company_id: Uuid, source_issue_id: Uuid, source_kind: &str, source_record_id: &str, document_key: Option<&str>, targets: &[(Uuid, String)]) -> StoreResult<()>
pub async fn list_issue_reference_summary(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<Value> // {outbound:[...], inbound:[...]}
// S6 budget B1 (section 8.3); range bounds are RFC3339 strings or None
pub async fn costs_by_agent_model(&self, company_id: Uuid, from: Option<&str>, to: Option<&str>) -> StoreResult<Vec<Value>>
pub async fn costs_by_provider(&self, company_id: Uuid, from: Option<&str>, to: Option<&str>) -> StoreResult<Vec<Value>>
pub async fn costs_by_biller(&self, company_id: Uuid, from: Option<&str>, to: Option<&str>) -> StoreResult<Vec<Value>>
pub async fn costs_by_project(&self, company_id: Uuid, from: Option<&str>, to: Option<&str>) -> StoreResult<Vec<Value>>
pub async fn window_spend(&self, company_id: Uuid) -> StoreResult<Vec<Value>>
pub async fn issue_cost_summary(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<Value> // direct issue_id rows only
pub async fn budget_overview(&self, company_id: Uuid) -> StoreResult<Value> // {companyId, policies[], activeIncidents[], pausedAgentCount, pausedProjectCount, pendingApprovalCount}
pub async fn list_open_budget_incidents(&self, company_id: Uuid) -> StoreResult<Vec<Value>>
pub async fn resolve_budget_incident(&self, company_id: Uuid, incident_id: Uuid) -> StoreResult<Value>
```

EXTENDED existing op (L1 signature + L3 callers same step):
`set_routine_trigger_webhook_secret(&self, trigger_id: Uuid,
secret_id: Option<Uuid>, replay_window_sec: Option<i64>,
signing_mode: Option<&str>) -> StoreResult<()>` — writes the
`signing_mode` column too; `None` clears it (legacy NULL =
hmac dispatch, section 6.3).

Anchor recomputation is L2 pure-module work (section 5.1);
the remap op only persists precomputed updates — no anchor
logic lives in the store.

## 3. S1 Plugin production spawn trigger (L3 + L1 op + INT boot)

Evidence: R1 (`plugin_worker.rs:114` WorkerKey,
`:1101` start_for_company test-only;
`routes_plugins.rs:34`–`:36` instance-only lifecycle;
upstream `app.ts:1512` boot loadAll, `plugins.ts:2467`
config PUT never spawns, `:1907` proxy 503 never spawns).

### 3.1 Explicit start is the only spawn path (auto-start rejected)

Upstream truth (R1): never spawn on `call_api`, never spawn
on config PUT for a running-but-unresponsive incarnation.
Rust per-company incarnations are therefore driven
explicitly per `(plugin, company)`. `call_api` stays
fail-loud unchanged (`NotFound`→404 / `NotRunning`→409 via
`routes_plugins.rs:49`–`:55` mapping).

L3 adds to `plugin_worker.rs` (signatures pinned):

```rust
pub async fn restart_for_company(&self, plugin_id: &str, company_id: Uuid) -> Result<(), PluginError> // mirrors restart() instance path, keyed
pub async fn start_configured_companies(&self, plugin_id: &str) -> Result<(), PluginError> // enumerates list_plugin_config_companies then start_for_company each; per-company failures logged, siblings still attempted; Err only on enumeration failure
pub async fn discovered_plugin_ids(&self) -> Vec<String> // INT boot seed input
```

(Reuse existing `start_for_company` `:1101`,
`stop_for_company` `:1129`, `state_for_company` `:1155`,
`start_key` idempotent no-op `:1110`.)

HTTP (L3, `routes_plugins.rs::routes()`): add exactly

- `POST /api/plugins/{id}/companies/{cid}/start`
- `POST /api/plugins/{id}/companies/{cid}/stop`
- `POST /api/plugins/{id}/companies/{cid}/restart`

Gate: board + `require_company(cid)` (same gates as
`set_plugin_config`). Unknown plugin → 404 via existing
`plugin_error` mapping. These routes are the ONLY HTTP path
that revives a `Crashed` incarnation.

Config PUT (`set_plugin_config`, `routes_plugins.rs:130`):
after persist, branch on `state_for_company`:
record ABSENT (`None`) → `start_for_company` (the row now
exists = a configured company, upstream `listConfigs`
seed semantics); record present → existing
`notify_config_changed` only. CRASH GUARD (pinned): a
present-but-`Crashed` record must NOT auto-start via PUT —
notify path only; revival is the explicit restart route.
Instance incarnation untouched by this branch.

Boot seed (INT, `main.rs`): after `AppState` built, spawn a
detached `tokio::spawn` task (never-reject, log failures,
never fail boot) calling
`start_configured_companies` for every
`discovered_plugin_ids()` entry. Mirrors upstream boot
loadAll (`app.ts:1512`–`:1525`) adapted to per-company
keys. Crash-budget interplay (pinned): boot seed and PUT
auto-start go through `start_key`, which no-ops while
`Starting|Running|BackingOff` and resets crash count on
fresh start — acceptable for these operator/config events;
watcher auto-restart preserves budget as today.

Tests (L3): per-company start/stop/restart sibling
isolation (fake worker scripts, existing harness);
PUT-absent-record spawns, PUT-present-Crashed does not;
`call_api` on absent company incarnation still 404/409
(no spawn); boot-seed enumeration test at manager level
(`start_configured_companies` over seeded config rows).

### 3.2 Instance incarnation unchanged

`POST /api/plugins/{id}/start|stop|restart` keep exact
current semantics. No test flips in `routes_plugins.rs`
beyond added cases.

### 3.3 `secrets.resolve` DEFER-LOUD (audit verdict: no substrate)

R1 audit (binding): Rust has `company_secrets`
(`0003_secrets.sql:5`), `get_secret_by_name`
(`crates/paperclip-db/src/lib.rs:3582`), company-AAD
decrypt (`services/secrets.rs:124`), but ZERO bindings
substrate: no `company_secret_bindings` table/op, no
config-PUT extract/validate/sync, no `SecretProvider`
field on `PluginHost` (`plugin_host.rs:292`), no
`secrets.read-ref` capability entry. Verdict: DEFER.
`secrets.resolve` stays `-32004` in dispatch
(`plugin_host.rs:453`); L3 keeps the pin test green and
adds no handler. Migration 0019 is NOT spent on bindings.

Re-entry (recorded, all required): migration
`company_secret_bindings` + sync/lookup ops; config-PUT
`{type:"secret_ref",secretId,version?}` extract+validate
(company match before persist); `PluginHost` gains
`Arc<dyn SecretProvider>`; handler order capability-first
→ bound-company-required (`None`→`UNKNOWN_ERROR`,
lifecycle precedent `:594`) → params-mismatch deny
(`:479`) → exactly-one binding else loud
`binding_missing`/`binding_ambiguous` → decrypt.
Known deviation to carry: Rust stores latest ciphertext
only (in-place version bump `lib.rs:3615`), so non-latest
`versionSelector` must loud-error until a history table
exists. 30/min per `(company,plugin)` limiter required.

### 3.4 `db.*` / tools / jobs / webhooks DEFER-LOUD

No newly bounded slice (R1c): needs per-plugin namespaced
DB + migration service and a plugin registry with status
lifecycle — prerequisite architecture, not a lane slice.
All stay `-32004`; pin test stays green.

## 4. S2 Evaluator widening E1 — pure-function parity (L2)

Evidence: R2 (upstream `issue-thread-interaction-resolution.ts`
evaluator: system `:232`, relayed `:169`–`:186`, review
exclusion `:126`–`:139`, restriction type `:42`–`:74`;
Rust gap `routes_mcp4.rs:2585` header, 5 call sites pass
`governed=false`).

### 4.1 Pinned signature (zero HTTP behavior change)

```rust
pub struct ResolverRestriction {
    pub policy: String,                              // persisted canonical policy (upstream :42-51)
    pub excluded_actor: Option<ExcludedActor>,
    pub unresolvable: bool,                          // requester could not be resolved -> deny-all (upstream :130-138)
}
pub struct ExcludedActor { pub is_agent: bool, pub id: String }

fn evaluate_resolver_audience(
    actor: &Actor,
    row: &InteractionRow,
    governed_action: bool,
    restriction: Option<&ResolverRestriction>,
) -> Result<(), ApiError>
```

All 5 HTTP call sites pass `restriction: None` and keep
`governed=false` — behavior byte-identical this phase.
Existing denial message prefixes stay stable
(`interaction_addressee_mismatch:`, `interaction_human_only:`,
etc.); upstream human-only denial DETAIL
(`{addresseeUserId, askerIsNotAddressee}`, upstream
`:193`–`:201`) is appended to the `human_only` message text
only — no new error envelope field is invented. If
`ApiError` already carries structured details, L2 may add
them; otherwise message-only (record which in lane evidence).

### 4.2 New branches (all inert over HTTP this phase)

- Review branch: `restriction.unresolvable == true` denies
  EVERY actor (board and agent) fail-closed; otherwise an
  actor matching `excluded_actor` (agent-id for agents,
  user-id for board) is denied with the review-exclusion
  token. With `None` restriction this branch never fires.
- Relayed-human branch: allows an `Actor::Agent` past a
  `human_only` policy ONLY when ALL upstream conditions
  hold (resolution.ts `:169`–`:186`): `relayed_human_user_id`
  present, not governed, persisted policy `human_only`,
  interaction creator == actor agent, provenance explicit,
  source requested, `restriction` is `None`, and addressee
  matches-or-is-absent. Diff `fn` helper
  `relayed_human_decision_allowed(...) -> bool` pure-tested.
- System actor: NO `Actor::System` variant. Upstream system
  is service-internal only (R2: sole producer is the
  pr-merged sweep, `issue-thread-interactions.ts:4779`);
  an HTTP-constructible system principal would be an
  allow-all bypass. The `allow_system` branch exists only
  as unreachable-until-producer pure code — L2 does NOT add
  it this phase (no caller shape); recorded DEFER in 4.3.

`Actor::Agent` gains `relayed_human_user_id: Option<String>`
(L2 `auth.rs` edit, additive field): extractor ALWAYS sets
`None` (all constructors updated same-step; grep-verify no
`Some` assignment exists in `crates/` outside tests).
Run-token path unchanged (`run_id` Some-only rule intact).

### 4.3 Producers DEFERRED loud (no routes, no minting)

- System producer: deferred until an internal sweep
  producer exists in Rust. No HTTP system actor, ever,
  without a new contract.
- Relayed minting: deferred until the confirmation-comment
  flow exists (latest-user-comment verification + bound-user
  resolution + governance cap; conversation fields absent
  in domain `Issue`/`companies`). Evaluator branch alone is
  inert — never present it as a working relay.
- Review restriction producer: deferred until `verdicts`
  kind + `issues.reviewPolicy` + review-requester
  resolution land (all absent; verdicts deferred since
  Phase 8). HTTP sites pass `None`.

### 4.4 Tests (L2, beside `resolver_evaluator_matrix` `:5141`)

Signature-adapted existing matrix (same expectations);
relayed matrix (explicit+requested+creator-match allows;
cap-source/governed/restriction/addressee-mismatch deny);
review `unresolvable` denies board+agent; excluded-actor
match denies, non-match allows. HTTP-level tests UNCHANGED
green (None restriction) — any HTTP flip fails gate 11.

## 5. S3 Documents: annotations AV1 + reference-sync RS1 (L1+L2, hooks L4)

Evidence: R2 (annotations service 1472 lines upstream,
anchor engine `document-anchors.ts` 464 lines, tables,
validators; reference service `issue-references.ts:117`;
sourceTrust resolver inputs absent in Rust —
`projects.execution_workspace_policy`, `issues.execution_policy`,
companies governance all missing).

### 5.1 AV1 annotation vertical (issue-owner ONLY)

Migration 0019 (L1, TEXT-style after 0010), exactly 3 tables:

- `document_annotation_threads`: `id, company_id, issue_id,
  document_id` (FKs cascade), `base_revision_id,
  base_revision_number, anchor_selector_json, quote,
  position, prefix, suffix, status ('open'|'resolved'),
  created_by_agent_id, created_by_user_id,
  created_by_run_id, resolved_by..., created_at,
  updated_at`. NO routine/case columns (owners deferred).
- `document_annotation_comments`: `id, company_id,
  thread_id` FK cascade, `body, author_agent_id,
  author_user_id, created_by_run_id, issue_comment_id,
  source_trust TEXT NULL` (always NULL this phase — server
  authorship only; body-supplied trust REJECTED/ignored,
  never stored, per R6 gate), timestamps.
- `document_annotation_comment_reactions`: `id, company_id,
  comment_id` FK cascade, `reaction, actor_type, actor_id,
  removed_at`, `UNIQUE(comment_id, reaction, actor_type,
  actor_id)`. Reaction enum pinned:
  `done|check|thumbs_up|question`.

DEFERRED table: `document_annotation_anchor_snapshots`
(remap audit only; thread anchor columns carry current
state). DEFERRED behavior: question-reaction wake
(upstream 10min/3-per-actor assignee wake) — reaction row
still records; no wake enqueued this phase.

Pure anchor module (L2, NEW `document_anchors.rs`):
`verify_anchor(body:&str, selector:&Value) ->
Result<Value, ApiError>` and
`remap_anchor(prev_body:&str, prev_anchor:&Value,
next_body:&str) -> Value` returning
`{anchor, anchorState, anchorConfidence, anchorReason}`
porting upstream `document-anchors.ts` semantics (quote+
position+prefix/suffix context; states matched/moved/
orphaned). L2 opens that body in-lane; sizes/call sites
were R2-verified, internals were not — credit no parity
claim beyond tests L2 writes against opened bodies.

Routes (L2, `routes_mcp4::routes()` additions; auth =
`load_issue` + `require_company` pattern, authorship
server-derived, body author fields ignored):

- `GET /api/issues/{id}/documents/{key}/annotations?status=open|resolved|all&includeComments=true|false`
- `GET /api/issues/{id}/documents/{key}/annotations/{threadId}`
- `POST .../annotations` — create thread + first comment
  inline; body strict `{baseRevisionId, baseRevisionNumber,
  selector{quote,position}, body<=20000, issueCommentId?}`;
  missing/stale revision → 409; failed anchor verify → 422.
  201.
- `POST .../annotations/{threadId}/comments` (body<=20000)
- `PATCH .../annotations/{threadId}` — `{status}` ONLY
  (any other key → 422).
- `PUT|DELETE .../annotations/{threadId}/comments/{commentId}/reactions/{reaction}`
  — enum-validated (other → 422); PUT sets, DELETE
  soft-removes (`removed_at`); idempotent.

Remap wiring (L2): document PUT (and restore) recompute
open-thread anchors via pure module + L1 remap op, skipped
when the document was just created (upstream
`issues.ts:12211`). Document DELETE cascades by FK.
Store ops per section 2.5. Comment `source_trust` column
exists but handler always writes NULL (B3 posture).

### 5.2 RS1 reference-sync (fits this phase, no anchor dependency)

Migration 0020 (L1): `issue_reference_mentions` —
`id, company_id, source_issue_id, target_issue_id,
source_kind ('title'|'description'|'comment'|'document'),
source_record_id, document_key NULL, matched_text,
created_at` + the 2 partial-unique indexes mirroring
upstream (same-company rewrite/delete idempotence).

Pure extractor (L2, NEW `issue_references.rs`):
`pub fn extract_reference_targets(text:&str, company_issue_ids:&[Uuid]) -> Vec<(Uuid,String)>` —
strip code (upstream `stripMarkdownCode`), identifier
match, dedup preserving order, self-reference excluded.
Resolution against company issue identifiers happens
server-side BEFORE the L1 replace op (op never invents
targets).

Hooks (pinned call sites):
- L2: document PUT/restore → sync `document`;
  document DELETE → delete source rows (op with empty
  targets via same replace op semantics: L1 op with
  `targets:&[]` deletes prior rows for the tuple).
- L4: issue create/update → sync `title`+`description`;
  comment create → sync `comment`; comment delete →
  sync with empty text. L4 calls L2's public extractor +
  L1 op; no L2 file edits by L4.
- L2: AV1 comment create/update handlers sync as
  `source_kind='comment'`, `source_record_id=commentId`
  (upstream `syncAnnotationComment`). If L2 finds the
  comment-handler shape diverges, DEFER loud in lane
  evidence (never silent skip).

Read (L2): `GET /api/issues/{id}/related-work` →
`list_issue_reference_summary` `{outbound:[{issueId,label,
mentionCount}...], inbound:[...]}` sorted mentionCount
desc then label. RECORDED DEVIATION: upstream embeds
`relatedWork` in the issue read; Rust adds a route instead
of changing the issue shape. `syncAllForCompany`: no op,
no route (deferred; per-source replace is the contract).

### 5.3 `sourceTrust` DEFER-LOUD (full resolver)

Firm defer (R2/R6): resolver needs facts Rust lacks
(`projects.execution_workspace_policy`, `issues.execution_policy`
+ writers, companies governance, run
`contextSnapshot.executionPolicy` writers) and the
read-side quarantine consumer. Today's branches would be
dead code claiming quarantine. `documents.source_trust`
stays always-NULL (existing pin `routes_mcp4.rs:3761`
UNCHANGED). Re-entry (all required): migration adding the
two policy columns + first writers; heartbeat writes run
executionPolicy; quarantine read-side redaction lands;
then ST1 ports preset+state resolvers and stamps at
document write/restore sites. Body-supplied `sourceTrust`
is IGNORED everywhere (never stored) — upstream
explicit-wins passthrough is NOT ported (R6 self-trust
hole).

### 5.4 Agent locked-redirect completion

Phase 8 landed the baseRevision-absent redirect. NO new
work this phase unless AV1/RS1 hooks touch the PUT path —
then existing locked behavior must stay green. Verdict-
target stale-flip remains deferred (Phase 8 register).

## 6. S4 Env setters + webhook modes (L3 handlers, L1 ops, INT exemption)

Evidence: R3 (instance-settings routes/validators/service;
six signing modes `constants.ts:831`; fire dispatch
`routines.ts:3298`–`:3374`; Rust gaps: no setter routes, no
experimental op, `is_auth_exempt` missing the fire path).

### 6.1 Instance setter routes (into `routes_environments::routes()`)

Exactly 4 new routes, NO new file (INT adds 4
`ROUTE_CATALOG` rows):

- `GET /api/instance/settings` — gate `require_read_access`
  (`routes_environments.rs:149`). 200 = `get_instance_settings()`
  verbatim `{defaultEnvironmentId, general, experimental}`.
  Upstream `id/createdAt/updatedAt` fields are NOT fabricated.
- `PATCH /api/instance/settings` — gate
  `require_instance_admin` (`:138`; upstream
  `assertCanManageInstanceSettings` identical semantics).
  Body strict, ONLY key `defaultEnvironmentId`:
  GUID-string | null | absent (unknown key → 422 via the
  existing `reject_unknown_keys` pattern). Absent = no-op
  200 with current settings; null clears via
  `set_instance_default_environment(None)`; `Some(id)`
  pre-validated handler-side: missing env → 422
  `Environment not found.`, archived → 422
  `Environment is archived.`, sandbox
  `config.provider=="fake"` → 422 (upstream
  `environment-selection.ts:19`–`:41` messages pinned).
  200 = full settings after write.
  DEFERRED divergence: agents-ready 409 assertion
  (`plugin-environment-driver.ts:98`) — no Rust substrate;
  recorded, never fake-passed.
- `GET /api/instance/settings/experimental` — read gate;
  200 = `settings.experimental` object only.
- `PATCH /api/instance/settings/experimental` — admin gate.
  Body strict: ONLY `{enableManagedSandboxOnly: bool}`
  accepted this slice (non-bool → 422; any other key →
  422). RECORDED DIVERGENCE: upstream accepts a ~50-key
  partial; Rust single-key bounded. Merge via L1
  `set_instance_experimental`; 200 = merged experimental
  object. `cloud_tenant`/`canManageExperimentalSettings`
  carve-out DEFERRED (no `BoardSource` equivalent).

No migration (0017 `experimental_json` exists).

### 6.2 Webhook create schema (L3 `routes_routines.rs`)

Extend `CreateTriggerBody` (`:265`): optional
`signingMode` enum `{bearer, app_webhook, hmac_sha256,
github_hmac}`. Rules pinned:

- Absent → stored as `hmac_sha256`. RECORDED DIVERGENCE
  from upstream `bearer` default (`validators/routine.ts:160`):
  existing NULL-mode triggers must keep firing; dispatch
  maps `None|hmac_sha256` → timestamped-HMAC branch.
- `none` → 422 `signingMode none not supported` (see 6.3).
  `fireflies_hmac` → 422 `signingMode fireflies_hmac not
  supported`. Any other string → 422.
- `replayWindowSec` when present: 30..=86400 else 422
  (TIGHTENS today's `>=0` — flip enumerated in 11.1).
- Every accepted mode REQUIRES `secretId` at create
  (absent → 422; stricter-at-create than upstream, recorded);
  secret company check existing (`:342`).
- Response echoes `signingMode`. Persistence via EXTENDED
  `set_routine_trigger_webhook_secret` (2.5).

### 6.3 Fire dispatch (L3 `fire_webhook_trigger`)

Modes IN: `hmac_sha256` (current timestamped path,
unchanged), `github_hmac` (HMAC over rawBody only, header
`x-hub-signature-256` fallback `x-paperclip-signature`,
`sha256=` strip, NO replay window), `bearer`
(`Authorization` exactly `Bearer {secret}`, trimmed,
constant-time compare), `app_webhook` (signature header
present ⇒ MUST be `^sha256=[0-9a-fA-F]{64}$` + HMAC(rawBody),
NO bearer fallback; absent ⇒ Bearer check).

`none` mode decision (owner default applied): NOT SHIPPED.
An unauthenticated fire endpoint whose only credential is
knowledge of `publicId` stays out this phase even
board-created (R6 permits board-only; this contract takes
the stricter default: do NOT ship unauthenticated `none`
without an explicit owner gate decision + rate-limit/audit
design). Create-time agent/board distinction is therefore
moot. Re-entry: owner decision recorded in BACKLOG +
per-trigger rate limit + delivery audit. Stored unknown
mode at fire (incl. legacy `none`/`fireflies_hmac` rows)
→ uniform 401.

All auth failures remain ONE uniform 401
`invalid webhook signature` (no oracle). Shared preamble
unchanged: unknown publicId 404, archived 404, disabled
409, secret resolve uniform 401 (secret modes only).
`fireflies_hmac` DEFER loud (no Rust consumer; payload
stripping/meeting semantics unported).

Delivery receipts (bounded, NO new table): L1
`set_trigger_last_webhook_delivery` writes
`lastWebhookDelivery` JSON `{status:"received"|"rejected",
receivedAt:<RFC3339 ms Z>, test:false}` — on 202 write
BEFORE `fire_routine` (failure → 500 loud); on post-load
401 attempt-write, failure ignored (auth answer stays
uniform). No record on 404/409/422. Test-receipts table +
`setupPending` flow DEFERRED with dedup (6.4).

### 6.4 Load-bearing prerequisite + deferred dedup (INT/L3)

INT adds to `is_auth_exempt` (`lib.rs:191`): POST
`/api/routine-triggers/public/{single-segment}/fire`
exact-shape only — handler self-authenticates per mode;
host-origin guard still applies above it. Without this,
full-app anonymous fire 401s in `require_auth` and every
mode is unreachable end-to-end (in-module tests mounting
`routes()` alone CANNOT see this). Gate 11 requires one
full-`app()` anonymous-fire test.

DEFERRED loud: idempotency-key/`x-github-delivery` dedup +
`hmacReplayKey` replay rejection (needs
`insert_routine_run` idempotency param + UNIQUE index —
that migration would be 0021, reserved for finance per
2.3; dedup re-entry takes 0022+). Within-window HMAC
replay fires twice until then — recorded divergence.
Also deferred: `x-paperclip-idempotency-scope` /
source-run-token headers, pre-auth 415/400 payload gates
(Rust keeps post-verify 422), routine-archived-at-fire 409.

## 7. S5 UI batch 1 bounded slice — catalog reads ONLY (L3)

Evidence: R4 (one-lane read slice recommendation; decisions
core NOT bounded — signing key/effects/workers absent;
responsibilities core is next write lane; import/export own
phase 6620-line service; cases own lane).

### 7.1 IN (exactly these 6 routes, NEW `routes_catalog.rs`)

- `GET /api/companies/{cid}/skills/{skillId}` — detail-lite
  = existing `get_company_skill` row (categories parsed).
  Malformed skillId → 404; cross-company → 404;
  non-UUID `cid` → 400 (precedent `routes_mcp5.rs:259`).
  Gate `require_company`.
- `GET /api/companies/{cid}/skills/categories` —
  `skill_category_counts` over `categories_json`, sort
  count-desc/slug-asc (upstream `company-skills.ts:3497`).
  ROUTE ORDER: register BEFORE `{skillId}` route.
- `GET /api/skills/catalog?kind=&category=&q=` and
  `GET /api/skills/catalog/{catalogId}` — embedded
  `assets/skills-catalog.json` (L3 copies the upstream
  generated manifest read-only at implementation time;
  `include_str!`); filter kind/category/q; resolve by
  `id|key|slug`; unknown → 404; `Actor::None` → 401.
- `GET /api/teams/catalog?kind=&category=&q=` and
  `GET /api/teams/catalog/{catalogId}` — same shape over
  `assets/teams-catalog.json`.

Catalog list/detail are pure functions over embedded JSON:
NO store ops, NO migration. Tests assert embedded-manifest
behavior (non-empty, filter, resolve, 404) — never
hardcoded upstream counts (17 skills / 5 teams at research
time are not pinned).

### 7.2 OUT — deferred loud (no routes, no tables)

Skills fork/fork-precheck/versions/test-inputs/test-runs/
star/comments/files/rename/create/install-catalog +
skill-sources (needs 0019-style widening of
`0014_company_skills` + versions/stars/comments tables —
re-entry lane); catalog `files` routes for skills AND
teams (manifests carry metadata only; needs a vendoring
decision — coordinator/owner call recorded unresolved at
contract time, NOT silently dropped); teams
installed/preview/install; decisions (all);
responsibilities (all); company import/export (all);
cases (all). See section 10 register.

## 8. S6 CLI lifecycle core + budget breakdowns B1 (L4 + L1 ops)

Evidence: R5 (upstream service-manager byte templates
`service-manager.ts:127`–`:178`, install-store, config
JSON-only proof `store.ts:42`, costs route inventory
`costs.ts:224`–`:418`; Rust gaps: no service/cost/budget
verbs, domain drops breakdown columns).

### 8.1 Service render/write/runner core (NEW `service.rs`, L4)

Byte-identical renderers ported from opened upstream bodies:
`render_systemd_unit(instance_id, shim_path, home)`,
`render_launchd_plist(...)` incl. escaping (systemd: reject
CR/LF, `$$`/`%%`/`\\`/`\"`; launchd: XML entity escape).
Names/paths parameterized on user HOME (upstream
`os.homedir()` semantics — definition paths are NOT under
`PAPERCLIP_HOME`): systemd `paperclipai.service` /
`paperclipai-<id>.service` under
`~/.config/systemd/user/`; launchd label
`ing.paperclip.paperclipai[.id]` under
`~/Library/LaunchAgents/`. Shim path =
`$PAPERCLIP_SHIM_PATH` else `~/.local/bin/paperclipai`.

Write-if-changed: dir 0700; refuse symlink/non-dir/
wrong-owner/hardlinked existing definition loud; 0644 via
tmp+rename; unchanged → `changed=false`. Shim ensure:
managed-marker shell script exec'ing the real
`paperclipai` binary (current_exe); existing non-managed
file → loud refusal (never overwrite).

Commands (L4 `main.rs`): `service install|uninstall|start|
stop|restart|status|logs` with `--instance/-i` (validate
`[A-Za-z0-9_-]+`, default `default`), `--json`; install
flags `--no-start-now/--no-start-on-login/--enable-linger`,
`--dry-run` (prints definitionPath + full definition +
planned argv, writes nothing). Execution via injectable
`CommandRunner` trait (argv arrays, NEVER shell strings;
production runner execs `systemctl/launchctl/journalctl/
loginctl/tail` directly, mirroring upstream call sequences:
daemon-reload→enable→start; stop/disable/remove/reload/
reset-failed; `show`/`print` output parsing). Detection:
darwin→launchd; linux requires
`systemctl --user show-environment` else loud
`{supported:false, reason}` envelope + nonzero exit, zero
writes; other platforms unsupported loud.

Also IN: `run --instance <id>` on the existing Run command
(byte-exact ExecStart is `<shim> run --instance <id>`; sets
`PAPERCLIP_INSTANCE_ID` + instance root; `-d` stays as
data-dir override) and the `runtime-info.json` upgrade:
upstream schemaVersion-1 shape `{instanceId, pid, host,
port, dashboardUrl, startedAt}` written atomically 0600
(pid = CLI pid — RECORDED DIVERGENCE: upstream CLI hosts
the server in-process; Rust CLI spawns the sibling binary;
flip enumerated in 11.1).

DEFERRED loud (no fake success): install/update PAYLOAD
machinery (npm/git download/build/prune/rollback-restart,
DB-backup-then-flip) and recursive store uninstall and
hot-restart lock/intent/report + server drain consumer.
`install`/`update` verbs: `update --check|--dry-run` reads
`<home>/cli/install.json` IF present (offline compare,
exit 10 = update-available upstream parity) else loud
`no managed install recorded` envelope; `install` without
a verified managed store refuses loud. Manifest `source`
enum (`npm|git`) has no honest Rust-binary value — owner
decision required before any manifest-writing verb
(recorded unresolved, BACKLOG home-dir decision sibling).
Uninstall bounded part only: service uninstall +
marker-verified managed-shim removal. PATH-block editing
PRINTED, never edited without `--yes` + TTY confirm.
`service restart` = plain supervisor restart (no
health-probe/intent machinery).

Tests (temp HOME only — `HOME=<tmp>`,
`PAPERCLIP_HOME=<tmp>`; fake runner; NEVER real
systemctl/launchd): golden-byte renderer tests incl.
escaping matrix; path/name tests; write-if-changed refusal
matrix (symlink/hardlink/wrong-owner); fake-runner argv
sequence + canned-output parsing; detection-unsupported
zero-write; CLI integration via existing
`crates/paperclip-cli/tests/cli.rs` temp-home harness
(`service install --dry-run` prints golden unit, writes
nothing; shim contents exact-match).

Home-dir owner decision (`BACKLOG.md:10`
`~/.paperclip-rs` vs `~/.paperclip`): OPEN, not resolved
here. Default stays `~/.paperclip-rs` (`config.rs:13`);
all service/store paths parameterize on HOME vs
`PAPERCLIP_HOME` exactly as upstream so a flip is a
one-line default change later.

### 8.2 JSON config compat subset (TOML premise corrected)

R5 disproof: upstream Paperclip instance config is JSON
(`cli/src/config/store.ts:42`, `server/src/config-file.ts:45`);
there is NO TOML instance config to be compatible with
(TOML exists only as Codex-home `config.toml` projections).
`TOML_COMPAT=NONE` — zero-dep rule preserved, no `toml`
crate, no TOML parser written. Re-scoped slice:

- Typed validation subset (CLI `config.rs` +
  server `config.rs` file-merge, L4): validate known keys
  with upstream-shaped loud errors (`<path>: <msg>` joined
  `; `), cross-field rules (exposure/bind/baseUrl coupling
  `config-schema.ts:144`–`:190`), unknown keys PRESERVED
  (passthrough via `serde_json::Value` round-trip — the
  only representation that survives), legacy
  `pglite`→embedded-postgres remap, ancestor
  `.paperclip/config.json` discovery BEFORE the default
  instance path (precedence: `-c` > `PAPERCLIP_CONFIG` >
  ancestor walk > instance default).
- Server precedence env > file > default per key for the
  consumed subset: today `server.port/bind/host` are read
  file-side; this slice extends acceptance to the rest of
  `server.*` (validated+preserved) and `database.*`.
  Keys Rust does not consume are validated+preserved, not
  acted on (loud `unsupported` only where pinned below).
- `database.mode`: `embedded-postgres|postgres` accepted
  and preserved in file (Rust runtime still uses
  `DATABASE_URL` env — RECORDED DIVERGENCE, file value is
  not acted on); `sqlite` → LOUD error
  `unsupported database.mode "sqlite": use DATABASE_URL`
  (today's quickstart writes exactly this invalid value).
- `onboard -y` quickstart writes FULL upstream-shaped
  `config.json` (all sections + defaults +
  `$meta{version:1, updatedAt, source:"onboard"}`) with NO
  `database.mode` key (absent = default; never writes the
  invalid `sqlite` claim) instead of the 2-key stub.
  Existing config preserved after validation (never
  overwrite). `.env` ensures ADD
  `PAPERCLIP_AGENT_JWT_SECRET` +
  `PAPERCLIP_TOOL_ACTION_SIGNING_SECRET` (32B hex, 0600,
  create-once, never regenerate) alongside existing
  `master.key` ensure. Interactive advanced wizard DEFERRED
  (prompt-UI decision); `-y` + dry-run is the contract.

### 8.3 Budget breakdowns Tier B1 (L1 ops + L4 routes/CLI)

Domain widening (L1 `paperclip-domain`): `CostEvent` gains
`biller: Option<String>, billing_type: Option<String>,
goal_id: Option<Uuid>, responsible_user_id: Option<String>,
input_tokens: i64, cached_input_tokens: i64,
output_tokens: i64` (serde `default`, skip-if-none/zero
where the existing style does). `record_cost` INSERT
extended same-step (columns exist `0001:392`–`:404`, no
migration). Legacy POST cost-events body compat: new
fields optional.

Money formatting PIN (owner-visible contract): amounts are
stored as `amount_sub_cents` i64 in 10^-7-cent units.
`spendCentsExact` = decimal string of cents with exactly 7
fractional digits (e.g. `15000000` → `"1.5000000"`);
`spendCents` = f64 parse of that exact string (display
parity only; exact string is authoritative; never float
money in storage or sums — sums stay i64).

Range contract (all B1 reads): `?period=all|month&
from=&to=` — `all` forbids from/to (400 if both), `month`
= current month bounds, explicit from/to are ISO
date-or-datetime (date-only normalized to
`T00:00:00Z`/`T23:59:59.999Z`), `from<=to` else 400;
invalid → 400 (upstream `costs.ts:42`–`:68`). `?limit`
1..500 default 100 on list-shaped reads only.

Authz PIN: NEW breakdown READ routes + `budgets/overview`
+ policy upsert + incident resolve are BOARD-only
(`require_board` then `require_company`, mirroring
upstream `assertBoard` + company access; `routes_core.rs:138`
`require_company_board` pattern where company-scoped).
LEGACY routes (`costs/summary`, `costs/by-agent`,
`PATCH budgets`, `POST cost-events`) keep EXACT current
gates and shapes — no flips (wire compat). Agents may
still record cost events exactly as today.

Routes IN (L4 `routes_issues.rs` unless noted; all under
`/api/companies/{cid}`):

Resolved pin (no ambiguity for lanes): legacy
`GET costs/summary` and `GET costs/by-agent` keep current
shapes/gates byte-identical (no additive-field takeover —
that wire-break needs an owner decision, section 8.3
deferred list). NEW upstream-shaped reads are additive
routes:

- `GET /api/companies/{cid}/costs/by-agent-model`
- `GET /api/companies/{cid}/costs/by-provider`
- `GET /api/companies/{cid}/costs/by-biller`
- `GET /api/companies/{cid}/costs/by-project` (direct
  `project_id` GROUP BY; run→activity→issue fallback DEFER)
- `GET /api/companies/{cid}/costs/window-spend`
- `GET /api/companies/{cid}/issues/{issueId}/cost-summary`
  (direct issue sums; `?excludeRoot=true` → 422 loud
  `subtree cost summary deferred`)
- `GET /api/companies/{cid}/budgets/overview`
- `POST /api/companies/{cid}/budgets/policies` (over L1
  `upsert_budget_policy`)
- `POST /api/companies/{cid}/budget-incidents/{incidentId}/resolve`
  (path segment per upstream `costs.ts:367`; L4 verifies
  exact upstream mount in-lane and records it)
- `PATCH companies/{cid}/budgets` + `PATCH agents/{id}/budgets`
  (L4 `routes_core.rs` handlers): AFTER existing column
  write, also upsert a policy row
  (`scope_type=company|agent`, `window_kind="month"`,
  `warn_percent=80`, `hard_stop_enabled = amount>0`)
  — additive side-write, response unchanged.

CLI verbs (L4): `cost summary|by-agent|by-agent-model|
by-provider|by-biller|by-project|window-spend|issue`
(over legacy summary/by-agent + new routes) and
`budget overview|policy-upsert|company-update|
agent-update|incident-resolve`, via existing `client.rs`,
`--payload-json`/flags mirroring upstream `cost.ts` shape
where the HTTP route exists. `summary` CLI prints LEGACY
route shape (recorded; full-summary fields ride
by-agent-model etc.). Finance CLI verbs DEFER with B2.

DEFERRED loud Tier B1 remainders: `by-user` rows,
issue-tree recursive/subtree summary, run-link project
fallback, budget admission/enforcement evaluation,
incident resolve approval/attention side-effects (resolve
flips status only), upstream summary field-shape takeover
of the legacy route (needs a wire-break owner decision).

### 8.4 Tier B2 finance DEFERRED (migration 0021 reserved)

`finance_events` table + record/summary/by-biller/by-kind/
list ops + board-only POST + CLI finance verbs: bounded
DESIGN exists (R5) but deferred this phase to keep 4-lane
fit (L1 already carries 0019+0020 + ~25 ops). Number 0021
RESERVED (section 2.3); no table, no stub routes.
Re-entry: next phase, mirror `finance_events.ts` columns in
TEXT/i64 house style, USD pivot excluding
`metadata.source='provider_cost_report'`.

Also DEFERRED loud, never stubbed: `quota-windows` (live
provider credential calls — forbidden by lane rules),
subscriptions report/refresh/price/link-merge, accounting
health/inspect/repair/retry/invoices/adjustments,
`costs/data-quality`, `costs/retry-accounting`.

## 9. Runner / PRP — NO-GO reaffirmed + fallback fix (INT)

### 9.1 GO/NO-GO against Phase 6 section 8 criteria (R6 evidence)

| Criterion (Phase 6 §8) | State | Evidence |
|---|---|---|
| (a) Coordinator decision incl. ticket/`connectUrl` lifecycle + tables | UNMET | No coordinator/ticket/WS in Rust; upstream coordinator hard-requires `driverKind=codex` + completionContracts (`runner-prp-coordinator.ts:189`–`:227`) which Rust lacks. Server spawns external `runnerd` binary with digest-pinned args (`durable-prp-control-plane.ts:5233`) — distribution decision absent. |
| (b) Fake-WS spike on `127.0.0.1:0` (handshake/version/fixtures) | UNMET | No spike run in Rust; secure-frame crypto cost under zero-dep rule unverified (R6 unresolved). |
| (c) Per-provider fake-transport mapping scoped to spike | UNMET | 8+ provider matrix (`registry.ts:423`–`:665`); no per-provider mapping exists. |

Verdict: `RUNNER=NO-GO`. No `paperclip_runner` arm, catalog
entry, or tool ships. Honest sizing recorded (R6): spike-only
handshake ≈2.5–4k lines + tests (crypto deps TBD); Codex-only
end-to-end ≈15–30k; parity ≈70–100k+. Phase 10 GO requires:
(1) fallback fix below FIRST, (2) spike lane, (3) owner
decision on in-process control plane + external `runnerd`
distribution/digest pinning. Both halves are required —
either alone is inert.

### 9.2 Fallback fix (INT, `crates/paperclip-adapters/src/lib.rs`)

Today's danger (verified `lib.rs:1412`–`:1422`):
`adapter_from_config("paperclip_runner", {command:"/bin/true"})`
executes via generic `ProcessAdapter` — silently presenting
as a working runner. INT adds an explicit arm BEFORE the
built-in fallback:

```rust
"paperclip_runner" => Err(AdapterError::Config(
    "paperclip_runner_coordinator_required: paperclip_runner requires the native runner coordinator, which is not available in this build".to_owned())),
```

Generic built-in fallback arm retained for any future
built-in without a concrete arm (warn log stays). Catalog
(`routes_adapters.rs:29`) already excludes `paperclip_runner`
— unchanged. The one existing test proving exec-via-fallback
(`crates/paperclip-adapters/tests/vendor.rs:1955`) FLIPS to
the loud error (enumerated 11.1 — the only adapters flip).

## 10. Deferred register (explicit; never stubbed)

Nothing here gets a route, tool, table, or success path
this phase. Each stays absent or loud-error exactly as
pinned in its section.

- S1: `secrets.resolve` (3.3 re-entry: bindings migration
  + PUT sync + host provider + rate limit; latest-only
  ciphertext deviation carried); `db.*`; plugin tools/jobs
  registration+dispatch; plugin webhooks; lifecycle
  PRODUCER; npm install + `manifest.js` execution
  (NO-GO stands); upstream one-worker spawn parity claim
  (per-company divergence stands, recorded 3.1).
- S2: system-actor producer + `allow_system` branch;
  relayed-human MINTING (confirmation-comment flow);
  review-restriction producer (`verdicts` kind,
  `issues.reviewPolicy`, requester resolution); governed
  toolAction/secretProposal branches (Phase 8 carry).
- S3: `sourceTrust` resolver + stamping + quarantine
  read-side (5.3 re-entry); annotation routine/case
  owners; `document_annotation_anchor_snapshots` table;
  question-reaction wake; verdict-target stale-flip
  (Phase 8 carry); `syncAllForCompany`.
- S4: agents-ready 409 assertion on default change;
  `cloud_tenant` experimental carve-out + ~50-key
  experimental patch (single-key bounded stands);
  webhook `none` mode (6.3 re-entry: owner decision +
  rate limit + audit); `fireflies_hmac`; idempotency/
  replay dedup + test-receipts + `setupPending`
  (re-entry migration 0022+); pre-auth 415/400 gates.
- S5: everything in 7.2 — skills write surface + sources,
  catalog `files` routes (vendoring decision OPEN),
  teams install/preview/installed, decisions,
  responsibilities, company import/export, cases.
- S6: install/update payload machinery + hot-restart +
  recursive store uninstall; interactive onboard wizard;
  Tier B2 finance (0021 reserved, 8.4); `quota-windows`,
  subscriptions, accounting suite, data-quality,
  retry-accounting; `by-user`, subtree cost summary,
  run-link project fallback, budget enforcement
  evaluation, incident side-effects; legacy summary
  wire-shape takeover (owner decision).
- Runner: NO-GO (9.1). Postgres live proof for
  0006–0020 stays DEFERRED (no owned instance;
  coordinator/owner scope only, never a lane).
- LATER (documented, no slot): MCP `--api-key` /proc
  visibility; cron timezone (tz dep required);
  CLI home-dir default flip (`BACKLOG.md:10` OPEN).

## 11. Acceptance gates (normative)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): `cargo test --workspace` — base
   624 passed / 0 failed (Phase 8 review `:78`). Final
   count = 624 + new tests − flipped assertions (flips
   change expectations, never delete coverage). Zero
   failures. Test enumeration check:
   `cargo test --workspace -- --list | grep -c ': test$'`
   reported alongside.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (lanes run check;
   coordinator applies fmt at close-out if needed).
4. Smokes IF PRESENT (coordinator runs; lanes must not
   break their APIs): `/tmp/pc-smoke.py` and
   `/tmp/pc-smoke15.py` if present at close-out. If a
   smoke asserts a flipped behavior (11.1), coordinator
   updates the expectation recording the flip — smoke
   edits are coordinator-owned, never lane-owned.
5. Migrations: fresh in-memory migrate applies
   `0001`–`0020` in order on SQLite; no existing DB
   touched; no `DATABASE_URL` used anywhere.
6. Full-app anonymous webhook proof: one test through
   `app()` (not bare `routes()`) shows anonymous fire
   reaching the handler (uniform 401 bad-sig / per-mode
   202) — proves the 6.4 exemption end-to-end.

### 11.1 Allowed test flips (exhaustive; anything else red = fail)

- Adapters (INT fallback fix): `tests/vendor.rs:1955`
  `paperclip_runner` + `/bin/true` now expects loud
  `paperclip_runner_coordinator_required` Config error
  (was: executes). The ONLY adapters flip.
- Evaluator (`routes_mcp4.rs` in-module): existing matrix
  adapted to the 4-arg signature, expectations UNCHANGED;
  `human_only` message may gain the detail suffix (4.1).
  HTTP-level interaction tests byte-identical green.
- Webhook schema (`routes_routines.rs`): fixtures with
  `replayWindowSec` <30 (incl. 0) now 422 at create
  (was: accepted); fixtures relying on secret-less create
  for secret modes now 422. NULL-mode legacy HMAC fire
  test UNCHANGED green. `set_routine_trigger_webhook_secret`
  callers updated same-step (compile flip, L1+L3).
- CLI config (`crates/paperclip-cli` tests): quickstart
  shape flips from 2-key stub (`database.mode:"sqlite"`)
  to full upstream-shaped config with NO `database.mode`
  key; `sqlite` mode now loud-errors. Runtime-info shape
  flips `{pid,port}` → schemaVersion-1 object (8.1).
- Everything else (documents/interactions HTTP suites
  except added AV1/RS1 cases, plugin pin `-32004` set for
  `db.*`/`secrets.resolve`/tools/jobs, legacy cost routes
  shapes+gates, skills list route, environments CRUD
  existing cases, heartbeat/grok fake suites, WS suites)
  must stay green byte-identical. NEW tests required per
  slice: 3.1, 4.4, 5.1/5.2, 6.1–6.4 (incl. gate 6 full-app
  proof), 7.1, 8.1–8.3, 9.2. A flip not listed here fails
  the gate even if the new behavior is intended — amend
  this contract first.
