# W2-35: environment leases and delete blast radius

Builder: small. Production mode. Read `docs/guides/small-model-lanes.md` first and run the steps back to back.

**Goal and size.** Three original GET addresses, one table, one migration. Reuse the existing blast-radius handler at its original and current addresses. Report active runtime use and the lease blockers the current DELETE must respect. No wave prerequisite. The coordinator determines the migration number and receives the check output at handback.

**Threat sketch.** Environments are instance-scoped, but lease records belong to a company and can point at private issues. Use the existing board organization gate, company visibility and issue readability. Expose only lease facts suitable for board readers. A pending teardown or active sandbox must keep its environment reference, so check blockers again inside the delete transaction.

**Copy from** `crates/paperclip-server/src/routes_environments.rs` for the existing registry gates, blast-radius handler and DELETE conflict shape.

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_environment_leases.sql` | New table and indexes. |
| `crates/paperclip-db/tests/phase13_store.rs` | Append the version assertion after the last ordered migration assertion and increment the length. |
| `crates/paperclip-db/src/lib.rs` | Append migration to `MIGRATIONS`. Add lease row and reads by `EnvironmentRow` and the environment methods. Use the atomic guard below for environment deletion. |
| `crates/paperclip-server/src/routes_environments.rs` | Three registrations and lease read handlers, extending the existing blast-radius and DELETE paths. |
| `crates/paperclip-server/src/lib.rs` | Three API descriptions after the existing blast-radius description. |
| `crates/paperclip-server/tests/routes_environments.rs` | Add in-memory GET and delete-guard tests. |

## Step 1. Migration

```sql
CREATE TABLE IF NOT EXISTS environment_leases (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  environment_id TEXT REFERENCES environments (id) ON DELETE SET NULL,
  execution_workspace_id TEXT REFERENCES execution_workspaces (id) ON DELETE SET NULL,
  issue_id TEXT REFERENCES issues (id) ON DELETE SET NULL,
  heartbeat_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  status TEXT NOT NULL DEFAULT 'active'
    CHECK (status IN ('active','released','expired','failed','retained','pending_cleanup')),
  lease_policy TEXT NOT NULL DEFAULT 'ephemeral'
    CHECK (lease_policy IN ('ephemeral','reuse_by_environment','reuse_by_execution_workspace','retain_on_failure')),
  provider TEXT,
  provider_lease_id TEXT,
  acquired_at TEXT NOT NULL,
  last_used_at TEXT NOT NULL,
  expires_at TEXT,
  released_at TEXT,
  failure_reason TEXT,
  cleanup_status TEXT CHECK (cleanup_status IN ('pending','success','failed')),
  metadata_json TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS environment_leases_env_status_idx
  ON environment_leases (environment_id, status);
CREATE INDEX IF NOT EXISTS environment_leases_env_order_idx
  ON environment_leases (environment_id, last_used_at, created_at, id);
CREATE INDEX IF NOT EXISTS environment_leases_company_env_idx
  ON environment_leases (company_id, environment_id);
CREATE INDEX IF NOT EXISTS environment_leases_run_idx
  ON environment_leases (heartbeat_run_id);
```

The migration creates storage only. Seed test leases with explicit inserts. Keep provider context and nullable `environment_id` for retained history and orphan cleanup records. There is no new lease writer in this lane.

Check: `cargo test -j 8 -p paperclip-db`.

## Step 2. Store reads and delete guard

Add `pub struct EnvironmentLeaseReadRow { pub company_id: Uuid, pub issue_id: Option<Uuid>, pub value: Value }` by `EnvironmentRow`.

| Add on `Store` | Contract |
|---|---|
| `list_environment_leases(&self, environment_id: Uuid, status: Option<&str>) -> StoreResult<Vec<EnvironmentLeaseReadRow>>` | Match `environment_id` and optional exact `status`; sort by `last_used_at DESC, created_at DESC, id DESC`. |
| `get_environment_lease(&self, lease_id: Uuid) -> StoreResult<Option<EnvironmentLeaseReadRow>>` | Read by ID, including retained orphan rows with null environment. |
| `environment_delete_impact(&self, id: Uuid) -> StoreResult<Option<Value>>` | One consistent read of the environment, default flag, lease summaries, holder labels and static counts. No row gives `None`. |
| `delete_environment_if_unblocked(&self, id: Uuid) -> StoreResult<Option<Vec<String>>>` | `None` if missing, `Some([])` if deleted, and `Some(reasons)` if blocked. Use the same rules as `environment_delete_impact`. |

Lease projections join `execution_workspaces`, `issues`, and `heartbeat_runs` by reference ID **and** `company_id`. For a stored non-null `issue_id` without a same-company issue, exclude the lease from both reads. Project workspace/run references only when they belong to the lease company. If a same-company linked run points at an issue via `heartbeat_runs.issue_id` or a workspace points at an issue via `execution_workspaces.source_issue_id`, use those issue IDs in authorization too. To carry them, add `pub related_issue_ids: std::collections::BTreeSet<Uuid>` to `EnvironmentLeaseReadRow`. This is an internal field. A mismatched/missing related issue causes that workspace/run ID to project as null. Select `CASE WHEN failure_reason IS NOT NULL AND TRIM(failure_reason) <> '' THEN 1 ELSE 0 END AS has_failure` for safe failure presentation. Keep `provider_lease_id`, `metadata_json` and raw `failure_reason` out of the route projections.

Lease object keys `id`, `companyId`, `environmentId`, `executionWorkspaceId`, `issueId`, `heartbeatRunId`, `status`, `leasePolicy`, `provider`, `providerLeaseId`, `acquiredAt`, `lastUsedAt`, `expiresAt`, `releasedAt`, `failureReason`, `cleanupStatus`, `metadata`, `createdAt`, `updatedAt`. Optional columns serialize null when absent. `providerLeaseId` and `metadata` always serialize null. `failureReason` is `"Environment lease operation failed"` when stored text is nonempty, otherwise null. Status, policy and cleanup strings are the migration values. IDs and dates are strings where present.

**Count and guard.** For the read path start with `self.pool.begin_with("BEGIN").await?` and on PostgreSQL run `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY` before reading data. Read the registry row using its ID and driver and read `instance_settings.default_environment_id` for `singleton_key='default'`. A missing singleton gives no default. Count all `active` leases on the environment, regardless of expiry stamp. Count `pending_cleanup` separately. Reusable holders have policy `reuse_by_environment` or `retain_on_failure` and status `active`, `released`, `retained` or `failed`, matching the set used by the original delete decision. Join holder names to `execution_workspaces.name`, and the issue identifier/title to `issues.identifier`/`title`, filtering each join by company. Holder fields with no matching row are null. Sort holders by lease ID ascending.

Add `fn environment_delete_reasons(is_managed_local: bool, is_instance_default: bool, pending_cleanup: usize, reusable: usize, other_active: usize) -> Vec<String>` near `environment_from`. Emit in this order: `managed_local`, `instance_default`, `pending_sandbox_cleanup`, `reusable_sandbox_lease`, `active_lease` when the corresponding value is true/nonzero. `other_active` is the count of active rows outside the reusable holder set. The port has no runtime drain here, so require those leases to finish before deletion. Other released, expired or failed ephemeral history should not block. `canDelete` is true only for an empty list.

**Blast response.** Both addresses return the same JSON below, with computed values. Each holder has `leaseId`, `leasePolicy`, `executionWorkspaceId`, `executionWorkspaceName`, `issueId`, `issueIdentifier`, `issueTitle`.

```json
{
  "environmentId":"…","canDelete":true,"deleteBlockedReasons":[],
  "pendingCleanupLeaseCount":0,"reusableSandboxLeaseCount":0,"reusableSandboxLeaseHolders":[],
  "staticReferences":{
    "isManagedLocal":false,"isInstanceDefault":false,"agentDefaultCount":0,
    "executionWorkspaceSelectionCount":0,"issueSelectionCount":null,"projectSelectionCount":0,"secretBindingCount":0
  },
  "activeRuntimeUse":{"activeLeaseCount":0,"activeCustomImageSetupSessionCount":null,"hasActiveRuntimeUse":false}
}
```

Count agent defaults on `agents.default_environment_id`, workspace selections on `execution_workspaces.metadata_json` at `config.environmentId`, project selections on `projects.execution_workspace_policy` at `environmentId` and company secret-binding rows on `company_secret_bindings` with `target_type='environment'` and `target_id` equal to the registry ID. For JSON text, count only well-formed objects with a matching string. A workspace/project/agent reference is informational. Leave `issueSelectionCount` and `activeCustomImageSetupSessionCount` null because their storage does not exist yet. `hasActiveRuntimeUse` means `activeLeaseCount > 0` in this lane.

**Atomic delete.** Call the guarded store method from the existing DELETE handler. Begin with `self.begin_write().await?`; on PostgreSQL lock the environment row `FOR UPDATE` before inspecting related rows and lock its existing lease rows `FOR UPDATE` as part of that inspection. The environment lock conflicts with FK checks on new leases; the lease row locks serialize changes to existing statuses. On SQLite `begin_write` reserves the writer. Read the default flag in the same transaction, use `environment_delete_reasons`, delete only if empty, and commit. Clearable historical references use the migration's SET NULL relation. Make the existing public store `delete_environment(&self, id: Uuid) -> StoreResult<bool>` delegate to the guarded method (`false` for missing, `true` for deleted, `StoreError::Conflict` with joined reason codes for blockers). Keep HTTP success `200 {"ok":true}`. Keep the handler-local 409 shape `{"error":"…","deleteBlockedReasons":[…]}` and the existing messages for the first two blockers. For other blockers use the first reason, in order: `Cannot delete this environment while sandbox cleanup is pending.`, `Cannot delete this environment while it has a reusable sandbox lease.`, `Cannot delete this environment while a lease is active.` No runtime or provider action is triggered. Use real SQL reads for both blast addresses and remove the now-redundant route-local `delete_blocked_reasons` helper.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 3. Routes and rights

| Route | Handler and success |
|---|---|
| `GET /api/environments/{id}/delete-blast-radius` | Alias with `get(get_environment_blast_radius)` beside the existing `/api/environments/{id}/blast-radius`. Both use `environment_delete_impact`, retain the existing instance-admin gate and return 200 blast JSON. |
| `GET /api/environments/{id}/leases` | New `list_environment_leases_route`, 200 `[lease,…]`, including `[]`. |
| `GET /api/environment-leases/{leaseId}` | New `get_environment_lease_route`, 200 lease. |

For leases call `actor.require_board()` then the existing route-local `require_read_access`. After that, parse UUIDs and for list require `Store::get_environment(id)` to exist. Retain only rows where `actor.can_access_company(row.company_id)` and every ID in the union of `row.issue_id` and `row.related_issue_ids` is readable in that company. Use `routes_tree_control::tree_board_actor` and `Store::readable_tree_issues`; use the route's `is_full_reader` local-board bypass for issue checks while respecting any company-scoped key in `can_access_company`. Detail applies identical checks and returns the same 404 as an unknown ID. For list group checks by company to use one issue-visibility call per company. Drop unreadable rows before writing JSON. Return `Cache-Control: private, no-store` for the lease and blast-radius replies.

List accepts optional `status` (empty is absent). Accept the six migration statuses. A different value returns 400 `Invalid environment lease status`. Use `Query<HashMap<String,String>>`, with decoding error mapped to 400 `Invalid environment lease query` after auth. Ignore other keys. Missing/invalid environment IDs for list or blast return 404 `environment not found`; missing, invalid, or inaccessible lease IDs return 404 `environment lease not found`. Unexpected database errors are 500 `internal server error`. Errors use `{"error":"…"}` except existing DELETE's conflict object.

| Caller | Lease list/detail | Both blast-radius addresses |
|---|---|---|
| Nobody signed in | 401 `authentication required` | same |
| Agent of this company | 403 `board access required` | same |
| Agent of another company | 403 `board access required` before lookup | same |
| Viewer of this company | 200 on readable leases in that company | 403 `instance admin access required` |
| Member of this company | 200 on readable leases in that company | same |
| Administrator | Company admin behaves as member; instance admin sees its allowed companies | Instance admin 200; company admin 403 `instance admin access required` |
| Local board | 200 | 200 |
| Board of a different company | 200 list with foreign leases omitted; foreign lease detail 404 `environment lease not found` | 403 `instance admin access required` |
| Board with no organization access | 403 `board organization access required` | 403 `instance admin access required` |

Add three `&["get"]` descriptions after `/api/environments/{id}/blast-radius` in `src/lib.rs`. The module and router merge are already present.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4. Tests

Extend `crates/paperclip-server/tests/routes_environments.rs` using `local_router_with_store`, `auth_router`, `board_request`, `agent_request` and `anonymous_request`. Reuse in-memory stores. Seed company scopes or session/viewer fixtures as in `src/routes_workspace_preferences.rs`.

| Test | Input | Expected |
|---|---|---|
| `lease_reads_filter_order_and_repeat` | Same environment with active and released rows, status filter, repeat list and detail | Correct sorted subset, exact camelCase/nulls, no writes. |
| `lease_reads_refuse_agents_and_unscoped_actors` | Anonymous, agents of both companies, board with no organization, member and viewer | Exact rights table across list/detail and both blast addresses. |
| `lease_reads_keep_foreign_and_private_references_hidden` | Two companies sharing an environment, two people in one company, lease tied indirectly to another person's private issue | Foreign/unreadable rows omitted or detail 404. Cross-company references never exposed. |
| `lease_reads_reject_invalid_query_and_missing_ids` | Unknown status, malformed and missing UUIDs | 400 or 404 with exact text. |
| `lease_projection_omits_provider_context` | Metadata, a raw failure and provider lease ID on saved record | Public fields agree with stored status and IDs; provider lease ID and metadata null, safe failure text. |
| `blast_alias_reuses_report_and_enforces_lease_guards` | Active ephemeral, pending cleanup, reusable retained, released ephemeral, plus one holder with workspace and issue | Both addresses equal; correct counts/reasons; DELETE gives 409 and preserves evidence while blocked, succeeds after blockers are released/expired as appropriate, leaves eligible historical lease rows with null environment. |
| `blast_existing_local_and_default_guards_still_apply` | Existing fixture-style local and instance-default environments | Existing reasons and DELETE response continue to match; returning either new alias or existing address does not change data. |

Check: `cargo test -j 8 -p paperclip-server --test routes_environments`, then format and clippy from the guide.

## Differences from the original

- Per-company and private-issue checks constrain instance-environment lease reads to the port's existing resource visibility. Reserved provider context and raw failure detail stay in storage. Exact 400/404 errors make unknown filters and invalid IDs predictable.
- The blast-radius alias preserves Rust's existing instance-admin requirement and adds the original counts where the port has evidence. Unsupported sources are null. Active leases that the port cannot drain block deletion until released; the Rust path does not attempt provider teardown.

Coordinator sources: wave split W2-35; route-gap section 2, `routes/environments.ts` lines 766, 1170 and 1183; original `services/environments.ts` (`toEnvironmentLease`, `getDeleteBlastRadius`, `listLeases`, `getLeaseById`), `packages/db/src/schema/environment_leases.ts`, `packages/shared/src/types/environment.ts` and `__tests__/environment-routes.test.ts`.
