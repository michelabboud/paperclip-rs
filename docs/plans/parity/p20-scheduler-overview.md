# P20: scheduler overview for administrators

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 1 route, no table, 1 new file.

**Goal.** An instance administrator can inspect every agent's heartbeat schedule across all companies in one list:
whether timed heartbeats are enabled, the interval in seconds, whether the agent's status allows scheduling, and when
its last heartbeat ran.

> **Dependency on timed heartbeat wakeups.** `paperclip-rs` currently executes queued agent runs
> (`agents_with_queued_runs` in `crates/paperclip-server/src/main.rs`) and ticks routine crons
> (`services::routines::spawn_ticker`), but no timer wakes an agent from `runtime_config.heartbeat.intervalSec` and
> nothing updates `agents.last_heartbeat_at` yet. Do not expose this route to operators as a live scheduler view until
> timed heartbeat wakeups land, or `schedulerActive: true` would imply timed wakeups are running when they are not.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (module layout, `local_router`,
`board_request`, `agent_request`, `anonymous_request`, `send`, `create_company`, `agent_key`, `session_board`) and
`agent_from` / `list_agents` / `WorkspacePreferenceRow` in `crates/paperclip-db/src/lib.rs` (store row and query).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | `SchedulerHeartbeatAgentRow` next to `WorkspacePreferenceRow`; `list_scheduler_heartbeat_agents` at the end of the `impl Store` block that holds `set_workspace_preference` |
| `crates/paperclip-server/src/routes_scheduler_heartbeats.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, 1 entry in `ROUTE_CATALOG` |

No migration is needed: all columns exist on `agents` and `companies` from `0001_phase1.sql`.

## Step 1: store function

Add next to `WorkspacePreferenceRow` in `crates/paperclip-db/src/lib.rs`:

```rust
#[derive(Debug, Clone, PartialEq)]
pub struct SchedulerHeartbeatAgentRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub company_name: String,
    pub company_issue_prefix: String,
    pub agent_name: String,
    pub role: AgentRole,
    pub title: Option<String>,
    pub status: AgentStatus,
    pub adapter_type: AdapterType,
    pub runtime_config: Value,
    pub last_heartbeat_at: Option<OffsetDateTime>,
}
```

Add on `Store` at the end of the `impl Store` block that holds `set_workspace_preference`:

```rust
pub async fn list_scheduler_heartbeat_agents(&self)
    -> StoreResult<Vec<SchedulerHeartbeatAgentRow>>
```

Run one explicit-column `SELECT` joining `agents a` with `companies c`:

```sql
SELECT a.id, a.company_id, c.name AS company_name, c.issue_prefix AS company_issue_prefix,
       a.name AS agent_name, a.role, a.title, a.status, a.adapter_type, a.runtime_config,
       a.last_heartbeat_at
