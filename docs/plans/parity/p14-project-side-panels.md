# P14: project environments and outside objects

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 2 routes, no table, 1 new file.

**Goal.** Two read routes for the project side panels and project creation: compatible project environments for a company
(and which one is selected by default), and the summary of outside objects linked to a project's open tasks. Outside
objects are tracked in wave 3, so the summary route checks project read access and returns the empty summary shape.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (module layout, router setup, test
helpers) and `crates/paperclip-server/src/services/skill_access.rs` (`readable_project_ids`).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_project_side_panels.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | `pub mod`, `.merge(…)`, and 2 entries in `API_DESCRIPTIONS` |

No migration and no store change: `Store::get_company`, `Store::list_environments`, `Store::get_instance_settings`,
`Store::get_agent`, and `Store::get_project` in `crates/paperclip-db/src/lib.rs`, plus
`crate::services::skill_access::readable_project_ids`, already exist.

## Step 1: project environment options

Write a plain helper so the selection rules are easy to verify:

```rust
pub(crate) fn project_environment_options(
    environments: &[EnvironmentRow],
    settings: &Value,
    agent_default_environment_id: Option<Uuid>,
) -> Value
```

Inputs from `Store`: `environments` is `list_environments(Some("active"), None).await?`, and `settings` is
`get_instance_settings().await?` (`{"defaultEnvironmentId", "general", "experimental"}`). Rules, in order:

1. `settings_default`: parse `settings["defaultEnvironmentId"]` as a `Uuid` when it is a string, else `None`.
2. `forced_kubernetes`: `settings["general"]["executionMode"].as_str() == Some("kubernetes")`.
3. `managed_only`: `settings["experimental"]["enableManagedSandboxOnly"].as_bool() == Some(true)`.
4. `preferred_id`: `agent_default_environment_id.or(settings_default)`.
5. `preferred`:
   - If `preferred_id` is `Some(id)`: find the first `active` row with `env.id == id` (if absent or archived, `None`; do
     not fall back to `local` when a preferred id was set).
   - If `preferred_id` is `None`: find the first `active` row with `env.driver == "local"`.
   - If `forced_kubernetes`: replace `preferred` with the first `active` row where `env.driver == "sandbox"` and
     `env.metadata.get("managedKubernetesSandbox") == Some(&Value::Bool(true))`.
   - Else if `managed_only` and (`preferred.is_none()` or `preferred.is_some_and(|e| e.driver == "local")`): replace
     `preferred` with the first `active` row where `env.driver == "sandbox"` and
     `env.metadata.get("managedByPaperclip") == Some(&Value::Bool(true))`.
6. Keep each `active` row where:
   - not (`forced_kubernetes` && `Some(env.id) != preferred.map(|e| e.id)`),
   - not (`managed_only` && `env.driver == "local"`), and
   - `storage_for_environment(env)` is `Some(plugin_id)`:
     - `driver == "local" | "ssh"` -> `Some(None)` (`storageProviderPluginId: null`),
     - `driver == "sandbox"` -> `None` when `env.config.get("provider").and_then(Value::as_str) == Some("fake")`, else
       `Some(None)`,
     - any other driver (including `"plugin"`) -> `None`.
7. Group kept rows by `storageProviderPluginId` (currently `None` for all kept rows). Each environment item is strictly
   `{"id": env.id.to_string(), "name": env.name}` — never include `config`, `envVars`, or `metadata`.
8. Sort environments in each group by `(env.name.to_lowercase(), env.name.clone(), env.id)`. Sort non-empty `groups`
   by `(group.environments[0].name.to_lowercase(), group.environments[0].name.clone(), group.storage_provider_plugin_id)`.
9. `default_available`: `preferred` is `Some(p)` and `groups` contains `p.id`.
   `default_environment_id`: `Some(p.id)` if `default_available`; else `Some(groups[0].environments[0].id)` when
   `groups.len() == 1`; else `None`.
10. `error`: when `default_environment_id.is_none()` and (`preferred_id.is_some()` || `forced_kubernetes` ||
    `managed_only` || `!environments.is_empty()`), return
    `Some("The default environment cannot use project workspace storage. Select an available environment or repair the default environment configuration.")`;
    otherwise `None`.

