# Phase 44 issue tree control contract

Single implementation lane, using production authorization and portable SQL. Contract → store and dispatch → HTTP → verification. The coordinator owns review and landing. The upstream reference is Paperclip at `d3d362864e`, including the issue-tree-control routes, service, resume service, recovery guard, schemas, validators and three test suites.

## Threat sketch

- Require a board actor and scope every load, recursive edge, snapshot, and mutation to the issue's company. Conceal inaccessible roots and authorize every current or snapshotted member affected by a tree operation.
- A hold and a runnable claim must serialize in the database. Process-local synchronization alone misses other server instances.
- A caller can choose a wake source and supply data. A waiver requires the canonical issue, exact reason/source pairing, a live persisted human comment, and attested authorship.
- Traverse cycle-safely and apply pauses through current ancestry, including descendants created after the snapshot.
- Interrupt active runners and revoke run credentials. Resume only current executable work after the last covering pause clears, with one durable dispatch per interrupted run.

## Migration 0059

Exact portable DDL. The lease deadline stores Unix milliseconds. The Linux process start time stores kernel clock ticks since boot. IDs and other timestamps follow the store's TEXT convention.

```sql
CREATE TABLE IF NOT EXISTS issue_tree_holds (
  id TEXT NOT NULL PRIMARY KEY,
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
  ON issue_tree_holds (company_id, root_issue_id, status, mode);
CREATE INDEX IF NOT EXISTS issue_tree_holds_company_status_mode_idx
  ON issue_tree_holds (company_id, status, mode);

CREATE TABLE IF NOT EXISTS issue_tree_hold_members (
  id TEXT NOT NULL PRIMARY KEY,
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
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_boot_id TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_lease_until BIGINT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_scope TEXT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_group INTEGER;
ALTER TABLE heartbeat_runs ADD COLUMN tree_executor_group_start_time BIGINT;
ALTER TABLE heartbeat_runs ADD COLUMN tree_reply_only INTEGER NOT NULL DEFAULT 0
  CHECK (tree_reply_only IN (0, 1));
ALTER TABLE issues ADD COLUMN tree_released_execution_run_id TEXT
  REFERENCES heartbeat_runs (id) ON DELETE SET NULL;
CREATE INDEX IF NOT EXISTS agent_wakeup_requests_company_run_idx
  ON agent_wakeup_requests (company_id, run_id);
CREATE INDEX IF NOT EXISTS heartbeat_runs_tree_pause_idx
  ON heartbeat_runs (company_id, tree_pause_hold_id)
  WHERE tree_pause_hold_id IS NOT NULL AND tree_pause_resumed_at IS NULL;
CREATE INDEX IF NOT EXISTS heartbeat_runs_tree_issue_latest_idx
  ON heartbeat_runs (company_id, issue_id, created_at DESC, id DESC) WHERE issue_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS heartbeat_runs_tree_legacy_latest_idx
  ON heartbeat_runs (company_id, created_at DESC, id DESC)
  WHERE issue_id IS NULL AND scope_kind = 'issue';
CREATE INDEX IF NOT EXISTS heartbeat_runs_watchdog_running_idx
  ON heartbeat_runs (started_at) WHERE status = 'running' AND tree_executor_boot_id IS NULL;
CREATE INDEX IF NOT EXISTS heartbeat_runs_executor_lease_idx
  ON heartbeat_runs (tree_executor_lease_until) WHERE tree_executor_boot_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS issues_tree_checkout_owner_idx
  ON issues (company_id, checkout_run_id, created_at, id) WHERE checkout_run_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS issues_tree_execution_owner_idx
  ON issues (company_id, execution_run_id, created_at, id) WHERE execution_run_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS issues_tree_released_execution_owner_idx
  ON issues (company_id, tree_released_execution_run_id) WHERE tree_released_execution_run_id IS NOT NULL;
```

## Store and dispatch

