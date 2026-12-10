# Phase 15 contract — skills DELETE wiring, decisions cancel_issue_tree

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.16` (`bbc48fe`, VERSION 0.1.16, 974 tests per
`docs/reviews/2026-12-09-phase14-review.md:4-6` and
`BACKLOG.md:34`).

Sources for every pin below: Phase-14 review coordinator rulings
(`docs/reviews/2026-12-09-phase14-review.md:34-38` U14-2 accepted,
conditional on in-tx guard recheck; `:42-49` U14-1 accepted,
U14-3 remainder carried; `:61` cancel stays deferred, Phase 15
slice; `:65-70` deferred-loud list), Phase-14 contract
(`docs/plans/2026-12-09-phase14-contract.md:421-518` section 5.3
skills pins, `:528` cancel deferred row, `:620-626` flip
authorization), `BACKLOG.md:35` (Phase 15+ line naming skills
DELETE wiring under U14-2 and decisions `cancel_issue_tree`),
and the two Phase-15 verify lanes (prior results 2 and 1, read
in full for this contract, every handoff part: result 2 =
skills DELETE unused ops + guarded-tx PIN; result 1 = cancel
collector/create/executor PIN). This contract re-opened every
load-bearing citation below against the current trees (section
1); items carried from the verify lanes without re-opening are
attributed to them in place and stay impl-time re-verification
duties where noted (section 10).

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

- Committed HEAD is `bbc48fe` (`checkpoint/0.1.16`); VERSION is
  `0.1.16` (`Cargo.toml:14`, workspace version line). Committed
  migrations end at `0041_cli_auth_challenges.sql` (verified by
  listing `crates/paperclip-db/migrations/`). Next free number is
  **0042** — **allocated to no slice in this phase** (section 3).
  The fresh-migrate pin lives at
  `crates/paperclip-db/tests/store.rs:963-984` (count 41, latest
  `0041_cli_auth_challenges` — opened); it does NOT advance this
  phase.
- W1 substrate re-verified: the two Phase-14 store ops landed
  unused — `delete_company_skill` is fetch-then-pool-DELETE with
  no transaction (`crates/paperclip-db/src/lib.rs:17193-17205` —
  opened), and `heartbeat_skill_protected_pins` reads on the pool
  (`lib.rs:17225-17265` — opened; TERMINAL set `:17236-17242`,
  fail-closed `None` on absent/malformed pins `:17251-17260`).
  They have zero server callers today
  (`docs/reviews/2026-12-09-phase14-review.md:58-60`). The route
  is still the loud deferred 404: `skill_delete_absent`
  (`crates/paperclip-server/src/routes_skills.rs:606-609` —
  opened, wording "Skill deletion is not available in the bounded
  skills slice"), wired at `routes_skills.rs:72` (opened), doc at
  `routes_skills.rs:603-605`. The attestation test pins that
  shape (`crates/paperclip-server/tests/routes_phase14_skills_delete.rs:31`
  DEFERRED const, `:70-135` board/agent/absent all 404 — opened;
  using-agent fixture `:137-162` — opened). Catalog still says
  delete-deferred (`crates/paperclip-server/src/lib.rs:1088` —
  opened) with the stale Phase-14 comment at `lib.rs:1727-1732`
  (opened). Usage substrate exists and was re-opened:
  `desired_entry_for_skill` (`routes_skills.rs:1493-1540` —
  opened; key/slug/last-segment/id match `:1530-1534`),
  fork-precheck use over `list_agents` (`routes_skills.rs:1555-1586`
  — opened; `list_agents` at `lib.rs:1645`), board gate
  `require_company_board` (`routes_skills.rs:146-149` — opened:
  cross-company 404, then board 403), resolver `resolve_skill`
  (`routes_skills.rs:117-142` — opened), activity logger
  `log_skill_activity_async` (`routes_skills.rs:831-868` —
  opened; warn-only on failure). Error mapping today:
  `StoreError` has five variants (`lib.rs:193-204` — opened);
  `ApiError::from` maps NotFound→404, Conflict→409, other→500
  (`crates/paperclip-server/src/error.rs:74-83` — opened);
  Validation→422 (`error.rs:49-51`, `:67`). Cascades exist:
  migration 0028 `forked_from_skill_id` SET NULL (`:10` —
  opened), versions/stars/comments CASCADE (`0028:16,29,44` —
  opened); responsibility links CASCADE on skill delete
  (`0023_responsibilities.sql:70` — opened). Tx substrate: pool
  is sqlite 4-conn/WAL/busy_timeout (`lib.rs:305-319` — opened;
  4-conn selection `:325`), memory 1-conn (`lib.rs:335-337` —
  opened); no BEGIN IMMEDIATE precedent in the db crate
  (result-2 grep carry).
- W2 substrate re-verified: create-side validators already have
  parity — strict-only 422 for cancel
  (`crates/paperclip-server/src/routes_decisions.rs:430-434` —
  opened), `reasonComment` required trimmed 1..20000
  (`routes_decisions.rs:557-560` — opened), destructive-style
  gate 422 (`routes_decisions.rs:655-661` — opened).
  `effect_target_ids` contributes only the direct target for
  cancel (`routes_decisions.rs:362-393` — opened; correct, do
  not extend, section 5.2 pin 2). The gap is real: `create_one`
  snapshots insert only `{status,assigneeAgentId,assigneeUserId,updatedAt}`
  (`routes_decisions.rs:898-925` — opened; loop `:899-924`) —
  no `descendantIds`/`descendantCount`, no collector call; the
  signed spec (`routes_decisions.rs:952-957` — opened) therefore
  carries no cancellation scope, so the new executor must
  loud-fail legacy rows (section 5.2 pin 3). Executor today:
  `execute_decision_effects` (`routes_decisions.rs:1485-1898` —
  opened in part); cancel falls to the `other` arm
  (`routes_decisions.rs:1882-1893` — opened) which records
  `failed`/`deferred_effect_type` via
  `record_deferred_decision_effect` (`lib.rs:14387-14409` —
  opened). Target-only strict stamp today
  (`routes_decisions.rs:1541-1550` — opened) is insufficient for
  the tree compare; mirror the multi-ref parse precedent in the
  `create_issue` arm (`routes_decisions.rs:1771-1805` — opened).
  Correction carried from result-1 notes and re-verified:
  `decider_can_assign` is the private fn at
  `routes_decisions.rs:1468-1478` (opened), not
  `routes_access.rs:601` — that line is `effective_grant_keys`,
  the `pub(crate)` helper it calls (`routes_access.rs:601` area
  — opened). No descendant collector op exists in the db crate
  (result-1 grep carry; the closest code is the capped,
  depth/title-ordered recursive-CTE subtree read at
  `lib.rs:8361-8381` area — opened — wrong order and shape,
  section 5.2 pin 1). Reusable in-tx primitives re-opened:
  claim-once `decision_execution_claim` (`lib.rs:13687-13743`),
  `decision_effect_finish` (`lib.rs:13746-13818`),
  `decision_effect_insert_comment` (`lib.rs:13836-13884` —
  idempotent on author+client_request_id), cancel UPDATE
  semantics (`lib.rs:14108-14124` — opened: status,
  `cancelled_at`=stamp, `updated_at`=stamp WHERE id+company),
  origin predicate (`lib.rs:9632-9634` — opened:
  any assignee `Some(other) != origin`) with its deny finish
  (`lib.rs:9636-9660` — opened). `decision_effect_issue`
  (`lib.rs:13820-13834` — opened) lacks `assignee_agent_id`;
  the new op selects it directly (section 5.2 pin 3).
- Upstream bodies re-opened for both slices. Skills:
  `assertUnused` checks protected FIRST (`:7499-7502` pins
  null-or-intersect → 422) then usage (`:7503-7507` sorted
  names) (`server/src/services/company-skills.ts:7494-7509` —
  opened); in-tx recheck under advisory lock (`:7530`, `:7534` —
  opened); hard delete (`:7552` — opened); route answers 200
  with the deleted row and `company.skill_deleted` `{slug,name}`
  in-tx activity, 404 if null
  (`server/src/routes/company-skills.ts:1733-1772` — opened).
  Cancel: draft type + validators
  (`packages/shared/src/types/decision.ts:51-55` — opened;
  `packages/shared/src/validators/decision.ts:48-53` — opened;
  destructive gate `:103-111` — opened); `decisionEffectTargetIssueIds`
  contributes ONLY the target for cancel
  (`types/decision.ts:70-80` — opened). Create snapshots:
  `cancellationTargetIds` from options
  (`server/src/services/decisions.ts:236-237` — opened); BFS
  `collectDescendantIds` queue+visited-seeded-root (`:163-176`
  — opened); descendants company-fetch + `issue:mutate` authz
  on EVERY descendant else forbidden (`:192-199` — opened);
  snapshot adds `descendantCount`+`descendantIds` (BFS order)
  only for cancel targets (`:201-203` — opened). Execute:
  signed `descendantIds` non-array →
  `failed`/`invalid_signed_cancellation_scope` (`:449-454` —
  opened); referenced=direct∪signed company-fetch
  count-mismatch → `failed`/`invalid_effect_reference`
  (`:455-457` — opened); origin `issue:mutate` over ALL
  referenced (`:461-462` — opened); cancel rides the
  board-direct else-branch, no `tasks:assign` (`:464-478` —
  opened); interaction asserts (`:480-499` — opened; no Rust
  substrate); strict direct-stamp mismatch OR
  `!sameIds(signed, fresh collect)` → `skipped`/`target_changed`
  (`:500-506` — opened; `sameIds` set equality `:52-56` —
  opened); `cancelled=[target,...signed].reverse()`, one
  interpolated `reasonComment` on the target, result exactly
  `{cancelledIssueIds}` (`:557-570` — opened).

## 2. Slice map (smaller chunk: two slices, DB lane first)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| W1 | Lane S (`routes_skills.rs`) + L-DB | skills DELETE executes behind protected + in-tx usage guards via one guarded transactional store op | company skills (DELETE row) | GO under recorded U14-2 ruling — no new ruling needed (section 5.1) |
| W2 | Lane C (`routes_decisions.rs`) + L-DB | `cancel_issue_tree` executes: descendant collector + signed descendant scope at create, dedicated in-tx executor op at decide | decisions effects (T5 carry) | GO, no migration expected (section 5.2) |

Execution order is binding: **L-DB implements the W1+W2 store
ops FIRST, alone** (section 4), and only then do Lane S and
Lane C start, each against landed signatures. A server lane
whose store ops have not landed reports BLOCKED-BY-LDB, never
invents a local stub store. Merge order at INT: L-DB → S (W1)
→ C (W2) → INT catalog. Lane S and Lane C touch disjoint
server files and may run in parallel after L-DB lands.

## 3. Migration ledger (pinned once; lanes never renumber)

**No slice in this phase ships a migration. 0042 stays free and
unallocated.** Fresh-migrate must still apply exactly
`0001`–`0041`; `store.rs:963-984` stays at 41/`0041` unchanged.

| Slice | Migration | Why none |
|---|---|---|
| W1 | none expected | Hard DELETE with existing FK cascades (`0028_company_skill_widening.sql:10,16,29,44`; `0023_responsibilities.sql:70`) and protected-pin reads over the existing `heartbeat_runs.context_snapshot` TEXT column (result-2 carry). The guarded op is ONE transaction over existing tables. Only if impl-time verify proves a schema gap does 0042 open — by coordinator amendment BEFORE L-DB starts, never mid-lane. |
| W2 | none expected | Descendants are derived from the existing `issues.parent_id` tree; the signed scope rides the existing `target_snapshots_json` TEXT (`routes_decisions.rs:898-925` snapshot loop; `decisions` row shape unchanged). Same amend-first rule if a gap is proven. |

If any impl lane hits a genuine schema need, it stops and
reports BLOCKED; the coordinator amends this ledger
(allocating 0042) and only then does L-DB proceed. Lanes never
renumber, never shadow a number, never edit a shipped
migration. Postgres live proof for `0006`–`0041` stays DEFERRED
loud (section 6; no new number extends the range this phase).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only** (W1
  guarded delete op + executor-generic protected refactor +
  pure usage matcher + two new `StoreError` variants; W2
  descendant collector + `execute_decision_cancel_tree_effect`;
  NEW `crates/paperclip-db/tests/phase15_store.rs`). No server
  lane edits it. L-DB runs FIRST and alone (section 2). The old
  `delete_company_skill` (`lib.rs:17193-17205`) and the public
  `heartbeat_skill_protected_pins` signature
  (`lib.rs:17225-17265`) stay byte-unchanged — Phase-14 store
  tests pin them (`phase14_store.rs:1065` area, `:1186` area —
  result-2 carry; `phase14_store.rs` itself is NOT edited this
  phase).
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only**. INT's only expected edit is the skills catalog
  summary flip "delete-deferred" → "delete" (`lib.rs:1088`) plus
  the stale-comment fix (`lib.rs:1727-1732`) when W1 ships.
  W2 adds no route, so no other catalog row changes. Any merge
  edit is INT's.
- Lane S: `crates/paperclip-server/src/routes_skills.rs` only;
  NEW tests `tests/routes_skills_delete.rs`; flip
  `tests/routes_phase14_skills_delete.rs` (section 8.1).
- Lane C: `crates/paperclip-server/src/routes_decisions.rs`
  only; NEW tests `tests/routes_decisions_cancel_tree.rs`;
  flip the cancel half of
  `tests/routes_phase13_chat_decisions.rs` (section 8.1).
- `crates/paperclip-server/src/error.rs`: **no lane edits it**
  this phase. W1 guard errors are matched explicitly in the
  Lane S handler before any `ApiError::from` conversion
  (section 5.1 pin 2) — mapping the new store variants through
  `Conflict` would wrongly answer 409 (`error.rs:74-83`).
- Shared/existing test files are edited ONLY where section 8.1
  lists a flip (`routes_phase14_skills_delete.rs`,
  `routes_skills.rs:2536-2542` inline case,
  `routes_phase13_chat_decisions.rs` cancel half). No lane
  edits another lane's new test file.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs with
  `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 W1 — skills DELETE wiring (Lane S; L-DB first; U14-2 already ruled)