FROM agents a
INNER JOIN companies c ON c.id = a.company_id
WHERE a.status NOT IN ('paused', 'terminated', 'pending_approval')
ORDER BY c.name, a.name, a.id
```

Map each row using the existing private helpers in `crates/paperclip-db/src/lib.rs`: `parse_uuid`, `text`, `opt_text`,
`status` (for `role` and `status`), `AdapterType::new(text(&row, "adapter_type")?)` (mapping the error to
`StoreError::InvalidData("adapter_type".into(), e.to_string())`, matching `agent_from`), `json_text`, and `opt_time`.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 2: route and helpers

| Route | Answer |
|---|---|
| `GET /api/instance/scheduler-heartbeats` | 200 JSON array of items, or `[]` when empty |

There are no path parameters, no query parameters (any supplied query parameters are ignored), and no request body.

**Rights**, checked first via `actor.require_instance_admin()?` (`crates/paperclip-server/src/auth.rs`):

| Caller | Answer |
|---|---|
| nobody signed in | 401 `{"error": "authentication required"}` |
| agent of this company | 403 `{"error": "board access required"}` |
| agent of another company | 403 `{"error": "board access required"}` |
| viewer | 403 `{"error": "Instance admin required"}` |
| member | 403 `{"error": "Instance admin required"}` |
| administrator (`instance_admin: true`, session or unrestricted unscoped board key) | 200 |
| local board (`BoardSource::LocalImplicit`) | 200 |

Company-scoped or restricted board API keys carry `instance_admin: false` in `auth.rs` and receive 403
`{"error": "Instance admin required"}`.

**Policy parsing.** Write `parse_scheduler_heartbeat_policy(runtime_config: &Value) -> (bool, f64)`:

1. Read `runtime_config.as_object()`, then `.get("heartbeat").and_then(Value::as_object)`. If either is missing or not
   an object, treat `heartbeat` as empty (`enabled = false`, `interval_sec = 0.0`).
2. `enabled`: inspect `heartbeat.get("enabled")`:
   - `Value::Bool(b)` -> `*b`
   - `Value::Number(n)` -> `Some(true)` if `n.as_f64() == Some(1.0)`, `Some(false)` if `n.as_f64() == Some(0.0)`,
     else `None`
   - `Value::String(s)` -> trim and `to_ascii_lowercase()`: `"true" | "1" | "yes" | "on"` -> `Some(true)`,
     `"false" | "0" | "no" | "off"` -> `Some(false)`, else `None`
   - anything else -> `None`. Default `None` to `false`.
3. `interval_sec`: inspect `heartbeat.get("intervalSec")`:
   - `Value::Number(n)` -> `n.as_f64().filter(|v| v.is_finite())`
   - `Value::String(s)` -> let `t = s.trim()`; if `t.is_empty()` then `Some(0.0)`, else
     `t.parse::<f64>().ok().filter(|v| v.is_finite())`
   - anything else -> `None`. Default `None` to `0.0`, and clamp values `<= 0.0` (including `-0.0`) to `0.0`.
4. Format `intervalSec` as a `serde_json::Number`: integer (`v as i64`) when `v == 0.0` or
   `(v.fract() == 0.0 && v <= i64::MAX as f64)`, otherwise `serde_json::Number::from_f64(v)` (falling back to `0`).

**Row mapping and sort.** Keep only rows whose `status` is not `AgentStatus::Paused`, `AgentStatus::Terminated`, or
`AgentStatus::PendingApproval`. For each remaining row:

- `agentUrlKey`: `crate::services::skill_publish::normalize_agent_url_key(&row.agent_name)` with fallback to
  `normalize_agent_url_key(&row.id.to_string())`, then `"agent"`.
- `schedulerActive`: `true` when `status` is eligible, `heartbeatEnabled` is `true`, and `interval_sec > 0.0`; else
  `false`.
- Sort items by: `schedulerActive` descending (`true` before `false`), then `companyName` ascending, then `agentName`
  ascending, then `id` ascending.

**Item JSON.** Use a `#[derive(Serialize)] #[serde(rename_all = "camelCase")]` struct with
`#[serde(with = "paperclip_domain::rfc3339_opt")]` on `last_heartbeat_at: Option<OffsetDateTime>` (no
`skip_serializing_if`, so missing values serialize as `null`):

