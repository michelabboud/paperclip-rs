# Phase 16 contract — decisions origin halves completion, secrets access-events + agent-me

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.17` (`896a71e`, VERSION 0.1.17, 1006 tests per
`docs/reviews/2026-12-09-phase15-review.md:4` and `BACKLOG.md:35`).

Sources for every pin below: Phase-15 review coordinator rulings
(`docs/reviews/2026-12-09-phase15-review.md:34-38` W15-2 accepted
as known divergence — fail-closed positive-assignment predicate;
`:44-46` W15-3 D13-8 remainder owed to Phase 16; `:47-48` W15-4
lease parity deferred; `:52-56` deferred-loud families),
`BACKLOG.md:36` (Phase 16+ line naming D13-8 remainder origin
halves and secrets remainder access-events/agent-me), the
Phase-15 contract (`docs/plans/2026-12-09-phase15-contract.md`
sections 5.2, 6, 8.1, 9 — W15-2/W15-3/W15-5 carried), and the two
Phase-16 verify lanes (prior results 1 and 2, read in full for
this contract, every handoff part: result 1 = X1 origin-halves
verify + PIN (create-time guard generalization, executor deny
points, exhaustive seed-flip list); result 2 = X2 secrets
verify + PIN (access-events route/migration 0042/write points,
agent-me reduced core, full-parity defer list)). This contract
re-opened every load-bearing citation below against the current
trees (section 1); items carried from the verify lanes without
re-opening are attributed to them in place and stay impl-time
re-verification duties where noted (section 10).

Hard rules (owner, all lanes, no exceptions): workspace
`/home/michel/projects/paperclip-rs`; upstream TS read-only at
`/home/michel/projects/paperclip` (never edit it); never run
destructive commands (no rm/truncate/purge/git reset/clean/stash/
history rewrite; coordinator owns cleanup); NO `git add`/commit/
tag/push (coordinator owns registrar); `CARGO_HOME=/tmp/pl-cargo-home`
always; zero new dependencies; tests are oneshot + in-memory/temp
SQLite the test itself creates only; never bind ports
(`127.0.0.1:0` if unavoidable), never touch `DATABASE_URL`, ports
3100/10000, or any existing DB; fake fixtures only, no real
provider/vendor/cloud calls. Deferred work must answer loud
422/404 (or existing deferred rows), never fake success (section 6).

## 1. Baseline verification (this contract, current tree)

- Committed HEAD is `896a71e` (`checkpoint/0.1.17`); VERSION is
  `0.1.17` (workspace root `VERSION` file — opened). Committed
  migrations end at `0041_cli_auth_challenges.sql` (verified by
  listing `crates/paperclip-db/migrations/`; registry tail at
  `crates/paperclip-db/src/lib.rs:184-185` — opened). Next free
  number is **0042 — allocated to X2** (section 3). The
  fresh-migrate pin lives at
  `crates/paperclip-db/tests/store.rs:964` (`fresh_migrate_applies_0001_through_0041`,
  count 41 / latest `0041_cli_auth_challenges` — opened); X2
  advances it (section 8.1).
- X1 substrate re-verified. Create path: `agent_context`
  requires a run-bound agent (`crates/paperclip-server/src/routes_decisions.rs:164-173`
  — opened; board/API-key-without-run answer 403 "Agent run
  context required"); single create calls it at
  `routes_decisions.rs:1099` and bundles at `:1115`, both
  funnelling into `create_one` (`:898-905` signature — opened;
  bundle loop `:1156` — opened). `effect_target_ids`
  (`routes_decisions.rs:374-406` — opened) collects target,
  plus create draft parent/blockedBy, plus resolve
  `removeBlockedByIssueIds` (upstream mirror
  `packages/shared/src/types/decision.ts:70-80` — opened).
  `validate_options` (`routes_decisions.rs:601-700` — opened)
  collects `targets` (`:676-680`) and `cancel_target_ids`
  (`:685-693`) in parallel; `ParsedCreate`
  (`routes_decisions.rs:768-780` — opened) carries both. The
  Phase-15 create-time guard stands at `routes_decisions.rs:951-956`
  (cancel target positively assigned else 403 "Decision effect
  exceeds the origin authority boundary") and per-descendant
  at `:996-1000` (both — opened); the snapshot loop runs
  BEFORE the idempotency return (`:1019-1038` — opened; Rust
  order diverges from upstream, recorded in section 5.1).
  Comment/status/assign/resolve targets are unguarded at
  create today. Executor: `decider_can_assign`
  (`routes_decisions.rs:1560-1570` — opened; null-scope
  `tasks:assign` via `effective_grant_keys`); assign arm always
  calls it (`:1723-1724` — opened) and denies via
  `record_denied_decision_effect` with `userReason:
  deny_tasks_assign`, `originReason: null` (`:1748-1761` —
  opened), shape drift → deferred row (`:1762-1772` — opened);
  create arm calls it only for assignee-bearing drafts
  (`:1915-1918` — opened) with the same deny shape
  (`:1944-1957` — opened); comment (`:1646-1667` — opened),
  status (`:1668-1694` — opened), resolve (`:1775-1836` —
  opened), cancel (`:1974-2053` area — opened) make NO decider
  call (board-direct). Store ops: create origin deny is the
  not-other form (`lib.rs:9761-9763` — opened:
  `matches!(assignee, Some(other) if *other != origin)`, deny
  finish `:9764-9789` — opened, before strict `:9790`); cancel
  origin deny is the Phase-15 positive form (`lib.rs:10066-10079`
  — opened: `*assignee != Some(origin_agent)`, same finish
  shape, before strict `:10080` — opened). The four remaining
  ops have NO origin deny (existence → strict → apply):
  resolve strict at `lib.rs:9445-9448` (existence finish
  `:9423-9444` — opened; remove-id handling is relation-row
  arithmetic only, `:9470-9543` area — opened), comment strict
  at `lib.rs:14406`, status strict at `lib.rs:14528`, assign
  strict at `lib.rs:14704` (all three — opened; existence
  finishes precede them in each op). Shared fetch
  `decision_effect_issue` (`lib.rs:14277-14291` — opened)
  selects `id, company_id, status, updated_at` — NO
  `assignee_agent_id`; one-column addition enables all four
  arms. Module header records the W15-2 divergence and the
  remaining board-only carry (`routes_decisions.rs:26-42` —
  opened). NO board-origin rows can exist: `agent_context`
  gate above plus `origin_agent_id TEXT NOT NULL REFERENCES
  agents` (`migrations/0024_decisions.sql:12` — opened).
- X2 substrate re-verified. Rust has NO `secret_access_events`
  surface (grep over `crates/` `*.rs`/`*.sql` for
  `secret_access_events|access-events|agents/me/secrets` = 0
  hits — this contract); `routes()` in
  `crates/paperclip-server/src/routes_secrets.rs:43-126`
  (opened) registers neither path — both currently fall
  through to 404 (loud, no fake success). Decrypt-for-consumer
  sites: POST resolve (`routes_secrets.rs:765-779` — opened:
  decrypt `:765-767`, best-effort `touch_secret_resolved`
  `:770`, activity `secret.resolved` `:771-779`); board reveal
  (`routes_secrets.rs:505-519` — opened: decrypt + audit
  `secret.revealed`, NO touch); plugin `secrets.resolve`
  (`crates/paperclip-server/src/plugin_host.rs:791` — opened:
  decrypt arm, tracing only on success); routine webhook
  verify (`crates/paperclip-server/src/routes_routines.rs:820`
  — opened: decrypt-then-verify); chat ingress
  (`crates/paperclip-server/src/routes_chat.rs:1056` — opened:
  Rust-only verification read). Store substrate:
  `SecretRow` (`lib.rs:4897-4924` — opened; `provider`,
  `version`, `owner_user_id`, `user_secret_definition_id`
  present); `touch_secret_resolved` (`lib.rs:6823-6835` —
  opened); `list_secret_bindings` (`lib.rs:16736-16751` —
  opened) with `secret_binding_from` projection (`lib.rs:12062-12078`
  — opened); `get_run` (`lib.rs:3141-3148` — opened) drops the
  snapshot, but `get_run_context_snapshot` exists
  (`lib.rs:12822-12831` — opened) and the running-run recheck
  pattern stands at `lib.rs:12785-12792` (opened: company +
  agent + `status = "running"` in one tx). Actor substrate:
  `Actor::Agent.run_id` is `Some` ONLY via the verified
  run-token path (`crates/paperclip-server/src/auth.rs:102-116`
  — opened); board gate `require_board` (`auth.rs:134-140` —
  opened: agent 403, `None` 401); company fence
  `require_company` (`auth.rs:148` area — opened: cross-company
  404). House fences: `fetch_secret_in_company`
  (`routes_secrets.rs:307-322` — opened: missing/deleted/
  cross-company all 404 "secret not found");
  `forbid_strict_agent` (`routes_secrets.rs:154-161` — opened);
  catalog gate precedent `list_catalog`
  (`routes_secrets.rs:679-705` — opened: `require_company` +
  strict only, no decide substrate). Services layer:
  `services/secrets.rs` is encryption-only today (header
  `:1-10` — opened; `SecretProvider` trait `:61-65` — opened;
  config-only imports) — the record funnel lands there as a
  new store-taking helper (section 5.2).
- Upstream bodies re-opened for both slices. X1: create-time
  `snapshots()` checks `issue:read` (403 outside visibility)
  plus per-effect required actions (comment → `issue:comment`,
  else `issue:mutate` over `decisionEffectTargetIssueIds`),
  403 "Decision effect exceeds the origin authority boundary",
  plus cancel-descendant `issue:mutate`
  (`server/src/services/decisions.ts:178-206` — opened;
  route gate `agentContext` else 403 at
  `server/src/routes/decisions.ts:139-142` — opened). Decide
  time (both halves, combined deny): referenced existence
  (`:457`), origin actor from decision origin (`:459-460`),
  origin action comment ? `issue:comment` : `issue:mutate`
  over ALL referenced (`:461-462`), user half assign-or-
  assignee-bearing-create → `tasks:assign` (`:464-470`) else
  board-direct (`:472-474`); deny if `!userAccess ||
  deniedOrigin` with both reasons (`:476-478`); strict
  staleness AFTER intersection (`:500-506`) — all opened.
  X2: access-events route bare array after `assertBoard` +
  company-scoped fetch else 404 "Secret not found"
  (`server/src/routes/secrets.ts:1104-1117` — opened); service
  `listAccessEvents` company+secret filter, `createdAt` desc,
  no limit (`server/src/services/secrets.ts:4065-4070` —
  opened); sole write funnel `recordAccessEvent` single insert
  (`:1225-1262` — opened); schema (`packages/db/src/schema/secret_access_events.ts:9-50`
  — opened, 6 indexes); outcomes (`packages/shared/src/constants.ts:944-953`
  — opened); projection (`packages/shared/src/types/secrets.ts:281-304`
  — opened); agent-me list strips `bindingId`/`configPath`,
  `secretId`→`secretRef`, activity `secret.access.listed`, NO
  access event (`routes/secrets.ts:320-340` — opened);
  `agentSecretContext` gate agent+agentId+companyId+runId else
  403 (`:131-144` — opened).

## 2. Slice map (smaller chunk: two slices, DB lane first)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| X1 | Lane D (`routes_decisions.rs`) + L-DB | Origin halves completion: Phase-15 positive-assignment predicate applied to comment/status/resolve_blocker/assign-origin at create (403) and in-tx at decide (`deny_decision_intersection`) | decisions effects (D13-8/W15-3 remainder) | GO under recorded W15-2 ruling — no new ruling needed (section 5.1) |
| X2 | Lane S (`routes_secrets.rs`, `services/secrets.rs`) + L-DB + INT call sites | Secrets remainder core: migration 0042 `secret_access_events` + record funnel at existing decrypt sites + `GET /api/secrets/{id}/access-events`; reduced agent-me core (`GET /api/agents/me/secrets`, `POST /api/agents/me/secrets/{key}/value`) | secrets-widening (remainder) | GO for access-events; agent-me GO as reduced core pending X16-1 acceptance (section 5.2) |

Execution order is binding: **L-DB implements the X1+X2 store
ops and migration 0042 FIRST, alone** (section 4), and only
then do Lane D and Lane S start, each against landed
signatures. INT merges last (catalog rows + the two external
record call sites, section 4). A server lane whose store ops
have not landed reports BLOCKED-BY-LDB, never invents a local
stub store. Lane D and Lane S touch disjoint server files and
may run in parallel after L-DB lands.

## 3. Migration ledger (pinned once; lanes never renumber)

**0042 is allocated to X2 only.** X1 ships no migration.
Fresh-migrate must apply exactly `0001`–`0042` after X2;
`store.rs:964` advances 41 → 42 (section 8.1 enumerated flip).

| Slice | Migration | Why |
|---|---|---|
| X1 | none | The predicate reads the existing `issues.assignee_agent_id` column inside the four existing executor ops; create-time 403 reads the already-fetched issue rows in the snapshot loop (`routes_decisions.rs:928-943`). No schema gap (result-1 carry, re-verified section 1). If impl-time verify proves a gap, Lane D/L-DB stop and report BLOCKED; the coordinator amends this ledger first — never mid-lane. |
| X2 | **0042 `0042_secret_access_events.sql`** (NEW file, L-DB) | New table mirroring upstream `secret_access_events` (`packages/db/src/schema/secret_access_events.ts:9-50` — opened), TEXT-adapted to house style (section 5.2 pin 1). Registered in `MIGRATIONS` after `0041` (`lib.rs:184-185` site). |

Lanes never renumber, never shadow a number, never edit a
shipped migration. Postgres live proof extends to
`0006`–`0042` and stays DEFERRED loud (section 6).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only** (X1:
  `assignee_agent_id` column on `decision_effect_issue` +
  origin-deny inserts in the four ops; X2: migration 0042
  registry entry + `NewSecretAccessEvent` + `record_secret_access_event`
  + `list_secret_access_events` + `secret_access_event_from` +
  `list_agent_secret_bindings` + `list_secret_bindings_by_ids`
  + `get_heartbeat_run_secret_context`; NEW
  `crates/paperclip-db/tests/phase16_store.rs`). No server lane
  edits it. L-DB runs FIRST and alone (section 2). Existing
  op signatures of the four executor ops are unchanged (the
  deny is internal; no new parameters).
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only**. INT's expected edits: three catalog rows (X2 routes,
  section 5.2 pin 2 site — after the secrets usage row at
  `lib.rs:915` — opened) and the two external record call
  sites (pin 4; X16-7 records the ownership choice).
- Lane D: `crates/paperclip-server/src/routes_decisions.rs`
  only; NEW tests `tests/routes_decisions_origin_halves.rs`;
  seed flips per section 8.1 in `routes_phase13_chat_decisions.rs`,
  `routes_phase14_create_issue.rs`, `phase12_store.rs`,
  `phase13_store.rs` (test files only, enumerated there).
- Lane S: `crates/paperclip-server/src/routes_secrets.rs` +
  `crates/paperclip-server/src/services/secrets.rs` only; NEW
  tests `tests/routes_secrets_access_events.rs` and
  `tests/routes_secrets_agent_me.rs`.
- `crates/paperclip-server/src/plugin_host.rs` and
  `routes_routines.rs`: **INT lane only**, and only the two
  pinned record call sites (section 5.2 pin 4) — no other
  edits. `routes_chat.rs` is edited by NO lane this phase
  (chat-ingress decrypt excluded, pin 4).
- `crates/paperclip-server/src/error.rs`: **no lane edits it**
  this phase. All new answers reuse existing `ApiError`
  shapes (403 forbidden, 404 not_found) and existing store
  error mapping.
- Shared/existing test files are edited ONLY where section 8.1
  lists a flip. No lane edits another lane's new test file.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs with
  `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 X1 — origin halves completion (Lane D; L-DB first; W15-2 already ruled)

