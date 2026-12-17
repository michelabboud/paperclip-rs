# W4-02 Read personal inbox agent policy

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-37. Size: 2 routes, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** Show the policy a person chose for agents acting in their inbox. Administrators with the existing
company permission can read an active company member's policy.

**Threat sketch.** A board user or agent might probe another person's consent settings. Take the identity from
the signed-in actor for the personal address. Reuse the port's company permission gate for the administrative
address, then require active membership of the subject in the same company. Both addresses read state only.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for the request and in-memory test setup.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | Add the projection reader beside W4-37's policy writer |
| `crates/paperclip-server/src/routes_access.rs` | W4-37 exposes `assert_company_permission` to its writer. Use it unchanged. |
| `crates/paperclip-server/src/routes_inbox_agent_policy_reads.rs` | New router, handlers and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and GET on the two existing descriptions |

## Step 1. Store projection

W4-37 owns the `user_inbox_agent_policies` table, enforcement and mutations. This reader uses
`id, company_id, user_id, mode, allowed_agent_ids, created_at, updated_at`, with JSON text for
`allowed_agent_ids` and a single row per company/user. No migration in this brief.

Add `pub async fn read_inbox_agent_policy(&self, company_id: Uuid, user_id: &str) -> StoreResult<Value>`
on `Store` beside the writer. Select `id, mode, allowed_agent_ids, created_at, updated_at` with bound
`WHERE company_id = ? AND user_id = ?`. Read with the existing `text` and `opt_json` helpers.
Validate the stored list as an array of UUID strings with no null entries and mode as `open`, `allowlist`,
or `disabled`.
A malformed stored value gives `StoreError::InvalidData` or `StoreError::InvalidJson`. Only a missing
row produces the default. Use the response keys below and return null timestamps/id for that default.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 2. Routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/users/me/inbox-agent-policy` | 200, policy of the requesting board user |
| `GET /api/companies/{cid}/users/{userId}/inbox-agent-policy` | 200, policy of the specified active company user |

Return exactly
`{"id":"uuid","companyId":"uuid","userId":"text","mode":"open","allowedAgentIds":[],"materialized":true,"createdAt":"timestamp","updatedAt":"timestamp"}`
with the stored values when present. The missing-row default keeps the same keys with `id:null`,
`materialized:false`, mode `open`, an empty array and both times null. Keep the distinction between
a default and a saved open policy. The strong admission check uses only saved choices as explicit consent.

Parse company UUID, call `actor.require_company(cid)?` and check `Store::get_company` first.
For `me`, use `crate::routes_issues::board_user_id(&actor)` for an actual board actor. A same-company
agent receives 401 `Board user context required`. For the administrative address call
`crate::routes_access::assert_company_permission(&state, &actor, cid, "users:manage_permissions")`.
After this gate, parse the person id as a UUID and call `Store::find_membership(cid, "user", user_id)`.
Only `status = 'active'` passes. A missing, inactive, malformed or foreign subject gives 404
`Active company user membership not found`. Do not substitute the caller's own id on the administrative
path, even when its UUID happens to match their identity.

| Caller | GET me | GET specified person |
|---|---|---|
| Nobody signed in | 401 `authentication required` | Same |
| Agent of this company | 401 `Board user context required` | 200 with the exact company grant, otherwise 403 |
| Agent of another company | 404 `resource not found` | Same |
| Viewer | Own policy | 200 with the grant, otherwise 403 |
| Member | Own policy | 200 with the grant, otherwise 403 |
| Administrator | Own policy | 200 for company owner, effective instance admin, or holder of the exact grant |
| Local board | Own `local-board` policy | 200 for active company users |

The exact 403 texts from the shared permission gate are `Permission denied` or
`permission grant with a scope is not honored by the bounded access core` for a scoped-only grant.
Invalid, missing or inaccessible company is 404 `resource not found` for an authenticated caller.
Use `ApiError` for failures, including 500 `internal server error` for unexpected store errors.
The GET handlers ignore unrelated query keys.

Add `pub mod routes_inbox_agent_policy_reads;` and its `routes()` merge next to the W4-37 policy router.
Add `"get"` to the method list of each existing API description for the addresses above. The router's
static `me` segment takes precedence over `{userId}`.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the copy file's `session_board` and agent setup. W4-37 supplies fixtures for stored policies and active,
inactive and unauthorized agent access. To create grants use `Store::set_principal_grants(company_id,
principal_type, principal_id, &grants, None)` from `crates/paperclip-db/src/lib.rs`. Keep a granted and
an ungranted caller for the administrative tests.

| Test | Input | Expected |
|---|---|---|
| `inbox_policy_default_does_not_materialize` | GET me twice, then read an explicitly saved open policy | Default has false and null id/times on both reads. Saved row has true, a UUID and times. |
| `inbox_policy_self_targets_current_user` | Same company, two members with different allowlists plus a query string naming the other person | Each receives only their own policy and the two rows stay unchanged |
| `inbox_policy_admin_uses_existing_permission` | Member and same-company agent with no grant, then exact grant, then scoped-only grant | 403, 200 and 403 respectively |
| `inbox_policy_admin_requires_active_subject` | Administrator checks inactive, unknown, foreign and malformed person ids | Same 404 body in all four cases |
| `inbox_policy_read_gates_and_cross_company` | Anonymous and both company agents on GET me, board viewer, invalid and inaccessible company | 401, 401, 404, 200, and company 404 respectively |
| `inbox_policy_read_bad_storage_fails_closed` | Fixture policy with corrupt JSON, then repeat GET | Both return 500, with policy bytes and activity unchanged |

Check with `cargo test -j 8 -p paperclip-server --lib routes_inbox_agent_policy_reads`, then format and clippy
from the guide.

## Differences from the original

- Missing policies also carry `id:null` to keep the response shape fixed.
- Company denials and error envelopes follow the Rust port. The administrative address accepts a UUID user id
  and uses the port's existing unscoped company grant check.

Source anchors for the coordinator are `server/src/routes/inbox-agent-policy.ts:15–43,68–89`,
`server/src/services/inbox-agent-policy.ts:7–26`, `server/src/services/authorization.ts:2525–2590`,
`packages/db/src/schema/user_inbox_agent_policies.ts`, and `server/src/__tests__/inbox-agent-policy-routes.test.ts`.
