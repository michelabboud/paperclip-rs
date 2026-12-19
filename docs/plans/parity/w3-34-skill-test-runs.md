# W3-34 — Skill test runs: create/cancel/delete execution substrate

Wave-3 plan. Research: workflow lanes A–F + synthesis (2026-12-09,
TS `paperclip@33d3628`, Rust `@386dab1`). Depends on W3-33 (0080
fixtures). Next migration: **0081**.

## Scope (substrate-only, execution bridge deferred loudly)

Build: migration 0081 (`company_skill_test_runs` 24 cols + `issues.harness_kind`),
store ops (create-with-supersede in one tx, find projections, mark-running,
complete, cancel-complete, soft-delete, prune), and the three routes
(create 201 / cancel 200 / delete 200) with full TS gate chain, validation,
harness-issue creation, and wake enqueue after commit.

**Deferred (named follow-up, stated in 0081 header):** completion bridge —
checkout→`running` hook, issue-done→`succeeded` mapping, heartbeat-finalize
outcome mapping, native-committer equivalent, pinned-files delivery and
`skill_test` JWT scope. Store ops for mark-running/complete/prune ARE built
and tested but no caller wires them yet; woken runs execute via the existing
dispatcher but stay `queued` until cancellation. Do not claim execution parity.

## Frozen decisions (synthesis Q1–Q12)

1. **Q1(a)** Add `issues.harness_kind TEXT` + `issues_company_harness_kind_idx`
   in 0081 (TS 0137 parity).
2. **Q2(b)** Dedicated store tx op `create_skill_test_run_tx`: raw harness-issue
   INSERT (column list copied from `create_issue_in_tx`) + supersede + run
   INSERT in ONE tx. Rollback replaces TS cleanup-on-failure (observable
   equivalent: no issue, no run, no wake). `NewIssue` untouched.
3. **Q3(a-adapted)** Wake enqueue AFTER commit in the route handler via
   `Store::enqueue_wakeup(cid, agent, Some(issue), "assignment", Some("system"),
   payload, None, actor…)`; payload `{issueId, skillId}` plus TS context keys
   as pinned by routines precedent. Enqueue failure propagates (500), row
   persists (TS parity).
4. **Q4** Substrate-only (§Scope).
5. **Q5 hybrid** Pin (`skillVersionId`) → `get_skill_version` scoped
   company+skill, missing → 404 `Skill version not found`. No pin → reuse
   `skill.current_version_id`; absent → `create_skill_version_snapshot`
   label `Auto version for test run`. Zero-files 422: **diverged** (Rust
   snapshot falls back to single-file inventory; recorded).
6. **Q6(a+)** Board fence + `assert_skill_import_authorized("skills.test",…)`
   + `tasks:assign` permission gate reproducing TS 403
   `Missing permission: tasks:assign`. Agents remain board-fenced
   (W3-33 divergence precedent). `tasks:assign` is permission-level in Rust
   (no per-issue resource decide); recorded.
7. **Q7 TS order:** `:skillId` param gate (404 skill) → create-body validation
   (400) → board fence → `skills.test` policy → (cancel/delete: scope load)
   → `tasks:assign` → conditional `project:read` (create only, when skill
   `access_source_id` set; failure 403 `Choose an agent with access to this
   skill's project.`) → service. Nonexistent run under cancel: `tasks:assign`
   decision still runs before 404 (403-before-404 parity).
8. **Q8(a) parity retention:** `retentionDays = 7` hardcoded (route passes
   none); expiry stamped only by supersession; prune op built, no caller.
   Supersede WHERE has **no `deleted_at` filter** (TS parity, recorded).
9. **Q9** Minimal inline projections (`find_skill_test_run_for_cancel`
   live+not-superseded; `find_skill_test_run_for_delete` live-only). No
   `harness_project_id` column (that W3-35 pin does not exist in TS).
10. **Q10(a)** `visibility='private'` + `projectId` only when the conditional
    project-binding loop found a project; else issue defaults.