- Preview lists depth, status counts, skip reasons, active runs and holds, affected agents and warning codes. The run counts include scheduled retries as queued work. The store audits each authorized preview in the same transaction that reads its scope.
- Pause coverage follows current ancestry. A new descendant inherits pause IDs from its current ancestors. A moved-out member loses pause coverage and remains in the original snapshot. Cancel holds still use snapshot membership in the preview. Resume releases pauses whose roots are in the requested subtree, as upstream does. A pause rooted outside that subtree appears in the live coverage and remains active after the operation. An issue covered only by such a pause has the resume skip reason `not_held`. A task whose local pause will be released but that will remain covered is listed in `resume_tasks_remain_paused` and excluded from the idle-after-unpause warning and the expected wake targets. Preview uses all live coverage for that decision, including unreadable holds whose identifiers it redacts.
- Create snapshots the current subtree. Pause interrupts live runs and unclaimed wakes while preserving issue statuses. Cancel also changes nonterminal statuses to cancelled and expires pending interactions. A pending confirmation with a linked secret proposal expires the proposal in the same transaction, scoped by company, interaction and proposal ID. The shared proposal transition scrubs ciphertext and rejects pending dependents. The cancel transaction records the linked proposal expiry audit. A linked proposal already settled by the regular lifecycle satisfies the proposal side of cancellation. Tree cancel expires its stale pending card in the same transaction and preserves the terminal proposal decision and audit trail. Linked bindings in the cancellation expire before their prerequisite secrets. A cancel has its own wake audit action. Only a pause produces the active-hold deferral diagnostic.
- Duplicate and nested pauses remain independent. Restore releases the active same-root cancel snapshots and restores still-cancelled current members from their newest eligible snapshot. It records a released restore operation and skips members changed by the board. A snapshotted `in_progress` issue returns to `todo`, as upstream does. A snapshotted issue reopened and then cancelled again is still eligible for restoration, matching upstream's status-based check.
- Release and resume use current assignment, `todo`, `in_progress` or `in_review` status, dependencies, the latest ordinary run and remaining pause coverage. A live reply-only run can coexist with one queued ordinary replacement. Claim resolves the issue from the canonical ID or legacy snapshot and waits while a previous run holds the execution fence. Release revisits snapshot members, current descendants and suppressed runs, including work that moved away. A remaining pause takes responsibility for an unpaid resume. The replacement wake and paid marker commit together. Explicit `metadata.wakeAgents` refreshes eligible snapshot members on release and eligible updated members on restore.
- SQLite store and route write transactions reserve the writer with `BEGIN IMMEDIATE` before taking a read snapshot. SQLite connections set a five-second busy timeout before requesting write-ahead logging and reject a setup statement that fails. Where the filesystem cannot provide write-ahead logging, the store logs a warning and continues in the mode SQLite reports. The read-only agent ancestry walk uses a deferred snapshot. The migration runner uses one driver-default transaction for each migration’s DDL and ledger row. Postgres uses a per-company advisory transaction lock for holds and dispatch decisions. The same lock protects enqueue, promotion, claim, checkout, adapter admission, the pre-spawn check and settlement. Hold mutations check restricted board users’ readability before audit or mutation. The effective pause query walks current ancestry cycle-safely and returns the closest root’s newest active pause. Migration 0059 indexes replay, pause obligations, checkout owners and watchdog candidates. Settlement updates the wake through the company/run index and the run's wake receipt.
- Denied enqueue records a skipped wake and issue activity. When a pause blocks claim or the pre-spawn check, the run records the covering hold so ordinary work remains owed on release. Minted token hashes can be written only to live runs. A pause or direct cancellation commits the durable stop before signaling a local executor.
- A signed `cancel_issue_tree` decision stops running, queued and scheduled-retry runs and unclaimed wakes for the exact root and descendants whose statuses the effect updates. The origin run is included if it belongs to that scope. The stop, token revocation, checkout release or lease fence, reason comment, and effect audit commit in the same tree transaction. A skipped, denied or replayed effect issues no new stop, and the decision creates no tree hold or resume obligation. Issue PATCH stops the target's active run when its status changes to cancelled. Stopping executors on the signed decision goes beyond upstream, which only updates statuses on that path; the PATCH behavior matches upstream.
- Every adapter waits for a successful durable status read before it is polled. A read error is logged and retried until the read succeeds or cancellation or lease loss stops the wait. Once execution starts, the status watcher logs and retries read errors. The lease deadline bounds a store outage.
- A local adapter performs one short pre-spawn transaction to check that the run is running, its lease and checkout still belong to this execution, and the current pause permits the prompt. A prepared reply revalidates the live comment and uses its original prompt even if the pause has cleared. Spawn runs outside the transaction. The adapter checks local cancellation immediately before starting and records the group and leader's start time afterwards. A pause or cancel committed after the read can allow that command to start. The immediate durable check after launch and the ongoing watcher stop it, with the same resume obligation as any interrupted run.
- On timeout, cancellation or failure after launch, including failure to record the group, the adapter sends TERM to the private Unix process group, allows bounded grace, sends KILL, and reaps its leader. If the adapter panics with a recorded child, the dispatcher takes ownership of its unreaped handle and stops the process group before settlement. Cancellation after the leader exits is a natural finish for process purposes. The Gemini version probe completes supervision before the ACP launch, and a cooperative ACP exit leaves background helpers alone. Output drains are bounded. Vendor results and usage already parsed survive a pipe held open by a helper.
- A running owner may release its checkout. The issue's internal execution fence still blocks claims and checkouts by any other run until settlement or recovery. A competing checkout reports that a run released the issue and is still finishing. The releasing run may check the issue out again, and the local pre-spawn check requires active checkout ownership. Pause and cancel still reach the released run. Ordinary release returns a shutdown-in-progress conflict when a stopped owner still holds a lease.
- Adapter return ends execution. Settlement commits the result, wake status and checkout release together and preserves a durable cancellation that committed first. Settlement retries database errors with bounded backoff. An external cancellation keeps an admitted run's execution fence through adapter shutdown. Natural exits release the fence even when background work survives. The run's reported cost is recorded with its existing idempotency key even if settlement is refused.
- Admission writes a random per-server-process boot ID and a 60-second lease. An error after claim and through admission fails an unleased run, releases any checkout and removes the local cancellation registration. Settlement retries database errors with the normal backoff and a 60-second budget. It leaves an already settled or leased run alone, including when admission committed before returning an error. A separate task renews every 10 seconds through adapter shutdown, output draining and settlement retries. Revocation or renewal failure through expiry cancels local execution and fences out settlement.
- Every 10 seconds the watchdog checks expired leases and compares the recorded ownership, deadline and process identity before releasing. Recovery delays while the recorded Linux group leader is alive, belongs to the same group and scope, and has the recorded start time. The watchdog logs when it first observes that delay. A zombie, a surviving helper without the leader, an identity mismatch or missing process evidence allows expiry recovery. The watchdog observes procfs and sends no signals. The Linux boot ID and PID namespace scope can repeat across container restarts. The leader's start time distinguishes a reused group number in that scope. Recovery records "execution lease expired" for a running leased execution. The 3,660-second cutoff for claims that never acquired a lease retains "orphaned: server restarted during run".
- Server shutdown cancels interrupted runs with "interrupted by server shutdown" and preserves any earlier durable cancellation. The dispatcher allows up to 135 seconds for adapter grace, output draining and settlement. Interrupt or terminate signals received less than two seconds after the first signal are treated as the same stop request and logged at debug level. A signal at or after the end of that window forces exit with 128 plus its signal number. At the drain deadline the server logs the remaining tasks and available registered run IDs and exits with status 1. Before either forced exit the server closes local launches and sends SIGKILL on Unix to its registered process groups whose leaders it still owns and has not reaped. A SIGKILL sent to the server itself skips this cleanup. Agent groups may survive and unfinished leases and checkouts remain subject to watchdog recovery.
- The lease follows upstream's controller ownership model. Clock jumps can accelerate or delay expiry. A partitioned server can keep working through its local deadline and shutdown, and a server paused by the operating system can react late. A process left by a crashed server can outlive lease recovery, especially in another PID namespace or between spawn and group recording. Operator force-release clears the execution fence while the previous adapter can continue, so a newly admitted run can overlap it on the same issue.
- The verified wake reason/source pairs are `issue_commented / issue.comment`, `issue_reopened_via_comment / issue.comment.reopen`, and `issue_comment_mentioned / comment.mention`. The persisted wake attests the human author and matches the run's company, agent and issue. The adapter receives the verified comment body and the issue identifier and title in a prompt limited to that comment. Manual wake can reference the board user's own comment by `commentId`, and the server derives the reason and source. The comment route does not enqueue by default.

