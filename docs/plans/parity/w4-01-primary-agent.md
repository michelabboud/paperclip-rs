# W4-01 Personal primary agent

Builder: small (`muse-ember-1.1`). Dev mode: production. First: P03. Size: 2 routes, 1 table, 2 new files.
The coordinator assigns the migration number and starts the next ready plan after checks and acceptance.
Read `docs/guides/small-model-lanes.md` first.

**Goal.** A person can choose their primary agent. The first agent they hire initializes the preference once. Leaving
or terminating the primary clears the selection while preserving the fact that it was initialized.

**Threat sketch.** Board users could probe another tenant's agents or use a body field to change someone else's
preference. Derive the user from the authenticated actor, scope every target by company, and keep the selection out of
the company activity payload. Serialize the preference and the join with lifecycle changes.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for the personal board gate and tests.

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_primary_agent.sql` | New migration below |
| `crates/paperclip-db/src/lib.rs` | Migration entry, primary preference methods and agent lifecycle hooks below |
| `crates/paperclip-db/tests/phase13_store.rs` | Append the migration to `fresh_migrate_applies_0001_through_0059_in_order`'s ordered assertions and increment its expected length |
| `crates/paperclip-server/src/routes_primary_agent.rs` | New handlers and unit tests |
| `crates/paperclip-server/src/lib.rs` | Module, router merge and one description entry |

## Step 1. Migration

P03 supplies `agent_memberships(company_id,user_id,agent_id,state,starred_at,created_at,updated_at)`. Use the
composite preference key as the row identity. The backfill uses explicit human hire events and falls back to the
agent's recorded creator where this port did not write a hire event. Rank before checking if the first agent still
exists, is terminated, or was left. An older choice always wins over the backfill.

```sql
CREATE TABLE IF NOT EXISTS user_company_preferences (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  primary_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  primary_agent_initialized INTEGER NOT NULL DEFAULT 0 CHECK (primary_agent_initialized IN (0, 1)),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (company_id, user_id)
);
CREATE INDEX IF NOT EXISTS user_company_preferences_primary_idx
  ON user_company_preferences (company_id, primary_agent_id);

WITH explicit_hires AS (
  SELECT company_id, actor_id AS user_id, entity_id AS agent_id, created_at, id AS event_id
  FROM activity_log
  WHERE actor_type = 'user' AND entity_type = 'agent'
    AND action IN ('agent.created', 'agent.hire_created')
    AND actor_id NOT IN ('', 'board', 'system', 'unknown', 'unknown-user')
), candidates AS (
  SELECT company_id, user_id, agent_id, created_at, event_id FROM explicit_hires
  UNION ALL
  SELECT a.company_id, a.created_by_user_id, a.id, a.created_at, a.id
  FROM agents a
  WHERE a.created_by_user_id IS NOT NULL
    AND a.created_by_user_id NOT IN ('', 'board', 'system', 'unknown', 'unknown-user')
    AND NOT EXISTS (
      SELECT 1 FROM explicit_hires h WHERE h.company_id = a.company_id AND h.agent_id = a.id
    )
), ranked AS (
  SELECT company_id, user_id, agent_id, created_at,
    ROW_NUMBER() OVER (PARTITION BY company_id, user_id ORDER BY created_at, event_id) AS rn
  FROM candidates
)
INSERT INTO user_company_preferences
  (company_id, user_id, primary_agent_id, primary_agent_initialized, created_at, updated_at)
SELECT h.company_id, h.user_id,
  CASE WHEN a.status <> 'terminated' AND COALESCE(m.state, 'joined') <> 'left' THEN a.id ELSE NULL END,
  1, h.created_at, h.created_at