**Ship gate: already satisfied.** Coordinator ruling **W15-2:
ACCEPTED as known divergence** (`phase15-review.md:34-38`): the
fail-closed positive-assignment predicate (deny unless
`assignee_agent_id == Some(origin_agent)`) is stricter than
upstream standard-trust semantics for unassigned issues, and
ships because Rust has no trust substrate. X1 applies the
**same predicate** to the four remaining arms for consistency
(result-1 PIN): comment / status / resolve_blocker target and
assign-origin. **No new ruling is needed for X1**; the
predicate's recorded divergence carries unchanged
(`routes_decisions.rs:26-34` header — opened).

Pins (result-1 evidence + PIN, carried in substance; section 1
re-opened the load-bearing bodies):

1. **Predicate (exact, all four arms, both halves):** deny iff
   `assignee_agent_id != Some(origin_agent)` — unassigned,
   user-assigned, and other-agent all deny. This is the cancel
   form (`lib.rs:10066-10068` — opened), NOT the create form
   (`lib.rs:9761-9763` — opened; `create_issue` keeps not-other
   this phase, section 6 / X16-8). **Board-origin rule
   (explicit, no exemption):** there is NO board-origin
   exemption branch anywhere in X1. No board-originated
   decision rows can exist — create/bundle require a run-bound
   agent (`routes_decisions.rs:164-173`, `:1099`, `:1115` —
   opened) and `origin_agent_id` is `TEXT NOT NULL`
   (`migrations/0024_decisions.sql:12` — opened); the decider
   is always board, the origin is always an agent. If a future
   slice ever creates board-originated decisions, the
   predicate must be re-ruled before it inherits X1's arms —
   lanes never invent the exemption (X16-2 records the
   coordinator confirm).
