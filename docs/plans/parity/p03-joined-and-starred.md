# P03: joined and starred projects, agents and documents

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 4 routes, 3 tables, 2 new files.

**Goal.** A person can leave a project or an agent they do not follow, join it again, and star projects, agents and
documents so they show at the top of the sidebar. All of it is personal: nobody sees or changes another person's
choices. Without a saved choice, a person has joined everything.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (handlers, errors, test setup) and
`get_workspace_preference` / `set_workspace_preference` in `crates/paperclip-db/src/lib.rs` (store functions).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_resource_memberships.sql` | new. The coordinator tells you the number NNNN |
| `crates/paperclip-db/src/lib.rs` | one migration entry; the types of step 2 next to `WorkspacePreferenceRow`; the functions of step 2 at the end of the `impl Store` block that holds `set_workspace_preference` |
| `crates/paperclip-server/src/routes_resource_memberships.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, 4 entries in the API description list |
| `crates/paperclip-db/tests/phase13_store.rs` | one line for your migration at the end of the ordered list, and the length one higher |

## Step 1: migration

```sql
-- Personal follow and star choices. No row means joined and not starred.
CREATE TABLE IF NOT EXISTS project_memberships (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'joined' CHECK (state IN ('joined', 'left')),
  starred_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, project_id)
);
CREATE INDEX IF NOT EXISTS project_memberships_project_idx ON project_memberships (project_id);
CREATE TABLE IF NOT EXISTS agent_memberships (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'joined' CHECK (state IN ('joined', 'left')),
  starred_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, agent_id)
);
CREATE INDEX IF NOT EXISTS agent_memberships_agent_idx ON agent_memberships (agent_id);
CREATE TABLE IF NOT EXISTS document_memberships (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  starred_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, document_id)
);
```

Check: `cargo test -j 8 -p paperclip-db` passes.

## Step 2: store functions