FROM ranked h
LEFT JOIN agents a ON a.company_id = h.company_id AND a.id = h.agent_id
LEFT JOIN agent_memberships m ON m.company_id = h.company_id AND m.agent_id = a.id AND m.user_id = h.user_id
WHERE h.rn = 1
ON CONFLICT (company_id, user_id) DO NOTHING;
```

Append `("NNNN_primary_agent", include_str!("../migrations/NNNN_primary_agent.sql"))` to `MIGRATIONS`.
Check with `cargo test -j 8 -p paperclip-db`.

## Step 2. Store and automatic changes

Add the type near `WorkspacePreferenceRow`, with public fields. Add the two public methods near
`set_workspace_preference`. `Applied` carries the state after the write.

```rust
pub struct PrimaryAgentPreference {
    pub primary_agent_id: Option<Uuid>,
    pub initialized: bool,
}
pub enum SetPrimaryAgent {
    Applied(PrimaryAgentPreference),
    AgentNotFound,
    AgentUnavailable,
}
```

| Function on `Store` | Behavior |
|---|---|
| `pub async fn get_primary_agent(&self, company_id: Uuid, user_id: &str) -> StoreResult<PrimaryAgentPreference>` | Read the person's preference with a left join to `agents` constrained by company. Missing row gives null/false. Missing or terminated joined agent gives null with the stored initialized bit. A pending initial hire is shown. |
| `pub async fn set_primary_agent(&self, company_id: Uuid, user_id: &str, agent_id: Uuid) -> StoreResult<SetPrimaryAgent>` | Lock the target, check status, join it and set the person's preference in one write transaction. |
| `async fn initialize_primary_agent_on(conn: &mut sqlx::AnyConnection, company_id: Uuid, user_id: &str, agent_id: Uuid) -> StoreResult<()>` | Insert initialized with the first agent. On conflict update only if `primary_agent_initialized = 0`. Audit only when the insert or update won. |
| `async fn clear_primary_agent_on(conn: &mut sqlx::AnyConnection, company_id: Uuid, agent_id: Uuid, user_id: Option<&str>) -> StoreResult<()>` | Read then clear matching primary rows, keeping initialized true. Bind the optional user twice in `(? IS NULL OR user_id = ?)` using `CAST(? AS TEXT)` for the null test, or use two fixed statements. Audit only changed rows. |

- In the setter open `self.begin_write().await?`. Lock the selected agent before the preference. Use a same-company
  `UPDATE agents SET updated_at = updated_at WHERE company_id = ? AND id = ?` for the lock on both databases, then
  select its `status` on that connection. Roll back on both refusal variants. Set the P03 agent membership to
  `joined` with an upsert on `(company_id,user_id,agent_id)`, using `new_id()` for a new row, preserving existing
  `starred_at` and `created_at`. An already joined membership needs no update. Upsert the preference on
  `(company_id,user_id)`. Set initialized to 1 and use `RETURNING primary_agent_id,primary_agent_initialized`.
  A repeated selection returns the same state with no second preference activity. Use the upsert's
  `WHERE primary_agent_id IS NULL OR primary_agent_id <> excluded.primary_agent_id OR primary_agent_initialized = 0`
  to decide whether it changed. No live work is enqueued.
- In `create_agent_on`, after the INSERT, call initialization when `created_by_user_id` is nonempty and is not
  a placeholder listed in the migration. Move its bare `create_agent` wrapper from `pool.acquire()` to
  `begin_write()` and commit before its `get_agent` read. `create_agent_with_bindings` already supplies a write
  transaction. Preserve its existing locks, binding changes and approval sequence. Pending first hires may initialize.
  W4-19's later built-in provisioning preserves creator attribution and skips this personal initialization hook.
- In P03's `update_resource_membership`, for an agent update lock the agent row first, as above, before selecting
  or changing its membership. Clear only for the affected person if the resulting membership is `left`. This includes
  a repeated leave, which can repair an inconsistent record. Keep P03's existing membership response and star rules.
- After setting an agent to `terminated` in `update_agent_on`, clear all matching primary preferences before commit.
  Also cover rejected hires in `apply_hire_approval` and a `Terminated` transition in `set_agent_status`, each with
  `begin_write` and clear in the same transaction. The foreign key clears on physical delete. Every update or clear
  uses `fmt_time(now())`. Locking order is agent, then membership if any, then preference.
- Insert activity within the transaction using the explicit columns of `Store::log_activity` in `lib.rs`, JSON
  `null` details, `entity_type = 'user_preference'`, `entity_id` equal to the preference user. Actions are
  `primary_agent.initialized`, `primary_agent.updated` (actor type `user`, the preference user), and
  `primary_agent.cleared` (actor type `system`, actor id `primary-agent-lifecycle`). Leave agent/run attribution
  null. Each clear selects the affected users with the same scope via `UPDATE … RETURNING user_id`.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 3. Routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/primary-agent/me` | 200 preference. No row is created. |
| `PUT /api/companies/{cid}/primary-agent/me` | 200 preference after saving. Only body `{"primaryAgentId":"uuid"}`. |