2. **Create-time 403 (Lane D, `create_one` snapshot loop):**
   generalize the Phase-15 cancel guard. `validate_options`
   (`routes_decisions.rs:601-700` — opened) additionally
   collects `guarded_target_ids: Vec<Uuid>` in the same loop:
   every id from `effect_target_ids` (`:374-406` — opened) of
   each `comment_on_issue` / `update_issue_status` /
   `assign_issue` / `resolve_blocker` effect (resolve includes
   its `removeBlockedByIssueIds` via the helper;
   `create_issue` ids stay unguarded at create; cancel ids
   keep their existing `cancel_target_ids` handling — the
   guarded set is collected independently, no behaviour change
   for cancel). `ParsedCreate` (`:768-780` — opened) gains
   `guarded_target_ids`. In the snapshot loop
   (`:928-1016` — opened), after the company check
   (`:939-943` — opened) and beside the cancel guard
   (`:951-956` — opened): if the target ∈ `guarded_target_ids`
   && `issue.assignee_agent_id != Some(agent_id)` → 403
   "Decision effect exceeds the origin authority boundary"
   (same string as `:954`). Bundles inherit via `create_one`
   (`:1156` — opened). Keep the Rust order (guard before the
   idempotency return at `:1019` — opened) and record the
   upstream-order divergence (upstream snapshots run inside
   `createInStore` after idempotency, `decisions.ts:214-240`
   area — opened) under X16-5.
3. **Executor origin deny (L-DB, store ops; Lane D unchanged
   arms):** add `assignee_agent_id` to the
   `decision_effect_issue` SELECT (`lib.rs:14282-14285` —
   opened). In each of the four ops, after the target
   existence finish and BEFORE the strict check (mirrors
   create `lib.rs:9761<9790` and cancel `lib.rs:10066<10080`;
   upstream intersection precedes staleness,
   `decisions.ts:476-478` before `:500-506` — opened): if the
   target's assignee `!= Some(origin_agent)`, finish
   `failed`/`deny_decision_intersection` with result
   `{reason: "deny_decision_intersection", userReason: null,
   originReason: "origin_agent_not_assignee"}` (shape
   `lib.rs:10070-10078` — opened), commit, return. Insertion
   points: comment between `lib.rs:14405-14406`; status
   between `lib.rs:14527-14528` (preempts the bad-status
   validation later in the op — upstream-consistent, deny
   precedes apply); assign between `lib.rs:14703-14704`
   (before strict and before assignee-existence); resolve
   between `lib.rs:9444-9445` (existence finish ends `:9444`
   — opened). **Resolve remove-ids:** additionally fetch each
   deduped `removeBlockedByIssueIds` id company-scoped on the
   tx connection (same `decision_effect_issue` helper); if any
   **in-company** remove-id's assignee `!= Some(origin_agent)`
   → same deny finish, nothing applied. A missing or
   cross-company remove-id is a NO-OP (leniency preserved —
   X16-3 records the coordinator decision vs upstream
   `invalid_effect_reference` at `decisions.ts:457`). Claim
   replay precedes the deny in all ops (terminal row returned
   unchanged), so replays never flip to deny. The assign
   decider half stays executor-first (`routes_decisions.rs:1723-1761`
   — opened): a both-halves failure reports `userReason` only
   — recorded divergence from upstream combined reasons
   (`decisions.ts:476-478` — opened); no Lane D change.
4. **Module-doc duty (Lane D):** update the header paragraphs
   (`routes_decisions.rs:26-42` — opened) to record: origin
   halves now ship for all six effect types (create keeps the
   not-other predicate, X16-8), the positive predicate is the
   W15-2 accepted divergence applied consistently, no
   board-origin exemption exists (pin 1), and assign
   both-fail reports userReason only (pin 3).