| Dispatch path | Enforcement |
| --- | --- |
| `enqueue_wakeup_inner` and `enqueue_and_checkout` in `paperclip-db` | Issue-bound enqueue, idempotent replay, checkout and promotion share the hold transaction |
| `checkout_issue` and `claim_next_run` in `paperclip-db` | Recheck current ancestry and persisted interactions. Claims wait for the preceding executor's fence |
| `tree_control::Store` operations and `settle_heartbeat_execution` | Hold decisions, release and restore wakes, adapter admission, the pre-spawn check and settlement use the tree transaction |
| `services::heartbeat` in `paperclip-server` | Durable cancellation, local process supervision, verified reply prompt, lease renewal and settlement retries |
| `routes_issues`, `routes_core`, `routes_mcp4`, `routes_decisions` and `services::routines` in `paperclip-server` | Checkout and wakes enter through the shared store gates |
| `routes_tree_control`, `routes_core::cancel_heartbeat_run`, issue PATCH and signed tree cancellation | Local executor signals follow the durable stop commit. Other executors observe the durable run status |
| `main` in `paperclip-server` | Dispatcher calls the gated heartbeat path and an independent lease watchdog |

## HTTP

All routes are board-only. A root may use a UUID or issue identifier. Hold IDs are UUIDs. Anonymous requests receive 401, agents receive 403, absent or inaccessible roots receive 404, malformed hold UUIDs receive 400, invalid bodies receive 422, duplicate releases receive 409, and storage failures receive 500. Missing holds and wrong-root hold IDs have the same 404 response. A held dispatch reports 409 `issue_paused`. Missing and foreign roots share the "Root issue not found" response. Viewers can read authorized tree state and receive 403 "Viewer access is read-only" on preview and mutation.

