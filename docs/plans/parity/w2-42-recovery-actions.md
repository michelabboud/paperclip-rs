# W2-42 — Task recovery actions (table + store + GET reads)

Status: ready. Size: 1 table, 6 store methods, 1 route (GET). Builder:
small (muse-ember-1.1), production mode. First: W2-40 (execution
workspaces) for the six workspace POSTs and the resolve transaction —
those stay **deferred** here (see Scope). This plan exists because
P33 and W4-05 are blocked on the table; HANDOFF.md directs building
recovery actions next. Migration: 0075 (next free after 0074).

## Goal

Own `issue_recovery_actions` end to end at the store layer: the
table, the source-scoped upsert with supersede/preserve/budget
semantics, active reads, resolve, and the two GET read shapes
(retained holds and source-run inspection), projecting the exact
read model TS serves. Deferred loudly: the resolve HTTP route and
the six workspace POSTs (they need the W2-40 workspace substrate and
the execution-reconciliation transaction), all creation sweeps and
watchdogs (owning-service plans), `nativeRunActivity` projection,
pg_notify side effects, and the aux tables
`issue_recovery_full_passes` / `issue_recovery_deferrals`.

## Threat model

- Cross-company leakage: every read/write is company-fenced; kinds,
  statuses, owner types and outcomes are closed sets validated in
  the store (InvalidData outside them), so a bug upstream cannot
  persist a state P33/W4-05 misclassify.
- One-active-per-source invariant: the partial unique indexes make
  double-active rows unrepresentable; the upsert runs in one
  `begin_write` transaction (replacing TS's promise queue + 23505
  retry), so concurrent writers serialize instead of racing.
- Evidence is operator-visible data, not credentials: it is stored
  and projected verbatim as TS does. Malformed stored evidence
  never matches a runId lookup and never panics a read.

## Copy-from

- Store patterns: `crates/paperclip-db/src/lib.rs` (0074 slice:
  `list_remote_agent_profiles`/`put_remote_agent_profile` beside
  the workspace/primary preferences, `remote_agent_profile_from`
  projection, `begin_write`, `log_activity_on` — not used here, see
  Step 2), decoders `json_text`/`opt_json`/`opt_text`/`int`.
- Route pattern: `crates/paperclip-server/src/routes_issues.rs`
  (`load_issue` 401/404 shape) and
  `crates/paperclip-server/src/routes_workspace_preferences.rs`
  (small-module shape, test harness).
- TS originals (coordinator refs, do not copy blindly):
  `packages/db/src/schema/issue_recovery_actions.ts`,
  `server/src/services/issue-recovery-actions.ts`,
  `server/src/services/system-recovery-state.ts` (`readSystemRecovery`,
  `exhaustedSystemRecoveryAction`),
  `server/src/routes/issues.ts` GET `/issues/:id/recovery-actions`,
  `packages/shared/src/validators/issue.ts` read-model schema,
  `packages/shared/src/types/execution-projection.ts`
  (`EXECUTION_RECONCILIATION_CAUSES`).