**Ship gate: already satisfied.** Coordinator ruling **U14-2:
ACCEPTED** (`docs/reviews/2026-12-09-phase14-review.md:34-38`,
recorded `:43-44`): the bounded fail-closed protected
approximation may ship, conditioned on closing the latent
TOCTOU first — protected+usage recheck **inside the delete
tx**. The bare pool ops (`lib.rs:17193-17205`,
`lib.rs:17225-17265`) must not be wired as-is. **No new ruling
is needed for W1**; if the in-tx recheck proves impossible at
impl time, Lane S/L-DB stop and report BLOCKED — they never
ship a precheck-only wiring. Exact upstream protected parity
(pin reader/writer, lease columns/tables, legacy runner path,
advisory lock) stays a FIRM DEFER (section 6, W15-1/W15-4).

Pins (result-2 PIN, carried in substance; section 1 re-opened
the load-bearing bodies):

1. **Store op (L-DB FIRST, exact cross-lane signature):**
   `delete_company_skill_guarded(&self, company_id: Uuid, skill_id: Uuid) -> StoreResult<Value>`
   in ONE `pool.begin()` transaction, in this order:
   (1) SELECT the skill row in-company on the tx connection →
   absent/cross-company is `StoreError::NotFound`;
   (2) protected re-read INSIDE the tx via an executor-generic
   refactor of the `heartbeat_skill_protected_pins` body
   (`lib.rs:17225-17265`; public signature unchanged, pool
   executor): `None` (absent/malformed pins on any
   active/recovering run), or any pin ∈ the skill's
   `company_skill_versions` ids (SELECT inside the tx) →
   new `StoreError::SkillProtected`;
   (3) usage re-read INSIDE the tx: `SELECT name, adapter_config
   FROM agents WHERE company_id = ?` on the tx connection,
   matched by the pure matcher in pin 3 below → sorted names
   non-empty → new `StoreError::SkillInUse(Vec<String>)`
   (names sorted ascending);
   (4) DELETE `execute(&mut *tx)`, commit, return the
   pre-delete row (`company_skill_from` projection, captured
   inside the tx at step 1). New variants on `StoreError`
   (`lib.rs:193-204` enum): `SkillProtected` and
   `SkillInUse(Vec<String>)` — variant names pinned here;
   message text lives in the route (pin 2), never in SQL.
   Keep the old `delete_company_skill` unchanged.
   Handler-param guards are **rejected**: a guard verdict
   computed before the tx leaves the usage-attach race exactly
   in the handler→tx gap (latent-MEDIUM class,
   `phase14-review.md:58-60`). The in-tx read closes it modulo
   the recorded residual below.
