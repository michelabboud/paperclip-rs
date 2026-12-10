# Phase 14 contract — verdict-create reachability, decisions create_issue, skills DELETE

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.15` (`d12477b`, VERSION 0.1.15, 948 tests per
`BACKLOG.md:33`).

Sources for every pin below: Phase-13 contract
(`docs/plans/2026-12-09-phase13-contract.md:978-980` deferred rows
for `create_issue`/`cancel_issue_tree`, `:977` skills row, `:1125-1129`
D13-8 carry), Phase-12 contract D12-4 authority
(`docs/plans/2026-12-09-phase12-contract.md:450-472` area, per
decisions verify lane), Phase-11 inventory
(`docs/plans/2026-12-09-phase11-inventory.md:2242` decisions row,
`:2239` issues row), `BACKLOG.md:33-34` (Phase-13 close line + the
Phase-14+ smaller-chunks line naming exactly these three items),
and the three Phase-14 verify lanes (prior results 3, 1, 2, read
in full for this contract, every handoff part: result 3 =
verdict-create evidence + PIN; result 1 = decisions `create_issue`
evidence + PIN; result 2 = skills DELETE evidence + PIN). This
contract re-verified the load-bearing citations against the
current trees (section 1); pins carried from the verify lanes
without re-opening are attributed to them in place and stay
impl-time re-verification duties where noted (section 13).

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

- Committed HEAD is `d12477b` (`checkpoint/0.1.15`); VERSION is
  `0.1.15`; committed migrations end at
  `0041_cli_auth_challenges.sql` (verified by listing
  `crates/paperclip-db/migrations/`). Next free number is **0042**
  — **allocated to no slice in this phase** (section 3). The
  fresh-migrate pin lives at
  `crates/paperclip-db/tests/store.rs:963-982` (count 41, latest
  `0041_cli_auth_challenges`); it does NOT advance this phase.
- U1 substrate re-verified: create gate rejects every kind outside
  the four CORE kinds (`routes_mcp4.rs:2575-2580`,
  `routes_mcp4.rs:3270-3274` "unsupported interaction kind");
  per-kind dispatch at `routes_mcp4.rs:3350-3356` has no verdicts
  arm. The submit side already shipped: routes exist for create
  (`POST /api/issues/{id}/interactions`, `routes_mcp4.rs:112-115`
  area) and verdicts submit
  (`POST /api/issues/{id}/interactions/{interactionId}/verdicts`,
  `routes_mcp4.rs:144-147`); the unit matrix still pins the gap
  (`routes_mcp4.rs:6192`, `request_item_verdicts` → 422).
  `kind`/`payload` are unconstrained TEXT
  (`crates/paperclip-db/migrations/0011_issue_thread_interactions.sql:11,26`
  — opened). Phase-13 e2e verdicts coverage seeds rows by direct
  INSERT, bypassing create (`routes_phase13_issues.rs:900-928`
  `seed_interaction`, per result-3 verify lane — carried).
- U2 substrate re-verified: `NewIssue` has no blocked-by field
  (`crates/paperclip-db/src/lib.rs:490-499`), `create_issue`
  inserts the issue row only, no relations write
  (`lib.rs:1714-1775` — opened), and normal HTTP create exposes
  no `blockedByIssueIds` (`routes_issues.rs:516-526` construction
  — opened). The executor fallthrough records every unhandled
  effect type loud (`routes_decisions.rs:1595-1606` →
  `record_deferred_decision_effect`, `lib.rs:13812` area).
  Create-side draft validation already covers the full draft
  incl. `blockedByIssueIds` ≤100 + both-assignee rejection
  (`routes_decisions.rs:449-513` area — opened). Relations
  substrate exists (`0001_phase1.sql:218-230` `issue_relations`
  + unique `(company,issue,related,type)` — opened).
- U3 substrate re-verified: PATCH+DELETE routes exist;
  DELETE handler is the loud deferred 404
  (`routes_skills.rs:603-609`, opened, wording "Skill deletion
  is not available in the bounded skills slice"); the deferred
  assertion lives at `routes_skills.rs:2536-2542` (opened).
  Usage substrate exists: `desired_entry_for_skill`
  (`routes_skills.rs:1493-1540`, opened) over
  `list_agents` (`lib.rs:1574`), already used by fork-precheck
  (`routes_skills.rs:1555-1586`). Cascades exist
  (`0028_company_skill_widening.sql:9-55` — opened: versions/
  stars/comments CASCADE, `forked_from_skill_id` SET NULL);
  `heartbeat_runs` carries `status`/`finished_at`/
  `context_snapshot` TEXT (`0001_phase1.sql:290-319` area —
  opened). Catalog already lists `delete`
  (`crates/paperclip-server/src/lib.rs:1085-1089` area, summary
  still "delete-deferred" — INT duty, section 4).

## 2. Slice map (smaller chunk: three slices, DB lane first where needed)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| U1 | A (`routes_mcp4.rs`) | verdict-create reachability: `request_item_verdicts` becomes creatable via the existing create route | `issues-long-tail` (29), verdicts row | GO, **zero store change, no migration** |
| U2 | B (`routes_decisions.rs`) + L-DB | decisions `create_issue` effect executes; `NewIssue.blocked_by_issue_ids` carries draft `blockedByIssueIds` | decisions effects (T5 carry) | GO, no migration expected (section 5.2) |
| U3 | C (`routes_skills.rs`) + L-DB | skills DELETE executes behind protected + usage guards | company skills (DELETE row) | GO **only if** U14-2 ruling accepts the bounded protected guard; else stays deferred 404 (section 5.3, section 9) |

Execution order is binding: **L-DB implements the U2+U3 store ops
FIRST, alone** (section 4), and only then do Lane B and Lane C
start, each against landed signatures. A server lane whose store
ops have not landed reports BLOCKED-BY-LDB, never invents a local
stub store. **U1 needs zero store change, so Lane A may start
after this contract without waiting for L-DB** (result-3 PIN:
store consumes the new kind as-is, section 5.1 pin 4). Merge order at
INT: L-DB → A (U1) → B (U2) → C (U3) → INT catalog. Lane A runs
in parallel with L-DB/B/C; it touches no file any other lane
touches.

## 3. Migration ledger (pinned once; lanes never renumber)

**No slice in this phase ships a migration. 0042 stays free and
unallocated.** Fresh-migrate must still apply exactly
`0001`–`0041`; `store.rs:963-982` stays at 41/`0041` unchanged.

| Slice | Migration | Why none |
|---|---|---|
| U1 | none | `kind TEXT NOT NULL` carries no CHECK and `payload TEXT NOT NULL` is free-form (`0011_issue_thread_interactions.sql:11,26`); the new kind is a value, not a schema change (result-3 verified). |
| U2 | none expected | `issue_relations` + its unique edge index already exist (`0001_phase1.sql:218-230`); blocked-by edges are rows in an existing table. Only if impl-time verify proves a schema gap does 0042 open — by coordinator amendment BEFORE Lane B starts, never mid-lane. |
| U3 | none expected | Hard DELETE with existing FK cascades (`0028_company_skill_widening.sql:9-55`) and protected-pin reads over the existing `heartbeat_runs.context_snapshot` TEXT column (`0001_phase1.sql:290-319` area). Same amend-first rule if a gap is proven. |

If any impl lane hits a genuine schema need, it stops and reports
BLOCKED; the coordinator amends this ledger (allocating 0042) and
only then does L-DB proceed. Lanes never renumber, never shadow
a number, never edit a shipped migration. Postgres live proof
for `0006`–`0041` stays DEFERRED loud (section 6; no new number
extends the range this phase).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only** (ALL store
  ops for U2+U3, `NewIssue` field, NEW
  `crates/paperclip-db/tests/phase14_store.rs`). No server lane
  edits it. L-DB runs FIRST and alone for U2/U3 (section 2).
  Sole exception, mechanical and compiler-forced: when L-DB adds
  `blocked_by_issue_ids` to `NewIssue` (`lib.rs:490-499`), L-DB
  also fills `blocked_by_issue_ids: vec![]` at every existing
  construction site workspace-wide (34 `NewIssue {` hits at base
  incl. the struct def; e.g. the normal-create site
  `routes_issues.rs:516-526`). That fill is a one-line mechanical
  change with no logic; server lanes must not make it themselves
  (parallel-edit collision), and Lane B/C start only after it
  lands. Normal HTTP create gains NO `blockedByIssueIds` field
  this phase (`CreateIssueBody` unchanged).
- `crates/paperclip-server/src/lib.rs`, `main.rs`: **INT lane
  only**. INT's only expected edit is the skills catalog summary
  flip "delete-deferred" → "delete" (`lib.rs:1088` area) when U3
  ships; methods already include `delete`. U1/U2 add no route,
  so no catalog row changes for them. Any merge edit is INT's.
- Lane A: `src/routes_mcp4.rs` only; NEW tests
  `tests/routes_phase14_verdicts_create.rs`. Existing suites stay
  green except the section 8.1 flips.
- Lane B: `src/routes_decisions.rs` only; NEW tests
  `tests/routes_decisions_create_issue.rs`.
- Lane C: `src/routes_skills.rs` only; NEW tests
  `tests/routes_skills_delete.rs`.
- Shared/existing test files are edited ONLY where section 8.1
  lists a flip (`routes_phase13_chat_decisions.rs` create half,
  `routes_mcp4.rs:6192` unit case, `routes_skills.rs:2536-2542`
  inline case). No lane edits another lane's new test file.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs with
  `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 U1 — verdict-create reachability (Lane A, zero store change)

Upstream-verified shape (this contract opened
`packages/shared/src/validators/issue.ts:2071-2163`): item schema
`id`/`label` trim 1..120, `description` trim ≤500 nullable,
`previewMarkdown` raw ≤20000 nullable, `href` nullable,
`attachmentId` guid nullable, `target` nullable, `qualityReview`
optional (`:2071-2080`); payload `version=1`, `prompt` trim
1..1000, `detailsMarkdown` raw ≤20000 nullable, `items` 1..=200
(limit `constants.ts:371-372`, per result-3), `verdicts` enum
2..=3 default `[approve,reject]`, `requireReasonOn` enum ≤3
default `[reject]`, `reasonLabel` trim 1..160, `allowBulkApprove`
default true, `supersedeOnUserComment` optional, `target`
nullable (`:2082-2106`); superRefine unique item ids, unique
verdicts incl. approve+reject, unique `requireReasonOn` ⊆ enabled
(`:2107-2163`). No per-item `required` field exists upstream —
completeness is "every payload item verdicted" (result-3).

Pins (result-3 PIN, carried verbatim in substance):

1. Widen the gate: `CORE_KINDS` (`routes_mcp4.rs:2575-2580`)
   `[4]`→`[5]`, add `"request_item_verdicts"` (keep the const
   name); add the dispatch arm in `parse_create`
   (`routes_mcp4.rs:3350-3356`):
   `"request_item_verdicts" => validate_request_item_verdicts(&mut payload)?`.
   `default_continuation` catch-all already yields
   `wake_assignee`, matching upstream — no change. Common fields
   (resolverPolicy canonicalization + legacy aliases
   `:3275-3293`, continuation enum `:3294-3309`, mutually
   exclusive addressees `:3310-3328`, `idempotencyKey` ≤255
   `:3329-3345`, title ≤240/summary ≤1000 `:3366-3367`) apply
   unchanged; default resolver `anyone`/inherited already
   matches upstream (result-3: service default table). Add NO
   `expiresAt` input and NO per-item `required` field.
2. New `validate_request_item_verdicts(&mut Value)` mirroring
   the upstream payload schema above with the existing CORE-lite
   helpers (result-3: stored verbatim + named defaults only,
   null = absent, unknown fields pass): `p_version_one`; `prompt`
   req-trimmed 1..=1000; `detailsMarkdown` absent/null ok else raw
   ≤20000; `items` req array 1..=200, each object with unique
   req-trimmed `id` 1..120, req-trimmed `label` 1..120,
   `description` opt-trimmed ≤500 nullable, `previewMarkdown`
   raw ≤20000 nullable, `href` nullable with the existing href
   predicate (result-3: `validate_target` href rule), `attachmentId`
   opt-guid, per-item `target` nullable via existing shape-only
   `validate_target` (`routes_mcp4.rs:3019` area); `verdicts`
   absent → insert `[approve,reject]`, else 2..=3 unique enum
   MUST contain approve AND reject; `requireReasonOn` absent →
   insert `[reject]`, else ≤3 (empty ok) unique ⊆ enabled;
   `reasonLabel` opt-trimmed 1..160 nullable; `allowBulkApprove`
   default-insert true; `supersedeOnUserComment` default-insert
   false (stored only — no comment-supersede consumer exists for
   ANY kind, deferred register); payload-level `target` nullable
   via `validate_target`.
   **`qualityReview`: if ANY item carries a non-null
   `qualityReview` → loud 422** ("quality review binding is not
   supported"). Deliberate deviation (result-3 PIN 2, U14-1):
   upstream binds it and forces human_only; Rust has zero
   quality-review substrate, so accepting would create unbound
   quality-gate rows = fake success. Unknown other fields pass
   through unvalidated per CORE-lite precedent.
3. Companion read/write shapes (required, tiny): (a)
   `administrative_outcome` (`routes_mcp4.rs:2664-2676`) gains a
   verdicts arm `{version:1,outcome:"issue_closed",complete:false,items:[]}`
   — without it, a pending verdicts row on a terminal issue
   presents a malformed result the moment U1 makes such rows
   creatable. (b) `flip_stale_targets` (`routes_mcp4.rs:731`
   area, kind IN-list currently confirmation kinds only) adds
   `"request_item_verdicts"` for the PAYLOAD-level target only,
   emitting `{version:1,outcome:"stale_target",complete:false,items:<existing result items or []>,staleTarget:target}`;
   per-item targets stay OUT (result-3; store documents no
   submit-time stale expiry, per result-3 `lib.rs:8493-8499`
   carry). Do NOT add a current-revision snapshot check at
   create — Rust confirmation create is shape-only by recorded
   deviation (result-3), and upstream's in-tx current check
   stays deferred uniformly (U14-4).
4. Store impact: **none** — this is why Lane A need not wait for
   L-DB. `kind` TEXT has no CHECK (`0011:11`); the shipped
   verdicts submit path already consumes `payload.items[].id`,
   `payload.verdicts` (default approve|reject), `requireReasonOn`
   (default reject) and writes `{version,outcome:resolved,complete,items}`
   (result-3: `lib.rs:4946-5008,8557-8721` carries). Create-time
   defaults are still inserted (pin 2) so stored = returned and
   idempotency deep-equal holds.
5. Gates (unchanged, inherited by widening the kind set — result-3
   PIN 5): cross-company 404 via `load_issue`; agent write gate
   403 board-or-assignee before oracle checks; self/cross-company
   `addresseeAgentId` 422; `sourceCommentId`-on-issue 422;
   `sourceRunId` run-token/company tightening 422; idempotent
   replay 201 before the terminal guard, conflicting key 409;
   closed issue 409. Accept/reject on the verdicts kind stay loud
   422 (result-3: `routes_mcp4.rs:4324,4371` carries).
6. Tests (NEW `tests/routes_phase14_verdicts_create.rs`,
   oneshot + temp SQLite): (a) e2e HTTP chain replacing seeding
   for this path — board create minimal valid verdicts → 201
   pending, `wake_assignee`, defaults inserted; partial submit →
   200 `complete:false`; reject-without-reason → 422; reject with
   reason → 200 `complete:true`, items in payload order;
   assignee-agent (run-token) create → 201. (b) Shape refusals
   422: version≠1, prompt blank/>1000, detailsMarkdown >20000/
   non-string, items missing/empty/201, dup item id, id/label
   bounds, description >500, previewMarkdown >20000, href
   `//evil`/`javascript:`/>2000, non-guid attachmentId, bad
   per-item/payload target, verdicts `[]`/len1/len4/dup/
   `[approve]`/`[reject,defer]`/unknown, requireReasonOn
   dup/len4/unknown/not-enabled, reasonLabel >160, non-bool
   allowBulkApprove/supersedeOnUserComment, any `qualityReview`.
   (c) Boundary OK: items=200, `[approve,reject,defer]` +
   requireReasonOn `[defer]`, requireReasonOn `[]`. (d)
   Idempotency: same key+body replay 201 same id; same
   key+different items 409. (e) Cross-company 404, other-company
   addressee/run 422, non-assignee 403, anon 401. (f) Closed
   issue create 409; terminal-issue GET presents expired +
   `{outcome:issue_closed,complete:false,items:[]}`. (g)
   Regression: seeded Phase-13 verdicts submit suite
   (`routes_phase13_issues.rs`, result-3 `:953-1206` carry) stays
   green byte-identical; accept/reject on verdicts kind still 422.

### 5.2 U2 — decisions create_issue effect (Lane B; L-DB first)

Upstream-verified (this contract opened
`server/src/services/decisions.ts:550-556`): the create call is
`parent = draft.parentId ?? target.id`,
`project = draft.projectId ?? target.projectId`,
`goal = draft.goalId ?? null`,
`blockedByIssueIds = draft.blockedByIssueIds ?? []`,
`createdByUserId = decidedBy`, `actorRunId = originRunId`, result
`{issueId}` (`:552-556`); strictly inside the claim-once tx
(result-1: `decisions.ts:411-441` carry). Rust today: deferred
fallthrough (`routes_decisions.rs:1595-1606` — opened) →
`failed`/`deferred_effect_type` (`lib.rs:13812` area). Draft
validation + snapshots already handle the full draft incl.
blockers (`routes_decisions.rs:449-513` — opened; target-id
collector `:349` area per result-1).

What it adds, plainly (result-1): under the standing D12-4/D13-8
board-only divergence (no origin intersection, no decider
`tasks:assign` substrate — U14-3), a board click on an agent-
authored signed decision now CREATES a new issue with
agent-chosen title/description/parent/project/goal, optional
assignee, and blocked-by edges. Mitigations that exist: signed
spec verified at decide, board-only decide, nil-identity 401
guard, create-time snapshot existence gate (result-1 carries).

Pins (result-1 PIN, carried verbatim in substance):

1. `NewIssue` substrate (L-DB, `lib.rs:490-499`): add
   `blocked_by_issue_ids: Vec<Uuid>` (the Rust field for draft
   `blockedByIssueIds`); mechanical `vec![]` fills at every
   existing site per section 4. Normal HTTP create unchanged.
   Refactor `create_issue` (`lib.rs:1714-1775`) around a shared
   in-tx helper (helper name is L-DB-internal, not cross-lane):
   validate refs on the tx conn (project/goal/parent/agent
   same-company as today `:1721-1728`, plus EACH blocker
   same-company), dedupe blockers (unique index
   `0001_phase1.sql:218-230` — opened), self-check
   blocker ≠ new id, cycle walk mirroring upstream
   `syncBlockedByIssueIds` (result-1: `issues.ts:7733-7792`
   carry; unreachable for a fresh id, pinned for parity/reuse) —
   refusal writes NO rows. Allocate the number IN tx (tx variant
   of `allocate_issue_number`, result-1 `lib.rs:713-727` carry;
   the pool retry loop `:1731-1774` need not survive inside the
   helper), insert the issue, then relation rows
   `(blocker → newId, 'blocks', created_by_agent_id NULL,
   created_by_user_id = creator/decider)` mirroring the
   resolve_blocker reinsert (`lib.rs:9140-9198` area — opened
   result tail `:9185-9200`). Public `create_issue` wraps the
   helper in its own tx; both-assignee `Conflict` (`:1715-1719`)
   kept.
2. Store op (L-DB FIRST, exact cross-lane signature; mirrors
   `execute_decision_assign_effect` `lib.rs:13633-13648` —
   opened — and `execute_decision_resolve_blocker_effect`
   `:9054` area):
   `execute_decision_create_effect(&self, decision_id: Uuid, effect_index: i64, company_id: Uuid, target_issue_id: Uuid, title: &str, description: Option<&str>, parent_issue_id: Option<Uuid>, project_id: Option<Uuid>, goal_id: Option<Uuid>, assignee_agent_id: Option<Uuid>, assignee_user_id: Option<&str>, blocked_by_issue_ids: &[Uuid], decided_by_user_id: &str, origin_run_id: Uuid, expected_updated_ats: Option<&[(Uuid, &str)]>, activity_details: &Value) -> StoreResult<Value>`
   Steps, ONE tx (result-1 PIN 2): load decision in-company
   (NotFound if absent); `decision_execution_claim` (`lib.rs:13148`
   area, result-1 carry) — terminal row replays as-is; read the
   target row company-scoped for the project fallback + ALL
   referenced rows (target, effective parent, every blocker) —
   any missing/cross-company → finish `failed`/
   `invalid_effect_reference`, NO issue created (do NOT copy
   resolve_blocker's foreign-id no-op leniency; blockers are
   direct refs); strict: if `expected_updated_ats` is `Some`,
   compare EVERY referenced row's `updated_at`
   (seconds-normalized, result-1 `lib.rs:9115-9117` carry) vs
   its snapshot — the executor's current TARGET-ONLY check
   (`routes_decisions.rs:1417-1426` area) is INSUFFICIENT here;
   any mismatch → finish `skipped`/`target_changed`, no issue.
   Lenient (`None`): no stamp checks. Assignee shape: neither/
   agent-only/user-only valid (create allows 0 — differs from
   assign's xor); agent must exist in-company else `failed`/
   `invalid_effect_reference` (mirror assign result-1
   `lib.rs:13733-13760` carry); user assignee = non-empty
   trimmed string as-is. Defaults: parent `draft ?? target.id`;
   project `draft ?? CURRENT target.project_id`; goal
   `draft ?? null`; description `draft ?? null`; priority
   `Medium` (draft has no priority field; pinned by inference
   from the normal-create default, result-1 carry — see U14-6);
   title verbatim (no interpolation on create). Insert via
   pin-1 helper in the same tx + relations; finish `executed`
   with result exactly `{"issueId": "<new id>"}`; the execution
   row's `target_issue_id` stays the SIGNED target, not the new
   id. Activity via the existing decision-finish path.
3. Executor arm (Lane B, BEFORE the other-fallthrough at
   `routes_decisions.rs:1595`): parse the draft leniently like
   the assign/resolve arms — title required non-empty;
   description `Option<String>`; parent/project/goal
   `Option<Uuid>` (null/absent → fallback/default);
   `assigneeAgentId Option<Uuid>`, `assigneeUserId`
   trimmed-non-empty option; `blockedByIssueIds` `Vec<Uuid>`
   ≤100 (absent → `[]`). Valid shape → pin-2 op with the
   multi-ref expected-stamp map when strict (snapshots already
   stored at create for all referenced ids, result-1
   `routes_decisions.rs:886-911` carry). Any drift (both
   assignees, bad UUID, blockedBy >100/non-array, missing
   title) → `record_deferred_decision_effect('create_issue')`
   loud row, exactly the assign-invalid pattern (result-1
   `routes_decisions.rs:1520-1531` carry). No comment field
   exists on the create draft — no comment insert.
4. Idempotency: NO issue-create idempotency-key substrate
   (result-1 verified) — claim-once covers replay: claim +
   issue + relations + executed finish commit atomically;
   replay returns the terminal row with the same `issueId`,
   zero duplicates. Upstream's `decision-effect:{id}:{index}`
   key is redundant under its own claim — recorded bounded
   divergence, intentional (result-1 PIN 4).
5. `cancel_issue_tree` stays OUT (section 6): needs signed
   descendant-set validation + collector + per-child asserts
   (result-1: `decisions.ts:449-569` carry). Its deferred loud
   row stays byte-identical.
6. Tests (NEW `tests/routes_decisions_create_issue.rs` + L-DB
   store tests in `phase14_store.rs`; result-1 matrix): happy
   default `{title}` only → executed `{issueId}`, parent=target,
   project=target's, goal NULL, unassigned, priority medium, no
   relations; explicit parent/project/goal/description honored;
   blockedBy `[b1,b2]`+dup → exactly 2 deduped relation rows
   (`created_by_user_id=decided_by`, agent NULL); assignee
   variants agent-only/user-only/neither all executed;
   both-assignees HTTP → 422 (existing), seeded drift → deferred
   row, NO issue; missing/cross-company agent → `failed`/
   `invalid_effect_reference`, no issue; strict-stale target /
   BLOCKER / parent → `skipped`/`target_changed`, no issue
   (multi-ref pin), lenient stale → executed; missing target or
   blocker at execute (seeded) → `failed`, no issue;
   cross-company blocker seeded → `failed`, no relations (NOT
   resolve_blocker no-op semantics); replay → same row/issueId,
   exactly ONE new issue; nil-identity board key → 401;
   decided row carries signed target + `{issueId}` only +
   activity logged; store-helper self-block defense unit.

### 5.3 U3 — skills DELETE (Lane C; L-DB first; gated on U14-2)

Upstream-verified (this contract opened
`server/src/services/company-skills.ts:7494-7558`): `assertUnused`
checks protected FIRST (422 while an active/recovering run may
need the skill), then agent usage (422 naming sorted agents)
(`:7499-7507`); re-checked inside the tx (`:7534`); hard
`tx.delete` (`:7552`); filesystem quarantine is managed-source
only (`:7545-7550`, restored on tx failure) — Rust skills are
DB-only, so no quarantine applies (result-2). Route answers 200
with the deleted row (result-2: `routes/company-skills.ts:1733-1772`
carry). Rust today: route wired to the loud deferred 404
(`routes_skills.rs:603-609` — opened).

**Ship gate:** exact upstream protected parity is a FIRM DEFER
(result-2 unresolved): Rust has no writer/reader of
`context_snapshot.skillVersions` pins, no
`controller_lease_expires_at` column, no `native_run_finalizations`
/ `environment_leases` tables, no `runner_profile_json` legacy
path (result-2 grep carries). The pin below is a bounded
fail-closed approximation. **Lane C starts only after the
coordinator records the U14-2 ruling accepting the approximation;
if the ruling is "defer", U3 does not ship, the 404 at
`routes_skills.rs:603-609` stays, and no flip in section 8.1
for skills applies.** Deferring is a valid close-out outcome.

Pins (result-2 PIN, carried verbatim in substance):

1. Protected guard FIRST (bounded, fail-closed): block 422
   `Cannot delete skill "<name>" while an active or recovering
   run may still need it.` if any `heartbeat_run` in the company
   has status NOT IN (`succeeded,failed,timed_out,cancelled,interrupted`)
   OR `finished_at IS NULL`, AND its `context_snapshot.skillVersions`
   is absent/not-object, OR any pin value is non-string/non-UUID,
   OR any pin ∈ the skill's `company_skill_versions` ids.
   Terminal + finished runs never block. `is_current` does not
   exist in Rust and is NOT the rule (result-2: upstream rule is
   run-pinned versions only). The operative branch today is
   missing-pins (no Rust writer exists); the intersection branch
   is defensive.
2. Usage guard SECOND: agents in the company whose
   `adapter_config.paperclipSkillSync.desiredSkills[]` match the
   skill via `desired_entry_for_skill` (`routes_skills.rs:1493-1540`
   — opened) over `list_agents` (`lib.rs:1574`). Non-empty → 422
   `ApiError::validation` (error.rs validation → 422, body
   `{error}` only — opened `error.rs:3-5,49-51` area) with sorted
   agent names embedded in the message (upstream wording,
   `company-skills.ts:7505` — opened). Recorded divergence
   (U14-5): upstream's 422 `details` object
   (`{skillId,skillKey,usedByAgents}`) cannot ride Rust
   `Validation`. Recorded safe-direction divergence (result-2):
   `desired_entry_for_skill` also matches slug/last-segment/id,
   upstream canonical-key-only — may false-positive block a
   delete, never false-allow one.
3. Store ops (L-DB FIRST, exact cross-lane signatures):
   `delete_company_skill(&self, company_id: Uuid, skill_id: Uuid) -> StoreResult<Value>`
   (fetch-then-DELETE-then-return-row, mirroring
   `update_company_skill_subset` `lib.rs:16498` area — opened;
   `get_company_skill` at `lib.rs:9341` area for the 404 check)
   and
   `heartbeat_skill_protected_pins(&self, company_id: Uuid) -> StoreResult<Option<Vec<String>>>`
   where `None` = a non-terminal/unfinished run exists whose
   pins are absent/malformed (fail-closed unknown → block), and
   `Some(pins)` = every non-terminal/unfinished run had a
   parseable `skillVersions` object, `pins` collects all its pin
   values (route intersects with `list_skill_versions`,
   `lib.rs:15986` area). Semantics: hard DELETE of the row only
   (no FS quarantine, no tombstone — result-2: no `deleted_at`
   on `company_skills`); cascades fire via FK
   (`0028:16,29,44` stars/comments/versions CASCADE,
   `forked_from_skill_id` SET NULL; responsibility links per
   result-2 `0023` carry). No advisory-lock/slug-change race
   guard (upstream `:7530-7534`) — bounded divergence, recorded:
   sequential guard-then-DELETE in one store op on SQLite.
4. Route (Lane C replaces `skill_delete_absent`,
   `routes_skills.rs:603-609`): `resolve_skill` → protected 422
   → usage 422 → delete → `log_skill_activity_async` (existing
   `routes_skills.rs:831` area, result-2 `:1448-1460` carry)
   `company.skill_deleted` `{slug,name}` → 200 pre-delete row.
   Gate: `require_company_board` (`routes_skills.rs:146` area —
   grep-verified; result-2 cite `:144-149`) stands; the
   `skills.remove` policy evaluate is NOT wired (section 6,
   D13-8/D12-3 carry). Folder-file DELETE (`delete_skill_file`)
   is untouched.
5. Tests (NEW `tests/routes_skills_delete.rs`; result-2 matrix):
   (1) in-use 422: agent desiredSkills=[skill.key] → board
   DELETE 422 naming the agent, row intact; clear desiredSkills
   → 200. (2) protected 422: running + `finished_at NULL` run
   (snapshot absent / pinning version / malformed pin) → 422
   even with zero usage; set `succeeded`+`finished_at` → delete
   proceeds. (3) clean cascades: skill with star+comment+
   version+responsibility link+fork child → 200 returns
   pre-delete row; GET 404; child survives with
   `forkedFromSkillId=null`; link/versions/stars/comments gone;
   second DELETE 404. (4) folder-prefix file delete + SKILL.md
   422 unchanged, sibling skill files intact. (5) gate:
   same-company agent DELETE 403, cross-company 404, anon
   unauthorized per `require_company_board` precedent.

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane that
cannot honour the envelope reports BLOCKED, never invents a
success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions `cancel_issue_tree` | existing `failed`/`deferred_effect_type` rows stay byte-identical (`routes_decisions.rs:1595-1606` fallthrough; Phase-13 row `phase13-contract:979`) | descendant collector + signed descendant set + per-child asserts (result-1) |
| Issues resolve-from-comment (`POST …/interactions/:id/resolve-from-comment`) | absent 404 (ADJ-2 carry; inventory `phase11-inventory.md:1410`) | conversation-columns + relayed-identity substrate (`BACKLOG.md:34`) |
| D13-8 policy substrate (decisions authority: origin intersection + decider `tasks:assign`; skills `skills.remove` policy evaluate) | board-only pins stand in U2/U3; `skills.remove` known to the evaluator but NOT wired in routes (result-2 carry) | owner policy-substrate decision (U14-3) |
| Skills rename | absent per Phase-12/13 pins (loud 404/422 as today) | skills rename slice + usage substrate beyond U3 |
| Skills import-install (+ policy gate) | absent/deferred loud as today | import substrate + D7 ruling (Phase-13 row `:977` carry) |
| Skills DELETE exact protected parity (pin reader/writer, lease/finalization/lease tables, legacy runner path, advisory lock) | bounded fail-closed approximation only (5.3 pin 1); if U14-2 rules "defer", DELETE stays loud 404 (`routes_skills.rs:603-609`) | run-pin substrate slice (result-2 pieces 1–5) |
| Verdicts `qualityReview` binding | create → loud 422 when any item carries non-null `qualityReview` (5.1 pin 2) | required-quality-review substrate (U14-1) |
| Verdicts current-target snapshot check at create + per-item stale targets + comment-supersede consumer + chat-publication consumer | shape-only validation (uniform with confirmation); payload-level stale flip only (5.1 pin 3); rows never stale-expire at submit (result-3 carry) | snapshot/conversation substrate (U14-4) |
| Decisions issue-create idempotency-key table | claim-once only (5.2 pin 4) — bounded divergence, intentional | only if a second create path appears |
| Postgres live proof `0006`–`0041` | deferred loud (D13-7 carry; range unchanged — no 0042 this phase) | owned instance only |

Not in this phase and not re-decided here: chat management
remainder, access Tier C/OAuth-AS, secrets remainder, issues
deferred families, plugin registry — all stay as registered in
`BACKLOG.md:34`.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers below
VERBATIM to `docs/plans/2026-12-09-phase11-inventory.md` at
close-out (this lane edits ONLY this contract file; the append
must be mechanical). Reclassification applies per landed slice
on verification, never on merge alone. U3's row applies only if
U3 ships (U14-2); if U3 defers, append the "U3 not shipped"
variant note instead — coordinator records which variant landed.

<!-- BEGIN Phase 14 addendum (verbatim) -->
### 11. Phase 14 addendum (2026-12-09-phase14-contract)

| Slice id | Routes | Phase-14 classification |
|---|---|---|
| issues-long-tail — verdict-create reachability (U1) | 0 new (existing `POST /api/issues/{id}/interactions`) | PRESENT verdicts create DIVERGENT-BOUNDED (shape-only target, `qualityReview` loud 422, payload-level stale flip only, no current-revision check); seeded Phase-13 submit suite unchanged |
| decisions effects — create_issue (U2) | 0 new (existing decide/execute path) | PRESENT DIVERGENT-BOUNDED (board-only authority carry D12-4/D13-8, multi-ref strict, claim-once idempotency, priority Medium inference); cancel_issue_tree deferred loud unchanged |
| company skills — DELETE (U3) | 0 new (existing catalogued DELETE, was deferred-404) | PRESENT DIVERGENT-BOUNDED (board-only gate, bounded fail-closed protected guard, 422 message-embedded names, no FS quarantine/advisory lock); rename/import-install/policy gate ABSENT-FEASIBLE deferred loud unchanged |

<!-- END Phase 14 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 14)

Coordinator runs gates at close-out; lanes keep tests green and
do NOT commit. Every lane runs with `CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **948 tests enumerated, 0
   failed** (`BACKLOG.md:33`; `--list` count reported
   alongside). Final = 948 + new tests − flipped assertions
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
   `crates/paperclip-db/src/lib.rs` touched by L-DB only
   (plus its section-4 mechanical `NewIssue` fills);
   `routes_mcp4.rs` Lane A only; `routes_decisions.rs` Lane B
   only; `routes_skills.rs` Lane C only; server
   `lib.rs`/`main.rs` INT only; adapters files untouched;
   upstream tree untouched; each lane's diff confined to its
   section-4 files (plus its NEW test files and section 8.1
   flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

- **U1 verdict-create**: `routes_mcp4.rs:6192` unit-matrix case
  (`request_item_verdicts` + `{"version":1}`) stays 422 but the
  reason changes unsupported-kind → missing prompt/items
  (relabel/repin only). End-to-end: valid-kind verdicts create
  flips 422 → 201 (covered in Lane A's NEW test file). Every
  other assertion in that matrix STAYS.
- **U2 create_issue**: ONLY the create half of
  `decisions_create_and_cancel_effects_stay_deferred_loud`
  (`routes_phase13_chat_decisions.rs:1069-1097` — opened):
  `create_issue` → executed `{issueId}` assertions. The
  `cancel_issue_tree` half inside the same test STAYS deferred,
  byte-identical (`failed`/`deferred_effect_type`). Splitting
  the fn into create-executed + cancel-deferred is allowed;
  cancel assertion values must not change. All other decisions
  assertions (assign/comment/status/resolve_blocker) STAY.
- **U3 skills DELETE (only if U3 ships)**: the inline deferred
  assertion at `routes_skills.rs:2536-2542` flips from deferred
  404 to the pinned-semantics outcome for that fixture (200
  clean, or the applicable guard 422 — Lane C pins which from
  the fixture, never deletes the assertion). INT catalog
  summary "delete-deferred" → "delete" (`lib.rs:1088`) lands
  with it. If U3 defers (U14-2), NEITHER flip applies.
- **No migration flip**: `store.rs:963-982` stays 41/`0041`.
- Everything else stays green byte-identical, including the
  seeded verdicts submit suite in `routes_phase13_issues.rs`
  and the folder-file/skills-write suites. NEW tests required
  per slice: U1 (`routes_phase14_verdicts_create.rs`), U2
  (`routes_decisions_create_issue.rs` + `phase14_store.rs`),
  U3 (`routes_skills_delete.rs`). A flip not listed here fails
  the gate even if intended — amend this contract first.

## 9. Open decisions (loud; lanes never resolve)

- U14-1 — Verdicts `qualityReview` (result-3): pin 5.1.2 rejects
  binding-bearing items loud 422 as a deliberate deviation from
  upstream acceptance. Alternative (shape-validate + pass
  through) was rejected by the verify lane because it would
  create unbound quality-gate rows = fake success. Owner/
  coordinator confirms the rejection, or funds the
  required-quality-review substrate slice. Lane A does not
  re-decide.
- U14-2 — Skills DELETE protected approximation (result-2):
  exact parity needs five missing substrate pieces (pin
  reader/writer, lease columns/tables, legacy runner path).
  Coordinator rules BEFORE Lane C starts: accept the bounded
  fail-closed approximation (5.3 pin 1) and ship U3, or defer
  U3 whole (404 stays). No silent middle path.
- U14-3 — D13-8/D12-4 authority carry (result-1): U2 widens the
  board-only + signed-spec divergence (agent-authored decision
  can spawn + assign + wire blockers on board click; no origin
  intersection, no decider `tasks:assign`). Coordinator records
  the choice before Lane B starts (parity would defer U2).
  Same substrate gates the unwired `skills.remove` policy
  evaluate in U3. Lanes do not re-decide.
- U14-4 — Verdicts current-target checks (result-3): Rust
  create is shape-only for ALL kinds (recorded confirmation
  deviation); upstream's in-tx current-revision check + submit-
  time stale expiry stay deferred uniformly. Parity is a
  larger substrate task, explicitly out of U1.
- U14-5 — 422 details body (result-2): upstream skills-guard
  422s carry a `details` object; Rust `ApiError::Validation`
  carries `{error}` only (`error.rs:3-5` area — opened). U3
  embeds names in the message. Accept the divergence, or fund
  an error-shape change (INT-owned, affects every lane) by
  amendment before Lane C starts.
- U14-6 — create_issue priority inference (result-1): draft
  carries no priority upstream; pin 5.2.2 uses `Medium` by
  inference from the normal-create default. Coordinator
  confirms or records a different default by amendment.

## 10. Research-lane gaps carried (not hidden)

All three verify results were read in full (every handoff part)
and are cited per slice above. Items the verify lanes left open
— NOT hidden, NOT waived — are binding impl-time re-entry checks
for the implementing lane:

- U1 (result-3 unresolved): upstream
  `getIssueDocumentTargetSnapshot`/`getIssueAttachmentTargetSnapshot`
  and `bindQualityReview` bodies not opened — the shape-only pin
  rests on the Rust confirmation precedent + zero Rust quality
  substrate (grep no hits), not on upstream snapshot internals.
  Upstream `acceptInteraction` switch beyond its opened range
  not read (irrelevant to creatability; verdicts-kind
  accept/reject 422s stand). Chat-publication and
  user-comment supersede consumers for verdicts rows absent in
  Rust — not verified whether a separate lane owns them;
  Lane A records them in the deferred register, does not invent
  consumers.
- U2 (result-1): verify lane reported NO unresolved items.
  Impl-time duty remains: copy upstream cite lines at build
  time if Lane B needs a body result-1 only carried (e.g.
  `syncBlockedByIssueIds` cycle walk details).
- U3 (result-2 unresolved): exact-parity protected pieces
  enumerated in 5.3 ship gate; 422-details divergence (U14-5);
  loose `desired_entry_for_skill` matching (safe direction,
  noted in PR); no advisory-lock race protection.

No slice above claims evidence it does not cite. Amendments to
this contract (0042 allocation, U14 resolutions, flips) are
coordinator-owned and recorded loud before the affected lane
starts.