```json
{
  "id": "01940000-0000-7000-8000-000000000001",
  "companyId": "01940000-0000-7000-8000-000000000002",
  "companyName": "AlphaCo",
  "companyIssuePrefix": "ALP",
  "agentName": "Worker",
  "agentUrlKey": "worker",
  "role": "general",
  "title": null,
  "status": "idle",
  "adapterType": "process",
  "intervalSec": 60,
  "heartbeatEnabled": true,
  "schedulerActive": true,
  "lastHeartbeatAt": null
}
```

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_scheduler_heartbeats;` in alphabetical order among the
`pub mod routes_…` lines, `.merge(routes_scheduler_heartbeats::routes())` after `routes_workspace_preferences::routes()`,
and `("/api/instance/scheduler-heartbeats", &["get"], "List scheduler heartbeat agents"),` in `ROUTE_CATALOG` right
after the `"/api/instance/settings/experimental"` entry.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3: tests

In `crates/paperclip-server/src/routes_scheduler_heartbeats.rs`, using the helpers copied from the pattern file. Create
companies with `create_company`, create agents with `POST /api/companies/{cid}/agents`, and update `runtimeConfig` via
`PATCH /api/agents/{id}`. Set `status` (`paused`, `terminated`, `pending_approval`, `running`, `error`) and
`last_heartbeat_at` (`2026-12-01T12:00:00.000Z`) directly in SQLite (`UPDATE agents SET … WHERE id = ?`). Test
non-admin, viewer, member, another person, and session instance-admin actors by calling the handler directly with
`Actor::Board` (as `put_status` does with `session_board`).

| Test | Expect |
|---|---|
| `empty_instance_returns_empty_list` | 200 `[]` when no agents exist |
| `item_shape_and_null_optional_fields` | all 14 keys present; missing `title` and `lastHeartbeatAt` are `null`; `"!!!"` name falls back to UUID for `agentUrlKey`; set `last_heartbeat_at` returns RFC 3339 string |
| `policy_parsing_handles_strings_booleans_and_bad_values` | `"on"`/`"yes"`/`"1"`/`1` -> `true`; `"off"`/`"0"`/`2` -> `false`; `" 120 "` -> `120`; `"-5"`/`"abc"`/`"inf"`/`""`/`null`/non-object -> `0`; `15.5` -> `15.5`; `intervalSec: 0` gives `schedulerActive: false` |
| `excludes_paused_terminated_and_pending_approval_agents` | `paused`, `terminated`, `pending_approval` omitted even with active policy; `idle`, `active`, `running`, `error` included |
| `sorts_active_first_then_company_name_then_agent_name` | across `"BetaCo"` and `"AlphaCo"`, `schedulerActive: true` rows precede `false` rows, ordered by `companyName` then `agentName` then `id` |
| `spans_all_companies_for_admin_and_local_board` | session instance admin with empty `memberships` and local board both receive 200 containing agents from two companies |
| `repeated_calls_return_identical_results` | two consecutive GETs return the exact same JSON array |
| `refused_callers_receive_401_or_403` | anonymous -> 401; agent of company A and agent of company B -> 403; viewer, member, another non-admin user, and company-scoped admin `BoardKey` (`instance_admin: false`) -> 403 |

Check: `cargo test -j 8 -p paperclip-server --lib routes_scheduler_heartbeats`, then `cargo fmt --all` and clippy
from the guide.

## Differences from the original

- **Timed heartbeat wakeups dependency:** `paperclip-rs` has no timer waking agents on `runtime_config.heartbeat` yet
  and nothing updates `agents.last_heartbeat_at`. Wait to expose this overview to operators until that timer exists.
- **Error message text:** `actor.require_instance_admin()` returns 403 `Instance admin required`; the original returns
  403 `Instance admin access required`.
- **Sort order:** sorts `companyName` and `agentName` with Rust UTF-8 byte order (`Ord::cmp`) plus an `id` tie-breaker
  instead of JavaScript `localeCompare`, avoiding a new locale dependency (matching `services/skill_scan.rs`).
- **Unused column omitted:** the original selects `agents.appearance` in its query without returning it; this port
  selects only the returned columns.
- **Invalid stored JSON:** `json_text` returns 500 if `agents.runtime_config` holds malformed JSON text (the schema
  defaults it to `'{}'`); valid non-object JSON falls back to `heartbeatEnabled: false, intervalSec: 0`.
- **No company path parameter:** this route is instance-wide, so unreachable company 404 rules do not apply; any
  non-admin caller receives 403.

For the coordinator's check: `server/src/routes/agents.ts` (line 4189, `parseSchedulerHeartbeatPolicy` at line 2233),
`packages/shared/src/agent-url-key.ts` (`deriveAgentUrlKey`), `packages/shared/src/types/heartbeat.ts`
(`InstanceSchedulerHeartbeatAgent`), and `server/src/routes/authz.ts` (`assertInstanceAdmin`).
