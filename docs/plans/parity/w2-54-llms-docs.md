# W2-54 · Agent configuration and icon reference texts

Dev mode: production. Size: 3 routes, no migration, 1 new Rust file.

**Goal.** A board user or an agent with explicit hiring permission can read documentation for configuring agents and choosing icons.

**Threat sketch.** The routes publish static reference material. Only the caller's own permissions are read from the store. Adapter names select entries in the compiled catalog. All inputs stay outside path and URL construction.

**Copy from** `crates/paperclip-server/src/routes_adapters.rs` for the static catalog, schema and router pattern.

**Files**

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_adapters.rs` | Make `CONCRETE_TYPES` and `config_fields` `pub(crate)` for reuse |
| `crates/paperclip-server/src/routes_llms.rs` | Add routes, static text and tests |
| `crates/paperclip-server/src/lib.rs` | Add `pub mod routes_llms;`, merge after `routes_adapters::routes()`, add the three addresses to `ROUTE_CATALOG` after `/api/adapters/{type}/config-schema` |

The builder hands back its check output. The coordinator admits the next ready task at close-out. There is no build prerequisite.

## Step 1 · Routes and admission

Add `async fn require_llms_reader(state: &AppState, actor: &Actor) -> Result<(), ApiError>` in `routes_llms.rs` and call it before resolving any adapter type.

- Board actors pass.
- For `Actor::Agent { agent_id, company_id, .. }` use `state.store.get_agent(*agent_id).await` and check the row belongs to the actor's company. Then call the existing `Store::get_agent_permissions(&self, id: Uuid) -> StoreResult<Value>`. Pass only when the stored `canCreateAgents` value is the JSON boolean `true`, using `Value::as_bool` as in `routes_mcp3.rs`. `StoreError::NotFound` from either lookup, company mismatch, missing permission, or non-boolean permission gives 403 `Missing permission to read agent configuration reflection`. Unexpected store failures give 500 `internal server error`.
- `Actor::None` gives 401 `authentication required`.

There are no new store functions. Every success is 200 with `Content-Type: text/plain; charset=utf-8`. There is no JSON success envelope. Use `ApiError` for JSON errors except the explicit plain-text adapter miss below.

**Rights**

| Caller | Result |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | Allowed with its own `canCreateAgents: true`, otherwise 403 with the permission error |
| Agent of another company | Same rule using that agent's own company and permissions. The documents are global. |
| Viewer | Allowed |
| Member | Allowed |
| Administrator | Allowed |
| Local board | Allowed on the existing loopback-only path |

### Text bodies

Add `pub fn routes() -> axum::Router<AppState>` in the new file. The three route entries are below. Axum 0.8 uses a whole segment capture for the adapter filename. Register `/api/llms/agent-configuration/{file}` and document `/api/llms/agent-configuration/{adapterType}.txt` in `ROUTE_CATALOG`. Strip exactly one case-sensitive `.txt` suffix after authorization. A missing suffix, empty basename, or basename containing anything outside ASCII lowercase letters, digits, and `_` returns 404 `resource not found` in JSON. For a valid but unknown basename the 404 is plain text `Unknown adapter type: <adapterType>` without a newline. Query keys and bodies are ignored.

### GET /api/llms/agent-configuration.txt

Use the text below. Replace the placeholder line with one line `- <type>: /api/llms/agent-configuration/<type>.txt` for each of `CONCRETE_TYPES` in its current sorted order. Keep the final newline.

```text
# Paperclip Agent Configuration Index

Installed adapters:
<one line per adapter>

Related API endpoints:
- GET /api/adapters/{type}/config-schema
- GET /api/agents/{id}
- POST /api/companies/{cid}/agent-hires

Agent identity references:
- GET /api/llms/agent-icons.txt

Notes:
- Use the paperclip-create-agent skill for end-to-end hiring, including adapter reflection, instruction source selection, icon choice, desiredSkills, sourceIssueId/sourceIssueIds and approval follow-up.
- Timer heartbeats are opt-in for new hires. Leave runtimeConfig.heartbeat.enabled false unless the role truly needs scheduled work or the user explicitly asked for it.
```

### GET /api/llms/agent-configuration/{adapterType}.txt

Use `config_fields(adapter_type)` from `routes_adapters.rs`. For a known adapter return this text with a final newline. The JSON line is the compact serialization of exactly `{"fields":[...]}`, with the same array and entries as `/api/adapters/{type}/config-schema`. An example of the envelope with an empty array is `{"fields":[]}`. Serialization failure maps to 500 `internal server error`.

````text
# <adapterType> agent configuration

Adapter: <adapterType>

`adapterConfig` field descriptors:

```json
<serialized JSON line>
```
````

### GET /api/llms/agent-icons.txt

Start with `# Paperclip Agent Icon Names`, a blank line, then `` Set the `icon` field on hire/create payloads to one of: ``. Append one `- <name>` line per entry in the ordered list below, which lives in `routes_llms.rs`.

```text
bot cpu brain zap rocket code terminal shield eye search wrench hammer lightbulb sparkles star heart
flame bug cog database globe lock mail message-square file-code git-branch package puzzle target wand
atom circuit-board radar swords telescope microscope crown gem hexagon pentagon fingerprint
```

Finish with a blank line, `Example:`, the literal JSON line `{ "name": "SearchOps", "role": "researcher", "icon": "search" }`, and one newline. There are no icon URLs or image bytes in this response.

Check `cargo check -j 8 -p paperclip-server`.

## Step 2 · Tests

| Test | Input | Expected |
|---|---|---|
| `llms_static_documents_are_plain_text` | GET all three as local board, including `codex_local.txt` | Three 200 responses, exact content type, top lines, final newline, and expected icon example. The JSON inside the adapter text equals the static config schema. |
| `index_links_resolve_for_every_concrete_adapter` | GET the index, then each compiled adapter link | Sorted links and all resolve, including `hermes_gateway`; `acpx_local` is absent |
| `llms_auth_uses_own_boolean_permission` | Signed-out caller and agents in two companies with true, false, absent and string-valued permissions | Signed-out 401, boolean true 200, all other agent permissions 403 |
| `another_person_gets_same_static_docs` | Viewer and a different board user, repeated requests | Identical bytes and no side effects |
| `adapter_input_is_checked_after_auth` | Unknown adapter, missing suffix, and escaped slash as permitted user; repeat as an unpermitted agent | Permitted user gets the two specified 404 forms. Unpermitted agent gets 403 without lookup. |

Check `cargo test -j 8 -p paperclip-server --lib routes_llms`, then format and run clippy from the guide.

## Differences from the original

- This port mounts the three addresses under `/api`, as its other Rust control-plane routes do. Upstream also mounts them at the root.
- Upstream uses adapter-specific prose and a separate plugin-only Hermes Gateway document. This port uses compiled Rust descriptors so it describes the fields and adapters this server implements, including its concrete `hermes_gateway`.
- Agent hiring permission must be boolean `true`, matching the existing Rust permission convention. Anonymous callers get the Rust API's standard 401.

Coordinator reference `server/src/routes/llms.ts:33,69,84`, `server/src/__tests__/llms-routes.test.ts:66,85`, `server/src/app.ts:705,801`, and `packages/shared/src/constants.ts:103`.