## Files

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/0075_issue_recovery_actions.sql` | new table + indexes |
| `crates/paperclip-db/src/lib.rs` | MIGRATIONS entry; types + 6 methods + projection helpers |
| `crates/paperclip-db/tests/phase13_store.rs` | ledger 74→75, `versions[74]` |
| `crates/paperclip-db/tests/recovery_actions_store.rs` | new store tests |
| `crates/paperclip-server/src/routes_recovery_actions.rs` | new GET route + tests |
| `crates/paperclip-server/src/lib.rs` | pub mod, merge, ROUTE_CATALOG row |

## Pinned contracts

### Table (0075, TS schema mapped to TEXT/INTEGER)

26 columns: `id TEXT PK`, `company_id TEXT NOT NULL REFERENCES
companies(id)` (no ON DELETE — TS restrict), `source_issue_id TEXT
NOT NULL REFERENCES issues(id) ON DELETE CASCADE`, `recovery_issue_id
TEXT REFERENCES issues(id) ON DELETE SET NULL`, `kind TEXT NOT NULL`,
`status TEXT NOT NULL DEFAULT 'active'`, `owner_type TEXT NOT NULL
DEFAULT 'agent'`, `owner_agent_id TEXT REFERENCES agents(id) ON
DELETE SET NULL`, `owner_user_id TEXT`, `previous_owner_agent_id
TEXT REFERENCES agents(id) ON DELETE SET NULL`, `return_owner_agent_id
TEXT REFERENCES agents(id) ON DELETE SET NULL`, `cause TEXT NOT NULL`,
`fingerprint TEXT NOT NULL`, `evidence TEXT NOT NULL DEFAULT '{}'`,
`next_action TEXT NOT NULL`, `wake_policy TEXT`, `monitor_policy
TEXT`, `attempt_count INTEGER NOT NULL DEFAULT 0`, `max_attempts
INTEGER`, `timeout_at TEXT`, `last_attempt_at TEXT`, `outcome TEXT`,
`resolution_note TEXT`, `resolved_at TEXT`, `created_at TEXT NOT NULL`,
`updated_at TEXT NOT NULL`. Timestamps are `fmt_time` UTC text
(fixed-width, so P33/W4-05 lexical bounds hold). JSON columns hold
serialized JSON text.

Indexes: `(company_id, source_issue_id, status)`,
`(company_id, owner_agent_id, status)`, `(company_id,
recovery_issue_id)`, partial uniques `(company_id, source_issue_id)`
and `(company_id, source_issue_id, cause, fingerprint)` WHERE
`status IN ('active','escalated')`. TS JSON-expression indexes
(evidence runId, systemRecovery due/adoption, retained/restore-hold)
have no SQLite form and are dropped — all such lookups parse
evidence in Rust. **Difference.**

Closed sets (validated in store, `StoreError::InvalidData` outside):
kinds = missing_disposition, deliberate_wait_without_target,
stranded_assigned_issue, workspace_validation,
configuration_validation, active_run_watchdog, issue_graph_liveness;
statuses = active, escalated, resolved, cancelled; owner types =
agent, user, board, system; outcomes = restored, handed_back,
owner_completed, delegated, false_positive, blocked, escalated,
cancelled.

### Store API

```rust
pub struct UpsertIssueRecoveryAction {
    pub company_id: Uuid, pub source_issue_id: Uuid,
    pub recovery_issue_id: Option<Uuid>, pub kind: String,
    pub owner_type: Option<String>, pub owner_agent_id: Option<Uuid>,
    pub owner_user_id: Option<String>,
    pub previous_owner_agent_id: Option<Uuid>,
    pub return_owner_agent_id: Option<Uuid>, pub cause: String,
    pub fingerprint: String, pub evidence: Option<Value>,
    pub evidence_on_create: Option<Value>, pub next_action: String,
    pub wake_policy: Option<Value>, pub monitor_policy: Option<Value>,
    pub max_attempts: Option<Option<i64>>, // None=keep, Some(None)=clear
    pub timeout_at: Option<String>, pub last_attempt_at: Option<String>,
    pub attempt_count: Option<i64>,
    pub supersede_on_identity_change: bool, pub create_only: bool,
    pub preserve_existing_owner: bool,
}
pub struct ResolveIssueRecoveryAction {
    pub company_id: Uuid, pub source_issue_id: Uuid,
    pub action_id: Option<Uuid>, pub kind: Option<String>,
    pub cause: Option<String>, pub fingerprint: Option<String>,
    pub status: String, pub outcome: String,
    pub resolution_note: Option<String>, pub source_terminal: bool,
}
upsert_source_scoped_recovery_action(&UpsertIssueRecoveryAction) -> StoreResult<Value>
resolve_active_recovery_action(&ResolveIssueRecoveryAction) -> StoreResult<Option<Value>>
get_active_recovery_action(company_id, source_issue_id) -> StoreResult<Option<Value>>
list_active_recovery_actions(company_id, &[Uuid]) -> StoreResult<HashMap<Uuid, Value>>
list_recovery_actions_for_issue(company_id, source_issue_id) -> StoreResult<Vec<Value>>
list_recovery_actions_by_source_run(company_id, source_issue_id, run_id: Uuid, action_id: Option<Uuid>) -> StoreResult<Vec<Value>>
```

All return the read-model projection (26 keys exactly as the TS
validator: id, companyId, sourceIssueId, recoveryIssueId, kind,
status, ownerType, ownerAgentId, ownerUserId, previousOwnerAgentId,
returnOwnerAgentId, cause, fingerprint, evidence, nextAction,
wakePolicy, monitorPolicy, attemptCount, maxAttempts, timeoutAt,
lastAttemptAt, outcome, resolutionNote, resolvedAt, createdAt,
updatedAt; JSON null for absent; `nativeRunActivity` **omitted** —
deferred difference, validator-optional). `nextAction` goes through
`read_system_recovery` + `exhausted_system_recovery_action` (pure
evidence functions ported from system-recovery-state.ts, incl.
stop-proof wait, sandbox_disk_full, git_operation_in_progress,
unrecoverable-saved-files and deterministic-refusal branches with
the refusal-reason table; light structural validation of the fields
those branches read — malformed parses to None → raw stored text).

Upsert semantics (one `begin_write` tx; TS notify* side effects
dropped — no SQLite listener equivalent):
1. Read active row (status IN active/escalated for company+source,
   latest updated_at; partial unique makes it ≤1).
2. `create_only && existing` → return existing.
3. No existing + source issue done/cancelled → settled lookup
   (status resolved + same cause + fingerprint +
   resolutionNote `source_terminal`) → return it if present.
4. ownerType defaults: input ?? (ownerAgentId ? agent : board).
5. `supersede_on_identity_change && (cause|fingerprint changed)` →
   cancel prior in-tx (status cancelled, outcome cancelled,
   resolutionNote `A new failure with a different identity
   superseded this recovery action.`, resolvedAt=updatedAt=now),
   then insert (attemptCount ?? 1, evidence = merge(evidence,
   evidenceOnCreate), lastAttemptAt ?? now).
6. Existing evidence `recoveryBudget.state == "exhausted"` → return
   unchanged, except the `native_workspace_finalization_owner_unverified`
   same-identity nextAction refresh (only when no
   `evidence.workspaceOwnerStop` and nextAction differs): update
   nextAction+updatedAt only.
7. nextAttempt = attempt_count ?? existing.attempt_count + 1;
   effectiveMax = preserve ? existing.max : (input.max_attempts
   None ? existing.max : input.max_attempts.flatten()).
   If effectiveMax.is_some() && nextAttempt >= effectiveMax →
   escalate: status escalated; ownerType system if existing or
   input is system else board; ownerAgentId/ownerUserId null;
   previousOwner = existing.owner_agent ?? existing.previous;
   returnOwner = input.return ?? existing.return ?? existing.owner;
   evidence = merge(existing, input) with recoveryBudget =
   {state:exhausted, attemptsUsed:max(existing.attempts,
   min(nextAttempt, max)), maxAttempts, exhaustedAt:now,
   cause:existing.cause, fingerprint:existing.fingerprint};
   nextAction = (cause == native_workspace_finalization_owner_unverified
   ? input.next_action : format `Automatic recovery exhausted after
   {used}/{max} attempts. Review the infrastructure failure and
   explicitly choose a replacement run or provider configuration.`);
   wake/monitor null; attemptCount=attemptsUsed; maxAttempts=max;
   timeoutAt null; lastAttemptAt = input ?? now; outcome escalated;
   resolutionNote/resolvedAt null. Kind/cause/fingerprint unchanged.
8. Else update: preserve_existing_owner keeps
   kind/status/ownerType/owner fields/cause/fingerprint/nextAction/
   wake/monitor/max/timeout/lastAttempt/outcome/resolutionNote and
   merges evidence {...existing, ...input}; otherwise replaces from
   input (status active; evidence = input ?? existing; previous/
   return fall back to existing; outcome/resolutionNote null).
   resolvedAt=null, updatedAt=now, attemptCount=nextAttempt.
9. No existing → insert per buildInsertValues (status active,
   attemptCount ?? 1, evidence merge, lastAttemptAt ?? now).

Resolve semantics: candidate = first row matching company+source+
active statuses (+ optional actionId/kind/cause/fingerprint),
ordered updated_at DESC, id DESC (TS unordered LIMIT 1 —
deterministic difference). No candidate → None. `source_terminal`
adds EXISTS(source issue same company+id, status done/cancelled).
SET status/outcome/resolutionNote (?? null)/resolvedAt=now/
updatedAt=now RETURNING projection. TS release-waiter/monitor
notifies dropped.

`list_active_recovery_actions`: empty slice → empty map, no query;
dedupe ids; first row per source wins (updated_at DESC; id DESC
tiebreak). `get_active_recovery_action`: same single-row read.

`list_recovery_actions_for_issue` (GET default branch): rows for
company+source matching the retained-holds predicate, ORDER BY
created_at DESC, id DESC. Predicate (evidence parsed in Rust):
- native-export branch: cause ∈ {native_workspace_sync_out_unrecoverable,
  native_workspace_sync_out_retry_exhausted} AND (
    ((status ∈ active/escalated) OR (status=resolved &&
    resolutionNote='new_source_execution_path')) AND
    evidence.executionReconciliation.workspaceReconstruction absent
    OR (status=resolved AND
    evidence.executionReconciliation.workspaceReconstruction.schema
    ='paperclip.workspace-reconstruction.v1' AND
    evidence.continuationDelivery='pending'))
  AND EXISTS heartbeat_runs (company match, id = evidence.runId as
  UUID text, status='failed'). **Difference:** TS also requires
  runtime_mode='native', native_issue_id match and prepared sync
  state in runner_profile_json — columns this port does not have;
  those sub-checks are dropped.
- OR evidence.automaticRecovery.replay == 'blocked'
- OR evidence.workspaceRestoreRecovery.schema ==
  'paperclip.workspace-restore-recovery.v1'
- OR cause ∈ EXECUTION_RECONCILIATION_CAUSES (19 literals:
  uncertain_provider_action, uncertain_external_action,
  uncertain_control_plane_action, completed_action_context_missing,
  continuation_evidence_incomplete,
  execution_finalization_deadline_exceeded,
  execution_recovery_budget_exhausted,
  provider_effect_inventory_unavailable,
  provider_failure_meaning_unverified, provider_ownership_unverified,
  native_provider_terminal_failed, native_governed_wait_settlement_pending,
  native_event_replay_conflict, native_session_cleanup_quarantined,
  native_session_retry_exhausted, native_restart_recovery_blocked,
  native_continuation_requires_reconciliation,
  native_provider_side_effect_pending,
  legacy_execution_requires_reconciliation).

`list_recovery_actions_by_source_run`: evidence.runId (string)
== run_id, optional id equality, ORDER BY created_at DESC, id DESC,
LIMIT 1 if action_id else 20. Malformed evidence never matches.

No activity rows are written by upsert/resolve (TS service writes
none; route-level activity belongs to the deferred resolve route).

## Route (Step 3)

`GET /api/issues/{id}/recovery-actions` in new
`routes_recovery_actions.rs`, merged in `app()`; ROUTE_CATALOG row
`{"/api/issues/{id}/recovery-actions", &["get"], "List recovery actions for an issue"}`.
Gate: Actor::None → 401 `authentication required`; bad UUID or
missing issue → 404 `Issue not found`; `actor.require_company(
issue.company_id)` (cross-company 404 `resource not found`, viewer
403 — house divergence from TS assertIssueReadAllowed, as in other
issue reads).
- Default: 200 `{active: <projection|null>, actions: [...]}` where
  actions = [active (if any)] + retained holds excluding active's
  id. **Difference:** TS first runs
  `revalidateActiveSourceRecoveryForRead` (a sweep-style refresh);
  deferred — active is read as stored.
- Inspect (`inspectSourceRunId` present, or `inspectSourceActionId`
  alone): validate UUIDs else 400 `A valid source run and optional
  recovery action are required.`; rows from
  `list_recovery_actions_by_source_run`; actionId given and empty →
  404 `Recovery source not found.`; 200 `{active: <first
  active/escalated in rows or null>, actions}`. **Difference:**
  TS may add `sourceInspection` via W2-40 workspace inspection —
  deferred, key omitted.

Deferred loudly in the module doc: POST resolve + six workspace
POSTs (W2-42b, after W2-40), inspectWorkspaceSource, revalidation,
nativeRunActivity, notify side effects, aux tables.

## Steps

1. Migration 0075 + MIGRATIONS entry + phase13 bump (74→75,
   versions[74]). Check: `cargo test -j 8 -p paperclip-db --test phase13_store`
   (other eight 74-asserting files are coordinator-owned; ESCALATE).
2. Store types/methods/helpers in db lib.rs near the 0074 slice.
   Check: `cargo check -j 8 -p paperclip-db`, then store tests.
3. GET route + wiring. Check: `cargo check -j 8 -p paperclip-server`.
4. Tests. Check: `cargo test -j 8 -p paperclip-db --test recovery_actions_store`
   and `cargo test -j 8 -p paperclip-server --lib routes_recovery_actions`,
   then scoped rustfmt + clippy on touched crates.

## Tests

Store (`recovery_actions_store.rs`, in-memory, run() harness):
insert defaults (attempt 1, evidence merge on create, ownerType
board when no agent); create_only returns existing; upsert++
attempt count and replaces owner/evidence; preserve_existing_owner
merges evidence, keeps owner/nextAction; supersede cancels prior
with exact note and inserts fresh row (attempt resets to input??1);
budget escalate at max (status escalated, owner board, policies
null, recoveryBudget.exhausted, used capped, exact nextAction
template); exhausted identity is sticky (further upsert returns
unchanged; finalization-owner-unverified refreshes nextAction
only); settled source_terminal short-circuit; get/list active
batch first-wins + empty slice; resolve by predicates +
source_terminal EXISTS guard refuses non-terminal source; retained
holds predicate per-cause (reconciliation cause, replay blocked,
restore schema, native-export branch with failed run, ordinary
active cause excluded); by-source-run parse match/malformed skip/
limit 20 vs 1; closed-set validation InvalidData.

Route (in-module): default shape (active first, holds after,
no duplicates); inspect branch + 404 with actionId; bad inspect
UUIDs 400; gate matrix (anon 401, agent own company 200 via
require_company pass? agent of same company passes require_company
— GET allows agents as TS assertIssueReadAllowed does for readable
issues; note: house gate admits same-company agent, board viewer
403 by require_company — pin in test); foreign company 404;
malformed issue id 404 `Issue not found`.

## Coordinator refs (not builder reading)

TS: schema `packages/db/src/schema/issue_recovery_actions.ts`,
service `server/src/services/issue-recovery-actions.ts`
(upsert :305–719, resolve :621–707), routes
`server/src/routes/issues.ts:10550` GET, `:10802` resolve,
validators `packages/shared/src/validators/issue.ts:636–819`,
tests `server/src/__tests__/issue-recovery-actions.test.ts`.
Readers unblocked: `p33-recovery-overview.md`,
`w4-05-attention-run-history.md`.
