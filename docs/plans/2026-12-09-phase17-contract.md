# Phase 17 contract — create_issue origin alignment, secrets proposals

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.18` (`8a5743c`, VERSION 0.1.18, 1031 tests per
`docs/reviews/2026-12-09-phase16-review.md:4-6` and
`BACKLOG.md:36`).

Sources for every pin below: Phase-16 review coordinator rulings
(`docs/reviews/2026-12-09-phase16-review.md` — X16-8
create_issue not-other exception CARRIED loud for Phase 16, now
the Y1 scope; X16-9 assign both-fail `userReason`-only CARRIED
loud, unchanged here; residuals W15-1/W15-4/W15-5 carried loud),
`BACKLOG.md:37` (Phase 17+ line naming create_issue origin
alignment (X16-8) and secrets proposals (6)),
the Phase-16 contract (`docs/plans/2026-12-09-phase16-contract.md`
section 6 X16-8 row, section 9 X16-8/X16-9), and the two
Phase-17 verify lanes (prior results 1 and 2, read in full for
this contract, every handoff part: result 1 = Y1 verify + PIN
(create_issue positive-predicate alignment at executor and at
create, exhaustive seed-flip list, board-flow verdict); result 2
= Y2 verify + PIN (six proposal routes, migration 0043, store
ops, approval cascade, reduced-core divergences and deferred
remainder)). This contract re-opened every load-bearing citation
below against the current trees (section 1); items carried from
the verify lanes without re-opening are attributed to them in
place and stay impl-time re-verification duties where noted
(section 10).

Carried rulings, not reopened: **W15-2** — the fail-closed
positive-assignment predicate (`assignee_agent_id ==
Some(origin_agent)`) is the house form, accepted as a known
divergence stricter than upstream trust semantics
(`phase16-review.md` X1 verdict; `routes_decisions.rs:42-54` —
opened). Y1 brings `create_issue` onto that same predicate
(the X16-8 alignment; no new predicate, no new ruling needed).
**X16-9** (assign both-fail reports `userReason` only) and
**W15-1 / W15-4 / W15-5** remain carried loud (section 6).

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

- Committed HEAD is `8a5743c` (`checkpoint/0.1.18`); VERSION is
  `0.1.18` (workspace root `VERSION` file — opened). Committed
  migrations end at `0042_secret_access_events.sql` (verified by
  listing `crates/paperclip-db/migrations/`; registry tail at
  `crates/paperclip-db/src/lib.rs:188-190` — opened). Next free
  number is **0043 — allocated to Y2** (section 3). The
  fresh-migrate pins live at
  `crates/paperclip-db/tests/store.rs:964`
  (`fresh_migrate_applies_0001_through_0042`, count 42 / latest
  `0042_secret_access_events` at `:977-985` — opened) and its
  twin `crates/paperclip-db/tests/phase13_store.rs:271`
  (`fresh_migrate_applies_0001_through_0042_in_order`, len 42,
  `versions[41]` at `:290` — opened); Y2 advances both
  (section 8.1).
- Y1 substrate re-verified. Executor: `execute_decision_create_effect`
  (`crates/paperclip-db/src/lib.rs:9707` — opened) collects
  `issue_assignees` = deduped {target, effective_parent
  (`parent_issue_id.unwrap_or(target)`, `lib.rs:9799` — opened),
  every blocker} company-scoped (`lib.rs:9804-9835` — opened;
  target seeded `:9804-9805`), existence-only checks for
  project/goal/agent-assignee (`lib.rs:9836-9865` — opened;
  agent assignee is NOT in `issue_assignees`), then the
  **not-other** origin deny (`lib.rs:9872-9874` — opened:
  `matches!(assignee, Some(other) if *other != origin_agent)`),
  deny finish `failed`/`deny_decision_intersection` /
  `origin_agent_not_assignee` (`lib.rs:9876-9900` — opened),
  BEFORE strict stamps (`lib.rs:9901` — opened). Doc states the
  not-other CORE-lite form (`lib.rs:9684-9692` — opened). The
  other five effects already carry the positive form:
  resolve (`lib.rs:9513`, remove-ids `:9523` — opened),
  cancel (`lib.rs:10177-10179` — opened), comment
  (`lib.rs:14575` — opened), status (`lib.rs:14746` — opened),
  assign (`lib.rs:14971` — opened), all
  `*assignee != Some(origin_agent)` deny unassigned/user/other.
  Create path (server): `agent_context` requires run-bound
  agent (`routes_decisions.rs:178-187` — opened; else 403
  "Agent run context required"); single create `:1174` and
  bundle `:1190` both require it, funnelling into `create_one`
  (`:952` — opened). `effect_target_ids`
  (`routes_decisions.rs:389-420` — opened) mirrors upstream
  (target + create draft parent/blockedBy `:400-409` + resolve
  remove-ids). `validate_options` guarded set
  (`routes_decisions.rs:711-722` — opened) collects
  comment/status/assign/resolve ids only; `create_issue`
  explicitly excluded (comment `:703-710`, `:1019-1021`
  "stay unguarded at create (not-other predicate, X16-8)";
  module doc `:50-51` — opened). Snapshot loop: existence/
  company 422 (`:988-997` — opened), cancel positive 403
  (`:1005-1010` — opened), guarded positive 403
  (`:1025-1031` — opened), else snapshot (`:1032-1037` —
  opened). Executor arm: strict referenced =
  target+parent+blockers deduped (`routes_decisions.rs:1942-1952`
  area — opened); decider `tasks:assign` only if draft
  assignee-bearing (`:1990-1993` — opened), else calls the
  store op (`:1997` — opened); the origin half is the store
  op's. No board-created decision flow can exist (agent gate
  above; board POST 403 pinned at
  `routes_phase16_origin.rs:515-531` — opened).
- Y2 substrate re-verified. Rust has ZERO proposals surface
  (grep `secret-proposal|secret_proposal|company_secret_proposals`
  over `crates/**/*.rs` = 0 hits — this contract); `routes()`
  in `crates/paperclip-server/src/routes_secrets.rs:49-142`
  (opened) registers no proposal route — all six upstream
  paths currently fall through to loud 404. Upstream routes
  (6, no GET-single): `POST /api/agents/me/secret-proposals`
  (`server/src/routes/secrets.ts:196` — opened), `GET` same
  (`:221` — opened), `DELETE .../:id` withdraw (`:236` —
  opened), `GET /api/companies/:companyId/secret-proposals`
  (`:242` — opened), `POST .../:id/approve` (`:261` — opened),
  `POST .../:id/reject` (`:290` — opened; reason-empty 422
  BEFORE 404 at `:294-297` — opened). Agent gate
  `proposalAgentContext` (`secrets.ts:146-160` — opened:
  `agent_jwt`, excludes `task_bridge`/`skill_test`,
  `access.decide secrets:propose`); pagination
  `proposalListPage` (`:43-58`) + headers (`:60-68`, result-2
  carry). Approve/reject gate `assertCanResolveProposal`
  (`secret-proposal-authorization.ts:18-40` — opened:
  secret-kind = definition-admin, binding-kind =
  `agent_config:update` + `requiresChangeGrant`);
  `boardProposalView` (`secrets.ts:181-194` — opened).
  Service (`server/src/services/secret-proposals.ts` —
  opened): constants `:25-30` (`CONFIG_PATH_RE`,
  `SECRET_NAME_RE`, quota 20 pending / 20-per-min, 64 KiB,
  14 d expiry); `createSecret` `:320-364` (opened);
  `createBinding` `:366-495` (opened: exactly-one-ref,
  `self_and_reports`, `sourceConfigPath`, user-scope guard,
  dep pending); `applySecretApproval` `:588-634`,
  `applyBindingApproval` `:685-743`, approve cascade
  `:745-810`, `markApproved` scrub `:636-677` (all opened in
  part); `transition` `:812-892`, `sweepExpired` `:894-932`
  (result-2 carry); `enrich` `:497-534`, `listForAgent`
  `:536-550`, `listForBoard` `:553-569` (opened in part).
  Schema (`packages/db/src/schema/company_secret_proposals.ts:13-73`
  — opened: columns, kind/status/projection/shape checks,
  5 indexes). Rust substrate stands: bindings
  (`migrations/0026_company_secret_bindings.sql:7-22` —
  opened; UNIQUE company/target_type/target_id/config_path);
  `list_agent_secret_bindings` (`lib.rs:17161` — opened),
  `list_secret_bindings_by_ids` (`lib.rs:17185` — opened),
  `secret_binding_from` (`lib.rs:12173` — opened per result-2;
  not re-opened here, impl-time duty section 10),
  `get_heartbeat_run_secret_context` (`lib.rs:17226` —
  opened); `create_secret_wide` local-only refusal
  (`lib.rs:6905-6912` — opened); `NewSecret`/`SecretRow`
  (`lib.rs:4908-4959` — opened; store never sees plaintext,
  `lib.rs:4939-4940` doc — opened); provider encrypt/decrypt
  (`services/secrets.rs:59-65` trait — opened; via
  `global_provider` at `routes_secrets.rs:44,180` — opened);
  `sha256_hex` (`auth.rs:43` — result-2 carry);
  `normalizeSecretKey` upstream (`services/secrets.ts:785-792`
  — opened; no Rust helper exists). Agent-me gate precedent:
  `agent_me_actor`/`agent_me_context`
  (`routes_secrets.rs:964-1018` — opened: run-token only,
  running recheck, strict forbid at `:999`); direct bindings
  `target_type='agent'`, `env.%`/`access.%`, company/active
  only (`routes_secrets.rs:1074-1079` doc + body — opened in
  part). Gates available: `require_company_board`
  (`routes_secrets.rs:163-166` — opened),
  `require_definition_admin` (`routes_secrets.rs:2461-2505`
  — opened: local-implicit / instance-admin / active
  owner-admin membership); `ApiError` mapping
  (`error.rs:61-71` — opened: validation = 422 `:67`,
  conflict = 409 `:64`, not_found = 404 `:63`; no 400
  variant). Columns Y2 needs exist: `issues.execution_run_id`/
  `checkout_run_id` (`0001_phase1.sql:175-176` — opened),
  `agents.reports_to` (`agent_from`, `lib.rs:790` — opened),
  `agents.adapter_config` (`lib.rs:794` — opened; Rust Agent
  carries no icon/appearance), `issue_thread_interactions`
  (`0011_issue_thread_interactions.sql:7-29` — opened). NO
  `user_secret_declarations` table in Rust (grep migrations +
  `lib.rs` = 0 — result-2 carry; Y2 does not create it,
  section 6 / Y17-5).
- Upstream Y1 bodies re-opened. `decisionEffectTargetIssueIds`
  = {target} + create draft.parentId + blockedBy
  (`packages/shared/src/types/decision.ts:70-80` — opened);
  `targetIds` union over all effects/options
  (`server/src/services/decisions.ts:33-37` — opened);
  `targetActions` maps EVERY referenced id to `issue:comment`
  only for comment else `issue:mutate` (`decisions.ts:39-50`
  — opened — so create target/parent/blockers are mutate,
  never a read-only ref); `snapshots()` existence-in-company
  422, `issue:read` 403, then requiredAction 403 "Decision
  effect exceeds the origin authority boundary"
  (`decisions.ts:178-206` — opened). Decide-time:
  `directReferencedIds` = target-ids fn, + cancel
  descendants, missing = `failed invalid_effect_reference`;
  origin action comment|mutate over ALL referenced; draft
  assignee/project/parent only enter decider `tasks:assign`
  scope, NOT the origin set; create defaults parent=target,
  project=target.project (`decisions.ts:447-478,550-556` —
  opened in part). Rust positive predicate remains the
  accepted stricter W15-2 divergence (upstream mutate allows
  no-agent-assignee cases Rust denies — result-1 carry via
  `authorization.ts:2736-2749`; Y1 does not re-decide it).

## 2. Slice map (smaller chunk: two slices, DB lane first)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| Y1 | Lane D (`routes_decisions.rs`) + L-DB | `create_issue` origin alignment: not-other → W15-2 positive predicate at executor (in-tx deny over {target, effective parent, blockers}) and at create (403 over the same set) | decisions effects (X16-8) | GO — X16-8 alignment onto the already-ruled W15-2 house form; no new ruling (section 5.1) |
| Y2 | Lane S (`routes_secrets.rs`) + L-DB + INT catalog | Secrets proposals reduced core: migration 0043 `company_secret_proposals` + 6 routes (agent create/list/withdraw, board list/approve/reject) + approval effects (secret create, binding insert + adapterConfig ref) + lazy expiry sweep | secrets-widening (remainder — proposals) | GO as reduced core per result-2 PIN; remainder deferred loud (sections 5.2, 6); declarations mediation NOT in Y2 (Y17-5) |

Execution order is binding: **L-DB implements FIRST, alone**
— Y1's one-line predicate flip in
`execute_decision_create_effect` (no signature change) AND
Y2's migration 0043 + store ops (section 4) — and only then do
Lane D and Lane S start, each against landed signatures. INT
merges last (Y2 catalog rows only, section 4). A server lane
whose store ops have not landed reports BLOCKED-BY-LDB, never
invents a local stub store. Lane D and Lane S touch disjoint
server files and may run in parallel after L-DB lands.

## 3. Migration ledger (pinned once; lanes never renumber)

**0043 is allocated to Y2 only.** Y1 ships no migration.
Fresh-migrate must apply exactly `0001`–`0043` after Y2;
both fresh pins advance 42 → 43 (section 8.1 enumerated flips).

| Slice | Migration | Why |
|---|---|---|
| Y1 | none | The predicate reads the existing `issues.assignee_agent_id` inside the existing executor op; the create-time 403 reads the already-fetched snapshot rows (`routes_decisions.rs:982-1037`). No schema gap (result-1 carry, re-verified section 1). If impl-time verify proves a gap, Lane D/L-DB stop and report BLOCKED; the coordinator amends this ledger first — never mid-lane. |
| Y2 | **0043 `0043_company_secret_proposals.sql`** (NEW file, L-DB) | New table mirroring upstream `company_secret_proposals` (`packages/db/src/schema/company_secret_proposals.ts:13-73` — opened), TEXT-adapted to house style (section 5.2 pin 3). Registered in `MIGRATIONS` after `0042` (`lib.rs:188-190` site). |

Lanes never renumber, never shadow a number, never edit a
shipped migration. Postgres live proof extends to
`0006`–`0043` and stays DEFERRED loud (section 6).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only, sole
  owner** (Y1: predicate line `lib.rs:9872-9874` + doc
  `lib.rs:9684-9692` only — no signature change; Y2:
  migration 0043 registry entry + `SecretProposalRow`/
  `NewSecretProposal` + the nine store ops in section 5.2
  pin 3; NEW `crates/paperclip-db/tests/phase17_store.rs`).
  No server lane edits it. L-DB runs FIRST and alone
  (section 2). Y1 flips in `phase14_store.rs` are L-DB-owned
  test-file edits this phase (section 8.1).
- Lane D: `crates/paperclip-server/src/routes_decisions.rs`
  only; test edits in `routes_phase14_create_issue.rs` and
  `routes_phase16_origin.rs` per section 8.1 (plus the new
  cases pinned in section 5.1 pin 5, added to those same two
  files). No new test file for Y1 (avoids colliding with
  Y2's `phase17_store.rs`).
- Lane S: `crates/paperclip-server/src/routes_secrets.rs`
  only; NEW tests
  `crates/paperclip-server/tests/routes_secrets_phase17.rs`.
  `services/secrets.rs` is edited by NO lane this phase:
  encrypt/decrypt already reach Lane S via `global_provider`
  (`routes_secrets.rs:44,180` — opened) and
  `normalizeSecretKey` is implemented in `routes_secrets.rs`
  (section 5.2 pin 2).
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only**. INT's expected edits: six catalog rows (Y2 routes,
  section 5.2 pin 1 site — after the agent-me value row at
  `lib.rs:934-938` — opened). Nothing else.
- `crates/paperclip-server/src/error.rs`: **no lane edits
  it** this phase. Y2's one 400 answer (exactly-one-ref) is
  an inline response built in `routes_secrets.rs`, not a new
  `ApiError` variant (Y17-2).
- Shared/existing test files are edited ONLY where section 8.1
  lists a flip. No lane edits another lane's new test file.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs with
  `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 Y1 — create_issue origin alignment (Lane D; L-DB first)

