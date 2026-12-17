# W2-14 · Instance general settings

Dev mode is production. For the builder, read `docs/guides/small-model-lanes.md` first. Size is 2 routes, 0 migrations.
This lane has no prerequisite. The coordinator accepts the evidence and starts the next authorized task at close-out.

**Threat sketch.** A company viewer, company administrator or agent can try to change instance-wide settings.
Reads require board organization access. Writes require instance authority and respect hosting operator controls.
Validate the four public fields before persistence. Commit the settings and activity rows together.

**Goal.** Board members can read the instance's general settings. An instance administrator can update individual fields.
The effective feedback sharing preference is available to the feedback lane.

**Copy from** `crates/paperclip-server/src/routes_environments.rs` for handlers, gates and the placement of the general route.

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/0017_environments_hardening.sql` | Read only. It already creates and seeds `instance_settings.general_json`. |
| `crates/paperclip-db/src/lib.rs` | General settings readers and writer beside `set_instance_experimental`. |
| `crates/paperclip-server/src/config.rs` | Parse the two general-setting operator inputs in `Config::from_getter_and_file`. |
| `crates/paperclip-server/src/routes_environments.rs` | Handlers, validation and route registration beside the experimental settings. |
| `crates/paperclip-server/src/lib.rs` | One API description entry. |
| `crates/paperclip-server/tests/routes_environments.rs` | In-memory tests using its existing request helpers. |

## Step 1 · Operator inputs and the public view

Add `general_hidden_fields: BTreeSet<String>` and `general_feedback_default: Option<String>` as public `Config` fields.
Use the existing injected environment getter so tests can pass independent configurations without changing process state.

- `PAPERCLIP_HIDDEN_SETTINGS` is comma-separated and trimmed. Collect the suffixes of the recognized keys
  `instance.general.censorUsernameInLogs`, `instance.general.backupRetention` and
  `instance.general.feedbackDataSharingPreference`. Duplicate keys have one effect. Ignore all other entries here.
- `PAPERCLIP_SETTING_DEFAULTS` is unset when absent or blank. Otherwise require a JSON object. Its only general default
  is `feedbackDataSharingPreference`, which accepts `allowed`, `not_allowed` or `prompt`. Ignore unknown keys.
  Add `ConfigError::InvalidGeneralSettingDefaults` rendered as
  `invalid PAPERCLIP_SETTING_DEFAULTS: expected a JSON object with a valid feedbackDataSharingPreference`.
  Use that error on malformed input or a bad known value, without echoing the environment value. Boot fails on this error.
- Use the existing `state.config.cloud_managed` flag for the execution-mode lock.

Both routes return the general object itself. Exact default JSON is:

```json
{
  "censorUsernameInLogs": false,
  "feedbackDataSharingPreference": "prompt",
  "backupRetention": {"dailyDays": 7, "weeklyWeeks": 4, "monthlyMonths": 1},
  "executionMode": null
}
```

Add `pub fn instance_general_view(stored: &Value, feedback_default: Option<&str>) -> Value` in the database crate beside
the store methods. Ignore unknown stored keys in the view. Fill absent fields and absent backup retention members with
their defaults above. Treat a stored null execution mode as absent. If any recognized stored value is invalid, or the
stored value is a non-null non-object, use the whole default object before applying the overlay. Invalid JSON text from
the database is a store error. Substitute the operator feedback default only when the normalized stored preference is
`prompt`. Read-time defaults never require a settings write. W2-15 uses the same effective view.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 2 · Store the patch atomically

Add these public items beside `Store::set_instance_experimental`. `Value` is `serde_json::Value`.

```rust
pub enum InstanceGeneralUpdate {
    Updated(Value),
    ExecutionModeManaged,
    OperatorManaged(String),
}

