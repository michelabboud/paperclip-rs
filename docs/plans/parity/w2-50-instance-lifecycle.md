# W2-50 · Instance lifecycle and unarchive primary

Builder: strong. Unarchiving changes task eligibility on a Cloud-managed instance. The upstream transition also notifies the Cloud harness.
Dev mode: production. Size: 2 routes, no migration, 1 new Rust file.

**Goal.** An instance administrator can see the state of the Cloud-pinned company and restore it if archived.

**Threat sketch.** Company status controls dispatch. Keep both routes behind the existing instance-admin gate. Derive the target from trusted startup configuration and commit the change and its audit together.

**Copy from** `crates/paperclip-server/src/routes_core.rs` for transport and company status. Read `auth.rs` for `require_instance_admin` and `routes_issues.rs` for `board_user_id`, in the same directory.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-server/src/config.rs` | Add optional Cloud stack metadata to `Config` and populate it in `from_getter_and_file` |
| `crates/paperclip-db/src/lib.rs` | Add two methods next to `update_company` |
| `crates/paperclip-server/src/routes_instance_lifecycle.rs` | Add the two handlers and their tests |
| `crates/paperclip-server/src/lib.rs` | Add the module, merge after `routes_core::routes()`, and add the two addresses to `ROUTE_CATALOG` after `/api/instance/settings/experimental` |

The builder runs the steps and hands back check output. The coordinator admits the next ready task as soon as this task closes. This plan has no build prerequisite.

## Step 1 · Read the Cloud stack identifier

Add `pub cloud_stack_id: Option<String>` to `Config` after `cloud_managed`. Use the existing getter to read `PAPERCLIP_CLOUD_STACK_ID`, trim it, and turn blanks into `None`. Keep the value out of `Debug`.

Check `cargo check -j 8 -p paperclip-server`.

## Step 2 · Store

Use existing `companies` and `activity_log` columns from `crates/paperclip-db/migrations/0001_phase1.sql`. Bind SQL values with `?`.

| Method to add on `Store` | Behavior |
|---|---|
| `pub async fn primary_company_lifecycle(&self, id: Uuid) -> StoreResult<(Option<String>, i64)>` | One `SELECT MAX(CASE WHEN id = ? THEN status END) AS primary_status, COUNT(CASE WHEN id <> ? AND status <> ? THEN 1 END) AS other_count FROM companies`. Bind the same ID twice and `archived`. Paused siblings count. |
| `pub async fn unarchive_primary_company(&self, id: Uuid, actor_id: &str) -> StoreResult<Option<(String, bool)>>` | Start `self.begin_write().await?`. Read `SELECT status FROM companies WHERE id = ?` on SQLite, where `begin_write` takes the writer lock. Append `FOR UPDATE` on PostgreSQL by choosing a separate static SQL literal. Commit and return `None` for missing or `Some((status, false))` for a nonarchived row. For an archived row run `UPDATE companies SET status = ?, updated_at = ? WHERE id = ? AND status = ?` with `active`, `fmt_time(now())`, the pinned ID and `archived`. Require one changed row, insert the audit below and commit. Return `Some(("active".to_owned(), true))`. |

For the audit reuse the column list in `Store::log_activity`, executing the insert on the same transaction. Use `new_id()`, the same timestamp as the update, actor type `user`, `routes_issues::board_user_id` as `actor_id`, action `company.reactivated`, entity type `company`, the primary ID for both company and entity, and null agent/run. Details are `{"agentsRestored": n}`. Count `agents` with `company_id = ? AND pause_reason = ?` binding `company_archived` as upstream does. That count is informational. Roll back the status if the audit fails. Concurrent calls can win the conditional update once.

Check `cargo check -j 8 -p paperclip-db`.

## Step 3 · Routes

Add `fn primary_company_id(config: &Config) -> Result<Uuid, ApiError>` in the new routes file. Require `config.cloud_managed` and a stack id. Missing either gives 404 `not_cloud_managed`. Hash the UTF-8 string `paperclip-cloud-tenant-company:<trimmed stack id>` with `sha2::Sha256`. Take the first 16 bytes. Set byte 6 to `(byte & 0x0f) | 0x50` and byte 8 to `(byte & 0x3f) | 0x80`. Use `Uuid::from_bytes`. This is the Cloud provisioning identifier, so use the derived ID even when no company exists.

Run `actor.require_instance_admin()?` first, then `primary_company_id`. No request body or query parameter is used. The status change makes the company active. This handler performs no process restart, task drain, data deletion, agent wakeup, or network call.

| Route | Success |
|---|---|
| `GET /api/instance/lifecycle` | 200 `{"primaryCompanyId":"<uuid>","primaryCompanyStatus":"active","otherUnarchivedCompanyCount":2}`. Status is `active`, `paused`, `archived`, or the literal `missing`. |
| `POST /api/instance/lifecycle/unarchive-primary` | 200 `{"status":"active","changed":true}` after the transition. Otherwise `{"status":"active","changed":false}` or `{"status":"paused","changed":false}`. |

Errors use `{"error":"<text>"}`. In addition to the rights below, POST on a missing primary is 404 `primary_company_not_found`. Unexpected store errors are 500 `internal server error`.

**Rights**

| Caller | Both routes |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 403 `board access required` |
| Agent of another company | 403 `board access required` |
| Viewer | 403 `Instance admin required` |
| Member | 403 `Instance admin required` |
| Administrator | Effective instance administrator allowed. Company administrator alone gets 403 `Instance admin required`. |
| Local board | Allowed on the existing loopback-only path |

Check `cargo check -j 8 -p paperclip-server`.

## Step 4 · Tests

Use `Store::connect_memory()` and `Config::from_getter` for startup fixtures. Seed company rows with explicit IDs. Use direct `Actor` fixtures for the rights matrix and assembled `crate::app` requests for wiring.

| Test | Input | Expected |
|---|---|---|
| `lifecycle_uses_cloud_pinned_id` | Stack `fixture-stack`, archived pinned row, active and paused siblings, archived sibling | 200 with ID `a53a8fef-9924-5602-a47d-6251e486eb49`, status `archived`, count 2 |
| `lifecycle_reports_missing_primary` | Managed stack with only an active sibling | GET 200, `missing` and count 1. POST 404 `primary_company_not_found`. |
| `cloud_metadata_is_required` | Self-hosted with a stack id, or managed with blank/missing stack id | Both routes return 404 `not_cloud_managed` to an instance admin |
| `caller_cannot_supply_target` | Attempt to target a sibling via body or query | Only the derived company can change |
| `unarchive_is_idempotent_and_attributed` | Archived primary, two instance admins call POST | First `changed:true`, second `changed:false`, one audit for the first caller. Siblings and unrelated agent rows retain their original data. |
| `concurrent_unarchive_audits_once` | Two overlapping POSTs for an archived primary | One `changed:true`, one `changed:false`, one audit with the winning caller |
| `unarchive_preserves_paused_status` | Pinned company paused | 200 `{"status":"paused","changed":false}`, no audit or timestamp change |
| `unarchive_is_atomic` | Reject audit insertion in the test database | 500 and the primary is still archived |
| `instance_admin_gate_precedes_config_lookup` | Exercise all refused callers on a self-hosted instance | 401 or 403 from the rights table without checking Cloud metadata |

Check `cargo test -j 8 -p paperclip-server --lib routes_instance_lifecycle`, then format and run clippy from the guide.

## Differences from the original

- The Rust actor model has no verified Cloud control assertion. Both routes use Rust instance-admin authentication and audit the actual caller. They do not add a trusted-header identity.
- Upstream also promotes deferred work, signals background workers, and sends a post-commit lifecycle notification to Cloud. This port changes status and audits it like an instance-local company operation. Cloud convergence and upstream dispatch notifications require their own Rust integration.
- The status transition and audit commit together. A stale concurrent request reports the persisted current status with `changed:false`.

Coordinator reference `server/src/routes/instance-settings.ts:492,520`, `server/src/services/cloud-instance.ts:92,112`, `server/src/services/companies.ts:313`, and `server/src/__tests__/instance-settings-routes.test.ts:1760`.
