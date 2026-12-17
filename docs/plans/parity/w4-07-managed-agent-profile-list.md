# W4-07 Managed agent profile list

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-31. Size: 1 route, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** A board operator can list the company's saved Claude Managed Agent profile metadata and its qualification
state.

**Threat sketch.** An agent or a user from another company could try to enumerate profile and key reference ids.
Use the existing board/company gate, read only the named metadata columns, and keep the reference as an opaque
UUID. The store does not select data from the secret store.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for the company read gate and tests.

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | New list method beside W4-31's managed profile writer |
| `crates/paperclip-server/src/routes_managed_agent_profile_list.rs` | New GET and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and GET on the existing description |

## Step 1. Store

W4-31 owns `managed_agent_profiles` and its validated metadata. No migration here. Add
`pub async fn list_managed_agent_profile_metadata(&self, company_id: Uuid) -> StoreResult<Vec<Value>>`
beside the writer. Query:

```sql
SELECT id, company_id, profile_key, display_name, service, anthropic_agent_id,
       agent_version, environment_id, beta_version, default_model,
       default_max_list_cost_cents, api_key_secret_id, enabled, retention_acknowledged,
       qualification, qualified_at, qualified_revision, created_at, updated_at
FROM managed_agent_profiles
WHERE company_id = ?
ORDER BY display_name ASC, id ASC
```

Use the exact output mapping below. Convert integer flags to booleans, validate `api_key_secret_id` as a UUID,
and decode `qualification` as an object. It is either `{}` or the writer's allowlisted attestation with
`probedAt,betaVersion,environmentPolicy,agentCapabilities`. For a nonempty object return those fields only, and
require their values to be strings. Unexpected malformed values give a store error, as with malformed JSON,
without falling back to arbitrary stored data. The query binds only the company id. No writes, logs, joins or
calls to the provider.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 2. Route

`GET /api/companies/{cid}/managed-agent-profiles` returns 200 and a list, or empty `[]`. Each row is exactly
`{"id","companyId","profileKey","displayName","service","anthropicAgentId","agentVersion","environmentId","betaVersion","defaultModel","defaultMaxListCostCents","apiKeySecretId","enabled","retentionAcknowledged","qualification","qualifiedAt","qualifiedRevision","createdAt","updatedAt"}`.
Each field maps to its listed SQL column. Ids/times are strings, cost cents is an integer, flags booleans,
`qualification` is an object, and absent qualification time and revision are JSON null. The supported
`service` is `anthropic_managed_agents` and the profile's default model is `claude-sonnet-5`.

With the authenticated API layer, parse the company UUID and call `actor.require_company`,
then `actor.require_board` and `Store::get_company`. Unknown, malformed and inaccessible company all answer
404 `resource not found`.
Return `Json<Value>` as in the pattern and use `ApiError` for errors (unexpected store error is 500
`internal server error`). The original ignores query keys. Do the same.

| Caller | Result |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 403 `board access required` |
| Agent of another company | 404 `resource not found` |
| Viewer | 200 within company access |
| Member | 200 within company access |
| Administrator | 200 within company access |
| Local board | 200 for an existing company |

Register `pub mod routes_managed_agent_profile_list;` beside the W4-31 module and merge its `routes()`
after the W4-31 router. Add `"get"` to the existing description method list for
`/api/companies/{cid}/managed-agent-profiles` in `crates/paperclip-server/src/lib.rs`.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the in-memory fixtures of the copy file and W4-31's fixtures for storing a disabled profile, a
qualified one and its opaque reference to a dummy company credential. No provider or credential resolution.

| Test | Input | Expected |
|---|---|---|
| `managed_profile_list_defaults_and_orders` | Read before profiles exist, then two profiles with different names | First empty. Then ordered by name, all documented keys and actual booleans/nulls |
| `managed_profile_list_outputs_only_metadata` | Qualified and disabled profiles, fixture secret material | Response contains the reference UUID and attestation fields only. No material or ciphertext |
| `managed_profile_list_is_company_scoped` | Same key in two tenants, foreign company UUID, invalid UUID | Own row only, 404 for the others. No data changed |
| `managed_profile_list_follows_board_roles` | Both agent types, anonymous, viewer, second board member in same company | 403/404/401 as above. Viewer and second board member can read the same public company rows |
| `managed_profile_list_repeat_is_read_only` | Read same populated company twice | Identical output, no new rows or activity |

Check with `cargo test -j 8 -p paperclip-server --lib routes_managed_agent_profile_list`, then format and clippy.

## Differences from the original

- The list uses a fixed projection and UUID tie-break for duplicate display names. Cross-company access has the
  port's 404 behavior.

Source anchors for the coordinator are `server/src/routes/managed-agent-profiles.ts:41–46`,
`server/src/services/managed-agent-profiles.ts:109–120`, `packages/db/src/schema/managed_agent_profiles.ts`,
and `server/src/__tests__/managed-agent-profile-routes-authz.test.ts`.