2. **Route wiring (Lane S replaces `skill_delete_absent`,
   `routes_skills.rs:606-609`; registration `:72` repointed):**
   `company_id_or_400` → `require_company_board`
   (`routes_skills.rs:146-149`) → `resolve_skill`
   (`routes_skills.rs:117-142`; absent → 404 "Skill not found")
   → protected precheck 422 → usage precheck 422
   (`list_agents` + `desired_entry_for_skill`, sorted names)
   → `delete_company_skill_guarded` with an **explicit match**
   before `ApiError::from`:
   `SkillProtected` ⇒ `ApiError::validation('Cannot delete
   skill "<name>" while an active or recovering run may still
   need it.')` (upstream `company-skills.ts:7500` — opened);
   `SkillInUse(names)` ⇒ `ApiError::validation('Cannot delete
   skill "<name>" while it is still used by
   <names.join(", ")>. Detach it from those agents first.')`
   (upstream `:7505` — opened); `NotFound` ⇒ 404; other ⇒
   `ApiError::from`. `<name>` is the resolved row's name from
   the precheck resolution. Fast-path prechecks exist only for
   upstream 422 order/wording; the in-tx verdict is
   authoritative and never fakes success. On success:
   `log_skill_activity_async` (`routes_skills.rs:831-868`)
   `company.skill_deleted` `{slug, name}` from the pre-delete
   row, then 200 with the pre-delete row. Recorded divergence:
   upstream persists the activity in-tx
   (`routes/company-skills.ts:1740-1741` — opened); Rust logs
   warn-only after commit (existing pin,
   `phase14-contract.md:496-499` carry). The
   `skills.remove` policy evaluate is NOT wired (section 6).
   Folder-file DELETE (`delete_skill_file`) is untouched.