`user_id` is text, from `board_user_id` (step 3). Use the private helpers near the top of `lib.rs`: `fmt_time`, `now`,
`new_id`, `text`, `opt_text`, `parse_uuid`. Add next to `WorkspacePreferenceRow`:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipKind { Project, Agent, Document }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceMembershipRow {
    pub resource_id: Uuid,
    /// `joined` or `left`; always `joined` for documents.
    pub state: String,
    pub starred_at: Option<String>,
    pub updated_at: String,
    /// The project is archived or the agent terminated: never listed as starred.
    pub hidden_from_stars: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipChange {
    pub state: String,
    pub starred_at: Option<String>,
    pub updated_at: String,
    /// `joined`, `left`, `starred` or `unstarred`; `None` when nothing changed.
    pub change_kind: Option<&'static str>,
}
```

Table and column names come only from a `match` on `MembershipKind` with fixed text, never from input.

| Function on `Store` | Does |
|---|---|
| `list_resource_memberships(&self, kind: MembershipKind, company_id: Uuid, user_id: &str) -> StoreResult<Vec<ResourceMembershipRow>>` | the three reads below; any order |
| `update_resource_membership(&self, kind: MembershipKind, company_id: Uuid, user_id: &str, resource_id: Uuid, state: Option<&str>, starred: Option<bool>) -> StoreResult<Option<MembershipChange>>` | `None` when the resource is not usable (below); else the rules below, in one `begin_write` transaction |

**Reads.** Projects: `SELECT m.project_id, m.state, m.starred_at, m.updated_at, p.archived_at FROM project_memberships m
JOIN projects p ON p.id = m.project_id AND p.company_id = m.company_id WHERE m.company_id = ? AND m.user_id = ?`;
`hidden_from_stars` is `archived_at` not null. Agents: the same with `agent_memberships`, `agents a` and `a.status`;
`hidden_from_stars` is status `terminated`. Documents: `SELECT m.document_id, m.starred_at, m.updated_at FROM
document_memberships m JOIN documents d ON d.id = m.document_id AND d.company_id = m.company_id WHERE m.company_id = ?
AND m.user_id = ?`; state `joined`, `hidden_from_stars` false. A stored state other than `left` reads as `joined`.

**Usable resource**, checked inside the transaction: a project of this company with `archived_at IS NULL`; an agent of
this company whose status is not `terminated`; a document of this company. Anything else returns `None`.

**Projects and agents.** `stamp = fmt_time(now())`. Read the person's row, if any.
- previous state: the row's state, `joined` without a row; previous star: the row's `starred_at`, none without a row.
- next state: `joined` when `starred` is `Some(true)`, else `state` when given, else the previous state.
- next star: none when the next state is `left`; else the previous star or `stamp` when `starred` is `Some(true)`;
  none when `Some(false)`; the previous star when `None`.
- Nothing changed: write nothing; answer the next state and star, `updated_at` from the row or `stamp` without one,
  and `change_kind` `None`.
- Otherwise insert the row (`new_id()`, `created_at` and `updated_at` = `stamp`) or update state, `starred_at` and
  `updated_at`. `change_kind`: when `starred` was given and the star changed, `starred` or `unstarred` after its value;
  else when the state changed, the next state; else `starred` when a star is set, `unstarred` when not.

**Documents.** `starred` is always given.
- `Some(true)`: with a row, nothing changes (its `starred_at` and `updated_at`, `change_kind` `None`). Without one,
  insert it with `starred_at` = `stamp`; `change_kind` `starred`.
- `Some(false)`: without a row, nothing changes (`starred_at` none, `updated_at` = `stamp`). With one, delete it and
  answer `starred_at` none, `updated_at` = `stamp`, `change_kind` `unstarred`.
- The state is always `joined`.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 3: routes

User id: use `crate::routes_issues::board_user_id(&actor)` after `actor.require_board()?`. It returns `local-board` for
the local board.

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/resource-memberships/me` | 200 summary |
| `PUT /api/companies/{cid}/resource-memberships/me/projects/{projectId}` | 200 result; 404 `Project not found` |
| `PUT /api/companies/{cid}/resource-memberships/me/agents/{agentId}` | 200 result; 404 `Agent not found` |
| `PUT /api/companies/{cid}/resource-memberships/me/documents/{documentId}` | 200 result; 404 `Document not found` |

The 404 texts go through `ApiError::not_found`: the store returned `None`, or the id in the address is not a UUID.

Result: `{"resourceType": "project" | "agent" | "document", "resourceId", "state", "starredAt", "updatedAt"}`.

Summary, from the three lists:

```json
{
  "projectMemberships": {"<projectId>": "joined" | "left"},
  "agentMemberships": {"<agentId>": "joined" | "left"},
  "starredProjectIds": ["…"],
  "starredAgentIds": ["…"],
  "starredDocumentIds": ["…"],
  "projectStarredAt": {"<projectId>": "<time>"},
  "agentStarredAt": {"<agentId>": "<time>"},
  "documentStarredAt": {"<documentId>": "<time>"},
  "updatedAt": "<time>" | null
}
```

- The two membership maps hold every row of their list, archived and terminated included.
- A starred list and its `…StarredAt` map hold the rows with a star and `hidden_from_stars` false, newest star first;
  equal times put the larger id first. Times are stored in one fixed format, so comparing the text is enough.
- `updatedAt` is the latest `updated_at` of all rows of the three lists, `null` without rows. Reading never writes.

**Rights**, in this order, before the body is checked:

| Caller | Answer |
|---|---|
| nobody signed in | 401, from `require_board` |
| agent of this company or of another | 403 `board access required`, from `require_board` |
| `{cid}` not a UUID, unknown company, or no access to it | 404 |
| viewer of the company | allowed: these are their own choices |
| member, administrator, local board | allowed |

For the company use the three checks of `set_preference` in the pattern file: parse, `can_access_company`,
`get_company`. Do not use `require_company`, which refuses viewers on writes. A project, agent or document of another
company answers 404 like an unknown one.

**Body checks.** Any failure is 400 `{"error": "…"}` through `ApiError::bad_request`. The body must be a JSON object:
`request body must be a JSON object`.

- Projects and agents, unknown keys ignored. `state`: missing, `joined` or `left`; text `state must be joined or left`.
  `starred`: missing or a boolean; text `starred must be a boolean`. `null` is refused with the same texts. Neither
  given: `state or starred is required`. `state` `left` with `starred` `true`: `starred resources must be joined`.
- Documents: `starred` is required and a boolean (`starred must be a boolean`); any other key:
  `unknown field: <key>`, as the pattern file says it.

**Activity**, only when `change_kind` is not `None`, written after the change as `set_preference` does: actor type
`user`, actor id the user id, action `resource_membership.<change_kind>`, entity type the resource type, entity id the
resource id. Details: `userId`, `resourceType`, `resourceId`, `state`, `starredAt`, `starred` (true when `starredAt` is
not null) and `policySource` `"oss_default"`.

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_resource_memberships;` next to the other `routes_…`
modules, `.merge(routes_resource_memberships::routes())` after `routes_workspace_preferences`, and four description
entries after the `workspace-preferences` ones (after P01's and P02's if they have landed), in the same form.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4: tests

In `routes_resource_memberships.rs`, with the helpers copied from the pattern file. Make a project with
`POST /api/companies/{cid}/projects` and body `{"name": "Site"}`, an agent as `agent_key` does, and a document with
`INSERT INTO documents (id, company_id, latest_body, created_at, updated_at) VALUES (?, ?, '', ?, ?)` and
`2026-01-01T00:00:00.000Z`. Archive a project with `UPDATE projects SET archived_at = '2026-01-02T00:00:00.000Z' WHERE
id = ?`, end an agent with `UPDATE agents SET status = 'terminated' WHERE id = ?`. For a second person or a viewer, call
the handler functions directly with an `Actor`, as `put_status` does with `session_board`. A viewer is the same actor
with the company in both `memberships` and `read_only_companies`.

| Test | Expect |
|---|---|
| `nothing_saved_reads_as_empty` | empty maps and lists, `updatedAt` null, no row in the three tables |
| `leaving_twice_keeps_one_row_and_one_activity` | `{"state": "left"}` twice on a project: 200, state `left`, `starredAt` null; one row; one `resource_membership.left` |
| `starring_keeps_the_first_time` | star twice: the same `starredAt`; the summary lists the project and its time; one `resource_membership.starred` with `starred` true |
| `leaving_clears_the_star` | star, then leave: `starredAt` null, activity `resource_membership.left` |
| `starring_a_left_resource_joins_it` | leave, then star: state `joined`, a time, activity `resource_membership.starred` |
| `unstarring_an_agent_keeps_it_joined` | star then `{"starred": false}` twice: joined, null, one `unstarred` activity |
| `archived_and_terminated_leave_the_starred_lists` | star a project and an agent, archive and end them: maps still show them, starred lists and times do not |
| `archived_and_terminated_cannot_be_changed` | 404 `Project not found` and `Agent not found` |
| `documents_star_and_unstar` | star twice: one row, same time, one activity; unstar twice: no row, one `unstarred` activity |
| `deleting_a_document_removes_its_star` | `DELETE FROM documents WHERE id = ?`: the summary no longer lists it |
| `resources_of_other_companies_are_not_found` | a project, agent and document of another company: 404 with the same text as an unknown id, nothing written |
| `bad_bodies_are_refused` | `{}`, `{"state": "gone"}`, `{"starred": "yes"}`, `{"state": null}`, `{"state": "left", "starred": true}`, a list; documents `{}`, `{"starred": true, "x": 1}`: 400 |
| `choices_are_private_to_each_person` | a second person's summary is empty after my changes |
| `viewers_may_change_their_own_choices` | 200 on all three PUT routes |
| `agents_and_signed_out_callers_are_refused` | 403 and 401 on all four routes |
| `other_companies_are_not_found` | 404 on all four routes for an unknown company and one the caller cannot reach |

Check: `cargo test -j 8 -p paperclip-server --lib routes_resource_memberships`, then `cargo fmt --all` and clippy from
the guide.

## Differences from the original

- 404 instead of 403 for a company the caller cannot reach, and for an address id that is not a UUID.
- The original has a policy hook that an add-on may install; it is empty in the open-source build, so `policySource` is
  always `oss_default` here.
- Leaving an agent in the original also clears it as the person's primary agent. This port has no primary agent yet;
  the plan that adds one (wave 4, `primary-agent`) must clear it here.
- Equal star times are ordered by id; the original leaves them in database order.
- Deleting a document removes its star, as in the original; deleting a project only archives it here, so its row stays
  and it leaves the starred list.

For the coordinator's check: `server/src/routes/resource-memberships.ts`, `services/resource-memberships.ts`,
`packages/shared/src/validators/resource-memberships.ts` and `__tests__/resource-memberships-routes.test.ts`.