Exact 200 JSON shape:

```json
{
  "groups": [
    {
      "storageProviderPluginId": null,
      "environments": [{ "id": "<uuid>", "name": "<name>" }]
    }
  ],
  "defaultEnvironmentId": "<uuid>" | null,
  "error": "<text>" | null
}
```

## Step 2: routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/project-environments` | 200 options object from Step 1 |
| `GET /api/projects/{id}/external-object-summary` | 200 empty summary object (below) |

**Handler 1 (`GET /api/companies/{cid}/project-environments`):**
1. If `matches!(actor, Actor::None)`, return `Err(ApiError::unauthorized("authentication required"))`.
2. Parse `cid` as `Uuid`; on failure return `Err(ApiError::not_found("company not found"))`.
3. `actor.require_company(cid)?`.
4. `state.store.get_company(cid).await?` (404 when missing).
5. Resolve `agent_default_environment_id`: for `Actor::Agent { agent_id, .. }`, call `state.store.get_agent(agent_id).await`;
   use `agent.default_environment_id` when `agent.company_id == cid`, `None` on `StoreError::NotFound(_)`, and propagate
   other store errors. For `Actor::Board { .. }`, use `None`.
6. Load `settings = state.store.get_instance_settings().await?` and
   `environments = state.store.list_environments(Some("active"), None).await?`, and return `200` with
   `project_environment_options(&environments, &settings, agent_default_environment_id)`.

**Handler 2 (`GET /api/projects/{id}/external-object-summary`):**
1. If `matches!(actor, Actor::None)`, return `Err(ApiError::unauthorized("authentication required"))`.
2. Parse `id` as `Uuid`; on failure return `Err(ApiError::not_found("Project not found"))`.
3. Fetch `project = state.store.get_project(project_id).await`, mapping `StoreError::NotFound(_)` to
   `ApiError::not_found("Project not found")`.
4. Check company access: `actor.require_company(project.company_id)` mapping `ApiError::NotFound(_)` to
   `ApiError::not_found("Project not found")` so missing and cross-company projects give the identical 404 body.
5. Check project privacy: call
   `crate::services::skill_access::readable_project_ids(&state.store, &actor, project.company_id, &[project.id]).await?`.
   If `!readable.contains(&project.id)`, return `Err(ApiError::not_found("Project not found"))`.
6. Return `200` with the empty external-object summary (outside objects are wave 3):

```json
{
  "total": 0,
  "byStatusCategory": {},
  "byLiveness": {},
  "highestSeverity": "neutral",
  "staleCount": 0,
  "authRequiredCount": 0,
  "unreachableCount": 0,
  "objects": []
}
```

**Rights:**