The default preference is `{"companyId":"uuid","userId":"text","primaryAgentId":null,"initialized":false}`.
Use the selected UUID string when present and `initialized:true` once the preference initializes.
With the standard authenticated API layer, parse the company UUID, use `actor.can_access_company` and confirm
`Store::get_company`. Then call `actor.require_board()?` and derive the id with
`crate::routes_issues::board_user_id(&actor)`. This uses P03’s viewer-friendly personal preference gate and
the company fence from `get_agent` in `routes_core.rs`. Use the
`Result<Json<Value>, ApiError>` handler form. Map invalid or nonobject JSON, missing/null/non-UUID id and any unknown
key to 400 `primaryAgentId must be the only field and a UUID`. Use a `Result<Json<Value>, JsonRejection>`
extractor argument so the gate decides first. Map the store refusal variants to 404 `Agent not found` and
422 `Choose an active, approved agent as your primary.` respectively. For all storage failures return
`ApiError` (unexpected error is 500 `internal server error`).

| Caller | GET | PUT |
|---|---|---|
| Nobody signed in | 401 `authentication required` | Same |
| Agent of this company | 403 `board access required` | Same |
| Agent of another company | 404 `resource not found` | Same |
| Viewer | Own preference | Own preference |
| Member | Own preference | Own preference |
| Administrator | Own preference in accessible company | Same |
| Local board | Own `local-board` preference | Same |

Bad, missing or inaccessible company answers 404 `resource not found`. A key already denied by
the actor extractor keeps that denial. No body or query user id changes the target of a call.

Add `pub mod routes_primary_agent;` beside `routes_workspace_preferences` and merge immediately after it in
`app`. Add `("/api/companies/{cid}/primary-agent/me", &["get", "put"], "Read or set the personal primary agent")`
beside the company workspace-preference description in `crates/paperclip-server/src/lib.rs`.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 4. Tests

Use the in-memory router from the copy file and its `session_board` pattern for second-person/viewer calls.
Test automatic changes through `Store::create_agent` with a creator, `Store::terminate_agent` and the P03 route.

| Test | Input | Expected |
|---|---|---|
| `empty_primary_is_a_read_only_default` | GET twice before a hire | 200, null/false both times, zero preference rows |
| `first_hire_initializes_once` | Two human hires, including a pending first hire | First id shown and one initialization activity |
| `selecting_primary_joins_and_preserves_star` | Set a left agent, then set it again | 200 twice, agent joined, one preference change. An already joined star survives a later selection |
| `leave_or_termination_keeps_initialization_sticky` | Leave chosen agent, hire another, select that agent, then terminate it | Null/true after each clear, new hire leaves selection alone |
| `primary_choices_are_personal` | Two callers in one company, one viewer | Each sees only their own choice. Viewer PUT works. Company role stays viewer |
| `primary_gate_refuses_agents_and_signed_out` | Both methods, each agent and anonymous | Rights table status and text. Zero writes |
| `primary_fences_companies` | Unavailable company, or PUT own company with foreign agent UUID | Respective 404, original preference stays |
| `primary_rejects_bad_payload_and_unavailable_agent` | Null, extra user key, malformed JSON, pending or terminated target | 400 for shape, 422 for known unavailable agent. Stored preference stays |
| `primary_lock_orders_selection_against_termination` | Race setter and termination on one agent | Either setter refuses or clear follows it. Final GET null/true if selected |
| `primary_backfill_keeps_first_known_hire` | Apply migration against old fixture, earliest agent gone with later one intact. Replay | Null/true remains, explicit preference remains, no extra row |

Check with `cargo test -j 8 -p paperclip-server --lib routes_primary_agent`, then format and clippy from the guide.

## Differences from the original

- The composite key replaces the upstream row UUID because the wire contract never uses a preference id.
- The backfill also uses this port's persisted creator where no hire activity exists. Its lifecycle takes the first
  attributed human hire using the same personal identity as the existing resource-membership port.
- The bounded agent read rule is the port's current company fence. Inaccessible companies answer 404 and the implicit
  board id is `local-board`. Repeating the same selection emits a single activity entry.

Source anchors for the coordinator are `server/src/routes/primary-agent.ts:15–48`, `server/src/services/primary-agent.ts:12–79`,
`packages/shared/src/primary-agent.ts`, `packages/db/src/migrations/0315_rapid_emma_frost.sql` and
`server/src/__tests__/primary-agent.test.ts`.