5. **Tests (result-1 matrix):** NEW
   `tests/routes_decisions_origin_halves.rs` (Lane D), per arm
   (comment, status, resolve_blocker, assign):
   (1) HTTP create ⇒ 403 for unassigned / other-agent /
   user-assigned target (and, for resolve, an unassigned
   in-company remove-id); 201 for positively-assigned target.
   (2) Seeded drift: direct-seed a signed decision, UPDATE the
   target's assignee to NULL/other/user, decide ⇒
   `failed`/`deny_decision_intersection` with
   `originReason: "origin_agent_not_assignee"`, payload
   untouched (no comment inserted, status unchanged, no
   assignment, relations unchanged), aggregate failed.
   Resolve with a foreign/missing remove-id still executes
   (no-op leniency). (3) Positively-assigned happy paths
   unchanged (the flipped seeds, section 8.1). (4) Assign
   combined viewer+drift ⇒ decider-first deny
   (`userReason: "deny_tasks_assign"`); operator+drift ⇒
   store origin deny. (5) Board POST create still 403
   "Agent run context required" — no board-origin exemption
   test needed (pin 1). Store-level additions in NEW
   `phase16_store.rs` (L-DB): per-op deny-before-strict order
   (drifted assignee + stale stamp ⇒ deny, not skip), claim
   replay unchanged after drift, resolve remove-id deny +
   foreign no-op.

### 5.2 X2 — secrets access-events + agent-me reduced core (Lane S; L-DB first)

Phase-13 secrets remainder (`phase11-inventory.md` section 10:
"agent-me 2, access-events 1" ABSENT-FEASIBLE; `BACKLOG.md:36`
names both for Phase 16). Disposition per result-2 PIN:
**access-events = PIN** (one migration + record calls at
existing decrypt sites + 1 route; no new substrate);
**agent-me = reduced core PIN, full parity DEFERRED** (the
decide substrate, run-redaction registry, and heartbeat
env-resolve/manifest writer do not exist in Rust — section 6;
the reduced core ships only on coordinator acceptance, X16-1).
The reduced catalog gate follows the already-shipped precedent
(`routes_secrets.rs:685-686` — opened — vs upstream decide;
loud divergence, same class).

Pins (result-2 evidence + PIN, carried in substance; section 1
re-opened the load-bearing bodies):

1. **Migration 0042 + store ops (L-DB FIRST, exact cross-lane
   signatures).** NEW `migrations/0042_secret_access_events.sql`,
   TEXT-adapted upstream shape
   (`secret_access_events.ts:9-50` — opened): `id` TEXT PK
   (store-generated `new_id()`); `company_id` TEXT NOT NULL
   REFERENCES `companies(id)` ON DELETE CASCADE; `secret_id`
   TEXT REFERENCES `company_secrets(id)` ON DELETE CASCADE;
   `user_secret_definition_id` TEXT REFERENCES
   `user_secret_definitions(id)` ON DELETE SET NULL (0039
   exists — real FK); `secret_scope` TEXT NOT NULL DEFAULT
   `'company'`; `version` INTEGER (nullable); `provider` TEXT
   NOT NULL; `responsible_user_id`, `credential_owner_user_id`,
   `credential_subject_type`, `credential_subject_id` TEXT
   nullable; `actor_type` TEXT NOT NULL; `actor_id` TEXT
   nullable; `consumer_type` TEXT NOT NULL; `consumer_id`
   TEXT NOT NULL; `config_path` TEXT nullable; `issue_id` TEXT
   REFERENCES `issues(id)` SET NULL; `heartbeat_run_id` TEXT
   REFERENCES `heartbeat_runs(id)` SET NULL; `plugin_id` TEXT
   nullable, plain (NO FK — house precedent `owner_plugin_id`
   on `SecretRow`, `lib.rs:4918` — opened); `outcome` TEXT NOT
   NULL; `error_code` TEXT nullable; `created_at` TEXT NOT
   NULL (store-stamped `fmt_time(now())`, house TEXT pattern).
   Six indexes mirroring upstream: `(company_id, created_at)`,
   `(secret_id, created_at)`, `(user_secret_definition_id,
   created_at)`, `(company_id, credential_owner_user_id,
   created_at)`, `(company_id, consumer_type, consumer_id)`,
   `(heartbeat_run_id)`. Registry entry appended after `0041`
   (`lib.rs:184-185` — opened). NO retention/pruning job
   (upstream none found — result-2 carry; secret delete
   cascades events via FK).
   `NewSecretAccessEvent` struct (db crate, field types pinned):
   `company_id: Uuid`, `secret_id: Option<Uuid>`,
   `user_secret_definition_id: Option<String>`,
   `secret_scope: String`, `version: Option<i64>`,
   `provider: String`, `responsible_user_id: Option<String>`,
   `credential_owner_user_id: Option<String>`,
   `credential_subject_type: Option<String>`,
   `credential_subject_id: Option<String>`, `actor_type: String`,
   `actor_id: Option<String>`, `consumer_type: String`,
   `consumer_id: String`, `config_path: Option<String>`,
   `issue_id: Option<Uuid>`, `heartbeat_run_id: Option<Uuid>`,
   `plugin_id: Option<String>`, `outcome: String`,
   `error_code: Option<String>`.
   - `record_secret_access_event(&self, event: &NewSecretAccessEvent) -> StoreResult<Value>`
     — single INSERT with store-stamped `created_at`; returns
     the `secret_access_event_from` projection row.
   - `list_secret_access_events(&self, company_id: Uuid, secret_id: Uuid) -> StoreResult<Vec<Value>>`
     — `WHERE company_id = ? AND secret_id = ? ORDER BY
     created_at DESC, id DESC`; no limit (upstream
     `secrets.ts:4065-4070` — opened).
   - `secret_access_event_from(row) -> StoreResult<Value>` —
     camelCase projection exactly: `id, companyId, secretId,
     userSecretDefinitionId, secretScope, version, provider,
     responsibleUserId, credentialOwnerUserId,
     credentialSubjectType, credentialSubjectId, actorType,
     actorId, consumerType, consumerId, configPath, issueId,
     heartbeatRunId, pluginId, outcome, errorCode, createdAt`
     (upstream type `types/secrets.ts:281-304` — opened).
   - `list_agent_secret_bindings(&self, company_id: Uuid, agent_id: Uuid) -> StoreResult<Vec<Value>>`
     — `target_type = 'agent' AND target_id = ?` (agent id as
     text), company-scoped in SQL, `secret_binding_from`
     projection (`lib.rs:12062-12078` — opened).
   - `list_secret_bindings_by_ids(&self, company_id: Uuid, binding_ids: &[String]) -> StoreResult<Vec<Value>>`
     — manifest half; empty slice returns `vec![]` without a
     query.
   - `get_heartbeat_run_secret_context(&self, run_id: Uuid) -> StoreResult<Option<(Uuid, Uuid, String, Option<String>)>>`
     — `(company_id, agent_id, status, context_snapshot_text)`;
     `None` when the run row is absent. (Snapshot-only reader
     `get_run_context_snapshot`, `lib.rs:12822-12831` — opened —
     stays for its existing callers; the route parses the text
     itself.)
   Sibling signature discipline: `touch_secret_resolved`
   (`lib.rs:6823` — opened) and `list_secret_bindings`
   (`lib.rs:16736` — opened) stay byte-unchanged.