**Ship gate: already satisfied.** Y1 is the X16-8 consistency
follow-up the Phase-16 contract deferred
(`phase16-contract.md` section 9, X16-8): bring the last
not-other arm onto the W15-2 positive predicate. Result-1 PIN,
carried in substance; section 1 re-opened the load-bearing
bodies. There is NO read-only create ref to preserve:
upstream `targetActions` gives `issue:mutate` to every create
ref at create (`decisions.ts:39-50` — opened) and origin
access gives mutate over all referenced at decide
(`decisions.ts:459-462` — opened), so both layers take the
positive predicate over the same set — no
not-other-at-create / positive-at-execute split.

Pins:

1. **Executor predicate (L-DB, `lib.rs:9872-9874` — opened):**
   change the not-other form
   `matches!(assignee, Some(other) if *other != origin_agent)`
   to the positive house form
   `*assignee != Some(origin_agent)` over the EXISTING
   `issue_assignees` set (`lib.rs:9804-9835` — opened) =
   deduped {target, effective_parent, every blocker} —
   exactly upstream `directReferencedIds`
   (`decisionEffectTargetIssueIds`, `decision.ts:70-80` —
   opened; effective_parent collapses to target when
   `draft.parentId` absent, `lib.rs:9799` — opened, so the
   set is identical). Keep excluded (existence-only,
   `lib.rs:9836-9865` — opened): draft
   assigneeAgent/assigneeUser, project, goal (upstream:
   draft assignee/project/parent enter only the decider
   `tasks:assign` scope, `decisions.ts:464-470` — opened).
   Keep the order existence (`invalid_effect_reference`)
   → origin deny (`lib.rs:9872` — opened) → strict
   (`target_changed`, `lib.rs:9901` — opened). Update the
   doc (`lib.rs:9684-9692` — opened): unassigned,
   user-assigned (`assignee_agent_id` NULL), and other-agent
   all deny. This now matches the other five (`lib.rs:9513`,
   `:10179`, `:14575`, `:14746`, `:14971` — opened).
   **No signature change**; the `issue_assignees` collection
   (`lib.rs:9804-9835`) is already the correct set/dedup.
