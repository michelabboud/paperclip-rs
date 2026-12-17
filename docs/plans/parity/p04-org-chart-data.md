# P04: the org chart as data

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 1 route, no table, 1 new file.

**Goal.** The org chart page shows who reports to whom. This route answers the company's agents as a tree: each agent
with the agents that report to it. It only reads; the pictures of the chart (`org.svg`, `org.png`) are a later plan.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (module layout, errors, test setup) and
`list_agents` in `crates/paperclip-server/src/routes_core.rs` (the rights check of a company read).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_org_chart.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, 1 entry in the API description list |

No migration and no store change: `Store::list_agents(company_id)` already exists. It returns `Vec<Agent>`
(`paperclip_domain::Agent`) ordered by `created_at, id`. The fields you use: `id: Uuid`, `name: String`,
`role: AgentRole`, `status: AgentStatus`, `reports_to: Option<Uuid>`. `role.as_str()` and `status.as_str()` give the
stored text; `AgentStatus::Terminated` is `terminated`.

## Step 1: the tree

Write a plain function, so it can be tested without a server:

```rust
pub(crate) fn org_tree(agents: &[Agent]) -> Vec<Value>
```

1. Drop the agents whose status is `AgentStatus::Terminated`. Call the rest the chart.
2. Each agent of the chart has a manager key: its `reports_to` when that id is an agent of the chart, else none. So an
   agent whose manager is terminated, missing or in another company becomes a top-level agent.
3. Group the chart by manager key, keeping the order of `agents` inside each group.
4. Build from the group with no manager: each agent becomes
   `{"id": "<uuid>", "name": "…", "role": "…", "status": "…", "reports": [<its group, built the same way>]}`.
   `reports` is `[]` when nobody reports to it.

An agent that reports to itself, or a loop of agents that report to each other, is never reached from the top and does
not appear. That is the original's behavior, and it also means the building cannot loop.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 2: the route

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/org` | 200, a JSON list of top-level agents built by `org_tree` |

Handler, in this order:
1. `{cid}` not a UUID: 404 through `ApiError::not_found("company not found")`.
2. `actor.require_company(cid)?`: 401 when nobody is signed in; 404 for a company the caller cannot reach. On a read
   this lets viewers through, as `list_agents` does.
3. `state.store.get_company(cid).await?`: 404 for an unknown company.
4. `state.store.list_agents(cid).await?`, then `org_tree`.

**Rights:**

| Caller | Answer |
|---|---|
| nobody signed in | 401 |
| agent of this company | 200 |
| agent of another company | 404 |
| viewer, member, administrator, local board | 200 |
| `{cid}` not a UUID, unknown, or not reachable | 404 |

There are no query parameters and no body.

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_org_chart;` next to the other `routes_…` modules,
`.merge(routes_org_chart::routes())` after `routes_workspace_preferences`, and one description entry
`("/api/companies/{cid}/org", &["get"], "Company org chart as a tree of agents")` next to the
`/api/companies/{cid}/agents` entry, in the same form.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3: tests

In `routes_org_chart.rs`, with the helpers copied from the pattern file. Make agents with
`POST /api/companies/{cid}/agents` and body `{"name": "…"}`, as `agent_key` does. Set a manager with
`UPDATE agents SET reports_to = ? WHERE id = ?`, end an agent with `UPDATE agents SET status = 'terminated' WHERE id = ?`.
For a viewer or a member who is not an administrator, call the handler directly with an `Actor`, as `put_status` does
with `session_board`. A viewer on a read is that actor with the company in `memberships` only: this port fills
`read_only_companies` only for requests that change something (`board_memberships` in `auth.rs`).

| Test | Expect |
|---|---|
| `an_empty_company_has_an_empty_chart` | 200 `[]` |
| `reports_nest_under_their_manager` | Ceo; Ann and Bob report to Ceo; Cid reports to Ann: one top-level node Ceo with reports Ann, Bob in creation order, and Ann's reports Cid. Every node has exactly the keys `id`, `name`, `role`, `status`, `reports` |
| `role_and_status_are_the_stored_text` | `role` and `status` equal the `agents` row's text |
| `terminated_agents_leave_and_their_reports_move_up` | Ann terminated: Ann absent, Cid at the top level after Ceo |
| `a_manager_in_another_company_counts_as_none` | Ann's `reports_to` set to an agent of a second company: Ann at the top level |
| `self_reports_and_loops_are_left_out` | Dan reports to Dan; Eve and Fay report to each other: none of the three appear, the call answers 200 |
| `viewers_and_agents_of_the_company_may_read` | viewer actor 200; agent key of the company 200 |
| `others_are_refused` | signed out 401; agent key of another company 404; unknown company and `not-a-uuid` 404 |

Also test `org_tree` directly with a hand-built list: same input, same output, twice.

Check: `cargo test -j 8 -p paperclip-server --lib routes_org_chart`, then `cargo fmt --all` and clippy from the guide.

## Differences from the original

- The original filters the top-level agents through its per-agent read rule. This port has no per-agent read rule: its
  agent list shows every agent of the company to anyone who can read the company, so the chart does the same. The
  plan that adds agent read rules must filter here too.
- The original keeps database order inside a group; here the order is creation time, then id.
- 404 instead of 403 for a company the caller cannot reach.

For the coordinator's check: `server/src/routes/agents.ts` (`/companies/:companyId/org` and `toLeanOrgNode`) and
`orgForCompany` in `server/src/services/agents.ts`.