3. **Single usage matcher (L-DB, db crate):** move the matcher
   into `paperclip-db` as
   `pub fn desired_entry_for_skill_config(agent_config: &Value, source_key: &str, source_slug: &str, source_id: &str) -> Option<Option<String>>`
   with the exact semantics of `desired_entry_for_skill`
   (`routes_skills.rs:1493-1540`: string | `{key,versionId?}`
   entries; exact key, else slug / last-segment / id match at
   `:1530-1534`). The server fn keeps its signature and
   delegates to it (extracting key/slug/id from the source
   row) — one matcher, because the db crate cannot call the
   server crate. Lane S makes the delegation edit in
   `routes_skills.rs`; L-DB owns the db-crate fn. Recorded
   safe-direction divergence (unchanged from Phase 14
   `phase14-contract.md:471-474`): the matcher also accepts
   slug/last-segment/id where upstream is canonical-key-only —
   may false-positive block a delete, never false-allow one.
4. **Recorded residual (loud, not a blocker):** sqlx `AnyPool`
   transactions are deferred on SQLite and there is no BEGIN
   IMMEDIATE precedent in the db crate (result-2 grep carry).
   Memory stores serialize fully (1-conn, `lib.rs:337`); file
   stores (4-conn/WAL, `lib.rs:325`, `:315`) leave a narrow
   window where a concurrent attach commits after the in-tx
   reads but before the DELETE takes RESERVED. This is
   strictly smaller than any precheck-only design. Upstream's
   `pg_advisory_xact_lock` + slug-conflict guard
   (`company-skills.ts:7530-7534` — opened) has no Rust
   substrate — recorded divergence (W15-1). The guarded op
   still never answers fake success: any guard hit is a loud
   422 with the row intact.
5. **Tests (result-2 matrix):** NEW
   `tests/routes_skills_delete.rs` (Lane S):
   (1) protected 422: exact upstream wording, row intact —
   absent snapshot, malformed pin, and pinning-version variants
   each block; terminal+finished run flips the same delete to
   proceeding. (2) in-use 422 naming sorted agents (two agents
   inserted in reverse name order; message names both sorted);
   detach both → 200. (3) clean delete: 200 returns the
   pre-delete row by equality; GET 404; star/comment/version/
   responsibility-link rows gone; fork child survives with
   `forkedFromSkillId=null`; second DELETE 404. (4) folder-file
   DELETE + SKILL.md 422 unchanged, sibling skill files intact.
   (5) gates: same-company agent 403, cross-company 404 with
   row intact, anon per `require_company_board` precedent.
   (6) TOCTOU proxy: seed an active run / using agent AFTER
   precheck-style reads, then the guarded op still answers
   Protected/InUse — the serial executable proxy for
   attach-between-precheck-and-tx. Store-level additions in
   NEW `phase15_store.rs` (L-DB) mirroring
   `phase14_store.rs:1065-1181` patterns: guarded-op protected
   (each variant), in-use sorted names, clean cascade +
   pre-delete equality, cross-company NotFound with row intact,
   second-delete NotFound, and matcher parity
   (`desired_entry_for_skill_config` vs the server wrapper over
   key/slug/last-segment/id entries).

### 5.2 W2 — decisions `cancel_issue_tree` (Lane C; L-DB first)