2. **Create-time 403 (Lane D):** add `create_issue` to the
   guarded set — the `validate_options` match list at
   `routes_decisions.rs:711-715` (opened) gains
   `"create_issue"` (equivalently: collect
   `effect_target_ids` for create types into
   `guarded_target_ids`). `effect_target_ids`
   (`routes_decisions.rs:400-409` — opened) already yields
   target+parent+blockers, so the snapshot loop
   (`routes_decisions.rs:1025-1031` — opened) then 403s
   positive over exactly the same set S, same string
   "Decision effect exceeds the origin authority boundary".
   Bundles inherit via `create_one` (`routes_decisions.rs:1190,1231`
   — opened at `:1190`). Keep the Rust order (guard before
   the idempotency return; existing X16-5 divergence stands).
   Update stale comments: module doc `routes_decisions.rs:50-51`
   (opened), `validate_options` comment `:703-710` (opened),
   snapshot-loop comment `:1019-1021` (opened), and the
   `routes_phase16_origin.rs:5,476-477` file/comment text
   (opened) — `create_issue` no longer "keeps its not-other
   predicate (X16-8)". Note in code: Rust positive remains
   stricter than upstream mutate (accepted W15-2 divergence,
   same as the other five).
3. **Executor arm (Lane D): unchanged.** Strict referenced
   set (`routes_decisions.rs:1942-1952` area — opened) and
   decider half (`:1990-1993` — opened) already match; the
   origin half is the store op's (pin 1). No decider change.
4. **Module-doc duty (Lane D):** header paragraphs
   (`routes_decisions.rs:42-56` — opened) updated to record:
   all six effect types now carry the positive predicate at
   create (403) and in-tx at decide; `create_issue` joined
   in Phase 17 (X16-8 closed); no board-origin exemption
   (unchanged); assign both-fail still `userReason`-only
   (X16-9 carried, section 6).