For a board user without instance-administrator access, preview, create and release require bulk readability of the operation's current tree and any snapshot or pending resume target it affects. An unreadable member yields a generic 403. List and detail omit unreadable members and parents. Hold history and issue activity also filter structured issue references and references to holds whose roots are unreadable. State on a readable issue with a pause rooted at an unreadable ancestor returns `{"activePauseHold":{"mode":"pause"}}`. A held wake or checkout returns the blocking hold and root IDs only when the caller passes the same root readability check. The restricted 409 retains the `issue_paused` code and pause message with the private UUIDs removed.

| Method and suffix below `/api/issues/{id}` | Request and response |
| --- | --- |
| POST `/tree-control/preview` | `{mode, releasePolicy?}` → 200 preview |
| POST `/tree-holds` | `{mode, reason?, releasePolicy?, metadata?}` → 201 for pause/cancel or 200 for resume/restore, `{hold,preview,resumedPauseHoldIds?}` |
| GET `/tree-control/state` | 200 `{activePauseHold}`, nullable, with details where the pause root is readable |
| GET `/tree-holds` | `status`, `mode`, `includeMembers=true` filters → 200 hold array |
| GET `/tree-holds/{holdId}` | 200 hold with members, 404 also for wrong root |
| POST `/tree-holds/{holdId}/release` | `{reason?,releasePolicy?,metadata?}` → 200 released hold with members |

Bodies reject unknown keys. Malformed JSON returns 400 and schema validation returns 422, following Rust's API error conventions. Optional strings may be null. Reason trims to 1–1,000 characters and policy note to 1–500. Metadata is an object or null. Policy defaults to manual. An omitted release policy preserves the current policy.

## Differences and verification

- The port uses heartbeat and dependency checks on its local execution substrate. Automatic after-active-runs policy can be previewed and returns 422 on mutation. Native reconciliation, managed headless dispatch, PostgreSQL notifications and provider-action recovery remain outside this phase.
- The Rust authorization layer uses project privacy and implicit private-issue principals. Upstream uses per-issue grants and inherited privacy roots. Rust also deliberately checks operation members in bulk and redacts unreadable ancestor pause details. Upstream checks only the root.
- Rust ignores reply-only runs in the latest-run test for an owed ordinary resume. Upstream considers the issue's latest run regardless of the prompt scope.
- Upstream's ordinary proposal transition reflects the result on its confirmation. Rust tree cancel also reconciles an already-terminal linked proposal with a card left pending by that lifecycle.
- Existing Rust checkout leaves ordinary `in_review` work alone. A persisted tree resume or restore wake can check out that status.
- Current ancestry has no fixed 100-edge cutoff. Rust preview uses live ancestry for pause coverage, where upstream preview uses snapshot membership. Pause waivers require human authorship. Upstream also accepts trusted system and matching agent requests.
- Store wake methods return a typed pause conflict because existing Rust callers return a concrete run. Skipped wakes and issue diagnostics provide the durable evidence. A release that cannot save its wakes due to a store error rolls back and can be retried. This replaces upstream's separate asynchronous claim and sweep. Board tree wakes can exceed the ordinary per-agent queue cap because one transaction bounds them to a single live wake per eligible issue.
- Tests use in-memory or isolated SQLite and Axum oneshot. Exercise the claim/create race, live cancellation, duplicate and overlapping holds, restoration conflicts, deep/cyclic trees, tenant access, wake receipts, and negative controls at each dispatch boundary. Lease tests exercise competing watchdogs, a failed policy stamp while preparing a claimed run, failed admission, a transient renewal error, lease loss through dispatch, process identity and liveness, cross-company writes during launch, and cancellation races. Shutdown tests exercise a durable operator cancel, a stuck dispatcher task and repeated signals. Adapter tests use fixture commands for group shutdown and bounded output draining. Catalog and migration ledger counts are pinned by targeted tests.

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