// On impl Store
pub async fn get_instance_general(
    &self, feedback_default: Option<&str>,
) -> StoreResult<Value>;
pub async fn set_instance_general(
    &self, actor_user_id: &str, patch: &serde_json::Map<String, Value>,
    cloud_managed: bool, hidden_fields: &std::collections::BTreeSet<String>,
    feedback_default: Option<&str>,
) -> StoreResult<InstanceGeneralUpdate>;
```

Read only `general_json` where `singleton_key = 'default'`; if the row is absent use the defaults without inserting.
For PATCH use `self.begin_write().await?`. Seed the singleton on absence using the column list of
`set_instance_experimental` with id 1, `general_json` and `experimental_json` set to `'{}'`, null default environment,
and bound timestamps. Use `ON CONFLICT (singleton_key) DO NOTHING`. Before reading, execute
`UPDATE instance_settings SET singleton_key = singleton_key WHERE singleton_key = ?` with `default` to take the
PostgreSQL row lock. Read, compare, merge, write and audit using this transaction.

1. Compute both the normalized stored view without operator defaults and its effective view with defaults. On cloud,
   compare a supplied `executionMode` with the effective value, treating null and `any` as equal. A different value
   returns `ExecutionModeManaged` and rolls back.
2. For supplied hidden fields, compare canonical JSON values to the effective view, including structural equality
   for `backupRetention`. A different value returns `OperatorManaged(field)` and rolls back. Use the field order in
   step 3 if several would change.
3. Shallow-merge the validated patch over the normalized stored object. A supplied `backupRetention` replaces the
   whole retention policy after nested defaults were filled. A null execution mode removes that key from storage.
   If the prior stored preference was `prompt` and the patch echoes the operator default, keep `prompt` stored.
   Preserve unrelated stored keys for rolling upgrades. Write only `general_json` and `updated_at`.
4. Insert one activity row per company with actor type `user`, the authenticated board user ID, null agent/run IDs,
   action `instance.settings.general_updated`, entity type `instance_settings`, entity ID `1`, and details
   `{"general": <effective merged view>, "changedKeys": <sorted supplied field names>}`. Use the explicit columns
   and redaction in `Store::log_activity`, on this transaction. Use `new_id()` and `fmt_time(now())`. Empty and
   same-value PATCHes also audit. No companies means zero audit rows. Commit and return the effective view.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 3 · Routes, rights and errors

| Route | Answer |
|---|---|
| `GET /api/instance/settings/general` | 200, general view. Call `actor.require_board()?`, then the existing private `require_read_access(&actor)?`. |
| `PATCH /api/instance/settings/general` | 200, updated general view. Call the existing private `require_instance_admin(&actor)?` in this module before body validation. Get the audit identity with `routes_issues::board_user_id(&actor)`. |

Both handlers take `State<AppState>` and `Actor` and return `HandlerResult`. PATCH additionally takes
`Result<Json<Value>, axum::extract::rejection::JsonRejection>`.

| Caller | GET | PATCH |
|---|---|---|
| Nobody signed in | 401 `authentication required` | Same |
| Agent of this company | 403 `board access required` | Same |
| Agent of another company | 403 `board access required` | Same |
| Viewer | 200 with active membership | 403 `instance admin access required` |
| Member | 200 with active membership | 403 `instance admin access required` |
| Administrator | 200 with effective instance authority or active company membership | 200 for an effective instance admin. Company-only admins get 403 `instance admin access required`. |
| Local board | 200 | 200 |
| Board user without membership or effective instance authority | 403 `board organization access required` | 403 `instance admin access required` |

Accept a JSON object, including `{}`. Capture JSON extractor rejections. Return 400 `Invalid JSON body` on JSON
syntax errors. Return 400 `Validation error` for a missing body, the wrong content type, an unknown top-level field
or any invalid value below. Send both using the `{"error":"..."}` envelope and `ApiError::bad_request`.
Validate and normalize in this order:

1. `censorUsernameInLogs` accepts a boolean.
2. `feedbackDataSharingPreference` accepts `allowed`, `not_allowed` or `prompt`.
3. `backupRetention` accepts an object. Ignore unknown nested keys. `dailyDays` accepts 3, 7 or 14, `weeklyWeeks`
   accepts 1, 2 or 4, and `monthlyMonths` accepts 1, 3 or 6. Accept integral JSON numbers. Fill missing members with
   7, 4 and 1 respectively. Explicit null at this field or any known member is invalid.
4. `executionMode` accepts `kubernetes`, `any` or null to clear. Missing fields leave their stored values alone.

Register with `get(get_instance_general).patch(patch_instance_general)` directly after the experimental registration in
`routes_environments::routes()`. Add one `("/api/instance/settings/general", &["get", "patch"], "Get or update general instance settings")`
entry after the experimental entry in `lib.rs`. Keep the current module and merge. Keep the existing root settings
response shape and behavior.

For the two managed denials use the status of `ApiError::forbidden` and return the following exact JSON with structured
details, following the pattern of the structured error in `crates/paperclip-server/src/error.rs`:

| Store outcome | Status and JSON |
|---|---|
| `ExecutionModeManaged` | 403 `{"error":"executionMode is platform-managed on cloud-managed instances","details":{"code":"execution_mode_platform_managed"}}` |
| `OperatorManaged(field)` | 403 `{"error":"<field> is managed by the hosting operator on this instance","details":{"code":"settings_operator_managed"}}` |

Storage and audit failures use 500 `{"error":"internal server error"}` through `ApiError::from`.
This is an instance address. It takes no company or person ID and an organization-admin role alone cannot change it.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 4 · Tests

Use the route test file's in-memory store and `oneshot` requests. Use `Config::from_getter` for operator settings and
cloud mode. Seed distinct authenticated board users and two companies on the same store. Use the existing auth gates.

| Test | Input | Expected |
|---|---|---|
| `general_defaults_and_repeated_reads` | Fresh singleton, two GETs | Exact default object both times. Stored `{}` and activity unchanged. |
| `general_patch_merges_and_audits_each_company` | Local board PATCH preference then retention `{"dailyDays":14}`, with two companies | Preference stays set; retention 14/4/1. Each company has two audit rows with sorted keys. Experimental/default environment values stay intact. |
| `general_reads_are_shared_and_company_admins_cannot_write` | Viewer from company A, member and company admin from B, instance admin without membership | Board readers see the same view. Only the instance admin can PATCH. |
| `general_refuses_agents_anonymous_and_unaffiliated_boards` | Both routes using each refused actor in the rights table | The declared 401 or 403 and exact text. |
| `general_validates_body_and_preserves_previous_values` | Top-level null, unknown key, numeric boolean, unsupported enum, null backup value, daily 8, malformed JSON | 400 `Validation error` for shape failures or `Invalid JSON body` for malformed JSON. No change or audit. Unknown nested retention key is ignored. |
| `general_cloud_execution_mode_is_pinned` | Stored `kubernetes`, cloud PATCH `any` or null, then `kubernetes` with another field | Two managed denials, then 200. On a fresh cloud row, null and `any` compare equal; setting `kubernetes` is refused. |
| `general_operator_hidden_fields_allow_only_echoes` | Hidden retention and censor fields, changed retention then equal retention in a different key order | First denied, second 200 with other supplied changes. |
| `general_operator_defaults_do_not_turn_into_stored_choices` | Operator default `allowed`; echo it twice, then change to `not_allowed`; read with overlay absent | Both echoes keep stored `prompt`. Explicit non-default persists and is still visible without the overlay. Bad operator JSON or value fails configuration. |
| `general_self_hosted_can_set_and_clear_execution_mode` | PATCH `kubernetes`, then null | Both 200; GET first returns `kubernetes`, then explicit null. |
| `general_simultaneous_partial_updates_keep_both_fields` | Two admin PATCHes on disjoint keys of one store | Both changes survive and audit once each. |

Check with `cargo test -j 8 -p paperclip-server --test routes_environments`, then formatting and clippy from the guide.

## Differences from the original

- Absent execution mode is explicit null to meet the Rust JSON convention. PATCH accepts null as a clear so a GET
  object can be echoed. The cloud lock still applies.
- Validation uses the Rust error envelope. The two managed denials retain their original machine-readable codes.
- Persist settings and audit rows together. The Rust store reads the row directly, so the original cache notification
  and hosted wake scheduling are unnecessary here. The endpoint persists general settings; existing runner, backup
  and logging consumers keep their current behavior.

For the coordinator, TypeScript `server/src/routes/instance-settings.ts:198`,
`server/src/services/instance-settings.ts:226` and `:610`,
`packages/shared/src/validators/instance.ts:18`, `packages/shared/src/setting-defaults.ts:31`, and
`server/src/__tests__/instance-settings-routes.test.ts:564`.