5. **Tests (result-1 matrix; additions to existing files per
   section 4 — no new Y1 test file):**
   - Store-level (additions to `phase14_store.rs`, L-DB):
     unassigned blocker (target+parent own-assigned, blocker
     `None`) ⇒ `failed`/`deny_decision_intersection` /
     `origin_agent_not_assignee`, no issue, no relations;
     unassigned target ⇒ deny (covered by the flipped deny
     test's isolation, section 8.1); user-assigned parent
     (`make_issue_opts` `assignee_user_id=Some`, agent `None`,
     `phase14_store.rs:62-90` — opened) ⇒ deny; other-agent
     blocker ⇒ deny (existing `:959` case); assigned happy
     (all refs `Some(origin)`) ⇒ executed `{issueId}` (flipped
     seeds); drift: create signed/passed then UPDATE a ref's
     assignee to `None`/other/user between create and decide
     ⇒ deny, payload untouched (store: reassign after
     `make_decision`). Ordering pins: cross-company/missing
     blocker still `invalid_effect_reference` not deny
     (existence first, `lib.rs:9830-9832` — opened);
     strict-stale with assigned refs still
     skipped/`target_changed` (flipped strict test); strict-
     stale + unassigned ref ⇒ deny not skip (origin before
     strict, pin 1 order).
   - HTTP create (additions to `routes_phase16_origin.rs`,
     Lane D): unassigned target 403 boundary (flipped
     `:476-490`, section 8.1); unassigned blocker-only 403
     (target assigned, blocker `None`); user-assigned parent
     403 (`routes_phase16_origin.rs` `make_issue` supports a
     user param, `:65-90` area — opened); other-agent
     parent/blocker 403; assigned happy 201 + executed
     (flipped phase14 HTTP tests); bundle inherits 403 via
     `create_one`.
   - Decide-time drift HTTP (rewrite site, section 8.1):
     assigned at create, drift blocker to unassigned/user
     before decide ⇒ `failed` deny_decision_intersection, no
     issue (seeded-direct variant via `seed_decision_direct`,
     `routes_phase14_create_issue.rs:303-333` — opened).
   - **Board-flow verdict (result-1, binding):** alignment
     cannot break board-created flows in Rust — none exist
     (`agent_context`, `routes_decisions.rs:178-187` — opened;
     create `:1174`, bundle `:1190` — opened; board POST 403
     tested `routes_phase16_origin.rs:515-531` — opened). It
     intentionally breaks agent-created/seeded flows over
     unassigned/user/other refs, identically to the other
     five effects.

### 5.2 Y2 — secrets proposals reduced core (Lane S; L-DB first)

Phase-13 secrets remainder (`BACKLOG.md:37` names proposals (6)
for Phase 17+; Phase-16 contract section 6 left proposals
"absent/deferred loud unchanged (404 fallthrough)"). Disposition
per result-2 PIN: **feasible core in ONE migration + store ops
+ binding insert/adapterConfig mutation; approval does NOT need
a generic decide/notifications substrate** because the binding
gate reduces to the board gate (house agent-me precedent,
section 5.2 pin 2). Full parity remainder deferred loud
(section 6). Declarations mediation (user-secret declarations
table) is NOT in Y2 (Y17-5).

Pins (result-2 evidence + PIN, carried in substance; section 1
re-opened the load-bearing bodies):

1. **Exact routes (6; NO get-by-id; withdraw IS the cancel):**
   registered in `routes()` (`routes_secrets.rs:49-142` —
   opened) beside the agent-me block (`:70-75` — opened):
   (1) `POST /api/agents/me/secret-proposals` → 201 agentView.
   Body dispatch on kind: secret `{name, key?, description?,
   value, justification}` | binding `{secretId |
   sourceConfigPath | secretProposalId (exactly one),
   targetAgentId?, configPath, justification}` with
   `bindingTargetPolicy` hardcoded `self_and_reports`
   (upstream `secrets.ts:196-218` — opened). kind
   other/missing → 422 `kind must be secret or binding`
   (`secrets.ts:217` — opened).
   (2) `GET /api/agents/me/secret-proposals` →
   `{proposals: [agentView], nextOffset}` envelope (upstream
   `secrets.ts:221-234` — opened). Pagination
   limit (default 100, max 200) / offset digits-only,
   limit ≥ 1 else 422 (`:43-58` — result-2 carry); headers
   `X-Page-Limit`/`X-Page-Offset` always, `X-Next-Offset`
   only if hasMore (`:60-68` — result-2 carry).
   (3) `DELETE /api/agents/me/secret-proposals/{id}` →
   agentView (withdrawn) (upstream `:236-240` — opened).
   (4) `GET /api/companies/{cid}/secret-proposals` → BARE
   ARRAY boardView[] (upstream `:242-259` — opened). Query
   `status?` free string (unknown → empty), `order=created|
   resolved` else 422 `order must be created or resolved`
   (`:248-250` — opened), same pagination.
   (5) `POST /api/companies/{cid}/secret-proposals/{id}/approve`
   body `{cascade?: bool === true only, overrides?: {name?,
   description?, providerConfigId?}}` → boardView (upstream
   `:261-288` — opened).
   (6) `POST /api/companies/{cid}/secret-proposals/{id}/reject`
   body `{reason}` required → boardView (upstream `:290-310`
   area — opened in part; reason check first, pin 2).
   **Views:** enrich strips valueCiphertext +
   bindingTargetPolicySnapshot + ancestor snapshots, adds
   secretName, secretProposalName, proposedBy, target,
   originIssue (`secret-proposals.ts:497-534` — opened in
   part); agentView additionally strips
   valueFingerprintSha256 + valueLength (`secrets.ts:162-165`
   — opened); boardView adds viewerCanApprove/
   approveBlockReason (`secrets.ts:181-194` — opened). Rust
   `proposedBy`/`target` = `{id, name}` only (Rust Agent has
   no icon/appearance — `agent_from`, `lib.rs:782-803` area,
   opened at `:790-794`) — recorded divergence (Y17-6).
   **Catalog (INT):** six rows after the agent-me value row
   (`lib.rs:934-938` — opened):
   `("/api/agents/me/secret-proposals", &["post"], …)`,
   `("/api/agents/me/secret-proposals", &["get"], …)`,
   `("/api/agents/me/secret-proposals/{id}", &["delete"], …)`,
   `("/api/companies/{cid}/secret-proposals", &["get"], …)`,
   `("/api/companies/{cid}/secret-proposals/{id}/approve",
   &["post"], …)`,
   `("/api/companies/{cid}/secret-proposals/{id}/reject",
   &["post"], …)`.
2. **Gates + validators (exact; Rust reduction pinned):**
   - Agent routes (1–3): `agent_me_context`
     (`routes_secrets.rs:997-1018` — opened): `Actor::Agent`
     `run_id=Some` (verified run-token only, `:964-982` —
     opened; API-key agents 403 automatically = upstream
     `agent_jwt`/`task_bridge`/`skill_test` exclusion,
     `secrets.ts:146-150` — opened), strict-mode 403 before
     fetch (`:999` — opened), run row company+agent match +
     `status="running"` via `get_heartbeat_run_secret_context`
     (upstream `access.decide secrets:propose`,
     `secrets.ts:151-158` — opened — **omitted: divergence
     D1**, no Rust decide substrate; `routes_secrets.rs:20-22`
     precedent — opened).
   - Board list (4): `require_company_board`
     (`routes_secrets.rs:163-166` — opened).
   - Approve (5): `require_company_board` + secret-kind
     additionally `require_definition_admin`
     (`routes_secrets.rs:2461-2505` — opened; local-implicit
     | instance-admin | active owner/admin membership =
     upstream `hasSecretDefinitionAdminAccess`). Binding-kind:
     board only. **Divergence D2 (Y17-1):** upstream
     `agent_config:update` + `requiresChangeGrant` decide
     (`secret-proposal-authorization.ts:28-40` — opened)
     deferred; `boardProposalView` for pending binding in
     core: `viewerCanApprove=true`, `approveBlockReason=null`
     (mirrors `decision?.allowed ?? true` fallback,
     `secrets.ts:191` — opened); secret-kind non-admin:
     `false` + `Company admin access required` (`:185-187`
     — opened); non-pending: `false` + `Proposal is no
     longer pending` (`:182-184` — opened).
   - Reject (6): same resolver gate as approve; reason
     trimmed-empty → 422 BEFORE 404 (upstream
     `secrets.ts:294-297` order preserved — opened).
   - Validators (manual, exact messages; no zod upstream on
     these routes): `ApiError::validation` = 422
     (`error.rs:67` — opened), `ApiError::conflict` = 409
     (`error.rs:64` — opened); exactly-one-ref → inline 400
     `{error}` response built in `routes_secrets.rs` (no 400
     `ApiError` variant exists; upstream `badRequest`,
     `secret-proposals.ts:378-380` — opened; Y17-2).
     Secret-kind (upstream `createSecret`, `:320-364` —
     opened): name trim + `^[^/\s]+(?:/[^/\s]+)*$` else 422;
     justification non-empty 422; value non-empty + ≤ 64 KiB
     bytes 422 (upstream constant `:29` — opened; NOT the
     Rust direct-secret 16 KiB, `routes_secrets.rs:46` —
     opened); `proposedKey = normalizeSecretKey(key ||
     last '/segment')` (upstream `secrets.ts:785-792` —
     opened: lowercase/replace `[^a-z0-9_.-]+` → `-`/
     trim `-`/slice 120 — implement in `routes_secrets.rs`,
     no Rust helper), empty → 422.
     Binding-kind (upstream `createBinding`, `:366-495` —
     opened): exactly one truthy of secretId/
     sourceConfigPath/secretProposalId else 400; configPath
     `^(env\.[A-Za-z_][A-Za-z0-9_]*|access\.[A-Za-z_][A-Za-z0-9_]*)$`
     else 422 exact (source path too); justification
     non-empty + ≤ 20000 chars 422. Target:
     `targetAgentId || proposer`; ancestor walk (cycle-
     guarded, `ancestorIds` `:57-72` — opened in part); not
     found 404 `Agent not found`; proposer ≠ target && not
     in target ancestors → 403 `Binding proposals may target
     only the proposing agent or its reports` (`:396-398` —
     result-2 carry). secretId ref: secret exists same
     company, not deleted, scope=company else 404 `Secret
     not found`. sourceConfigPath ref: proposer's OWN direct
     binding (`target_type=agent, target_id=proposer,
     config_path=source`, via `list_agent_secret_bindings`
     `lib.rs:17161` — opened) else 404 `Source secret
     binding not found`; resolved user-scope → DEFER loud
     422 (section 6). secretProposalId ref: dep company +
     kind=secret else 404; dep pending else 422
     `Prerequisite secret proposal is no longer pending; use
     secretId to reference an approved secret` (`:465-470`
     — result-2 carry).
   - Quota (both kinds, before insert): pending ≥ 20 → 422
     `Agents may have at most 20 pending secret proposals`;
     created < 60 s ≥ 20 → 422 rate message (upstream
     `:122-126,152` area — opened in part; constants `:27-28`
     — opened). Divergence: no `pg_advisory_xact_lock`
     (Y17-7); server counts then inserts.
   - Origin: `originRunId` = verified run id; `originIssueId`
     = first issue in company with `execution_run_id = run`
     OR `checkout_run_id = run` (upstream `:50-54` — opened;
     columns `0001_phase1.sql:175-176` — opened) via the new
     store helper (pin 3). `expiresAt = now + 14d`.
     Secret-kind value: `ciphertext = provider.encrypt(
     company_id, value)` (`services/secrets.rs:63` trait —
     opened; reached via `global_provider`,
     `routes_secrets.rs:44,180` — opened),
     `fingerprint = sha256_hex(value)` (`auth.rs:43` —
     result-2 carry; cf. `create_secret` precedent
     `routes_secrets.rs:552-553` area — opened),
     `valueLength` = byte len. Redaction registration
     DEFERRED (no Rust registry, `routes_secrets.rs:20-22`
     — opened; section 6).
3. **Migration 0043 + store ops (L-DB FIRST, exact cross-lane
   signatures).** NEW `migrations/0043_company_secret_proposals.sql`,
   TEXT-adapted mirror of upstream
   (`company_secret_proposals.ts:13-73` — opened):
   `id` TEXT PK (store-generated); `company_id` TEXT NOT NULL
   REFERENCES `companies(id)` ON DELETE CASCADE; `kind` TEXT
   NOT NULL CHECK (kind IN (`secret`, `binding`)); `status`
   TEXT NOT NULL DEFAULT `pending` CHECK (status IN
   (`pending`, `approved`, `rejected`, `withdrawn`,
   `expired`)); `proposed_name`, `proposed_key`,
   `proposed_description` TEXT nullable; `justification` TEXT
   NOT NULL; `value_ciphertext` TEXT nullable (provider
   envelope string — house TEXT adaptation of upstream jsonb);
   `value_fingerprint_sha256` TEXT nullable; `value_length`
   INTEGER nullable; `secret_id` TEXT REFERENCES
   `company_secrets(id)` ON DELETE CASCADE; `secret_proposal_id`
   TEXT REFERENCES `company_secret_proposals(id)` ON DELETE
   CASCADE; `target_type` TEXT nullable; `target_id` TEXT
   REFERENCES `agents(id)` ON DELETE CASCADE; `config_path`
   TEXT nullable; `projection_class` TEXT NOT NULL DEFAULT
   `unclassified` CHECK (= `unclassified`); 
   `binding_target_policy_snapshot` TEXT nullable;
   `proposer_ancestor_ids_snapshot`,
   `target_ancestor_ids_snapshot` TEXT nullable (JSON-array
   TEXT); `proposed_by_agent_id` TEXT NOT NULL REFERENCES
   `agents(id)` ON DELETE CASCADE; `origin_issue_id` TEXT
   REFERENCES `issues(id)` ON DELETE SET NULL; `origin_run_id`
   TEXT NOT NULL REFERENCES `heartbeat_runs(id)` ON DELETE
   CASCADE; `interaction_id` TEXT REFERENCES
   `issue_thread_interactions(id)` ON DELETE SET NULL (core
   always NULL — deferred card, section 6);
   `resolved_by_user_id` TEXT nullable; `resolved_at` TEXT
   nullable; `resolution_reason` TEXT nullable;
   `created_secret_id` TEXT REFERENCES `company_secrets(id)`
   ON DELETE SET NULL; `applied_binding_config_path` TEXT
   nullable; `ciphertext_scrubbed_at` TEXT nullable;
   `expires_at` TEXT NOT NULL; `created_at`/`updated_at` TEXT
   NOT NULL (house RFC3339 `fmt_time` stamps). Shape CHECK
   mirroring upstream: (kind=`secret` AND proposed_name NOT
   NULL AND proposed_key NOT NULL AND secret_id/
   secret_proposal_id/target_type/target_id/config_path ALL
   NULL) OR (kind=`binding` AND exactly one of
   secret_id/secret_proposal_id NOT NULL AND
   target_type=`agent` AND target_id NOT NULL AND config_path
   NOT NULL). Indexes (upstream `:50-54` — opened):
   `(company_id, status)`, `(proposed_by_agent_id, status)`,
   `(status, expires_at)`, `(secret_proposal_id)`,
   `(interaction_id)`. Registry entry appended after `0042`
   (`lib.rs:188-190` site — opened).
   Types (db crate, house style):
   `pub SecretProposalRow` incl. ciphertext, NOT `Serialize`
   (cf. `SecretRow`, `lib.rs:4904-4906` doc — opened);
   `pub NewSecretProposal` mirroring the columns (caller
   supplies created/expires stamps; store stamps nothing
   itself on create).
   - `secret_proposal_from(row) -> StoreResult<Value>` — DB
     projection EXCLUDING `value_ciphertext` + the 3 snapshot
     columns; includes fingerprint/length (agent route
     strips those keys server-side, pin 1).
   - `get_secret_proposal(&self, company_id: Uuid, proposal_id: Uuid) -> StoreResult<Option<SecretProposalRow>>`
   - `create_secret_proposal(&self, new: &NewSecretProposal) -> StoreResult<SecretProposalRow>` — single INSERT; activity by server.
   - `count_pending_secret_proposals(&self, company_id: Uuid, agent_id: Uuid) -> StoreResult<i64>`
   - `count_recent_secret_proposals(&self, company_id: Uuid, agent_id: Uuid, since_rfc3339: &str) -> StoreResult<i64>`
   - `list_secret_proposals_for_agent(&self, company_id: Uuid, agent_id: Uuid, limit: i64, offset: i64) -> StoreResult<Vec<SecretProposalRow>>` — `WHERE company AND (proposed_by = agent OR (kind='binding' AND target_id = agent)) ORDER BY created_at DESC, id DESC` (upstream `listForAgent` `:536-550` — opened).
   - `list_secret_proposals_for_board(&self, company_id: Uuid, status: Option<&str>, order_resolved: bool, limit: i64, offset: i64) -> StoreResult<Vec<SecretProposalRow>>` — created order as above; resolved order: `ORDER BY (resolved_at IS NULL), resolved_at DESC, created_at DESC, id DESC` (SQLite NULLS handling; upstream `:558-568` — result-2 carry).
   - `list_agent_ancestors(&self, company_id: Uuid, agent_id: Uuid) -> StoreResult<Vec<Uuid>>` — cycle-guarded `reports_to` walk (column at `lib.rs:790` — opened); `NotFound` if agent absent (upstream `:57-72` — opened in part).
   - `get_issue_id_for_run(&self, company_id: Uuid, run_id: Uuid) -> StoreResult<Option<Uuid>>`
   - `transition_secret_proposal(&self, company_id: Uuid, proposal_id: Uuid, status: &str, resolved_by: Option<&str>, reason: Option<&str>) -> StoreResult<SecretProposalRow>` — `status` ∈ rejected/withdrawn/expired; ONE tx CAS UPDATE pending-only (rows ≠ 1 → `Conflict` `Only pending proposals can be resolved` / `Proposal is no longer pending`, cf. upstream `:94-99,835` — result-2 carry), scrub `value_ciphertext=NULL` + `ciphertext_scrubbed_at=now` + `resolved_at=now`; if secret-kind, cascade in same tx: pending dependents (`secret_proposal_id = id`) → rejected, reason `Dependent secret proposal {id} was {status}` (upstream `:836-850` — result-2 carry).
   - `mark_secret_proposal_approved(&self, company_id: Uuid, proposal_id: Uuid, resolved_by: &str, created_secret_id: Option<Uuid>, applied_config_path: Option<&str>) -> StoreResult<SecretProposalRow>` — CAS pending → approved + scrub (upstream `markApproved` `:636-677` — opened).
   - `apply_secret_binding_approval(&self, company_id: Uuid, proposal_id: Uuid, secret_id: Uuid, resolved_by: &str) -> StoreResult<SecretProposalRow>` — ONE tx (pin 4).
   - `sweep_expired_secret_proposals(&self, company_id: Option<Uuid>, now_rfc3339: &str, limit: i64) -> StoreResult<Vec<(Uuid, Uuid)>>` — pending + `expires_at <= now` ORDER BY expires_at LIMIT; returns `(proposal_id, company_id)` pairs; server loops `transition_secret_proposal(.., "expired", None, Some("Pending proposal expired"))` (upstream `:894-918` — result-2 carry).
   Sibling discipline: `create_secret_wide` (`lib.rs:6905` —
   opened), `list_agent_secret_bindings` (`lib.rs:17161` —
   opened), `get_heartbeat_run_secret_context`
   (`lib.rs:17226` — opened) stay byte-unchanged; Lane S must
   not widen them. Plaintext never enters the store
   (`lib.rs:4939-4940` — opened).
4. **Approval effect (Lane S orchestrates; provider/plaintext
   never enter store).**
   Secret-kind: gate (pin 2) → get row pending? (404 `Secret
   proposal not found` / 409 `Only pending proposals can be
   resolved`) → expired (`expires_at <= now`) → 409 `Expired
   proposals cannot be approved` (upstream `:101-105` —
   opened in part) → decrypt `value_ciphertext`
   (`provider.decrypt(company_id, …)`; missing → 409
   `Proposed secret value is no longer available`,
   `applySecretApproval` `:588-634` — opened) → overrides:
   name revalidated (`SECRET_NAME_RE`) 422
   (`:594` area — opened), `providerConfigId` if present must
   exist same company else 404 `Provider vault not found`
   (`:600-607` — opened), config provider ≠ `local_encrypted`
   → DEFER loud 422 (section 6; vs Rust `create_secret_wide`
   refusal `lib.rs:6907` — opened) → `create_secret_wide(
   NewSecret{scope: "company", key: proposedKey ||
   normalize(last segment), provider: local_encrypted,
   value_sha256: sha256_hex(value), fingerprint_sha256:
   sha256_hex(ciphertext), created_by: resolved_by, …})`
   (`lib.rs:6905` + `NewSecret` `:4941-4959` — opened) →
   `mark_secret_proposal_approved(created_secret_id)`.
   Divergence (Y17-4): upstream single-tx atomic
   (`:761-766` — result-2 carry); Rust two steps (concurrent
   resolve race can leave an orphan secret) — pre-check
   pending immediately before create, note in code.
   Binding-kind resolution of `secret_id`: row.secret_id
   direct; or `secret_proposal_id` dep — dep approved +
   created_secret_id → use it (upstream `:773-777` —
   result-2 carry; dep missing/not-secret 404, dep
   terminal-nonapproved 409 `Prerequisite secret proposal
   {id} is not approvable`); dep pending: !cascade → 409
   `Binding proposal requires pending secret proposal {id};
   retry with cascade=true` (`:779-781` — result-2 carry),
   cascade → secret-kind approve dep first (re-gate: pin
   `require_definition_admin` when dep.kind=secret — always),
   then use the new secret. Secret must be active
   company-scope, not deleted, else 409 `Binding proposal
   secret is not active` (`:800-803` — result-2 carry);
   user-scope → DEFER loud 422.
   `apply_secret_binding_approval` tx: re-read proposal
   pending + not-expired + snapshot-current (policy =
   `self_and_reports` && snapshot-allowed && current-allowed
   else 409 exact upstream `:583-585` — result-2 carry;
   current ancestors via `list_agent_ancestors`) → load
   target agent same company else 404 `Target agent not
   found` (`:694` area — opened) → adapterConfig conflict:
   `env.*` → `adapterConfig.env[key]`, `access.*` →
   `adapterConfig["access.<ALIAS>"]` top-level
   (`:716-729` — result-2 carry); blank (undefined | "" |
   `{type: plain, value: ""}` `:679-683` — opened) or
   JSON-identical to `{type: "secret_ref", secretId,
   version: "latest"}` passes, else 409 `Agent config path
   already exists: {configPath}` → UPDATE
   `agents.adapter_config` merged (single-column update; do
   NOT call any wholesale agent update — no binding sync
   exists there) → binding row: SELECT by (company, `agent`,
   target, path); exists same secret_id → reuse; exists
   different → 409; absent → INSERT
   `company_secret_bindings(id=new, company_id, secret_id,
   target_type='agent', target_id, config_path,
   version_selector='latest', required=1, label=NULL,
   projection_class='unclassified',
   projection_allowlist_key=NULL, created=updated=now)`
   (`0026:7-22` shape — opened; agent-me reads exactly these
   rows) → UPDATE proposal approved +
   `applied_binding_config_path` + scrub. End state matches
   upstream (adapterConfig ref + synced binding) without
   replaceAll (never deletes other bindings) (result-2 PIN).
   Activities after commit (house audit-then-return
   precedent `routes_secrets.rs:557-563` area — opened):
   `secret.proposal.created/approved/rejected/withdrawn/
   expired` + `agent.updated` on binding apply (upstream
   `:156-174,657-672,734-742,853-863` — result-2 carry).
5. **Expiry/status without decide/delivery substrate:**
   machine pending → {approved, rejected, withdrawn, expired}
   terminal, pending-only transitions 409 (upstream `:94-99`
   — opened in part). No background deadline work (DEFER,
   section 6): **lazy sweep (Y17-3)** — every list/approve/
   reject/withdraw handler first runs
   `sweep_expired_secret_proposals(company, now, 100)`
   transitioning due pendings (scrub + cascade-reject
   dependents); approve additionally asserts not-expired 409
   exact before the sweep race. Rows untouched sit `pending`
   past expiry in DB (only divergence). Withdraw:
   proposer-only 403 `Only the proposer can withdraw this
   proposal` (upstream `:818-820` — result-2 carry), else the
   same terminal transition (`resolvedBy` NULL, reason NULL).
   Reject reason stored as `resolutionReason`.
6. **Tests (result-2 matrix; oneshot + in-memory/temp SQLite
   the test itself creates only; run-bound fixture cf.
   `routes_secrets_phase16.rs:28,194` `mint_run_token` +
   heartbeat_runs insert — opened by grep; NEW files
   `crates/paperclip-db/tests/phase17_store.rs` (L-DB) +
   `crates/paperclip-server/tests/routes_secrets_phase17.rs`
   (Lane S)):**
   Store: DDL shape CHECKs reject (secret w/o name, binding
   both refs, binding `target_type ≠ agent`); FK cascade —
   hard-delete secret removes binding proposal; create/get
   roundtrip (ciphertext never in projection Value);
   listForAgent proposer + targeted-binding visibility,
   excludes other agent/cross-company; listForBoard status
   filter + `order=resolved`; transition pending-only +
   scrub + dependents cascade reason; quota counts; sweep
   only due pendings bounded; ancestors cycle-safe + missing
   agent NotFound.
   Routes happy: create secret 201 agentView (no
   fingerprint/length/ciphertext/value in body); approve
   secret (definition-admin) → `company_secrets` row
   decryptable; create binding (secretId) → approve →
   adapter_config env ref + bindings row +
   `GET /agents/me/secrets` lists it + POST value 200 (full
   chain); `access.*` path variant; `sourceConfigPath`
   own-binding variant; `secretProposalId` + `cascade=true`
   (both approved, secret created once) and `cascade=false`
   409 exact; dep approved separately then binding approve;
   pagination headers/nextOffset/clamp 200; board
   `order=resolved`.
   Routes errors/gates: kind invalid 422; exactly-one-ref
   400; configPath/sourceConfigPath bad 422; justification
   empty + >20000 (binding) 422; value empty + >64 KiB 422;
   secret name bad slash 422; target stranger 403, target
   missing 404, source missing/other-agent 404, dep terminal
   422 exact; quota 21st pending 422; agent routes board
   actor 403 + api-key agent 403 + queued/nonrunning run 403
   + strict mode 403; board routes agent actor 403,
   cross-company id 404 everywhere; approve/reject
   secret-kind non-admin-board 403; reject reason missing
   422 (also 422-not-404 for unknown id — order); withdraw
   non-proposer 403; double-approve / approve-after-reject /
   withdraw-terminal 409; adapter conflict (different
   existing value) 409 with NO agent/binding/proposal
   mutation (tx rollback assert), blank-plain overwrite ok,
   identical ref + existing same-secret binding ok; org
   reparent breaks snapshot → approve 409 no mutation;
   expired (backdated fixture) list shows expired+scrubbed,
   approve direct+cascade 409; DEFER loud: user-scope source
   binding create → 422 deferred msg; `overrides.
   providerConfigId` non-local config → 422 deferred,
   unknown config → 404.
   Not in core tests (deferred): interaction card mirror,
   notifications, delivery deadlines, `user_secret_ref`
   approval.

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane that
cannot honour the envelope reports BLOCKED, never invents a
success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions assign both-halves combined deny reasons (upstream `decisions.ts:476-478`) | executor-first `userReason`-only deny stands (unchanged by Y1) | combined-deny alignment in executor (X16-9 carried loud) |
| Decisions interaction-policy asserts (upstream `decisions.ts:480-499`) | CORE-lite origin predicate only (all six arms positive after Y1); no assert rows, no fake pass | interaction-policy substrate (W15-2 carry) |
| Decisions create-time `issue:read` visibility + per-effect action decide (upstream `decisions.ts:184-189`) | positive-assignment 403 stands in place (now including create_issue, Y1 pin 2); no decide substrate faked | authz substrate (W15-2 carry) |
| Decisions scoped-grant evaluation + `skills.remove` policy evaluate (D13-8 substrate remainder, W15-3) | board-only standings unchanged; no policy row faked | owner policy-substrate decision (unchanged) |
| Skills DELETE tx-serialization window (W15-1) | deferred-tx residual stands; guard verdicts in-tx, loud 422, never fake success | tx-serialization substrate (W15-1 carry) |
| Skills lease-window protected parity (W15-4) | bounded fail-closed approximation stands; lease parity **deferred** — needs lease substrate/migration | run-pin/lease substrate slice (W15-4 carry) |
| Lenient cancel unreachable (W15-5) | carried loud unchanged | executor alignment (W15-5 carry) |
| Secrets proposals — issue-thread interaction card create+reflect+card-to-proposal mirroring (upstream `secret-proposals.ts:176-318`) | **DEFER (loud)**: core leaves `interaction_id` NULL, never creates a card (`0011_issue_thread_interactions.sql` table exists — opened — but no card is faked) | interaction-card substrate |
| Secrets proposals — `notifySecretProposalResolution` issue comment+wakeup (upstream `secret-proposal-notifications.ts:15-61`) | **DEFER (loud)**: board approve/reject responses do not claim notification | notifications substrate |
| Secrets proposals — delivery-work expiry scheduling (upstream `secret-proposal-expiry-work.ts:7-29`; `notifyDeliveryWork` `secret-proposals.ts:149,642,824`) | **DEFER (loud)**: replaced by lazy sweep on read/approve (Y2 pin 5) | delivery-work substrate |
| Secrets proposals — user-scope bindings (`sourceConfigPath` via `user_secret_declarations`, upstream `:413-432`; `user_secret_ref` approval `:697-715`) | **DEFER loud 422**: no Rust declarations table; agent-me is company-scope only (`routes_secrets.rs:1074-1079` area — opened) | declarations substrate (Y17-5) |
| Secrets proposals — approve `overrides.providerConfigId` naming a non-`local_encrypted` provider config (upstream `:600-607`) | **DEFER loud 422** (vs Rust `create_secret_wide` refusal `lib.rs:6907` — opened); unknown config still 404 | provider-config substrate |
| Secrets proposals — `secrets:propose` decide gate (upstream `secrets.ts:151-158` — opened) | **DIVERGENCE D1 (loud)**: omitted, no decide faked (Y2 pin 2) | access/decide substrate |
| Secrets proposals — `agent_config:update` binding gate + binding `viewerCanApprove` preflight (upstream `secret-proposal-authorization.ts:28-40` — opened) | **DIVERGENCE D2 (loud, Y17-1)**: board-only binding resolve; pending binding viewerCanApprove=true fallback | access/decide substrate |
| Secrets proposals — run-secret redaction registry (upstream `createSecret` registerForRedaction) | **DEFERRED**: proposed value returned unregistered (same posture as existing resolve route, `routes_secrets.rs:20-22` — opened) | redaction-registry substrate |
| Secrets proposals — pg advisory quota lock (upstream `createWithinQuota` `:133` area) | **DIVERGENCE (loud, Y17-7)**: count-then-insert; SQLite serialized writes mitigate | quota-lock substrate |
| Secrets proposals — `rejectPendingBindingsForSecret` on secret delete (upstream `:947-968`) | Rust `delete_secret` hard-DELETE (`lib.rs:6830` — opened) cascades proposal rows via FK; no reject cascade faked | delete-settle substrate |
| Secrets declarations mediation (Phase-16 remainder row) | absent/deferred loud unchanged (404 fallthrough as today); NOT created by 0043 | declarations substrate (Y17-5) |
| Secrets agent-me parity — `secrets:read` decide, redaction registry, env-resolve/manifest writer | reduced core stands (Phase 16 X2); Y2 binding approval feeds it but does not widen it | agent-me parity substrate (X16-1 carry) |
| Postgres live proof `0006`–`0043` | deferred loud (range extends by 0043) | owned instance only |

Not in this phase and not re-decided here: chat management
remainder, access Tier C/OAuth-AS, issues deferred families,
plugin registry, skills rename/import, import/export waves —
all stay as registered in `BACKLOG.md:37` and
`phase16-review.md` deferred list.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers below
VERBATIM to `docs/plans/2026-12-09-phase11-inventory.md` at
close-out (this lane edits ONLY this contract file; the append
must be mechanical). The inventory currently ends at section
13, the Phase-16 addendum (verified by tail read this
contract). This block becomes section 14. Reclassification
applies per landed slice on verification, never on merge alone.
Lanes never edit this block.

<!-- BEGIN Phase 17 addendum (verbatim) -->
### 14. Phase 17 addendum (2026-12-09-phase17-contract)

| Slice id | Routes | Phase-17 classification |
|---|---|---|
| decisions effects — create_issue origin alignment (Y1) | 0 new (existing create/decide/execute path) | PRESENT DIVERGENT-BOUNDED (X16-8 closed: create_issue joins the W15-2 positive-assignment predicate at create 403 + in-tx deny over target/effective-parent/blockers, existence before origin before strict; all six effect types now positive; assign both-fail reports userReason only (X16-9 carried)); scoped-grant evaluation + interaction asserts deferred loud unchanged |
| secrets-widening (remainder) — proposals (Y2) | 6 new (POST+GET /api/agents/me/secret-proposals; DELETE /api/agents/me/secret-proposals/{id}; GET /api/companies/{cid}/secret-proposals; POST .../{id}/approve; POST .../{id}/reject) | PRESENT DIVERGENT-BOUNDED (0043 company_secret_proposals, run-bound agent create/list/withdraw + quota, board list/approve/reject with definition-admin for secret-kind, lazy expiry sweep, adapterConfig secret_ref + binding row on binding approval; no secrets:propose/agent_config:update decide, no redaction registry, interaction card/notifications/delivery-work/user-scope/providerConfigId deferred loud 422); declarations mediation ABSENT-FEASIBLE deferred loud unchanged |

<!-- END Phase 17 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 17)