Phase-14 U14-3 remainder in part: the origin half for cancel
ships here (in-tx, over target+descendants); the decider half
does not apply (upstream cancel rides the board-direct branch,
`decisions.ts:464-478` — opened; Rust decide is already
board-gated, `routes_decisions.rs:28-29` header divergence).
The rest of U14-3 stays carried (section 6, W15-3).

Pins (result-1 PIN, carried in substance; section 1 re-opened
the load-bearing bodies):

1. **Descendant collector (L-DB FIRST, db crate):** private
   `async fn collect_decision_descendant_ids(conn: &mut AnyConnection, company_id: Uuid, root_id: Uuid) -> StoreResult<Vec<Uuid>>`
   — BFS loop mirroring `decisions.ts:163-176` (queue +
   visited seeded with root; per-parent `SELECT id FROM issues
   WHERE company_id = ? AND parent_id = ?`; cycle-safe) — plus
   pub wrapper
   `list_issue_descendant_ids(&self, company_id: Uuid, root_id: Uuid) -> StoreResult<Vec<Uuid>>`
   for the create handler. The single conn helper serves both
   create-time signing and the in-tx changed-tree compare. Do
   NOT reuse the recursive-CTE subtree read (`lib.rs:8361-8381`
   area): capped, depth/title order — wrong order and shape.