11. **Q11** Exact TS strings preserved (`Paused agents cannot run skill
    tests.` 422, `Test input content cannot be empty.` 422,
    `Cancel the run before deleting it.` 422, bare `{error}` 404 bodies,
    `Cancelled by operator`, `Superseded by newer run`). `Failed to persist
    skill test run` unreachable in single-tx design → internal error 500
    (recorded divergence). Rust cancel-run error string differs from TS
    `Cancelled by skill test run request` → store `cancel_run` message kept,
    divergence recorded.
12. **Q12(a)** No status CHECK (parity); reads normalize unknown status →
    `queued`. `agent_config_snapshot` stored TEXT JSON, field-for-field per
    `snapshotAgentConfig` (model fallback chain, `assignedSkills` from
    `paperclipSkillSync`, instructionsRef chain), non-object → `{}`.

## Response shape

`CompanySkillTestRun` camelCase: row fields + `cost{costCents,inputTokens,
cachedInputTokens,outputTokens}` (via `issue_cost_summary`) + `taskExpired`
(`harnessIssueDeletedAt != null`). Status normalized. Eight timestamps as
stored TEXT. `templateId` stores built-in sentinel verbatim; all-null
template cols = "No template".

## Steps (each with its check)

1. **Migration 0081** `crates/paperclip-db/migrations/0081_skill_test_runs.sql`
   + register in `lib.rs` migrations list; update `phase13_store.rs` count
   80→81. *Check:* applies on fresh DB (`--test phase13_store` green);
   columns/indexes/FKs match TS 0137+0138+0139 exactly; header carries the
   loud deferral.
2. **Store ops** in `lib.rs` (`SkillTestRunRow`, `NewSkillTestRun`,
   create/find/mark-running/complete/cancel-complete/soft-delete/prune +
   cost hydration helper). Create tx: issue INSERT → supersede (bucket:
   `input_id = ?` or `IS NULL`, `superseded_at IS NULL`) → run INSERT.
   *Check:* new `crates/paperclip-db/tests/skill_test_runs_store.rs` —
   create round-trip w/ stamps, supersede semantics (active→cancelled +
   error coalesce + expiry; terminal keeps status), mark-running CAS,
   complete CAS + terminal-noop + superseded-filtered, cancel-complete,
   delete terminal-only path at store level, prune stamps
   `harness_issue_deleted_at` only, UNIQUE(company,issue) enforced.
3. **Server routes** new `routes_skill_test_runs.rs` (reuse
   `skill_param_gate` from fixtures, made `pub(crate)`; reuse
   `BUILT_IN_TEMPLATE_ID`/`built_in_template`): validation (create schema
   incl. snapshot all-null-xor refine message verbatim, unknown keys
   stripped), gate chain per Q7, service logic (agent/input/version/template
   resolution, snapshot compose, placeholder validate+render, description
   compose), store create tx, wake enqueue after commit, cancel wiring
   (`cancel_run` on issue `execution_run_id` if set + issue→cancelled +
   complete), delete wiring (soft-delete tx + hide `hiddenAt` best-effort).
   Activity appends: `issue.created` (harness),
   `company.skill_test_harness_issue_cleaned_up` n/a (tx rollback; recorded),
   `company.skill_test_run_created/_cancelled/_deleted`.
   *Check:* new `crates/paperclip-server/tests/routes_skill_test_runs.rs` —
   201 happy path (issue stamps, run queued, wakeup enqueued),
   400 validation, 403 tasks:assign on all three, 404s, paused-agent 422,
   empty-content 422, built-in vs null vs custom template, unknown
   placeholder 422, supersede on second create, cancel idempotent-terminal
   200, superseded cancel 404, delete non-terminal 422 → cancel → delete 200,
   second delete 404.
4. **Wire** module in server `lib.rs` (routes merge + `ROUTE_CATALOG` rows),
   CI steps (`skill_test_runs_store`, `routes_skill_test_runs` filters).
   *Check:* clippy `-D warnings` db+server clean; `cargo fmt --check` clean
   on touched files; targeted tests green.
5. **Commit + push** on `lane/w2-42-recovery-actions`; dispatch CI.
   *Check:* push accepted; CI run observed.

## ESCALATE triggers

- `create_issue_in_tx` column list cannot be copied safely (unknown NOT NULL
  columns) → stop, name the columns.
- Conditional `project:read` loop semantics unclear from TS source → stop.
- Coordinator ledger files fail on 0081 count → ESCALATE (never edit).
