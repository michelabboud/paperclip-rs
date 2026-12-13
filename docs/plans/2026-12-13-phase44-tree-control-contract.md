# Phase 44 issue tree control contract

Single implementation lane, using production authorization and portable SQL. Contract → store and dispatch → HTTP → verification. The coordinator owns review and landing. The upstream reference is Paperclip at `d3d362864e`, including the issue-tree-control routes, service, resume service, recovery guard, schemas, validators and three test suites.

## Threat sketch

- Require a board actor and scope every load, recursive edge, snapshot, and mutation to the issue's company. Conceal inaccessible roots.
- A hold and a runnable claim must serialize in the database. Process-local synchronization alone misses other server instances.
- A caller can choose a wake source and supply data. A waiver requires the canonical issue, exact reason/source pairing, a live persisted human comment, and attested authorship.
- Traverse cycle-safely and apply pauses through current ancestry, including descendants created after the snapshot.
- Interrupt active runners and revoke run credentials. Resume only current executable work after the last covering pause clears, with one durable dispatch per interrupted run.

## Migration 0058

Exact portable DDL (IDs and timestamps follow the store's TEXT convention).

```sql
CREATE TABLE IF NOT EXISTS issue_tree_holds (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  root_issue_id TEXT NOT NULL,
  mode TEXT NOT NULL CHECK (mode IN ('pause', 'resume', 'cancel', 'restore')),
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'released')),
  reason TEXT,
  release_policy TEXT,
  created_by_actor_type TEXT NOT NULL DEFAULT 'system',
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  released_at TEXT,
  released_by_actor_type TEXT,
  released_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  released_by_user_id TEXT,
  released_by_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  release_reason TEXT,
  release_metadata TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id),
  FOREIGN KEY (company_id, root_issue_id) REFERENCES issues (company_id, id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS issue_tree_holds_company_root_status_idx
  ON issue_tree_holds (company_id, root_issue_id, status);
CREATE INDEX IF NOT EXISTS issue_tree_holds_company_status_mode_idx
  ON issue_tree_holds (company_id, status, mode);

CREATE TABLE IF NOT EXISTS issue_tree_hold_members (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id),
  hold_id TEXT NOT NULL,
  issue_id TEXT NOT NULL,
  parent_issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  depth INTEGER NOT NULL DEFAULT 0 CHECK (depth >= 0),
  issue_identifier TEXT,
  issue_title TEXT NOT NULL,
  issue_status TEXT NOT NULL,
  assignee_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  assignee_user_id TEXT,
  active_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  active_run_status TEXT,
  skipped INTEGER NOT NULL DEFAULT 0 CHECK (skipped IN (0, 1)),
  skip_reason TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (hold_id, issue_id),
  FOREIGN KEY (company_id, hold_id) REFERENCES issue_tree_holds (company_id, id) ON DELETE CASCADE,
  FOREIGN KEY (company_id, issue_id) REFERENCES issues (company_id, id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS issue_tree_hold_members_company_issue_idx
  ON issue_tree_hold_members (company_id, issue_id);
CREATE INDEX IF NOT EXISTS issue_tree_hold_members_hold_depth_idx
  ON issue_tree_hold_members (hold_id, depth);

ALTER TABLE heartbeat_runs ADD COLUMN tree_pause_hold_id TEXT
  REFERENCES issue_tree_holds (id) ON DELETE SET NULL;
ALTER TABLE heartbeat_runs ADD COLUMN tree_pause_resumed_at TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_active INTEGER NOT NULL DEFAULT 0
  CHECK (tree_executor_active IN (0, 1));
CREATE INDEX IF NOT EXISTS heartbeat_runs_tree_pause_idx
  ON heartbeat_runs (company_id, tree_pause_hold_id) WHERE tree_pause_hold_id IS NOT NULL;
```

## Store and dispatch

- Preview returns ordered issues and depth, counts by status, skip reasons, active runs and holds, affected agents and upstream warning codes. It counts scheduled retries with queued work because Rust has a pre-checkout retry state. It audits the preview without changing issues or runs.
- Create snapshots every member. Pause leaves issue statuses alone and interrupts current runs and unclaimed wakes. Cancel also changes nonterminal issues to cancelled and expires pending interactions. Duplicate and nested pauses remain independent. Resume releases pauses rooted within the requested subtree. Restore takes the newest eligible same-root cancel snapshot for each still-cancelled member, releases those cancel holds, and records a released restore operation. Members changed by the board after cancel are skipped.
- Release and resume use current assignment, `todo/in_progress/in_review`, dependencies, latest run and remaining hold checks. They revisit snapshot members, current descendants and work suppressed for the released hold even if it moved. Automatic resumes are owed only for actual interrupted or claim-refused runs, never arbitrary skipped enqueue attempts. A durable marker and the replacement wake commit together. Explicit `metadata.wakeAgents` refreshes eligible snapshot members on pause release and updated members on restore.
- SQLite uses `BEGIN IMMEDIATE` and Postgres uses the same per-company advisory transaction lock for hold mutations and dispatch admission. Queue/run inserts and the running transition are atomic with admission. A denied enqueue records a skipped request and `issue.tree_hold_wakeup_deferred` on the issue so the existing diagnostics can show it. Denied queued claims settle and record the covering hold. Active executor cancellation uses the heartbeat token and the durable cancelled status. Keep the checkout of a stopping executor until it acknowledges exit. A release can save the replacement wake immediately. The dispatcher leaves it queued during shutdown.
- The verified wake reason/source pairs are `issue_commented / issue.comment`, `issue_reopened_via_comment / issue.comment.reopen`, and `issue_comment_mentioned / comment.mention`. The persisted wake must attest the comment author and match the run's company, agent and issue. A new manual wake may explicitly reference the board user's own comment by `commentId` and the server derives the reason/source. The existing comment route does not enqueue by default.

| Dispatch path | Enforcement |
| --- | --- |
| `crates/paperclip-db/src/lib.rs:4496` `enqueue_wakeup_inner` | Issue-bound enqueue and skipped wake audit in one transaction |
| `crates/paperclip-db/src/lib.rs:4624` `enqueue_and_checkout` and promotion at `:4683` | Enqueue or replay, checkout and promotion share the hold transaction |
| `crates/paperclip-db/src/lib.rs:3604` `checkout_issue` | Existing-run checkout re-verifies the persisted interaction |
| `crates/paperclip-db/src/lib.rs:4741` `claim_next_run` | Candidate, stop acknowledgment, gate, durable refusal or claim, and wake bookkeeping share the hold transaction |
| `crates/paperclip-db/src/tree_control.rs:2003,2072,2120` | Release and restore enqueue through shared admission. Adapter launch and stop acknowledgment share the hold transaction |
| `crates/paperclip-server/src/services/heartbeat.rs:181,890,989,1177,1271` | Wake enqueue, claim, checkout, pre-execution check, and durable cancellation watch |
| `crates/paperclip-server/src/routes_issues.rs:848,910` | Both checkout arms use the corresponding store gate |
| `crates/paperclip-server/src/routes_core.rs:1565` | Manual wake uses shared admission |
| `crates/paperclip-server/src/routes_mcp4.rs:4321,4966` and `crates/paperclip-server/src/routes_decisions.rs:2213` | Interaction, verdict and decision wakes use shared admission |
| `crates/paperclip-server/src/services/routines.rs:476` | Routine wakes use shared admission |
| `crates/paperclip-server/src/routes_tree_control.rs:228` | Committed cancellation signals the local executor |
| `crates/paperclip-server/src/main.rs:110` | Dispatcher calls the gated heartbeat path |

## HTTP

All routes are board-only. A root may use a UUID or issue identifier. Hold IDs are UUIDs. Anonymous 401, agent 403, absent or inaccessible root 404, malformed hold UUID 400, invalid body or wrong-root release 422, missing hold 404, duplicate release 409, storage failure 500. A held dispatch reports 409 `issue_paused` with hold details.

| Method and suffix below `/api/issues/{id}` | Request and response |
| --- | --- |
| POST `/tree-control/preview` | `{mode, releasePolicy?}` → 200 preview |
| POST `/tree-holds` | `{mode, reason?, releasePolicy?, metadata?}` → 201 for pause/cancel or 200 for resume/restore, `{hold,preview,resumedPauseHoldIds?}` |
| GET `/tree-control/state` | 200 `{activePauseHold}`, nullable |
| GET `/tree-holds` | `status`, `mode`, `includeMembers=true` filters → 200 hold array |
| GET `/tree-holds/{holdId}` | 200 hold with members, 404 also for wrong root |
| POST `/tree-holds/{holdId}/release` | `{reason?,releasePolicy?,metadata?}` → 200 released hold with members |

Bodies reject unknown keys. Malformed JSON returns 400 and schema validation returns 422, following Rust's API error conventions. Optional strings may be null. Reason trims to 1–1,000 characters and policy note to 1–500. Metadata is an object or null. Policy defaults to manual. an omitted release policy preserves the current policy.

## Differences and verification

- No PostgreSQL notification or native runtime reconciliation, managed headless dispatch, or provider-action recovery subsystem exists in this port. The native runner spike has no production issue queue. Automatic after-active-runs policy returns an explicit 422 on mutation. Preview can describe it. Local heartbeat cancellation and dependency checks use this port's execution substrate. A worker that disappears before acknowledging cancellation leaves its checkout for operator confirmation and the existing force-release endpoint.
- Restore returns a snapshotted `in_progress` issue to `todo`, as upstream does, because its run was cancelled with the tree. Independently changed and terminal rows are skipped.
- The Rust authorization layer has project privacy and implicit private-issue principals. Upstream's per-issue grants and inherited privacy roots are absent. Inaccessible private roots return 404.
- Existing Rust checkout leaves ordinary `in_review` work alone. A persisted tree resume or restore wake can check out that status. Verified paused runs receive interaction-only prompt context.
- Current ancestry has no fixed 100-edge cutoff. This prevents deep descendants silently escaping a hold. Pause waivers require human authorship. Upstream also accepts trusted system and matching agent requests. Preview uses current pause ancestry as well as snapshot membership so new descendants show their effective pause.
- Store wake methods return a typed pause conflict because existing Rust callers return a concrete run. Skipped wakes and issue diagnostics provide the durable evidence. A release that cannot save its wakes due to a store error rolls back and can be retried. This replaces upstream's separate asynchronous claim and sweep. Board tree wakes can exceed the ordinary per-agent queue cap because one transaction bounds them to a single live wake per eligible issue.
- Tests use in-memory or isolated SQLite and Axum oneshot. Exercise the claim/create race, live cancellation, duplicate and overlapping holds, restoration conflicts, deep/cyclic trees, tenant access, wake receipts, and negative controls at each dispatch boundary. Catalog and migration ledger counts are pinned by targeted tests.

The negative-control build temporarily disabled each independent safeguard below. Each corresponding regression failed. The source files were then restored and checked against their saved hashes.

| Disabled safeguard | Regression that failed |
| --- | --- |
| Issue wake admission | `enqueue_gate_records_a_deferral_and_never_creates_a_run` |
| Checkout admission, including idempotent promotion | `explicit_run_checkout_gate_rechecks_the_issue_current_ancestry`, `direct_enqueue_and_checkout_gate_rechecks_idempotent_replay` |
| Queued run claim admission | `claim_gate_suppresses_work_moved_into_a_hold_and_resumes_it_after_move_out` |
| Pre-execution admission | `pre_execute_gate_catches_a_hold_after_claim_and_checkout` |
| Waiting for a stopping predecessor | `resume_claim_waits_for_the_interrupted_executor_to_exit` |
| Local cancellation signal | `pause_route_interrupts_the_live_adapter_and_release_resumes_once` |
| Durable cancellation watch | `durable_cancel_stops_a_live_adapter_without_a_process_local_signal` |
