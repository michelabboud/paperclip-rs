# Phase 21 contract — secrets declarations mediation (bounded proposal-boundary slice, migration 0045); C2 none

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.22` (`1e2b985`, VERSION 0.1.22, migrations end
`0044_issue_conversation_trust`, 1139 tests enumerated per
`HANDOFF.md:7-9` and `docs/reviews/2026-12-09-phase20-review.md`
Counts — opened). Route catalog base: **266 paths / 350 ops**
(Phase-20 review `:6-7`, `:122-123` — opened).

**Slice choice (recorded here, rationale in section 2): C1 is
the secrets declarations mediation bounded proposal-boundary
slice** — migration `0045_user_secret_declarations.sql` pinned
once, store sync/lookup ops, and route mediation at the two
existing proposal-boundary sites that today answer the deferred
loud 422 (section 5.1). Zero new routes; catalog unchanged for
C1. **C2 is NONE**: neither chat publications (V2) nor skills
import-install (V3) is feasible as a bounded, no-migration slice
on opened substrate (sections 1, 5.2), so per the cascade no
scope is invented; both stay deferred loud with exact
envelopes (section 6). A declarations-adjacent remainder
(agent adapter-config declaration sync + heartbeat runtime
guard) is pinned deferred loud, not claimed as C2, because no
route writer for declarations exists to bound it this phase
(sections 5.1 pin 4, 6).

Sources for every pin below: `HANDOFF.md:3,7-9,14-17,27-33`
(seam, 1139 tests, gates, Phase-21+ smaller-chunks direction —
opened), `BACKLOG.md:41` (Phase 21+ line naming declarations
mediation as a bounded proposal-boundary slice pinned for
migration 0045 with the heartbeat runtime guard deferred, plus
chat publications and skills import-install/policy gate —
opened), the Phase-20 review
(`docs/reviews/2026-12-09-phase20-review.md` — opened; deferred
register at `:104-113` names declarations mediation as the
Phase-21 candidate needing migration 0045), the Phase-20
contract (`docs/plans/2026-12-09-phase20-contract.md` sections
1, 3, 6 — structure and the `0045` ledger note at `:287-288`
mirrored here), and inventory sections 10–17
(`docs/plans/2026-12-09-phase11-inventory.md:2219-2292` —
opened). **Evidence caveat:** no VERIFY handoff parts (no ctx
refs, no resolved prior results) were present in this
architect lane's context, so no V1/V2/V3 verdict is cited as
evidence anywhere below. Every load-bearing pin was re-derived
this contract from opened bodies (section 1); the coordinator
MUST diff these pins against the V-lane results (V1
declarations, V2 chat publications, V3 skills import) before
any lane starts, and any mismatch is an amendment, never a
silent lane choice (section 10).

Carried loud, not reopened (section 6): **X16-9** (assign
both-fail reports `userReason` only), **W15-1** (skills DELETE
tx-serialization window; rename-only discharge stands),
**W15-4** (skills lease-window parity deferred), **W15-5**
(lenient cancel unreachable), **Y17-7** (proposals quota
advisory-lock absence), **D1** in both recorded senses —
webhook none mode and the secrets `secrets:propose` decide-gate
omission divergence — and **resolve-from-comment Blockers A–D**
(conversation writers + review-policy producer/restriction +
run-write revocation + atomic claim tx; still loud 404). None
of the carried items is touched by C1 except as section 6
states.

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

- Committed HEAD is `1e2b985` (`checkpoint/0.1.22`, Phase 20);
  VERSION is `0.1.22` (workspace root `VERSION` file — opened).
  Committed migrations end at `0044_issue_conversation_trust.sql`
  (listed `crates/paperclip-db/migrations/` this contract:
  `0001`..`0044`). **Exactly one migration is allocated this
  phase**: `0045_user_secret_declarations.sql` (section 3).
  Fresh-migrate pins today:
  `crates/paperclip-db/tests/store.rs:964`
  (`fresh_migrate_applies_0001_through_0044`, body asserts
  count 44 + latest `0044_issue_conversation_trust` — opened)
  and twin `crates/paperclip-db/tests/phase13_store.rs:271`
  (`fresh_migrate_applies_0001_through_0044_in_order`, body
  asserts len 44 + `versions[43]` — opened). These two, and
  only these two, flip through-0044 → through-0045 (section
  8.1 exhaustive). Migration registry tail in
  `crates/paperclip-db/src/lib.rs` ends with the `0044` entry
  (opened; `0039` entry at `:176-177` — grep this contract);
  L-DB appends the `0045` entry there (section 5.1 pin 1).
- **C1 upstream facts (all opened this contract).** Table
  `user_secret_declarations`
  (`packages/db/src/schema/user_secret_declarations.ts:6-40` —
  opened in full): `id, company_id→companies CASCADE,
  user_secret_definition_id→user_secret_definitions CASCADE,
  target_type, target_id, config_path, env_key,
  version_selector DEFAULT 'latest', required DEFAULT true,
  allow_missing_override DEFAULT false, label NULL,
  created_at, updated_at`; indexes company, definition,
  `(company,target_type,target_id)`, `(company,required)`,
  partial `(company,allow_missing_override) WHERE
  allow_missing_override = true`; unique
  `(company_id, target_type, target_id, config_path)`.
  Sync writer `syncUserSecretDeclarationsForTarget`
  (`server/src/services/secrets.ts:4350` — opened): resolves
  each ref's `definitionKey` to a definition, defaults
  `versionSelector ?? "latest"`, `required ?? true`,
  `allowMissingOverride ?? false`, `label ?? null`, then in
  one tx deletes by `(company,target)` (`replaceAll`) or by
  `(company,target, config_path LIKE '{pathPrefix}:%')`
  (`pathPrefix` default `env`) and inserts all refs
  (`:4398-4437` — opened). Callers: agent adapter-config sync
  (`server/src/services/agent-secret-bindings.ts:161`
  `syncAgentAdapterEnvBindings`, refs collected from
  `adapter_config` `user_secret_ref` entries at `:120-140` —
  opened) and connection-credential bindings
  (`connection-credential-bindings.ts:93` — grep this
  contract). Runtime guard: `resolveUserSecretValue` looks up
  the declaration by `(company, definition, consumerType,
  consumerId, configPath)` and 422s `binding_missing` when
  absent (`secrets.ts:4477-4495` — opened); generic resolver
  refuses user-scope secrets outside declarations
  (`User-scoped secrets must be resolved through user secret
  declarations`, `:1445-1448` — opened). Further declaration
  readers at `:5619`, `:5776` (grep-located only — section
  10).
- **C1 Rust current state (all opened this contract).**
  Definitions substrate: `0039_user_secret_definitions.sql`
  (opened in full; TEXT-adapted mirror, soft-delete). Linkage:
  `company_secrets.user_secret_definition_id`
  (`migrations/0036_secrets_widening.sql:31` — grep this
  contract; row field `lib.rs:6107` — grep). Proposals
  substrate: `0043_company_secret_proposals.sql` (opened in
  full; binding arm carries exactly one of
  `secret_id`/`secret_proposal_id` + agent target +
  config path, `secret_id` FK → `company_secrets`). No Rust
  declarations table exists (migration list above). Deferral
  is explicit and loud at exactly two route sites:
  `const DEFER_USER_SCOPE_BINDINGS` =
  `user-scope secret bindings are deferred: user secret
  declarations are not available` (`routes_secrets.rs:3506-3507`
  — opened at `:3494-3530`), fired (a) in
  `create_binding_proposal_handler` when a `sourceConfigPath`
  resolves to a user-scope secret (`:4195` — opened in the
  handler body `:4086-4210`), and (b) in
  `resolve_binding_secret` when the resolved secret is
  user-scope (`:4668` — opened in `:4594-4675`). Direct
  `secretId` refs to non-company scopes answer 404 in the
  same create handler (body opened). Approve applies via
  `apply_secret_binding_approval` (`:4710ff` call site —
  opened; body NOT opened here — section 10). Runtime
  resolution today: agents resolve company-scope only, board
  resolves own user-scope (`routes_secrets.rs:887-892` —
  grep this contract) — untouched by C1.
- **V2 chat publications substrate gap (why not C2; opened
  this contract).** Upstream publications routes:
  `POST .../conversations/:conversationId/publications`
  (`server/src/routes/chat-channels.ts:663`), publication
  `replay` (`:616`), `resolve` (`:628`), batch `status`
  (`:697`) — bodies opened (`:600-720`); create fans out to
  `publishComment`/`publishBoardMessage` (provider send).
  Rust: NO publications table — `0034_chat_channels.sql`
  header states publications/actions/leases/SDK state are
  NOT created (`:17-18` — opened); module doc: outbound
  publications DEFERRED LOUD, no publication row
  (`routes_chat.rs:25-26` — opened). The create route alone
  is registered as the deferred stub
  (`routes_chat.rs:112-113` — opened), answering 422
  `outbound chat delivery is deferred loud in the bounded
  core; no message was sent` after endpoint/conversation
  404 checks (`:867-892` — opened). Replay/resolve/status
  are unregistered (inventory rows
  `phase11-inventory.md:787-791` — grep this contract).
  Publications therefore need a new table (migration) plus
  an outbound Chat-SDK send substrate Rust does not port
  (ingress is Slack/GitHub inbound HMAC only,
  `routes_chat.rs:15-26` — opened) — not bounded, not
  no-migration.
- **V3 skills import substrate gap (why not C2; opened this
  contract).** Upstream routes (inventory
  `phase11-inventory.md:905-911` — grep this contract):
  `POST .../skills/import` (`company-skills.ts:1590`),
  `install-catalog` (`:1635`), `browse-project` (`:1686`),
  `scan-projects` (`:1697`), `:skillId/install-update`
  (`:1810`) — route bodies opened (`:1580-1830` region).
  Service bodies opened: `browseProjectWorkspace`
  (`services/company-skills.ts:5223+` — realpath containment
  over a project workspace cwd, dir listing), 
  `scanProjectWorkspaces` (`:5283+` — FS scan + import/
  conflicts), `installFromCatalog` (`:5864+` — catalog file
  copy to scratch FS, audit snapshot, managed publish),
  `importFromSource` (`:6632+` — local path / URL / GitHub /
  skills.sh readers). Rust: no import route
  (`routes_skills.rs:9-10` module doc `import stays deferred
  loud` — opened; router `:37-82` registers no import-family
  route — opened), no `sourceType`/`sourceLocator` columns
  (Phase-20 contract section 1 — carried), and the embedded
  skills catalog manifest carries file metadata only
  (`assets/skills-catalog.json`: 17 entries, `files[]` =
  `{path,kind,sizeBytes,sha256}`, no content — opened this
  contract) with NO embedded skills file tree under
  `assets/` (only `assets/teams-catalog/catalog/**` exists —
  listed this contract; teams install precedent
  `routes_catalog.rs:10-12` — grep). Unlike teams install,
  skills install-catalog has no file bodies to install from;
  import/browse/scan/update additionally need local-FS and
  network source readers plus the audit substrate — not
  bounded, not no-migration-equivalent.

## 2. Slice map (smaller chunk: one landed slice + explicit none)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| C1 | L-DB then L-SRV (sequential) | Secrets declarations mediation, proposal-boundary bound: NEW migration `0045_user_secret_declarations.sql` + store sync/lookup/approval ops (L-DB first) + mediation at the two existing `DEFER_USER_SCOPE_BINDINGS` sites in `crates/paperclip-server/src/routes_secrets.rs` (L-SRV second). Zero new routes; catalog unchanged | secrets-widening (remainder) — declarations mediation | GO per section 5.1 pins; heartbeat runtime guard + adapter-config sync stay deferred loud |
| C2 | NONE | No slice. Chat publications (V2) and skills import-install (V3) both deferred loud (sections 5.2, 6); declarations-adjacent remainder not claimed (section 5.1 pin 4) | chat-channels-management-core (publications) / skills-import-install | NONE per cascade; coordinator amendment only |

**C1 rationale (binding choice):** mediation is feasible
bounded precisely at the proposal boundary because every other
input already exists — definitions (`0039`), the
`company_secrets.user_secret_definition_id` link (`0036:31`),
binding proposals (`0043`), and the two deferral sites are
the only places user-scope bindings are refused today. The
missing substrate is exactly one table (`0045`, upstream
schema opened section 1) plus sync/lookup/approval store ops
with opened Rust precedents (proposal ops, definition
getters). Route work is a consultation swap at those two
sites: declared ⇒ proceed in proposals; undeclared ⇒ the
byte-identical deferred 422 stands. Runtime resolution
(heartbeat/agent-me) is explicitly out of bound and stays
fail-closed as shipped.

**C2 rationale (binding choice, recorded here):** neither V2
nor V3 passes the bounded/no-migration test on opened bodies.
Chat publications need a publications table (migration —
`0034` header) AND an outbound provider send path Rust does
not have (inbound HMAC ingress only); a status/replay/resolve
slice over rows that can never be created would fake success.
Skills import-install needs local-FS/URL/GitHub source
readers, catalog file bodies (the embedded manifest carries
sha256/size only — no `assets/skills-catalog/` tree, unlike
the teams precedent), and the audit-snapshot substrate;
browse-project alone (read-only FS listing) without
scan/import is not a coherent slice and adds a path-
containment surface for no shippable gain. Per the cascade,
when neither candidate is feasible and the declarations
slice pins its remainder (adapter-config sync, heartbeat
guard) as deferred rather than as a second bounded slice,
**C2 = NONE** — lanes never invent scope to fill it. The
coordinator may overturn this only by recorded amendment
presenting V-lane feasibility evidence before lanes start
(B21-6, section 9).

Execution order is binding: **L-DB implements FIRST, alone**
— migration `0045`, the store ops (section 5.1 pins 1–2),
`phase21_store.rs` cases (section 5.1 pin 5), and the two
allowed fresh-pin flips (section 8.1) — and only then does
L-SRV start (route mediation in `routes_secrets.rs`), against
the landed signature. There is **no INT edit** this phase
(section 4). A server lane whose store ops have not landed
reports BLOCKED-BY-LDB, never invents a local stub store.

## 3. Migration ledger (pinned once; lanes never renumber)

**Exactly one migration ships**: `0045_user_secret_declarations.sql`
(registry name `0045_user_secret_declarations`). Fresh-migrate
ends at `0001`–`0045`; exactly the two pins in section 8.1
flip through-0044 → through-0045.

| Slice | Migration | Why |
|---|---|---|
| C1 | `0045_user_secret_declarations.sql` (NEW) | Rust has no declarations table (section 1); mediation is impossible without it. Mirrors upstream schema TEXT-adapted to house style (`0039` precedent — opened) |
| C2 | none (no slice) | No C2 work; V2 would need its own publications migration in a future contract, V3 needs FS/catalog-content substrate, not a number today |

Lanes never renumber, never shadow a number, never edit a
shipped migration. If impl-time verify proves a second
migration is required for C1, the lane stops and reports
BLOCKED — the coordinator amends this ledger first; any
amended Phase-21 migration would be exactly one additional
file `0046_*`, never mid-lane. Postgres live proof extends
to `0006`–`0045` and stays DEFERRED loud (section 6).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only, sole
  owner** (C1: `0045` registry entry appended after the
  `0044` entry — registry tail opened section 1; NEW store
  ops + one row type, section 5.1 pin 2). L-DB runs FIRST and
  alone (section 2). Plus L-DB-owned files:
  `crates/paperclip-db/migrations/0045_user_secret_declarations.sql`
  (NEW), `crates/paperclip-db/tests/phase21_store.rs` (NEW),
  and the two section-8.1 flip files ONLY
  (`crates/paperclip-db/tests/store.rs`,
  `crates/paperclip-db/tests/phase13_store.rs` — pin lines
  only, no other edit).
  `crates/paperclip-domain/src/lib.rs`: **no lane edits it**
  — declarations surface as store rows/projections; no
  domain type change.
- L-SRV: `crates/paperclip-server/src/routes_secrets.rs`
  **only** (C1 mediation at the two pin-3 sites + inline
  tests, section 5.1 pins 3/5). L-SRV starts only after the
  L-DB landing (section 2). No other server file is touched
  by L-SRV.
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  owns, expected edit = NONE.** C1 adds zero routes (catalog
  unchanged 266/350) and C2=NONE adds no catalog rows, so
  INT makes **no edit at all** this phase; any `lib.rs` diff
  is an ownership-audit failure (section 8 gate 9) unless a
  coordinator amendment recorded loud first names the exact
  row. Module merges already exist for both route files.
- `crates/paperclip-server/src/routes_chat.rs`,
  `routes_skills.rs`, `routes_catalog.rs`, `error.rs`,
  `routes_mcp4.rs`: **no lane edits them** (V2/V3 deferred
  loud, section 6; 409/422 mappings exist).
- Shared/existing test files are edited ONLY where section
  8.1 lists a flip (the two migration pins). No lane edits
  another lane's files.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs
  with `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 C1 — declarations mediation, proposal-boundary bound (L-DB first, then L-SRV)

**Ship gate: satisfied for the proposal-boundary bound.**
Upstream sync + declaration-lookup semantics (section 1) map
onto opened Rust substrate with exactly one new table; the
runtime guard and the adapter-config writer have no bounded
Rust surface this phase and stay deferred loud (pin 4).
Pins 1–2 + store tests are L-DB; pin 3 + route tests are
L-SRV. Re-verification duties are section 10.

Pin 1 — migration `0045` (L-DB,
`crates/paperclip-db/migrations/0045_user_secret_declarations.sql`
NEW + one registry entry after `0044` in
`crates/paperclip-db/src/lib.rs`): TEXT-adapted mirror of
upstream (`user_secret_declarations.ts:6-40` — opened), house
style per `0039` (opened): `id TEXT PRIMARY KEY`, `company_id
TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE`,
`user_secret_definition_id TEXT NOT NULL REFERENCES
user_secret_definitions (id) ON DELETE CASCADE`, `target_type
TEXT NOT NULL`, `target_id TEXT NOT NULL`, `config_path TEXT
NOT NULL`, `env_key TEXT NOT NULL`, `version_selector TEXT
NOT NULL DEFAULT 'latest'`, `required INTEGER NOT NULL
DEFAULT 1 CHECK (required IN (0, 1))`, `allow_missing_override
INTEGER NOT NULL DEFAULT 0 CHECK (allow_missing_override IN
(0, 1))`, `label TEXT`, `created_at TEXT NOT NULL`,
`updated_at TEXT NOT NULL`; indexes with upstream names
(`user_secret_declarations_company_idx`,
`..._definition_idx`, `..._target_idx` on
`(company_id, target_type, target_id)`,
`..._company_required_idx` on `(company_id, required)`),
unique `user_secret_declarations_target_path_uq` on
`(company_id, target_type, target_id, config_path)`, partial
`user_secret_declarations_required_override_idx` on
`(company_id, allow_missing_override) WHERE
allow_missing_override = 1`. No CHECK on `config_path` grammar
at DDL (upstream has none; route/store validate, pin 2).
`IF NOT EXISTS` house style throughout (`0039` precedent).

Pin 2 — store ops (L-DB, `lib.rs` only). NEW row type +
three ops; exact Rust shapes follow the proposal/definition
precedents (`lib.rs:6107,6455,8920` — grep this contract),
names and semantics pinned:
  (a) `sync_user_secret_declarations_for_target(company_id,
  target_type, target_id, refs, replace_all, path_prefix)`
  where each ref carries `{definition_id, config_path,
  env_key, version_selector: Option, required: Option<bool>,
  allow_missing_override: Option<bool>, label: Option}`.
  ONE transaction mirroring upstream `writeDeclarations`
  (`secrets.ts:4398-4437` — opened): validate every
  `definition_id` belongs to the company (absent/foreign ⇒
  `NotFound`, zero writes — upstream resolves-or-404s,
  opened `:4374-4385`); defaults `version_selector :=
  "latest"`, `required := true`, `allow_missing_override :=
  false`, `label := NULL`; DELETE target rows
  (`replace_all` ⇒ all for `(company,target)`; else
  `config_path LIKE '{path_prefix}.%'`, `path_prefix` default
  `env` when the caller passes None/empty — upstream
  `:4397`); INSERT all refs (empty refs = delete-only);
  unique-violation ⇒ `constraint_conflict` precedent, whole
  tx rolls back. Returns the normalized refs as JSON
  (upstream returns `normalizedRefs` — opened). Ids/timestamps
  generated store-side (house `new_id`/now precedents;
  impl-locates).
  (b) `get_user_secret_declaration(company_id, definition_id,
  target_type, target_id, config_path)` — explicit-column
  SELECT (SELECT* class closed Phase 20 — no `*` anywhere),
  company-scoped; absent ⇒ `None`. This is the mediation
  read (pin 3).
  (c) `apply_secret_declaration_approval(company_id,
  proposal_id, resolved_by_user_id)` — the user-scope approve
  transition: single tx, re-read the proposal in-company,
  non-`pending` ⇒ `Conflict` (loud, zero writes, mirroring
  approve-gate precedents), then set `status='approved'`,
  `resolved_by_user_id`, `resolved_at`, `updated_at`, and
  `applied_binding_config_path = config_path` (the row's own
  — `0043` opened); `created_secret_id` stays NULL. It
  writes NO `company_secret_bindings` row and NO
  `adapter_config` rewrite (pin 3 divergence, loud). Expiry
  is gated route-side before the call (existing sweep +
  409 precedent at `:4680ff` — opened region), not re-decided
  in the store.
  No existing signature changes (proposals, definitions,
  bindings ops untouched) — flips stay section 8.1 only.
  SELECT lists are final-schema explicit (post-`0045`
  column set = pin-1 DDL exactly).

Pin 3 — route mediation (L-SRV, `routes_secrets.rs` only).
The `DEFER_USER_SCOPE_BINDINGS` const (`:3506-3507` — opened)
**stays byte-identical** and stays reachable (undeclared /
unlinked cases below). Two sites gain a declaration
consultation BEFORE the existing deferral; nothing else in
the file changes behaviour:
  (a) CREATE arm (`create_binding_proposal_handler`): where
  the `sourceConfigPath` resolution today hits
  `secret.scope == "user"` ⇒ 422 DEFER (`:4195` — opened),
  FIRST resolve `definition_id :=
  secret.user_secret_definition_id` (`0036:31` linkage —
  grep; secret row opened via `get_secret` precedents). If
  `definition_id` is NULL ⇒ 422 DEFER unchanged (fail-closed,
  B21-4). Else look up (b) with `target_type="agent"`,
  `target_id=` the proposal's resolved target agent (the
  handler's existing `target_id` resolution — opened
  `:4155-4160` region), `config_path=` the proposal's
  `configPath` (B21-2). Found ⇒ proceed exactly as the
  company-scope arm (quota check, proposal insert with
  `secret_id` = the user secret — `0043` FK satisfied).
  Not found ⇒ 422 DEFER, byte-identical string, zero writes
  (B21-3). The direct-`secretId` arm keeps today's 404 for
  user-scope secrets — mediation does NOT widen to it
  (B21-5; no declaration consultation added there).
  (b) APPROVE arm (`resolve_binding_secret`): where today
  `scope == "user"` ⇒ 422 DEFER (`:4668` — opened), FIRST
  resolve `definition_id` as in (a) (NULL ⇒ 422 DEFER) and
  look up with `target_type="agent"`, `target_id=
  row.target_id`, `config_path=row.config_path` (B21-2).
  Found ⇒ the approve handler takes the declaration path:
  call pin-2(c) INSTEAD of `apply_secret_binding_approval`,
  then the existing approved-response/activity tail with
  `appliedBindingConfigPath` from the transitioned row; the
  `agent.updated` adapterConfig activity at `:4728ff`
  (opened region) is NOT logged on this arm (no adapter
  write happened — divergence loud here + section 6).
  Not found ⇒ 422 DEFER unchanged, proposal stays `pending`.
  Cascade/prerequisite arms (secret-proposal deps) keep
  today's behaviour; a user-scope secret surfacing through
  a prerequisite goes through this same lookup (no new
  branch invented).
  Gates unchanged everywhere: run-bound create actor, target
  walk, quota (Y17-7 posture), board + resolver gate +
  pending/expiry 409s on approve, lazy sweep. No
  `secrets:propose` decide is faked (D1 stands).

Pin 4 — stays deferred / N/A loud (never fake success):
- **Heartbeat/agent runtime guard**: upstream declaration
  lookup in `resolveUserSecretValue` (`secrets.ts:4477-4495`
  — opened) and the generic scope guard (`:1445-1448` —
  opened) stay **DEFERRED loud**: Rust runtime resolution
  keeps today's postures byte-for-byte (agents: company-scope
  only; board: own user-scope — `routes_secrets.rs:887-892`
  — grep). C1 adds NO runtime resolution through
  declarations; a declared user secret still does not
  resolve at heartbeat/agent-me this phase. Re-entry:
  runtime-guard slice (its own contract, no migration —
  `0045` is the substrate).
- **Declaration writers via routes** (agent adapter-config
  sync `agent-secret-bindings.ts:161` + ref collection
  `:120-140` — opened; connection-credential sync
  `connection-credential-bindings.ts:93` — grep):
  **DEFERRED loud**. No route writes declarations this
  phase; the pin-2(a) sync op is store-only (tests seed
  through it). Agent `adapter_config` writes gain no
  declaration side-effect and fake none. Re-entry:
  adapter-config sync slice (with the runtime guard or
  standalone).
- **Approve-arm binding/adapter divergence**: declared
  approval writes no `company_secret_bindings` row and no
  `adapter_config` secret_ref (pin 2(c)/3(b)) —
  **DIVERGENCE (loud)**: upstream approval materializes a
  binding; Rust records the declaration-mediated approval
  only. The proposal row + declaration row are the record.
- **Direct-`secretId` user-scope proposals**: 404 unchanged
  (pin 3(a), B21-5) — **divergence loud** vs a future
  declaration-checked direct arm; do not widen mid-lane.

Pin 5 — C1 test matrix (binding). Store cases in NEW
`crates/paperclip-db/tests/phase21_store.rs` (L-DB, memory
store style; fixtures via `create_user_secret_definition` /
secret + agent precedents — impl locates exact fixture ops):
(S1) sync roundtrip: two refs (one full, one relying on all
defaults) ⇒ `get_user_secret_declaration` returns both with
defaults applied (`latest`/required=1/override=0/label NULL),
company-scoped. (S2) replace modes: `replace_all=true`
clears other-prefix rows too; prefix mode (`env`) clears
only `env.%`, preserves `access.%`; empty refs =
delete-only. (S3) unique `(company,target,config_path)`
collision within one sync ⇒ loud constraint error, prior
rows byte-intact (tx rollback). (S4) isolation: same
target/config in two companies coexists; foreign-company
`definition_id` in refs ⇒ `NotFound`, zero writes; lookup
with wrong company ⇒ `None`. (S5) definition cascade:
hard-delete the definition row (raw SQL seed precedent) ⇒
declarations gone (FK CASCADE — impl verifies FK
enforcement in the memory store; enforcement absent ⇒
BLOCKED report per section 10, never a faked pass).
(S6) approval op: pending binding proposal ⇒ approved,
`applied_binding_config_path` set, `created_secret_id`
NULL, zero `company_secret_bindings` rows for the secret;
non-pending ⇒ `Conflict`, row unchanged. (S7) absent
declaration lookup ⇒ `None` (no error).
Route cases inline in `routes_secrets.rs` (oneshot+memory
house style; fixture: board user + definition + user-scope
secret linked via `user_secret_definition_id` + agent with
`env.` source binding — impl locates seed ops):
(R1) create declared: `sourceConfigPath` → user-scope
secret WITH declaration for (target agent, proposal
configPath) ⇒ 201 binding proposal created (was 422 DEFER).
(R2) create undeclared: same seed, no declaration ⇒ 422
exact `DEFER_USER_SCOPE_BINDINGS` string, zero proposals.
(R3) approve declared: ⇒ 200 approved,
`appliedBindingConfigPath` = proposal configPath, proposal
GET/list shows approved; agent secret-bindings list gains
NO company binding row; agent `adapter_config` unchanged.
(R4) approve undeclared (declaration removed after create,
or create via company secret then secret re-scoped — impl
picks the seedable path): ⇒ 422 exact DEFER string,
proposal still `pending`. (R5) direct `secretId` →
user-scope ⇒ 404 unchanged (with and without declaration).
(R6) NULL `user_secret_definition_id` user secret ⇒ 422
exact DEFER at create-source AND approve (fail-closed).
(R7) company-scope binding proposal create + approve
regression: byte-identical outcomes to today (binding row
+ adapterConfig secret_ref + `agent.updated` activity).

### 5.2 C2 — NONE (no slice; envelopes pinned, never widened)

**Ship gate: not satisfied for V2 or V3** (section 1 gaps).
C2 ships nothing. Binding envelopes while deferred (section
6 carries the register rows):
- Chat publications create: existing registered stub keeps
  404-then-422 order and exact string `outbound chat
  delivery is deferred loud in the bounded core; no message
  was sent` (`routes_chat.rs:867-892` — opened). Status /
  replay / resolve publication routes stay unregistered
  (authenticated 404, no catalog row). Other providers
  (discord/microsoft-teams/telegram/imessage-photon ingress)
  keep 422 loud (`routes_chat.rs:25-26` — opened); the 48
  management routes stay absent.
- Skills import family (`import`, `install-catalog`,
  `browse-project`, `scan-projects`, `:skillId/install-update`):
  stay unregistered (authenticated 404, no catalog rows);
  module doc `import stays deferred loud`
  (`routes_skills.rs:9-10` — opened) remains true. No
  FS/network reader, no fake catalog install from
  hash-only manifest entries.
- A lane that finds itself "almost able" to ship part of V2
  or V3 reports BLOCKED for amendment — partial publication
  rows or hash-only installs are fake success, forbidden.

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane
that cannot honour the envelope reports BLOCKED, never
invents a success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions assign both-halves combined deny reasons (upstream `decisions.ts:476-478`) | executor-first `userReason`-only deny stands (unchanged) | combined-deny alignment in executor (X16-9 carried loud) |
| Skills DELETE tx-serialization window (W15-1) | deferred-tx residual stands for DELETE/snapshot ops (rename-only discharge Phase 20 stands); loud errors, never fake success | tx-serialization substrate (W15-1 carry) |
| Skills lease-window protected parity (W15-4) | bounded fail-closed approximation stands; lease parity **deferred** — needs lease substrate/migration | run-pin/lease substrate slice (W15-4 carry) |
| Lenient cancel unreachable (W15-5) | carried loud unchanged | executor alignment (W15-5 carry) |
| Secrets proposals pg advisory quota lock (upstream `createWithinQuota`) | **DIVERGENCE (loud, Y17-7)**: count-then-insert stands; SQLite serialized writes mitigate. C1 mediation adds no lock | quota-lock substrate (Y17-7 carry) |
| Webhook none mode (D1) | **DEFERRED**: none mode not shipped; existing loud behavior unchanged | webhook none-mode slice (D1 carry) |
| Secrets `secrets:propose` decide gate (upstream `secrets.ts:151-158`) | **DIVERGENCE D1 (loud)**: omitted, no decide faked (Phase-17 posture stands; C1 adds none) | access/decide substrate (D1 carry) |
| Secrets declarations — heartbeat/agent runtime guard (upstream `resolveUserSecretValue` declaration lookup `secrets.ts:4477-4495` + scope guard `:1445-1448`) | **DEFERRED loud**: runtime resolution keeps shipped postures (agents company-scope only; board own user-scope); declared user secrets do NOT resolve at runtime this phase; no fake resolution | runtime-guard slice on `0045` substrate (own contract) |
| Secrets declarations — route writers (agent adapter-config sync `agent-secret-bindings.ts:161,120-140`; connection-credential sync `connection-credential-bindings.ts:93`) | **DEFERRED loud**: no route writes declarations; store sync op (pin 2(a)) is test-seeded only; adapter writes fake no declaration side-effect | adapter-config sync slice (own contract) |
| Secrets declarations — approve materialization (company binding row + adapter secret_ref) | **DIVERGENCE (loud)**: declared approval transitions the proposal only (pin 2(c)); no binding row, no adapter write, no `agent.updated` activity on this arm | binding-materialization alignment with runtime guard |
| Secrets declarations — direct-`secretId` user-scope arm | **DIVERGENCE (loud, B21-5)**: 404 unchanged with/without declaration (pin 3(a)) | declaration-checked direct arm (future contract) |
| Chat publications (create/status/replay/resolve) + other providers + 48 mgmt (V2; upstream `chat-channels.ts:616,628,663,697`) | **ABSENT-FEASIBLE deferred loud**: create keeps registered 422 `outbound chat delivery is deferred loud in the bounded core; no message was sent` (`routes_chat.rs:867-892`); status/replay/resolve unregistered 404; other-provider ingress 422 loud | publications slice: NEW migration (publications table) + outbound send substrate, own contract |
| Skills import-install family (V3; `import`/`install-catalog`/`browse-project`/`scan-projects`/`install-update`, upstream `company-skills.ts:1590,1635,1686,1697,1810`) | **ABSENT-FEASIBLE deferred loud**: unregistered 404, no catalog rows; hash-only manifest entries never faked into installs | import slice: FS/catalog-content + audit substrate, own contract |
| Issues resolve-from-comment (`POST .../interactions/{id}/resolve-from-comment`) | **ABSENT loud 404**: unregistered, no catalog row; `routes_mcp4.rs` untouched (Phase-18/19/20 posture stands) | Blockers A–D closed: conversation writers + review-policy producer/restriction + run-write revocation + atomic claim tx |
| Postgres live proof `0006`–`0045` | deferred loud (range extends by `0045` only) | owned instance only |

Discharged this phase (not carried): the declarations
**proposal-boundary mediation** slice itself — the Phase-20
register row (`phase20-contract.md:633`) converts to C1
closure on landed pins, while its runtime/writer halves stay
above as new deferred rows. Not in this phase and not
re-decided here: access Tier C/OAuth-AS, issues deferred
families beyond substrate, import skills wave + export
projects/goals, teams projects wave, plugin registry — all
stay as registered in `BACKLOG.md:41` and inventory addenda
through section 17.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers
below VERBATIM to
`docs/plans/2026-12-09-phase11-inventory.md` at close-out
(this lane edits ONLY this contract file; the append must
be mechanical, at EOF after section 17). This block becomes
section 18. Reclassification applies per landed slice on
verification, never on merge alone. Lanes never edit this
block.

<!-- BEGIN Phase 21 addendum (verbatim) -->
### 18. Phase 21 addendum (2026-12-09-phase21-contract)

| Slice id | Routes | Phase-21 classification |
|---|---|---|
| secrets-widening (remainder) — declarations mediation (C1) | 0 new (existing binding-proposal create/approve widened) | PRESENT DIVERGENT-BOUNDED (0045 user_secret_declarations TEXT mirror + store sync/lookup/approval ops; mediation consulted ONLY at the two former DEFER_USER_SCOPE_BINDINGS proposal sites — declared user-scope bindings create/approve, undeclared or definition-unlinked keep byte-identical 422 `user-scope secret bindings are deferred: user secret declarations are not available`; approved declaration arm writes no company binding row/adapter rewrite (divergence loud); heartbeat runtime guard + agent adapter-config declaration sync + direct-secretId arm ABSENT-FEASIBLE deferred loud (no route writes declarations this phase)) |
| chat publications (V2) / skills import-install (V3) — C2 none | 0 new | ABSENT-FEASIBLE deferred loud unchanged (C2=NONE: publications need table migration + outbound send substrate — create keeps 422 loud, status/replay/resolve unregistered; skills import family needs FS/catalog-content/audit substrate — all five routes unregistered; no scope invented) |

<!-- END Phase 21 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 21)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1139 tests enumerated, 0
   failed** (`HANDOFF.md:7-9`; Phase-20 review Counts —
   opened; `--list` count reported alongside). Final =
   1139 + new tests (C1 store `phase21_store.rs` S1–S7 +
   C1 route R1–R7 inline) − 0 flipped assertions outside
   section 8.1's two migration pins. Zero failures. Known
   ETXTBSY flakes stay isolated-green per HANDOFF (never
   counted as regressions; coordinator reruns isolated
   before judging).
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
   `0001`–`0045` in order on SQLite; **exactly one new
   migration file** (`0045_user_secret_declarations.sql`);
   the two section-8.1 pins flipped, no other pin moves;
   no existing DB touched; no `DATABASE_URL` anywhere.
8. C1 surface gates: catalog UNCHANGED at **266 paths / 350
   ops** (coordinator recounts by the Phase-11 inventory
   section 1 method — any delta = fail, C1 adds zero routes
   and C2=NONE); mediation matrix per section 5.1 pin 5
   (201/200 declared, 422 exact DEFER undeclared/unlinked,
   404 direct arm, company-scope regression); workspace
   star grep stays ZERO (Phase-20 closure carried — rerun
   `SELECT *` + dotted variants as a cheap guard).
9. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only (+
   NEW migration + NEW `phase21_store.rs` + two pin files,
   pin lines only); `routes_secrets.rs` by L-SRV only;
   server `lib.rs`/`main.rs` touched by NOBODY (zero INT
   edits — any diff = fail absent a prior recorded
   amendment); `crates/paperclip-domain/src/lib.rs`,
   `error.rs`, `routes_chat.rs`, `routes_skills.rs`,
   `routes_catalog.rs`, `routes_mcp4.rs` untouched; upstream
   tree untouched; each lane's diff confined to its
   section-4 files (plus its NEW/inline test files and
   section 8.1 flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

- **Migration pins: EXACTLY TWO flips (the only migration-pin
  flips allowed).** (1)
  `crates/paperclip-db/tests/store.rs:964`
  `fresh_migrate_applies_0001_through_0044` →
  `fresh_migrate_applies_0001_through_0045`; body count
  `44` → `45`, latest-version probe `0044%`/`0044_issue_conversation_trust`
  → `0045%`/`0045_user_secret_declarations`, ledger comment
  gains the Phase-21 `0045` line (opened body — pin lines
  only). (2)
  `crates/paperclip-db/tests/phase13_store.rs:271`
  `fresh_migrate_applies_0001_through_0044_in_order` →
  `..._through_0045_in_order`; `versions.len()` `44` → `45`,
  new `versions[44] = "0045_user_secret_declarations"`
  assert (opened body — pin lines only). If impl-time search
  finds ANY other through-0044 / count-44 / latest-0044
  assertion anywhere, the lane stops and reports BLOCKED
  for an amended flip entry — never flips unlisted.
- **C1 store: ZERO flips.** Three NEW ops; no existing
  signature changes (`create_user_secret_definition`,
  proposal ops, `apply_secret_binding_approval`, bindings
  ops untouched). No mechanical argument flips anywhere.
- **C1 route: ZERO assertion flips expected.** Every
  pre-existing proposal case seeds no declarations, so
  undeclared behavior (422 DEFER at the two sites, 404
  direct arm, company-scope apply) is byte-identical (pin
  3). This contract grepped the DEFER string over `crates/`
  — hits only the const definition (`routes_secrets.rs:3507`,
  grep this contract); if impl-time search finds any test
  asserting the old blanket-422 on a now-declarable seed,
  the lane stops and reports BLOCKED for an amended entry —
  never flips unlisted.
- **No-flip pins:** `DEFER_USER_SCOPE_BINDINGS` string
  byte-unchanged (`routes_secrets.rs:3506-3507`); chat
  deferred string byte-unchanged (`routes_chat.rs:867-892`);
  runtime resolution postures unchanged (agents
  company-scope only / board own user-scope —
  `routes_secrets.rs:887-892`); proposal views/activity
  shapes unchanged on company-scope arms; `ROUTE_CATALOG`
  unchanged (no count/census assert flips — recount is
  gate 8, not a test).
- Everything else stays green byte-identical. NEW tests
  required: C1 store (`phase21_store.rs`, L-DB), C1 route
  (inline in `routes_secrets.rs`, L-SRV) per section 5.1
  pin 5.

## 9. Open decisions (loud; lanes never resolve)

- B21-1 — Approve transition op (pin 2(c)): pinned NEW
  `apply_secret_declaration_approval` op (transition-only,
  no binding/adapter write). Coordinator may instead rule
  widening `apply_secret_binding_approval` with a scope
  branch BEFORE L-DB starts. Default: new op.
- B21-2 — Declaration lookup keys at both sites (pin 3):
  pinned `(definition from secret link, agent = proposal
  target agent, configPath = proposal configPath)` at
  create and `(definition, row.target_id, row.config_path)`
  at approve. Coordinator may rule proposer/source-path
  keys before L-SRV starts. Default: proposal-target keys.
- B21-3 — Undeclared surface (pins 2–3): pinned retention
  of the byte-identical 422 `user-scope secret bindings
  are deferred: user secret declarations are not available`
  (zero existing-case churn). Coordinator may rule the
  upstream `binding_missing` 422 message
  (`secrets.ts:4491-4495` — opened) before L-SRV starts, as
  an amended flip entry. Default: retain DEFER string.
- B21-4 — NULL definition link (pin 3): pinned fail-closed
  422 DEFER at both sites. Coordinator records acceptance
  before L-SRV starts. Default: fail-closed.
- B21-5 — Direct-`secretId` arm (pin 3(a)): pinned NO
  widening (404 unchanged). Coordinator may widen to a
  declaration-checked direct arm before L-SRV starts only
  with an amended test matrix (R5 replacement). Default:
  no widening.
- B21-6 — C2=NONE (sections 2, 5.2): pinned NONE on opened
  substrate gaps. Coordinator may overturn ONLY by
  presenting V2/V3 V-lane feasibility evidence (bounded
  slice, exact routes/files) recorded as an amendment
  BEFORE L-SRV starts; lanes never self-promote V2/V3
  work. Default: NONE stands, both deferred loud.
- B21-7 — Route declaration writers (pin 4): pinned
  store-only sync seeding (no route writes declarations).
  Coordinator may pull the agent adapter-config sync into
  Phase 21 only as a recorded amendment naming its route
  file + tests before L-SRV starts. Default: store-only.

Coordinator rulings already recorded and NOT reopened
here: **X16-9 CARRIED loud** — assign both-fail reports
`userReason` only. **W15-1, W15-4, W15-5 CARRIED loud**
(rename-only W15-1 discharge stands).
**Y17-7 CARRIED loud** — quota count-then-insert. **D1
CARRIED loud** in both senses (webhook none mode deferred;
secrets decide omission divergence) — section 6.
**Resolve-from-comment Blockers A–D CARRIED loud** —
section 6. **B20-A/B/D + B20-1..B20-7 RATIFIED as shipped**
(Phase-20 contract sections 11–12 — opened); nothing here
reopens rename semantics.

## 10. Research-lane gaps carried (not hidden)

No VERIFY handoff parts were present in this architect
lane's context (no `ctx` refs, no resolved prior results,
no handoff files supplied), so no V-lane verdict is cited
as evidence. Pins were re-derived from bodies opened in
section 1. Items left open — NOT hidden, NOT waived — are
binding impl-time checks; the coordinator MUST diff this
contract against the three VERIFY results (V1 declarations,
V2 chat publications, V3 skills import) before lanes start
and amend any mismatch loudly (amendment is coordinator-
owned, recorded before the affected lane starts):

- V-diff duty (coordinator): compare sections 5.1/5.2 pins
  against V1 (declarations bounded-slice shape — especially
  any V1-pinned remainder that would change C2=NONE per
  B21-6), V2 (publications feasibility/substrate claims),
  V3 (skills import feasibility/substrate claims). Any
  V-pinned narrower trim, exact string, route/file name, or
  substrate fact contradicting this contract wins only via
  recorded amendment — lanes never pick silently between
  texts.
- Apply-op body (contract-open gap):
  `apply_secret_binding_approval` body NOT opened here
  (call site `:4710ff` + activity tail opened). L-DB opens
  it before pin 2(c) lands; if its transition semantics
  differ from pin 2(c)'s assumptions (e.g. it owns expiry
  or resolver checks), that is a BLOCKED report, not a
  silent re-shape.
- Definition resolution (contract-open gap):
  `resolveUserSecretDefinition` body NOT opened here (only
  its call inside sync `:4374-4385` — opened). Pin 2(a)
  takes resolved `definition_id`s store-side, so no lane
  depends on it; L-DB re-opens only if a future writer
  slice needs key resolution (existing
  `get_user_secret_definition_by_key` precedent
  `lib.rs:8920` — grep).
- Runtime readers (grep-located only:
  `secrets.ts:5619,5776` declaration lookups): deferred
  with the runtime guard (pin 4). The runtime-guard slice
  re-opens them; C1 lanes must not touch runtime
  resolution paths.
- FK enforcement (impl duty): S5 cascade proof depends on
  SQLite FK pragma state in `connect_memory` (not opened
  here). L-DB verifies at build time; absent enforcement
  ⇒ BLOCKED/amendment (section 5.1 pin 5 S5), never a
  faked pass.
- Target-resolution lines: create handler `target_id`
  resolution cited from the opened `:4086-4210` body
  region; L-SRV re-derives exact lines from symbols at
  build time (pins rest on bodies, not stale numbers).
  Items cited as grep-located in section 1
  (`lib.rs:176-177` registry entry, `:6107`/`:8920`
  precedents, `0036:31` linkage, `routes_secrets.rs:887-892`
  runtime postures, upstream test cites) must be
  body-opened by the owning lane before editing near them.
- Postgres: `0045` DDL + mediation DML argued PG-safe from
  shared DDL only (no live PG run — section 6 deferred
  stands, Phase-20 carry). Partial-index + FK-cascade
  syntax is standard in both dialects; PG proof of
  `0006`–`0045` stays owned-instance-only.

No slice above claims evidence it does not cite.

## 11. Amendment protocol (binding until close-out)

Amendments to this contract (B21 resolutions, V-diff
outcomes, ledger or flip changes, any C2 promotion) are
**coordinator-owned and recorded loud before the affected
lane starts** — as a dated amendment block appended to this
file (Phase-20 sections 11–12 are the precedent), never as
silent lane edits, never mid-lane improvisation. BLOCKED
triggers (report, stop, await amendment): a second
migration proves necessary; any unlisted through-0044/count
assert or DEFER-string test surfaces; `apply_secret_binding_approval`
semantics contradict pin 2(c); FK enforcement absent for
S5; V-lane evidence contradicts any section-1 substrate
claim; any V2/V3 partial implementation tempts itself into
existence. At close-out the coordinator appends the
dispositions block (and the section-7 inventory block at
EOF after section 17) in the same loud style, so the next
phase reverses nothing silently.

## 12. Coordinator amendment (recorded pre-relaunch, 0.1.23)

The §11 BLOCKED triggers fired at build time (DB lane):
a third unlisted through-0044 pin exists. The coordinator
V-diff (V1/V2/V3 vs §5.1 pins) also found mismatches.
Rulings, recorded before any lane relaunches:

- **Third flip AUTHORIZED:** `phase19_store.rs` count
  44→45 + latest→`0045_user_secret_declarations` + premise
  comments ("applies only 0044" → "applies 0044+0045";
  pre-0044 staged-fail asserts unchanged; fn name kept).
  L-DB ownership extends to that file for those lines
  only. §8.1 now lists three flips total.
- **B21-1 (approve transition): WIDEN, do not add an op.**
  V1 shape wins: `apply_secret_binding_approval` gains a
  user-scope branch (definition-active gate → verbatim
  `user_secret_ref` value → in-tx declaration upsert →
  NO `company_secret_bindings` row); the pinned NEW
  `apply_secret_declaration_approval` op is REJECTED.
  Store ops = sync + get + find-by-declaration + widened
  apply. Expiry stays route-gated (confirmed: sweep +
  409s precede apply; `mark_secret_proposal_approved`
  CAS-only precedent); kind/incomplete guards mirrored.
- **B21-2 (lookup keys): PROPOSER keys.** Create fallback
  joins declarations on the proposing run's agent id +
  `responsible_user_id` (upstream :413-31), NOT the
  proposal target. Wrong-owner miss → 404 (no oracle).
- **B21-3 (undeclared surface): upstream 404 shape.**
  Company-binding miss AND declaration-join miss both
  answer 404 `"Source secret binding not found"`. The
  `DEFER_USER_SCOPE_BINDINGS` const is RETIRED at both
  sites (delete the const when its last use lands; any
  other live use = STOP + report). Approve-site
  user-scope resolves via store gates (Conflict 409s).
- **B21-4:** NULL/inactive definition fails closed in
  store: Conflict `"Binding proposal user secret
  definition is not active"` verbatim (409), zero writes.
- **B21-5:** direct-`secretId` user-scope arm NOT widened;
  today's 404 fallthrough stands (R3 expects 404).
- **B21-6 (C2): NONE ratified for Phase 21.** V2 chat
  staging ledger (migration 0046 + 4 routes, dispatch
  deferred) and V3 skills legacy import (source-columns
  migration + policy wiring) are both real bounded slices
  but each needs the next migration slot and its own
  phase weight; queued Phase 22+ loud. No overturn.
- **B21-7:** sync op kept store-only (seeding + future
  writers); route declaration writers stay deferred loud.
- **Serialized begin:** sync op + widened apply take
  `BEGIN IMMEDIATE` (SQLite) / `pg_advisory_xact_lock`
  keyed per company (house pattern, Phase-20 gap-fix).
- **Process:** review/gap-fix lanes were routed to
  `muse-wonder`, which is not in this session's model
  catalog (provider meta, profile tbh) — calls never
  started. Relaunch attempts `muse-wonder-1.1` for the
  two review lanes; gap-fix runs on the session model
  either way (fix work must not stall on routing). The
  outcome is recorded loud at close-out, not hidden.

## 13. Close-out dispositions (coordinator, 0.1.23)

- **C1 PASS post-gap-fix.** Migration 0045 + sync/get/find
  store ops + widened `apply_secret_binding_approval`
  (B21-1 RATIFIED; new-op default rejected) + serialized
  begins (RATIFIED) + proposer-keyed fallback (B21-2
  RATIFIED) + 404 surface with `DEFER_USER_SCOPE_BINDINGS`
  retired (B21-3 RATIFIED — incl. the `routes_secrets_phase17.rs`
  422→404 assertion flip, ratified as entailed mechanical
  consequence; provider-vault half untouched) + B21-4
  store Conflict verbatim and the SRV create-side
  NULL-definition 404 reading (RATIFIED fail-closed,
  no oracle) + B21-5 direct-arm 404 (RATIFIED) + B21-7
  store-only sync (RATIFIED). Route tests landed in NEW
  `routes_secrets_phase21.rs` vs pin-5 inline placement —
  RATIFIED deviation (phase17 file precedent). Third
  migration-pin flip (`phase19_store.rs`) RATIFIED (§12).
- **Reviews:** `muse-wonder` and `muse-wonder-1.1` are
  BOTH absent from this session's model catalog
  (provider meta, profile tbh; two zero-attempt admission
  rejections). The gap-fix lane therefore ran a bounded
  self-review on the session model (labeled as such —
  independence loss recorded, not hidden). It confirmed
  no BLOCKER/HIGH and fixed 1 MEDIUM (prefix-mode sync
  DELETE used SQLite case-insensitive `LIKE`, deleting
  case-variant rows SQLite-only; replaced with portable
  case-sensitive `substr` predicate; regression test
  `sync_prefix_delete_is_case_sensitive`, mutation-proved
  both directions). Gap-fix LOWs carried loud: non-`user`
  scope falls to company arm (raw-SQL-seed only reachable);
  create via company hit checks link parseability only;
  find-op oldest-active determinism vs upstream
  unordered; get-op returns soft-deleted-definition rows
  (no route consumer); declaration upsert overwrites at
  path without bindings-conflict check (B21-1 design).
- **C2=NONE RATIFIED (B21-6).** V2 chat staging ledger
  (0046 + 4 routes, dispatch deferred) and V3 skills
  legacy import (source-columns migration + policy
  wiring) queued as Phase 22+ candidates loud.
- **INT:** zero-edit verified (catalog 266/350 unchanged,
  lib.rs diff 0); workspace 1157 green pre-gap-fix-test,
  1158 enumerated at coordinator gates.