2. **Access-events route (Lane S; exact upstream shape):**
   `GET /api/secrets/{id}/access-events` — bare JSON array,
   `createdAt` DESC, no wrapping/pagination (upstream
   `routes/secrets.ts:1104-1117` + service `:4065-4070` — both
   opened). Registered in `routes()` (`routes_secrets.rs:43-126`
   — opened) beside the company-secrets block. **Gate order
   (pinned):** (1) `Actor::require_board` first
   (`auth.rs:134-140` — opened: agent 403, `None` 401) — no
   existence oracle for non-board actors; (2) fetch the secret
   by id: missing or soft-deleted ⇒ 404; (3) `scope !=
   "company"` ⇒ same 404 (upstream `isCompanyScopedSecret`
   gate, opened above); (4) `actor.require_company(
   secret.company_id)` (`auth.rs:148` area — opened):
   cross-company board ⇒ identical 404. All four 404s answer
   house `{"error":"secret not found"}` via the existing
   `ApiError::not_found` shape (casing divergence from
   upstream "Secret not found" recorded here; fence helpers
   `fetch_secret_in_company` pattern, `routes_secrets.rs:307-322`
   — opened). The store list op is NOT called on any fence
   failure (structural — no call site reachable). No
   `secrets:read` decide (upstream route gate is
   `assertBoard` + accessible-resource only). Success: 200
   bare array from `list_secret_access_events`.
   **Catalog (INT):** one row `("/api/secrets/{id}/access-events",
   &["get"], …)` after the usage row (`lib.rs:915` — opened).
3. **Record funnel (Lane S, `services/secrets.rs`):** one
   helper `pub async fn record_secret_access_event(store: &paperclip_db::Store, event: paperclip_db::NewSecretAccessEvent)`
   that best-effort records and swallows store errors
   (`let _ = …`, mirroring upstream `.catch` posture and the
   existing `touch_secret_resolved` best-effort at
   `routes_secrets.rs:770`). **Never** value, ciphertext,
   fingerprint, or raw error strings in any column — fixed
   `error_code` subset only: `provider_error` (decrypt
   failure), `version_missing` (pinned version unavailable).
   `outcome` ∈ upstream set (`constants.ts:944-953` — opened);
   this slice writes `success` / `failure` only (result-2
   carry: full `secretResolutionErrorCode` list not read;
   pin uses the fixed subset above).
4. **Write points (pinned; responses never change):**
   (a) **POST resolve success** (`routes_secrets.rs:765-779` —
   opened): after decrypt, beside `touch_secret_resolved`
   (`:770`): `consumerType = "agent_api"` +
   `consumerId = agent_id` when `Actor::Agent`, else
   `system`/`system`; `actorType` agent|user, `actorId` =
   agent_id | board user id; `responsibleUserId` from
   `Actor::Agent.responsible_user_id` else NULL;
   `configPath` NULL; `credentialOwnerUserId =
   secret.owner_user_id`; `credentialSubjectType = "user"`
   iff scope=user else NULL; outcome success, `version =
   secret.version`, `provider = secret.provider`,
   `secretScope = secret.scope`,
   `userSecretDefinitionId = secret.user_secret_definition_id`.
   Decrypt failure at this site: response unchanged (500),
   failure event `provider_error` recorded (upstream failure
   call site `services/secrets.ts:1527-1540` — result-2 carry).
   Keep `touch_secret_resolved` exactly as-is — do NOT
   re-derive `lastResolvedAt` from events this slice (upstream
   derives, `:1414-1425` — result-2 carry; X16-6).
   (b) **Board reveal** (`routes_secrets.rs:505-519` — opened):
   success event `actorType=user`, consumer `system`/`system`
   (reveal is Rust-only — no upstream board value-read route;
   included because it is a value read already audited as
   `secret.revealed`; X16-4). Decrypt failure: response
   unchanged, failure/`provider_error` event.
   (c) **Plugin `secrets.resolve`** (`plugin_host.rs:791` —
   opened; **INT call site**): success ⇒ `consumerType =
   "plugin_worker"`, `consumerId = plugin_id`, `actorType =
   "plugin"`, `actorId = plugin_id`, `pluginId = plugin_id`,
   `configPath = bound_config_path`; decrypt failure after a
   binding was found ⇒ failure/`provider_error`. Binding-
   missing/ambiguous/version refusals before decrypt: NO event
   (handler throws before internal resolve upstream).
   (d) **Routine webhook verify** (`routes_routines.rs:820` —
   opened; **INT call site**): INCLUDE — success ⇒
   `consumerType = "routine"`, `consumerId = routine_id`,
   `actorType = "system"`, `configPath =
   webhookSecret:{secretId}` (upstream records via
   `consumerType=routine`, result-2 carry). Decrypt failure ⇒
   failure/`provider_error`; the 401/200 verify outcome is
   unchanged.
   (e) **Agent-me value fetch** (pin 5): success + post-binding
   decrypt failure only; pre-internal denies record NO event.
   **EXCLUDED:** chat ingress decrypt (`routes_chat.rs:1056`
   — opened; Rust-only verification read, no upstream consumer
   counterpart — X16-5); heartbeat env (no Rust decrypt exists;
   env events arrive only with the env-resolve substrate,
   never faked — section 6). Read-only-inspection paths skip
   both outcomes upstream (`:1495,1527` — result-2 carry);
   the only Rust inspection-shaped read here is metadata GET,
   which never decrypts and records nothing.
5. **Agent-me reduced core (Lane S; ships only if X16-1
   accepts).** Routes registered in `routes()` beside the
   secrets block: `GET /api/agents/me/secrets` and
   `POST /api/agents/me/secrets/{key}/value` (upstream
   `routes/secrets.ts:320-365` — opened). **Gate (pinned):**
   `Actor::Agent` with `run_id = Some(run)` ONLY (`auth.rs:106-110`
   — opened: `Some` ⟺ verified run-token — the Rust exact
   analogue of upstream `agent_jwt`, `services/secrets.ts:1863`
   — result-2 carry; API-key agents carry `None` ⇒ 403);
   Board ⇒ 403; `None` ⇒ 401. Then re-check the run row via
   `get_heartbeat_run_secret_context`: company + agent match
   AND `status = "running"` strictly (pattern
   `lib.rs:12785-12792` — opened; the extractor's permissive
   queued/running/scheduled_retry acceptance is NOT
   sufficient) else 403. **Strict mode:** apply
   `forbid_strict_agent` (`routes_secrets.rs:154-161` —
   opened), fail-closed and consistent with catalog/resolve
   (divergence: upstream has no strict mode — X16-1 records
   the coordinator choice to exempt or keep).
   **List:** direct bindings (`list_agent_secret_bindings`)
   with `config_path` `env.%` or `access.%`, UNION manifest
   bindingIds parsed from the run snapshot's
   `paperclipSecrets.manifest[].bindingId` (reader only —
   inert for Rust-created runs today, no manifest writer;
   tests seed the snapshot directly). Secrets filtered
   `scope = company` AND `status = active` AND not
   soft-deleted. One entry per secret (`access.*` binding
   preferred internally for configPath/versionSelector),
   `delivery` env|api|both derived from the binding path
   prefix(es), sorted by key. Response `{secrets: [{secretRef,
   key, name, description, delivery, projectionClass,
   latestVersion, versionSelector, resolvedVersion}]}` —
   `secretId` renamed `secretRef`, `bindingId`/`configPath`
   stripped (upstream `:338-340` — opened). Activity
   `secret.access.listed` `{count}` (house `audit` helper
   precedent); NO access event on list (upstream test-pinned
   — result-2 carry).
   **Value:** exact stored-key lookup in the list result;
   miss ⇒ 403 `{"error": "Secret access is not granted for
   this agent"}` with NO event and NO activity (upstream
   `:342-365` pin — opened in part). Hit ⇒ re-validate the
   binding row (`list_secret_bindings_by_ids`: id + company +
   secret + configPath; direct OR manifest-listed — manifest
   check waived when the snapshot carries no manifest);
   pinned-version rule: latest (`versionSelector` null) or
   `== secret.version` proceeds (Rust latest-only deviation,
   plugin precedent `plugin_host.rs:780-790` — opened), else
   failure event `version_missing` + 403. Decrypt success ⇒
   success event (`consumerType=agent_api`, `configPath =
   binding path`, `heartbeatRunId = run`, `issueId` from run
   snapshot `issueId`/`paperclipIssue.id` if parseable else
   NULL, `responsibleUserId` = actor responsible) + activity
   `secret.value.read` `{configPath, outcome, version}` +
   `{key, value, version}` with `Cache-Control: no-store`
   (handler sets the header on the response — the house
   `json_response` helper at `routes_secrets.rs:132-134` —
   opened — gains no global change; Lane S builds this one
   response explicitly). Decrypt failure ⇒ failure event
   `provider_error` + failure activity + 500 (response shape
   unchanged from house decrypt-failure answers). User-scope
   secrets are NEVER listed or fetchable here (company filter
   — upstream parity; Rust has no agent-runtime user-secret
   resolve to wire).
   **Catalog (INT):** two rows after the access-events row
   (pin 2 site): `("/api/agents/me/secrets", &["get"], …)` and
   `("/api/agents/me/secrets/{key}/value", &["post"], …)`.