2. **Create-side scope (Lane C, `routes_decisions.rs`):**
   `ParsedCreate` (`:741-752` — opened) gains
   `cancel_target_ids: Vec<Uuid>`, filled by `validate_options`
   (`:588-672` — opened) in parallel to `targets` (the
   destructive-style gate block `:655-661` is the precedent
   site), mirroring upstream `cancellationTargetIds`
   (`decisions.ts:236-237` — opened). `effect_target_ids`
   (`:362-393`) stays UNCHANGED — cancel contributes only its
   direct target to the referenced set (upstream
   `types/decision.ts:70-80` — opened). In `create_one`'s
   snapshot loop (`:898-925` — opened), after the base insert
   per target: if the target ∈ `cancel_target_ids`, collect
   descendants via `list_issue_descendant_ids`, verify each
   descendant exists company-scoped (same `get_issue` pattern
   as `:900-914`, else 422 "All referenced issues must exist
   in the company"), and add `descendantCount` +
   `descendantIds` (BFS order) to that target's snapshot JSON
   (upstream `:201-203` — opened). Signing auto-covers the
   scope: the signed spec already embeds `targetSnapshots`
   (`routes_decisions.rs:952-957` — opened). Create-time
   per-descendant origin `issue:mutate` 403 (upstream
   `:192-199` — opened) is NOT mirrored — the executor's
   CORE-lite origin deny (pin 3) stands instead, consistent
   with every Rust effect; recorded divergence (W15-2).
3. **Store op (L-DB FIRST, exact cross-lane signature;
   mirror `execute_decision_create_effect` at `lib.rs:9467-9485`
   — opened):**
   `execute_decision_cancel_tree_effect(&self, decision_id: Uuid, effect_index: i64, company_id: Uuid, target_issue_id: Uuid, signed_descendant_ids: Option<&[Uuid]>, reason_comment: &str, decided_by_user_id: &str, origin_run_id: Uuid, expected_target_updated_at: Option<&str>, client_request_id: &str, activity_details: &Value) -> StoreResult<Value>`
   (allow `too_many_arguments`, sibling precedent). ONE tx, in
   this order: load the decision in-company → claim
   `cancel_issue_tree` (`decision_execution_claim`,
   `lib.rs:13687-13743` — opened; terminal replay returns the
   recorded row, never re-executes) → `signed_descendant_ids`
   is `None` ⇒ `failed`/`invalid_signed_cancellation_scope`
   result `{reason: "invalid_signed_cancellation_scope"}`
   (upstream `:449-454` — opened) → fetch target + deduped
   signed descendants company-scoped selecting
   `id, status, updated_at, assignee_agent_id` (the op selects
   the assignee column itself; `decision_effect_issue`
   `lib.rs:13820-13834` lacks it) — any missing/cross-company ⇒
   `failed`/`invalid_effect_reference` (upstream `:455-457` —
   opened) → origin deny over ALL referenced issues (predicate
   `lib.rs:9632-9634` — opened) ⇒
   `failed`/`deny_decision_intersection` with result
   `{reason, userReason: null, originReason:
   "origin_agent_not_assignee"}` (finish pattern
   `lib.rs:9636-9660` — opened) → strict check:
   `expected_target_updated_at` mismatch OR
   `!sameIds(dedup(signed), fresh conn-collector)` (set
   equality, `decisions.ts:52-56` — opened) ⇒
   `skipped`/`target_changed` result `{reason: "target_changed"}`
   (upstream `:500-506` — opened) → UPDATE each issue in
   `reverse([target, ...signed])` order: `status='cancelled'`,
   `cancelled_at=stamp`, `updated_at=stamp` WHERE id+company
   (semantics `lib.rs:14108-14124` — opened) →
   `decision_effect_insert_comment` on the TARGET only
   (`lib.rs:13836-13884` — opened) → finish `executed` with
   result exactly `{cancelledIssueIds: [<reversed ids>]}`.
   Order is pinned: existence (`invalid_effect_reference`)
   precedes strict (`target_changed`) precedes any write;
   nothing is cancelled on any deny/skip/fail path. Legacy
   rows whose signed snapshot lacks `descendantIds` therefore
   fail loud `invalid_signed_cancellation_scope` — the
   executor never expands scope beyond the signed set.
4. **Executor arm (Lane C, before the `other` arm at
   `routes_decisions.rs:1882-1893` — opened):** new
   `"cancel_issue_tree"` arm in `execute_decision_effects`:
   parse `reasonComment` as a non-empty string — missing/empty
   ⇒ drift ⇒ `record_deferred_decision_effect` (sibling
   precedent: the `create_issue` drift arm `:1868-1879` —
   opened); interpolate inputs via the existing
   `interpolate_input` (upstream `:568` — opened); parse
   `snapshots[target].descendantIds` as an array of UUID
   strings → `Option<Vec<Uuid>>` (missing / non-array / any
   unparseable entry ⇒ `None`, passed through — the store op
   owns the `invalid_signed_cancellation_scope` finish, pin
   3); strict target stamp from `snapshots[target].updatedAt`
   (parse precedent `:1541-1550` / `:1789-1799` — opened;
   missing stamp ⇒ drift ⇒ `record_deferred_decision_effect`,
   never call the op stamp-less); **NO `decider_can_assign`
   call** (`routes_decisions.rs:1468-1478` — opened) — cancel
   rides the board-direct branch upstream (`:464-478` —
   opened) and Rust decide is board-gated (header `:28-29`).
   Call `execute_decision_cancel_tree_effect` with
   `client_request_id` in the existing executor format
   `decision-effect:{decision_id}:{index}` (`:1551` — opened)
   and the shared `activity_details` (`:1524-1527` — opened).
   Result row shape is the store op's execution row, exactly
   like sibling arms.
5. **Module-doc duty (Lane C):** update the header paragraph
   (`routes_decisions.rs:19-21` — opened: "The remaining one
   (`cancel_issue_tree`) records a loud
   `failed`/`deferred_effect_type` row") to record the shipped
   executor + the two recorded divergences (no interaction
   asserts, no create-time descendant authz — section 6).
6. **Tests (result-1 matrix):** NEW
   `tests/routes_decisions_cancel_tree.rs` (Lane C):
   (1) happy tree — root + 2 children + grandchild created via
   HTTP create pins BFS `descendantIds` in the signed snapshot;
   decide ⇒ executed, result `cancelledIssueIds` =
   reverse-signed order, every issue `cancelled` with
   `cancelled_at` set, exactly 1 comment (`reasonComment`
   interpolated) on the ROOT only. (2) stale add-child,
   shrink, and root-touch each ⇒ `skipped`/`target_changed`
   with nothing cancelled and no comment. (3) deleted signed
   descendant ⇒ `failed`/`invalid_effect_reference`
   (existence precedes strict — order pinned in pin 3).
   (4) legacy snapshot without `descendantIds` (seeded direct,
   signed) ⇒ `failed`/`invalid_signed_cancellation_scope`.
   (5) cross-company signed descendant ⇒
   `invalid_effect_reference`; cross-company cancel target at
   HTTP create ⇒ 422. (6) origin-denied descendant
   (assignee = other agent) ⇒
   `failed`/`deny_decision_intersection`
   `{originReason: "origin_agent_not_assignee"}`, nothing
   cancelled. (7) replay: decide twice ⇒ claim-once (same
   terminal row/result, still exactly 1 comment). (8) cycle
   root↔child executes once per issue, no hang. (9) existing
   422s keep passing: lenient cancel → 422
   (`routes_decisions.rs:430-434`), non-destructive style →
   422 (`:655-661`; unit pin `:2811` area — opened). Plus the
   section 8.1 half-flip in
   `routes_phase13_chat_decisions.rs`. Store-level collector
   cases in NEW `phase15_store.rs` (L-DB): BFS order,
   cycle-safe, company-scoped (foreign children excluded),
   leaf ⇒ empty.

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane that
cannot honour the envelope reports BLOCKED, never invents a
success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions interaction-policy asserts (upstream `decisions.ts:480-499`: origin edit/comment per descendant) | executor relies on the CORE-lite origin predicate only (W2 pin 3); no assert rows, no fake pass | interaction-policy substrate (W15-2) |
| Decisions create-time per-descendant origin `issue:mutate` 403 (upstream `decisions.ts:192-199`) | not mirrored; executor-side in-tx deny instead (W2 pins 2–3) | authz substrate (W15-2) |
| Lenient stored-row `cancel_issue_tree` | unreachable via Rust validators (strict-only, `routes_decisions.rs:430-434`); direct-seeded legacy rows fail loud `invalid_signed_cancellation_scope` (W2 pin 3) | only via direct-sign test if a lenient path ever ships (W15-5) |
| Skills DELETE exact protected parity (pin reader/writer, `controller_lease_expires_at`, finalization/lease tables, legacy runner path) | bounded fail-closed approximation only (W1 pins 1–2), under recorded U14-2 | run-pin substrate slice (W15-4) |
| Skills DELETE tx-serialization substrate (BEGIN IMMEDIATE / advisory lock, upstream `company-skills.ts:7530-7534`) | deferred-tx residual stands (W1 pin 4); guard verdicts in-tx, loud 422, never fake success | tx-serialization substrate (W15-1) |
| D13-8 policy substrate remainder (comment/status/resolve_blocker origin halves, assign origin half, scoped-grant evaluation; skills `skills.remove` policy evaluate) | W1/W2 board-only + pinned-halves stand; `skills.remove` known to the evaluator but NOT wired in routes | owner policy-substrate decision (W15-3; U14-3 carry) |
| Skills rename | absent per Phase-12/13/14 pins (loud 404/422 as today) | skills rename slice |
| Skills import-install (+ policy gate) | absent/deferred loud as today | import substrate + D7 ruling |
| Issues resolve-from-comment (`POST …/interactions/:id/resolve-from-comment`) | absent 404 (unchanged) | conversation-columns + relayed-identity substrate |
| Verdicts consumers (`qualityReview` binding, per-item stale flips, comment-supersede, chat publication) | unchanged Phase-14 pins (U14-1 accepted; shape-only + loud 422) | snapshot/conversation substrate |
| Postgres live proof `0006`–`0041` | deferred loud (range unchanged — no 0042 this phase) | owned instance only |

Not in this phase and not re-decided here: chat management
remainder, access Tier C/OAuth-AS, secrets remainder, issues
deferred families, plugin registry — all stay as registered in
`BACKLOG.md:35` and `phase14-review.md:65-70`.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers below
VERBATIM to `docs/plans/2026-12-09-phase11-inventory.md` at
close-out (this lane edits ONLY this contract file; the append
must be mechanical). The inventory currently ends at section
11, the Phase-14 addendum
(`phase11-inventory.md:2244`, 2250 lines — verified). This
block becomes section 12. Reclassification applies per landed
slice on verification, never on merge alone.

<!-- BEGIN Phase 15 addendum (verbatim) -->
### 12. Phase 15 addendum (2026-12-09-phase15-contract)

| Slice id | Routes | Phase-15 classification |
|---|---|---|
| company skills — DELETE wiring (W1) | 0 new (existing catalogued DELETE, was deferred-404) | PRESENT DIVERGENT-BOUNDED (board-only gate, bounded fail-closed protected guard with in-tx protected+usage recheck under U14-2, 422 message-embedded names, no advisory lock/BEGIN IMMEDIATE, warn-only activity log); rename/import-install/policy gate ABSENT-FEASIBLE deferred loud unchanged |
| decisions effects — cancel_issue_tree (W2) | 0 new (existing decide/execute path) | PRESENT DIVERGENT-BOUNDED (signed BFS descendant scope at create, strict tree-change skip, CORE-lite origin deny over all referenced, claim-once replay, single target comment; interaction asserts and create-time descendant authz deferred loud); D13-8 remainder deferred loud unchanged |

<!-- END Phase 15 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 15)

Coordinator runs gates at close-out; lanes keep tests green and
do NOT commit. Every lane runs with `CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **974 tests enumerated, 0
   failed** (`phase14-review.md:4-6`; `--list` count reported
   alongside). Final = 974 + new tests − flipped assertions
   (flips change expectations, never delete coverage). Zero
   failures.
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies fmt
   at close-out if needed).
4. Smokes IF PRESENT (coordinator runs; lanes must not break
   APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py` if present
   at close-out (both present when this contract was written).
   Smoke edits are coordinator-owned, never lane-owned.
5. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound).
6. Migrations: fresh in-memory migrate applies `0001`–`0041`
   in order on SQLite; no `0042` file, no ledger row, no
   `store.rs` head-pin change; no existing DB touched; no
   `DATABASE_URL` used anywhere.
7. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions);
   `cargo audit` no new vulnerabilities.
8. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only;
   `routes_skills.rs` Lane S only; `routes_decisions.rs` Lane
   C only; server `lib.rs`/`main.rs` INT only; `error.rs`
   untouched; adapters files untouched; upstream tree
   untouched; each lane's diff confined to its section-4 files
   (plus its NEW test files and section 8.1 flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

- **W1 skills DELETE 404 → guarded delete (Lane S + INT):**
  (a) `routes_phase14_skills_delete.rs` flips in full: header
  doc (`:1-14` — opened) rewritten to the shipped pin; the
  `DEFERRED` const (`:31` — opened) is removed;
  `skill_delete_stays_deferred_loud_404_and_row_intact`
  (`:70-135` — opened) becomes the shipped-behavior attestation
  over the same using-agent fixture (`:137-162` — opened,
  `desiredSkills: ["demo-skill"]`): board DELETE ⇒ 422 in-use
  naming the agent, row intact; agent DELETE ⇒ 403 (board-only
  gate now stands, `routes_skills.rs:146-149`); absent skill
  ⇒ 404 "Skill not found" (`resolve_skill`,
  `routes_skills.rs:134` — opened). Clean-200 and guard-matrix
  coverage lives in the NEW `routes_skills_delete.rs`.
  (b) Inline block `routes_skills.rs:2536-2542` (opened) flips
  deferred-404 → 200 **and relocates to the end of
  `skill_write_subset_matrix`**: the fixture agent is seeded
  with `{}` config (`:2433` — opened; no `desiredSkills`) and
  the skill has no runs, so the guarded delete is a clean 200;
  an in-place 200 would break the files assertions that follow
  on the same skill (`:2544-2558` — opened). The assertion is
  preserved (moved), never deleted — authorized by the
  Phase-14 flip rule (`phase14-contract.md:620-626`).
  (c) `routes_skills.rs` docs: `:8` and `:68` (both opened)
  drop DELETE from the deferred list. (d) INT catalog:
  `lib.rs:1088` summary "delete-deferred" → "delete", and the
  stale comment `lib.rs:1727-1732` (opened) rewritten to
  record the shipped DELETE. Methods already include
  `delete` — zero catalog row delta.
- **W2 cancel deferred → executed (Lane C):** ONLY the cancel
  half of `decisions_create_executes_and_cancel_stays_deferred_loud`
  (`routes_phase13_chat_decisions.rs:1108-1128` — opened)
  flips: `failed`/`deferred_effect_type` ⇒ executed /
  `succeeded`, result exactly `{cancelledIssueIds: [<origin>]}`
  (origin fixture has no children: `make_issue` parent `None`
  at `:154` area, origin seeded `:82` — opened), origin issue
  `status=cancelled` with `cancelled_at` set, exactly 1 comment
  `Cancel it.` on the origin. Required seed change (pinned,
  part of this flip): `seed_decision_direct` today signs
  empty snapshots (`:839-869` — opened; `snapshots = json!({})`
  at `:841`), which under W2 pin 3 correctly fails
  `invalid_signed_cancellation_scope` — so the cancel half
  must seed a signed snapshot for the origin target
  `{updatedAt: <current stamp read via get_issue>,
  descendantCount: 0, descendantIds: []}` (helper variant or
  param added by Lane C in this test file only; the `create`
  half's seeding stays byte-identical). The fn name changes
  to `decisions_create_and_cancel_both_execute` and the file
  header (`:9-13` — opened) drops "cancel stays deferred".
  The create half (`:1074-1106` — opened) STAYS executed,
  byte-identical. Splitting the fn is allowed; assertion
  values beyond this pin must not change.
- **No migration flip**: `store.rs:963-984` stays 41/`0041`.
- Everything else stays green byte-identical, including the
  seeded verdicts suite, the `create_issue` suite, and the
  folder-file/skills-write suites. NEW tests required per
  slice: W1 (`routes_skills_delete.rs` + `phase15_store.rs`
  guarded-op cases), W2 (`routes_decisions_cancel_tree.rs` +
  `phase15_store.rs` collector cases). A flip not listed here
  fails the gate even if intended — amend this contract first.

## 9. Open decisions (loud; lanes never resolve)

- W15-1 — Skills DELETE tx serialization (result-2 residual):
  the guarded op runs in a deferred sqlx tx with no BEGIN
  IMMEDIATE/advisory substrate (W1 pin 4). Coordinator accepts
  the recorded residual, or funds a tx-serialization slice
  (BEGIN IMMEDIATE pool path or equivalent) by amendment
  before W1 ships — lanes never silently widen the window.
- W15-2 — Cancel authz depth (result-1 unresolved): upstream
  asserts interaction policy per descendant (`decisions.ts:480-499`)
  and 403s at create-time per descendant (`:192-199` — both
  opened). W2 ships the CORE-lite in-tx origin deny only.
  Coordinator accepts the divergence or funds the authz/
  interaction substrate; Lane C does not re-decide.
- W15-3 — D13-8 remainder (U14-3 carry,
  `phase14-review.md:45-49`): comment/status/resolve_blocker
  origin halves, assign origin half, scoped-grant evaluation,
  and the unwired `skills.remove` policy evaluate stay
  deferred loud. W2 closes the cancel origin half only; W1
  does not wire `skills.remove`. Owner policy-substrate
  decision still pending; lanes never resolve it.
- W15-4 — Skills exact protected parity (result-2 carry):
  five missing substrate pieces (pin reader/writer, lease
  columns/tables, legacy runner path). The bounded fail-closed
  approximation ships under the already-recorded U14-2 ruling;
  exact parity is a separate funded slice. If the coordinator
  wants parity before wiring, that is a new ruling amending
  section 5.1 — not a lane decision.
- W15-5 — Lenient stored-row cancel (result-1 unresolved):
  upstream lenient cancel is unreachable via Rust validators
  (strict-only, `routes_decisions.rs:430-434`). Accept
  unreachable (legacy rows fail loud, section 6), or pin an
  optional direct-sign test — coordinator records the choice;
  no lane invents a lenient path.

Coordinator rulings already recorded and NOT reopened here:
U14-2 ACCEPTED conditional on in-tx recheck — W1 ships under
that ruling, no new ruling needed
(`phase14-review.md:34-38`, `:43-44`); U14-1 accepted (verdicts
`qualityReview` loud-422 deviation stands, out of scope);
U14-3 remainder carried (W15-3 above).

## 10. Research-lane gaps carried (not hidden)

Both verify results were read in full (every handoff part)
and are cited per slice above. Items the verify lanes left
open — NOT hidden, NOT waived — are binding impl-time checks
for the implementing lane:

- W1 (result-2): the BEGIN IMMEDIATE/advisory absence is a
  grep result over the db crate (no precedent found), not a
  proof that sqlx Any cannot express it — L-DB re-verifies at
  impl time and, if a serialized-tx path exists in-crate
  without new dependencies, uses it and records the stronger
  guarantee; otherwise W1 pin 4 stands and W15-1 is the
  coordinator's call. Upstream `duration`-based recovering-run
  refinement inside `protectedVersions` was carried by
  result-2, not re-opened here; the bounded pin (status +
  `finished_at` only, `lib.rs:17236-17242` semantics) is
  unchanged either way — fail-closed direction only.
- W2 (result-1 unresolved): interaction asserts and
  create-time descendant authz have no Rust substrate (W15-2);
  the lenient stored-row path is unreachable via validators
  (W15-5). Impl-time duty: if Lane C needs an upstream body
  result-1 only carried (e.g. claim-once replay lines
  `decisions.ts:432-441`), copy the cite at build time — the
  pins above rest on the bodies this contract re-opened
  (section 1).
- Correction carried from result-1 notes, re-verified here:
  `decider_can_assign` is `routes_decisions.rs:1468-1478`
  (private), not `routes_access.rs:601` — the latter is
  `effective_grant_keys`, the helper it calls. W2 pin 4 (no
  decider call for cancel) cites the correct site.

No slice above claims evidence it does not cite. Amendments to
this contract (0042 allocation, W15 resolutions, flips) are
coordinator-owned and recorded loud before the affected lane
starts.