Coordinator runs gates at close-out; lanes keep tests green and
do NOT commit. Every lane runs with `CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1031 tests enumerated, 0
   failed** (`phase16-review.md:4-6`; `--list` count reported
   alongside). Final = 1031 + new tests − flipped assertions
   (flips change expectations, never delete coverage). Zero
   failures.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies fmt
   at close-out if needed).
4. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions);
   `cargo audit` no new vulnerabilities.
5. Smokes IF PRESENT (coordinator runs; lanes must not break
   APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py` if present
   at close-out. Smoke edits are coordinator-owned, never
   lane-owned.
6. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound).
7. Migrations: fresh in-memory migrate applies `0001`–`0043`
   in order on SQLite; exactly one new file
   (`0043_company_secret_proposals.sql`); BOTH fresh pins
   advanced per section 8.1; no existing DB touched; no
   `DATABASE_URL` used anywhere.
8. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only;
   `routes_decisions.rs` Lane D only; `routes_secrets.rs`
   Lane S only; `services/secrets.rs` untouched; server
   `lib.rs`/`main.rs` INT only (six catalog rows); `error.rs`
   untouched; upstream tree untouched; each lane's diff
   confined to its section-4 files (plus its NEW test files
   and section 8.1 flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

**Rule for all Y1 flips:** seed reassignments to
origin-assigned (`Some(origin)`) keep every assertion
behavior-identical — same executed/skipped/failed outcome,
same result payloads — because the flipped seeds now satisfy
the positive predicate the other five effects already
enforced. The ONLY assertion-value changes in Y1 are the two
enumerated below (the `routes_phase16_origin.rs:476-490`
CREATED → 403 flip, and the HTTP half of the
`create_issue_origin_without_mutate_denied_no_issue` rewrite).
Any other assertion change fails the gate even if intended —
amend this contract first. Discovery basis (result-1, grep
`"type":"create_issue"` across `crates/`): only
`phase14_store.rs`, `routes_phase14_create_issue.rs`,
`routes_phase16_origin.rs`, `routes_phase13_chat_decisions.rs`
carry create_issue effects (re-verified by grep this contract:
effect literals at `routes_phase14_create_issue.rs:265`,
`routes_phase13_chat_decisions.rs:1098`,
`routes_phase16_origin.rs:483` — opened).

- **Y1 store seeds (L-DB flip list; `phase14_store.rs` is
  L-DB-owned this phase; `make_issue`/`make_issue_opts` at
  `phase14_store.rs:62-105` — opened):**
  (a) `decision_create_effect_defaults_explicit_blockers_and_replay`
  (`:320` — opened): target `:330-341` (the `None` assignee
  arg at `:337`) → `Some(agent.id)`; `_blocker_one`/
  `_blocker_two` (`:342-343` — opened) are unused by the
  effect — leave `None`.
  (b) `decision_create_effect_explicit_assignees_blockers_and_refusals`
  (`:434` — opened): target `:449`, parent `:450`,
  blocker_one `:451`, blocker_two `:452` `None` →
  `Some(agent.id)`; foreign `:453` stays `None` (existence
  precedes origin; both-assignees `InvalidData` and
  missing-agent `invalid_effect_reference` cases unaffected
  — existence `:9856` before origin `:9872`, `lib.rs` —
  opened).
  (c) `decision_create_effect_strict_multi_ref_stamps_and_missing_refs`
  (`:666` — opened): target `:672`, parent `:673`, blocker
  `:674` `None` → `Some(agent.id)` (preserves fresh-executed,
  stale-skipped, lenient executes).
  (d) `decision_create_effect_origin_intersection_denies_other_assignee_refs`
  (`:860` — opened): `plain_target` `:868` `None` →
  `Some(agent.id)` to isolate the victim-parent/victim-blocker
  denies (victim `:867,869,871` and own `:872` unchanged;
  pre-flip `plain_target` was de-facto unassigned-deny
  coverage — replaced by the new unassigned cases in
  section 5.1 pin 5).
- **Y1 HTTP seeds (`routes_phase14_create_issue.rs`, Lane D;**
  `make_issue` honors its agent param since Phase 16 —
  `:165-185` area, opened; `make_issue_full` always `None` at
  `:138-163` — opened):**
  (a) `create_issue_defaults_parent_and_project_from_target`
  (`:368` — opened): target `:374` (`make_issue_full`, always
  `None`) → assign `seed.agent_a` (`assign_issue_to_agent`
  `:886` area — opened, or `make_issue` with `Some(...)`
  preserving the project).
  (b) `create_issue_explicit_fields_blockers_and_assignees`
  (`:419` — opened): target `:435`, parent `:436`,
  blocker_one `:437`, blocker_two `:438` `None` →
  `Some(seed.agent_a)` (HTTP creates `:457,:491` — opened in
  part; both-assignees 422 is parse-stage, unaffected).
  (c) `create_issue_strict_multi_ref_stale_skips_lenient_executes`
  (`:513` — opened): target `:515`, parent `:516`, blocker
  `:517` `None` → `Some(seed.agent_a)`.
  (d) `create_issue_replay_creates_exactly_one_issue`
  (`:786` — opened): target `:788`, depending blocker `:789`
  `None` → `Some(seed.agent_a)` (create `:796` — opened).
  (e) `create_issue_identity_less_board_key_cannot_decide`
  (`:821` — opened): target `:823` `None` →
  `Some(seed.agent_a)` (else the HTTP create 403s before the
  401-guard assertions).
  (f) `create_issue_origin_without_mutate_denied_no_issue`
  (`:896` — opened) **MUST REWRITE, not flip:**
  `plain_target :910 None`, `victim_parent :911-912`,
  `victim_target :913-914` (all — opened). After the create
  guard, both HTTP creates (`:925,:953` area — opened) 403 at
  create, breaking the CREATED + decide-deny assertions.
  Convert the HTTP half to 403/boundary assertions; keep
  decide-deny coverage via `seed_decision_direct`
  (`:303-333` — opened) bypass (section 5.1 pin 5 drift case).
  (g) `create_issue_seeded_drift_and_bad_refs_fail_loud_without_issue`
  (`:601` — opened): target `:603` `None` — **NO flip
  required** (all sub-cases are deferred-row or
  existence-first `invalid_effect_reference`, which precede
  origin `lib.rs:9872` — opened); optional isolation flip to
  `agent_a` permitted, assertions unchanged either way.
  (h) `decider_tasks_assign_guard_create_and_assign`
  (`:1016` — opened): target `:1018` already
  `Some(seed.agent_a)` — **no flip**.
- **Y1 phase16 flip (`routes_phase16_origin.rs`, Lane D):**
  `:476-490` (opened) plain-target `CREATED` unguarded
  assertion **FLIPS to 403 FORBIDDEN + BOUNDARY_ERROR**
  (mirror `:466-474` — opened), comment renamed; the
  positive control needs an assigned target
  (`seed.origin_issue` is `Some(agent_a)`, `:106` area —
  opened). This is the ONLY assertion-value flip besides
  (f) above. File header `:5` text updated (pin 2).
- **Y1 no-flips:** `routes_phase13_chat_decisions.rs`
  `decisions_create_executes_under_signed_target` (`:1090` —
  opened): origin_issue already `Some(agent.id)` (setup,
  `:83` area — opened; helper `:143-167` — result-1 carry)
  — **NO flip**. `phase15_store.rs`/`phase16_store.rs`/
  `routes_decisions_cancel_tree.rs`: only `.create_issue(`
  store helper calls, no create_issue effect (grep this
  contract) — **no flip**.
- **Y2 migration flips (L-DB):** BOTH fresh pins advance
  42 → 43: `store.rs:964` `fresh_migrate_applies_0001_through_0042`
  → through-0043 (count 42 → 43, latest
  `0042_secret_access_events` → `0043_company_secret_proposals`,
  ledger comment +1 line — opened) AND its twin
  `phase13_store.rs:271` (len 42 → 43, `versions[41]` →
  `versions[42]` = `0043_company_secret_proposals` — opened;
  Phase-16 review ratified this twin-pin class). These are
  the ONLY `store.rs`/`phase13_store.rs` changes.
- **Y2 route/test flips:** NONE to existing assertions. All
  six proposal paths are currently 404 fallthrough with zero
  proposal references in `crates/**/*.rs` (grep this
  contract, section 1); coverage lands in the NEW files
  (pin 6). If impl-time search finds an existing assertion
  pinning the 404 absence on any new path, the lane stops
  and reports BLOCKED for a contract amendment — it never
  flips unlisted.
- Everything else stays green byte-identical. NEW tests
  required per slice: Y1 (additions to `phase14_store.rs` +
  `routes_phase16_origin.rs` per section 5.1 pin 5), Y2
  (`phase17_store.rs` + `routes_secrets_phase17.rs`).

## 9. Open decisions (loud; lanes never resolve)

- Y17-1 — Binding-kind board gate reduction (Y2 pin 2, D2):
  pinned board-only resolve for binding proposals with
  `viewerCanApprove=true` fallback, deferring upstream
  `agent_config:update` + `requiresChangeGrant` decide
  (`secret-proposal-authorization.ts:28-40` — opened).
  Coordinator records acceptance (recommended, same class as
  the accepted X16-1 agent-me reduction) or amends before
  Lane S starts Y2 pin 4. Lane S never resolves it.
- Y17-2 — Exactly-one-ref 400 shape (Y2 pin 2): pinned an
  inline `{error}` 400 response from `routes_secrets.rs`
  (no `ApiError` 400 variant exists, `error.rs:61-71` —
  opened; `error.rs` is no-lane-edit this phase). Coordinator
  confirms the inline shape or funds an `error.rs` variant
  as a separate INT change before Lane S starts.
- Y17-3 — Lazy expiry sweep (Y2 pin 5): pinned sweep-on-
  handler (list/approve/reject/withdraw) in place of
  upstream delivery-work expiry scheduling. Coordinator
  records acceptance or amends; untouched rows sitting
  `pending` past expiry in DB is the recorded divergence.
- Y17-4 — Secret-approve atomicity (Y2 pin 4): pinned
  two-step create-then-mark (orphan-secret race window
  possible) vs upstream single-tx. Coordinator records
  acceptance or funds a single-tx store op before Lane S
  starts pin 4.
- Y17-5 — Declarations mediation split (Y2 scope): pinned
  OUT of Y2 — proposals only; `user_secret_declarations`
  mediation (no Rust table) and user-scope binding paths
  stay deferred loud 422/404 (section 6). `BACKLOG.md:37`
  lists "proposals (6) + declarations mediation" together;
  coordinator confirms the split or amends Y2 before L-DB
  starts 0043 (0043 carries no declarations table either way).
- Y17-6 — Proposal view `proposedBy`/`target` shape (Y2
  pin 1): pinned `{id, name}` only (Rust Agent has no
  icon/appearance). Coordinator records acceptance; widening
  the Agent row is out of scope.
- Y17-7 — Quota advisory lock absence (Y2 pin 2): pinned
  count-then-insert without upstream `pg_advisory_xact_lock`.
  Coordinator records acceptance (SQLite serialized writes
  mitigate) or funds a lock substrate.

Coordinator rulings already recorded and NOT reopened here:
**W15-2 ACCEPTED** — fail-closed positive-assignment predicate
stricter than upstream standard trust; Y1 applies it to
`create_issue` for consistency (X16-8 now closed by Y1).
**X16-9 CARRIED loud** — assign both-fail reports `userReason`
only. **W15-1, W15-4, W15-5 CARRIED loud** (section 6).

## 10. Research-lane gaps carried (not hidden)

Both verify results were read in full (every handoff part)
and are cited per slice above. Items the verify lanes left
open — NOT hidden, NOT waived — are binding impl-time checks
for the implementing lane:

- Y1 (result-1 carry): upstream `authz.decide` exact allow
  set for an UNASSIGNED issue was not fully traced by the
  verify lane; the Y1 pin rests on W15-2 (stricter positive
  is the recorded Rust divergence, `routes_decisions.rs:42-54`
  — opened). No impl-time tracing duty — the divergence is
  accepted loud, not papered over.
- Y2 (result-2 unresolved, carried): issue-thread interaction
  card mirroring, resolution notifications, and delivery-work
  expiry scheduling are DEFERRED loud (section 6), never
  faked; user-scope bindings and non-local `providerConfigId`
  approve overrides answer loud 422. Recorded divergences
  (not loud): `secrets:propose` decide gate,
  `agent_config:update` binding gate + viewerCanApprove
  preflight, redaction registry, pg advisory quota lock,
  `rejectPendingBindingsForSecret` on secret delete.
  Unverified minor (result-2): exact upstream lifecycle wiring
  `updateAgentConfigurationInTransaction ->
  syncAgentSecretBindings` (service exists upstream; Y2 pin 4
  does not depend on it — Rust inserts the binding row
  directly). Impl duty: if that wiring contradicts pin 4's
  end state, Lane S reports it; lanes never widen Y2 to chase
  it mid-lane.
- Correction/duty carried from result-2 and re-verified here:
  `secret_binding_from` (`lib.rs:12173`) was cited by result-2
  but NOT re-opened by this contract — Lane S re-opens it at
  build time before relying on its projection fields.
  `auth.rs:43` `sha256_hex` likewise result-2 carry.
- Impl-time duty (both slices): line numbers in this contract
  were re-opened at `checkpoint/0.1.18` (`8a5743c`). L-DB
  lands first and shifts `lib.rs` lines below its insertion
  points (0043 registry + Y2 ops after `:188`); Lane D/Lane S
  re-derive exact lines at build time from the symbols named
  here — the pins rest on the bodies, not on stale numbers.

No slice above claims evidence it does not cite. Amendments to
this contract (0043 ledger changes, Y17 resolutions, flips)
are coordinator-owned and recorded loud before the affected
lane starts.