6. **Tests (result-2 matrix; oneshot + test-created
   temp/in-memory SQLite only; harness precedent
   `tests/secrets_routes.rs` oneshot — result-2 carry):**
   Store (`phase16_store.rs`, L-DB): 0042 applies fresh;
   record+list roundtrip DESC order; cross-company isolation
   (SQL company filter); secret delete cascades events.
   Access-events route (NEW `routes_secrets_access_events.rs`,
   Lane S): board sees the resolve-recorded success event (all
   projection fields; plaintext substring absent from body);
   agent 403; `None` 401; missing id 404 shape; cross-company
   board 404 identical; user-scope secret id 404; deleted
   secret 404. Event-on-resolve: POST resolve success ⇒
   exactly 1 success event + `lastResolvedAt` still touched;
   reveal ⇒ success event; corrupt-ciphertext decrypt ⇒
   failure/`provider_error`, response unchanged, no value in
   the row. INT-site cases (in the same new file, INT-owned
   assertions): plugin `secrets.resolve` ⇒ `plugin_worker`
   event, binding-missing ⇒ no event; routine webhook verify
   still 401/200 correctly + routine event on success.
   Agent-me (NEW `routes_secrets_agent_me.rs`, Lane S; only if
   X16-1 ships it): run-token fixture (running run) list =
   only direct-bound company secrets sorted by key, no
   `bindingId`/`configPath`, no values; list ⇒ activity
   `secret.access.listed` + zero access events; value fetch
   (env-bound) ⇒ `{key, value, version}` + no-store +
   `agent_api` success event + `secret.value.read` activity;
   unbound key 403 + no event/activity; another agent's
   binding not listed/fetchable; API-key agent 403 both
   routes; board 403 both; queued run 403; cross-company run
   lists only own-company bindings; user-scope bound secret
   excluded from list and 403 on fetch; disabled secret
   excluded; strict-mode agent 403 (pin 5 decision).

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane that
cannot honour the envelope reports BLOCKED, never invents a
success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions interaction-policy asserts (upstream `decisions.ts:480-499`) | CORE-lite origin predicate only (X1 pins 1–3); no assert rows, no fake pass | interaction-policy substrate (W15-2 carry) |
| Decisions create-time `issue:read` visibility + per-effect action decide (upstream `decisions.ts:184-189`) | positive-assignment 403 stands in place (X1 pin 2); no decide substrate faked | authz substrate (W15-2 carry) |
| Decisions assign both-halves combined deny reasons (upstream `decisions.ts:476-478`) | executor-first `userReason`-only deny stands (X1 pin 3) | combined-deny alignment in executor (X16-9) |
| Decisions `create_issue` origin predicate alignment not-other → positive (`lib.rs:9761-9763`) | NOT in X1 scope; not-other predicate stands byte-unchanged | consistency follow-up slice (X16-8; would flip phase14 seeds) |
| Decisions scoped-grant evaluation + `skills.remove` policy evaluate (D13-8 substrate remainder, W15-3) | board-only standings unchanged; no policy row faked | owner policy-substrate decision (unchanged) |
| Skills lease-window protected parity (W15-4) | bounded fail-closed approximation stands (Phase 15 ship); lease parity **deferred** — needs lease substrate/migration | run-pin/lease substrate slice (W15-4 carry) |
| Skills DELETE tx-serialization window (W15-1) | deferred-tx residual stands; guard verdicts in-tx, loud 422, never fake success | tx-serialization substrate (W15-1 carry) |
| Secrets full agent-me parity — `secrets:read` decide incl. low-trust preset + `keyScope` task_bridge/skill_test deny (upstream `services/secrets.ts:1724-1739,:1878-1891`) | **DEFERRED**: reduced core (X2 pin 5) lets a low-trust run-bound agent with a direct binding pass — loud divergence, same class as catalog; no decide faked | access/decide substrate (X16-1) |
| Secrets run-secret redaction registry (upstream `services/secrets.ts:1813`) | **DEFERRED**: reduced core returns the value unregistered (same posture as existing resolve route) | redaction-registry substrate (X16-1) |
| Secrets heartbeat env `secret_ref` resolution + manifest writer (upstream `run-preparation.ts:487-575`) | **DEFERRED**: manifest reader inert for Rust-created runs; NO env events faked (no decrypt exists) | env-resolve substrate (X16-1) |
| Secrets proposals (3) + declarations mediation | absent/deferred loud unchanged (404 fallthrough as today) | mediation substrate |
| Secrets access-event retention/pruning | none shipped (upstream none found); deletion cascades via FK | retention design if ever needed |
| Postgres live proof `0006`–`0042` | deferred loud (range extends by 0042) | owned instance only |

Not in this phase and not re-decided here: chat management
remainder, access Tier C/OAuth-AS, issues deferred families,
plugin registry, skills rename/import, import/export waves —
all stay as registered in `BACKLOG.md:36` and
`phase15-review.md:52-56`.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers below
VERBATIM to `docs/plans/2026-12-09-phase11-inventory.md` at
close-out (this lane edits ONLY this contract file; the append
must be mechanical). The inventory currently ends at section
12, the Phase-15 addendum (verified by tail read this contract).
This block becomes section 13. Reclassification applies per
landed slice on verification, never on merge alone. If X16-1
defers the agent-me reduced core, the coordinator amends the
second row's classification before appending — lanes never
edit this block.

<!-- BEGIN Phase 16 addendum (verbatim) -->
### 13. Phase 16 addendum (2026-12-09-phase16-contract)