| Caller | `project-environments` | `external-object-summary` |
|---|---|---|
| nobody signed in | 401 | 401 |
| agent of this company | 200 (uses agent's `defaultEnvironmentId`) | 200 on open or granted private project; 404 on ungranted private project |
| agent of another company | 404 | 404 `Project not found` |
| viewer of this company | 200 | 200 on open or granted private project; 404 on ungranted private project |
| member of this company | 200 | 200 on open or granted private project; 404 on ungranted private project |
| administrator (instance admin) | 200 | 200 (including private projects) |
| local board | 200 | 200 (including private projects) |
| non-member user / other scoped key / bad UUID / unknown id | 404 | 404 `Project not found` |

Register in `crates/paperclip-server/src/lib.rs`:
- `pub mod routes_project_side_panels;` next to the other `routes_…` modules,
- `.merge(routes_project_side_panels::routes())` after `routes_workspace_preferences::routes()`,
- two entries in `API_DESCRIPTIONS`:
  - `("/api/companies/{cid}/project-environments", &["get"], "List compatible project environments and the caller's default")`
  - `("/api/projects/{id}/external-object-summary", &["get"], "Get external object status summary for a project")`

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3: tests

In `crates/paperclip-server/src/routes_project_side_panels.rs`, with test helpers copied from
`routes_workspace_preferences.rs`. Seed environments with `state.store.create_environment`, defaults with
`state.store.set_instance_default_environment`, experimental flags with `state.store.set_instance_experimental`,
`general` with `UPDATE instance_settings SET general_json = ? WHERE singleton_key = 'default'`, and agent defaults with
`UPDATE agents SET default_environment_id = ? WHERE id = ?`.

For `external-object-summary` tests: `readable_project_ids` reads `users` and `company_memberships`, so seed human
members and viewers with `state.store.create_user`, `state.store.ensure_membership` (`Some("operator")` or
`Some("viewer")`), and `state.store.create_session` (sending `cookie: pc_session=<token>` as in
`crates/paperclip-server/tests/routes_phase35_visibility.rs`); for agent keys pass `"responsibleUserId": "local-board"`
instead of `"user-1"`. Mark private projects with `UPDATE projects SET visibility = 'private' WHERE id = ?` and grant
access with `state.store.insert_project_access_member`.

| Test | Expect |
|---|---|
| `project_environments_empty_company_returns_empty_and_null_error` | no environments, no default: `groups: []`, `defaultEnvironmentId: null`, `error: null`; repeated GET matches |
| `project_environments_groups_active_envs_sorts_and_omits_secrets` | local, ssh with secret config/envVars, sandbox, fake sandbox, archived ssh, plugin driver: fake/archived/plugin excluded, sorted by name, no `config`/`envVars`/`metadata` in response |
| `project_environments_prefers_agent_then_instance_default_then_local` | board uses instance default or local; agent uses its `default_environment_id`, then instance default once cleared |
| `project_environments_honors_managed_only_and_forced_kubernetes` | `enableManagedSandboxOnly` hides `local` and picks `managedByPaperclip` sandbox; `executionMode: "kubernetes"` returns only `managedKubernetesSandbox` sandbox |
| `project_environments_reports_error_when_default_unavailable_and_only_incompatible_exist` | archived default or fake-only sandbox: `defaultEnvironmentId: null` and non-null `error` |
| `external_object_summary_returns_empty_shape_for_open_project_repeatedly` | 200 twice with the exact 8-key empty JSON |
| `external_object_summary_enforces_private_project_access_for_other_person_and_agent` | private project: local board and instance admin 200; member and viewer without grant 404 `Project not found`; granted second person 200 while ungranted person stays 404; same-company agent 404 before grant and 200 after grant |
| `bad_inputs_and_other_companies_are_not_found` | `not-a-uuid`, unknown UUID, and another company's company/project id -> 404 on both routes (uniform `Project not found` on the second route) |
| `signed_out_callers_are_unauthorized` | `Actor::None` -> 401 on both routes |

Check: `cargo test -j 8 -p paperclip-server --lib routes_project_side_panels`, then `cargo fmt --all` and clippy from the
guide.

## Differences from the original

- 404 instead of 403 for an unreachable company or non-UUID path id, as everywhere in this port.
- `external-object-summary` always returns the empty summary shape because outside objects (`external_objects` and
  `external_object_mentions`) are wave 3.
- `project-environments` excludes `plugin`-driver environments and omits `built_in_managed_resources` company-ownership
  filtering because neither workspace-provider plugins nor `built_in_managed_resources` exist in this port yet.
- Board callers on `project-environments` fall back to `instance_settings.default_environment_id` because
  `user_company_preferences.primary_agent_id` is wave 4.
- Environment name sorting uses case-insensitive then exact string order plus UUID tiebreak instead of JS `localeCompare`.
- Only UUID project IDs are accepted on `/api/projects/{id}/external-object-summary` (no shortname lookup, matching
  `routes_core.rs`).

For the coordinator's check: `server/src/routes/projects.ts` (lines 383–399), `server/src/services/project-environments.ts`,
`server/src/services/project-workspace-provider.ts` (`projectStorageForEnvironment`), `server/src/services/external-objects.ts`
(`getProjectSummary`, `emptySummary`), and `server/src/__tests__/project-environments.test.ts`.