| Slice id | Routes | Phase-16 classification |
|---|---|---|
| decisions effects — origin halves completion (X1) | 0 new (existing create/decide/execute path) | PRESENT DIVERGENT-BOUNDED (W15-2 positive-assignment predicate at create 403 + in-tx deny over comment/status/resolve_blocker/assign-origin, resolve remove-ids included with foreign no-op leniency, no board-origin exemption; assign both-fail reports userReason only; create_issue origin half remains not-other predicate); scoped-grant evaluation + interaction asserts deferred loud unchanged |
| secrets-widening (remainder) — access-events + agent-me (X2) | 3 new (GET /api/secrets/{id}/access-events; GET /api/agents/me/secrets; POST /api/agents/me/secrets/{key}/value) | PRESENT DIVERGENT-BOUNDED (0042 secret_access_events, best-effort record funnel at resolve/reveal/plugin/routine/agent-me decrypt sites, chat-ingress excluded, touch column kept; agent-me reduced core: run-token + running-run recheck + direct/manifest bindings, no secrets:read decide, no redaction registry, env-resolve/manifest writer deferred loud); proposals + declarations mediation ABSENT-FEASIBLE deferred loud unchanged |

<!-- END Phase 16 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 16)

Coordinator runs gates at close-out; lanes keep tests green and
do NOT commit. Every lane runs with `CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1006 tests enumerated, 0
   failed** (`phase15-review.md:4`; `--list` count reported
   alongside). Final = 1006 + new tests − flipped assertions
   (flips change expectations, never delete coverage). Zero
   failures.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies fmt
   at close-out if needed).
4. Smokes IF PRESENT (coordinator runs; lanes must not break
   APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py` if present
   at close-out. Smoke edits are coordinator-owned, never
   lane-owned.
5. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound).
6. Migrations: fresh in-memory migrate applies `0001`–`0042`
   in order on SQLite; exactly one new file
   (`0042_secret_access_events.sql`); `store.rs:964` pin
   advanced per section 8.1; no existing DB touched; no
   `DATABASE_URL` used anywhere.
7. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions);
   `cargo audit` no new vulnerabilities.
8. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only;
   `routes_decisions.rs` Lane D only; `routes_secrets.rs` +
   `services/secrets.rs` Lane S only; `plugin_host.rs` +
   `routes_routines.rs` INT only (two pinned call sites);
   server `lib.rs`/`main.rs` INT only; `error.rs` untouched;
   `routes_chat.rs` untouched; adapters files untouched;
   upstream tree untouched; each lane's diff confined to its
   section-4 files (plus its NEW test files and section 8.1
   flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

**Rule for all X1 flips:** seed reassignments to
origin-assigned (`Some(origin)`) keep every assertion
behavior-identical — the same executed/skipped/failed outcome,
the same result payloads — because the flipped seeds now
satisfy the predicate the ops already enforced for
create/cancel. The ONLY assertion-value changes in X1 are the
four sites enumerated below (three inline `:4161/:4193/:4226`
plus the one phase14 site). Any other
assertion change fails the gate even if intended — amend this
contract first.

- **X1 store seeds (L-DB flip list; `phase12_store.rs` /
  `phase13_store.rs` are L-DB-owned test files this phase):**
  (a) `phase12_store.rs:1548` (`decision_assign_effect_execute_skip_fail_and_replay`
  target, `None`) → `Some(agent.id)`; PLUS re-sequencing:
  the sequenced executes that reuse the same target after
  idx0 assigns it away (idx1/idx2/idx3 calls in the same fn —
  opened at `:1631`/`:1651`/`:1673` area) must each run
  against an origin-assigned target (reset the assignee to
  `agent.id` before each, or use a fresh target per execute) —
  expectations unchanged. (b) `phase13_store.rs:2009-2011`
  (resolve target / blocker_one / blocker_two, `None`) →
  `Some(agent.id)`; foreign `:2012` stays `None`. No other
  `phase12_store.rs`/`phase13_store.rs` lines change.
- **X1 route seeds (`routes_phase13_chat_decisions.rs`, Lane D):**
  `make_issue` honors its agent param (`:143` area — opened),
  so flips are argument changes only: `:889-893` (target,
  b1, b2, b3, unrelated) `None` → `Some(seed.agent_a)`;
  `:939` (b4 — late blocker; claim-replay never re-executes,
  flip keeps the fixture uniform) → `Some(seed.agent_a)`;
  `:982-983` (strict target/blocker) → `Some(seed.agent_a)`;
  `:1013-1014` (gone target/blocker) → `Some(seed.agent_a)`;
  `:1051-1052` (cross target/b1) → `Some(seed.agent_a)` —
  b2 `:1053` is NOT a remove-id in that test (remove =
  `[b1, foreign]` — opened) and stays `None`; foreign `:1054`
  stays `None`; `:1190-1191` (guarded target/blocker) →
  `Some(seed.agent_a)`. Origin seed `:83` already
  `Some(agent.id)` — unchanged. Assertions byte-identical;
  in particular the cross-company remove-id no-op test
  (`:1049-1081` area — opened) still executes.
- **X1 HTTP assign seeds (`routes_phase14_create_issue.rs`,
  Lane D):** `make_issue` today IGNORES its agent param
  (`:165-172` — opened: `_agent`, always `None` via
  `make_issue_full` `:155-156` — opened). Fix: honor the
  param (defined behaviour for every caller in the file;
  callers passing `None` unchanged). `decider_tasks_assign_guard_create_and_assign`
  target (`:1006` area — opened, created with `None`) →
  `Some(seed.agent_a)`, and its post-decide assertion
  `assignee_agent_id == None` → `Some(seed.agent_a)` — the
  ONE assertion-value change in this file (the guard target
  stays origin-assigned because the decider deny never
  applies the assignment). Reason: under X1 pin 2 the HTTP
  create of that assign effect 403s on an unassigned target,
  and under pin 3 the operator-decide half would origin-deny.
  No other line in the file changes; the `create_issue` arm
  seeds in the same file stay `None` (create keeps not-other,
  X16-8).
- **X1 inline seeds (`routes_decisions.rs` unit tests, Lane D):**
  `:3889` (unassigned happy-path fixture), `:4094` (Assign
  user), `:4136` (Assign strict), `:4164` (Assign ghost),
  `:4197` (Assign cross) — `None` → `Some(seed.agent_a)`.
  Assertion-value changes (exactly three): `:4161`, `:4193`,
  `:4226` (`assignee_agent_id == None` after strict-skip /
  ghost / cross decides) → `Some(seed.agent_a)` — the target
  was never mutated, so it keeps its origin assignment. The
  `:4125` assertion (after user-assign executes, agent
  assignee cleared by the assign op itself) stays `None` —
  pin 3's deny never fires there because the target IS
  origin-assigned at decide. Direct-inserted `seed_decision`
  (`:2792` — opened) bypasses the HTTP create guard by
  construction; no change. Deleted-target and cross-company
  `issue_b` fixtures stay `None` (existence precedes origin).
  No flips: phase11 store seeds (already `Some(agent)`,
  e.g. `phase11_store.rs:148` — opened), phase14/15
  create/cancel store+route suites, cancel-tree route file.
- **X2 migration flip (L-DB):** `store.rs:964`
  `fresh_migrate_applies_0001_through_0041` → through-0042:
  count 41 → 42, latest `0041_cli_auth_challenges` →
  `0042_secret_access_events`; fn name updated to match;
  ledger comment extended one line. This is the ONLY
  `store.rs` change.
- **X2 route/test flips:** NONE to existing assertions. Both
  new surfaces are currently 404 fallthrough with no test
  pinning that absence (grep-verified section 1); coverage
  lands in the NEW files (program pin 6). If impl-time search
  finds an existing assertion pinning 404 on either new path,
  the lane stops and reports BLOCKED for a contract amendment
  — it never flips unlisted.
- Everything else stays green byte-identical. NEW tests
  required per slice: X1 (`routes_decisions_origin_halves.rs`
  + `phase16_store.rs` deny-order cases), X2
  (`routes_secrets_access_events.rs`,
  `routes_secrets_agent_me.rs` if X16-1 ships it +
  `phase16_store.rs` access-events cases).

## 9. Open decisions (loud; lanes never resolve)

- X16-1 — Agent-me reduced core acceptance (result-2 PIN):
  ship the reduced core (X2 pin 5) with three loud divergences
  — no `secrets:read` decide substrate (low-trust `keyScope`
  denies absent), no run-redaction registry, no heartbeat
  env-resolve/manifest writer (manifest reader inert) — plus
  the strict-mode application choice (pin 5), or DEFER
  agent-me whole (both routes stay loud 404 fallthrough) until
  the decide/redaction/env substrates exist. Coordinator
  records the choice before Lane S starts X2 pin 5; Lane S
  never resolves it. If deferred, section 7's second row is
  amended before append and section 3's 0042 + pin 4(a)–(d)
  still ship (access-events does not depend on agent-me).
- X16-2 — Board-origin exemption confirm (X1 pin 1): X1 pins
  NO exemption — the positive predicate applies uniformly
  because board-originated rows cannot exist today
  (`routes_decisions.rs:164-173`; `0024_decisions.sql:12`).
  Coordinator confirms the uniform predicate (recommended, per
  the W15-2 consistency ruling), or records an exemption rule
  for a future board-originated path before Lane D starts.
- X16-3 — Resolve remove-id leniency (result-1 unresolved):
  X1 pins preserving Rust's no-op for missing/cross-company
  remove-ids (relation arithmetic, `lib.rs:9470-9543` area —
  opened; test `routes_phase13_chat_decisions.rs:1049-1081` —
  opened) vs upstream `invalid_effect_reference`
  (`decisions.ts:457` — opened). Coordinator records the
  choice; the in-company remove-id deny ships either way.
- X16-4 — Board-reveal access events (X2 pin 4b): reveal is a
  Rust-only route with no upstream counterpart; the pin
  INCLUDEs a success/failure event (it is a
  value read already audited `secret.revealed`). Coordinator
  confirms or excludes; Lane S never decides.
- X16-5 — Chat-ingress exclusion + routine inclusion + Rust
  create-guard order (X2 pin 4 / X1 pin 2): pinned as stated
  (chat decrypt records nothing; routine verify records;
  create-time guard stays before idempotency, diverging from
  upstream order). Coordinator records acceptance or amends.
- X16-6 — `lastResolvedAt` source (X2 pin 4a): pinned KEEP the
  `touch_secret_resolved` column (`lib.rs:6823` — opened) and
  do not re-derive from events (upstream derives,
  `services/secrets.ts:1414-1425` — result-2 carry). Amending
  re-derivation is a separate funded change.
- X16-7 — Plugin/routine call-site ownership (X2 pin 4c/d):
  pinned INT-lane insertions in `plugin_host.rs:791` and
  `routes_routines.rs:820` (Lane S owns only
  `routes_secrets.rs` + `services/secrets.rs`). If the
  coordinator prefers Lane S ownership of those two files,
  section 4 is amended before lanes start.
- X16-8 — `create_issue` predicate alignment (result-1
  unresolved): the create executor keeps the not-other form
  (`lib.rs:9761-9763` — opened) while X1's four arms take the
  positive form. Aligning create to positive is a recommended
  consistency follow-up in a later phase (it would flip
  phase14 create/cancel seeds as result-1 enumerated) — NOT
  X1 scope.
- X16-9 — Assign combined-deny reporting (X1 pin 3): pinned
  executor-first, `userReason`-only on both-fail (diverges
  from upstream `decisions.ts:476-478`). Alignment (evaluate
  both halves, report both reasons) is a later executor
  change, never a Lane D invention this phase.

Coordinator rulings already recorded and NOT reopened here:
W15-2 ACCEPTED — fail-closed positive-assignment predicate
stricter than upstream standard trust (`phase15-review.md:34-38`);
X1 applies the same predicate for consistency. W15-4 lease
parity DEFERRED (`phase15-review.md:47-48`) — carried in
section 6, not re-decided. D13-8 remainder is X1's scope for
the origin halves (W15-3, `phase15-review.md:44-46`); the
policy-substrate remainder (scoped grants, `skills.remove`
evaluate) stays deferred loud and is NOT widened here.

## 10. Research-lane gaps carried (not hidden)

Both verify results were read in full (every handoff part)
and are cited per slice above. Items the verify lanes left
open — NOT hidden, NOT waived — are binding impl-time checks
for the implementing lane:

- X1 (result-1 unresolved): upstream `authz.decide` exact
  allow set for an UNASSIGNED issue (agent grants/trust/
  mention paths) was not fully traced by the verify lane; the
  X1 pin rests on the Phase-15 precedent that stricter
  positive-assignment is the recorded Rust divergence
  (`routes_decisions.rs:26-34` — opened). No impl-time tracing
  duty — the divergence is accepted loud, not papered over.
  The resolve remove-id leniency choice is X16-3.
- X2 (result-2 unresolved): upstream `secretResolutionErrorCode`
  full code list was not read (only call sites
  `services/secrets.ts:1526,1835` — result-2 carry); pin 3's
  fixed subset (`provider_error` / `version_missing`) stands
  regardless. The no-pruning claim rests on a grep of upstream
  server services (result-2 carry), not a whole-repo proof —
  if impl finds a retention job upstream, L-DB reports it and
  the coordinator amends pin 1; lanes never invent pruning.
  Upstream consumer-attribution contexts beyond the opened
  bodies (heartbeat env contexts `run-preparation.ts:487-575`,
  plugin handler `:241-258` — result-2 carry) are NOT pinned
  this phase beyond pins 4(c)/4(d); env-consumer events stay
  deferred with the env substrate.
- Correction carried from result-2 notes and re-verified
  here: the run-secret-context store op is NEW
  (`get_heartbeat_run_secret_context`, pin 1) even though
  `get_run_context_snapshot` exists (`lib.rs:12822-12831` —
  opened) — the existing reader returns snapshot text only,
  without the company/agent/status recheck the agent-me gate
  needs (`lib.rs:12785-12792` pattern — opened). Lane S must
  not widen the existing reader's signature.
- Impl-time duty (both slices): line numbers in this contract
  were re-opened at `checkpoint/0.1.17` (`896a71e`). L-DB
  lands first and shifts `lib.rs` lines below its insertion
  points; Lane D/Lane S re-derive exact lines at build time
  from the symbols named here — the pins rest on the bodies,
  not on stale numbers.

No slice above claims evidence it does not cite. Amendments to
this contract (0042 ledger changes, X16 resolutions, flips)
are coordinator-owned and recorded loud before the affected
lane starts.
