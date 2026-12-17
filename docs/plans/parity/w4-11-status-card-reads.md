# W4-11 Read status cards

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-16. Size: 2 routes, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** A company can see its current or archived status cards, and a reader can open one card with its summary,
watched-task count and daily usage.

**Threat sketch.** A reader could infer private task contents from the generated document, watched identifiers
or fingerprints. Use W4-16's existing card read projection for every list and detail answer. That projection
implements the task-visibility and derived-content checks shared with the strong card work.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for the company gate, router and tests.

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_status_card_reads.rs` | New GETs and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and GET methods in the two existing card descriptions |

## Step 1. Prerequisite contracts

W4-16 owns the `status_cards`, `status_card_updates`, card-to-document linkage, source provenance, query
normalization and access-aware public response. It adds these crate-visible helpers in
`crates/paperclip-server/src/routes_status_cards.rs`. Use them as the only source of public card objects:

```rust
pub(crate) async fn list_status_cards_for_actor(
    state: &AppState, actor: &Actor, company_id: Uuid, archived: bool,
) -> Result<Vec<Value>, ApiError>;
pub(crate) async fn get_status_card_for_actor(
    state: &AppState, actor: &Actor, id: Uuid,
) -> Result<Value, ApiError>;
```

Both use the W4-16 store. The list queries `company_id` with `archived_at IS NULL` or
`archived_at IS NOT NULL` and orders by `updated_at DESC, id DESC`. Detail resolves the company from the card
and checks access before returning metadata. The projection hydrates watched tasks under the existing task
visibility rule, includes only readable mentioned ids, and keeps current summary text and any derived labels
hidden when the saved revision's sources are inaccessible. Stored fingerprint entries, query details and
generation references go through that same projection. Do not forward freely shaped rows. Today usage is the sum
of input plus output tokens and of costs from this card's updates starting at or after this day's 00:00 UTC,
with zero for both when there are no updates. The store's money unit stays integer until conversion to
wire cents. This brief adds no store methods and no migration.

## Step 2. Routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/status-cards` | 200 array of public cards, including `[]` for no matching cards. |
| `GET /api/status-cards/{id}` | 200 public card, with the same projection as a list item. |

Exact public card keys:

```text
id, companyId, createdByUserId, createdByAgentId, title, titlePinned, interestPrompt,
queries, queryVersion, queryCompiledAt, queryCompiledByAgentId, agentId, refreshPolicy,
state, pendingChangeCount, pendingChangeHash, lastChangeAt, fingerprint, fingerprintAt,
mentionedIssueIds, documentId, lastUpdateRunKind, lastGeneratedAt, lastModel,
generatingIssueId, failureReason, nextEvalAt, archivedAt, archivedByUserId, archivedByAgentId,
createdAt, updatedAt, summaryBody, watchedIssueCount, privacyRedacted, todayTokens,
todayCostCents, href
```

- Id, company, timestamps and labels use strings. Missing field values are JSON null. `titlePinned` and
  `privacyRedacted` are booleans. State is `compiling`, `active`, `error`, `paused_budget` or `paused_hours`.
  Query version, pending changes, watched count and today tokens are nonnegative integers, cost is numeric cents.
  `queries` is the array of W2-02 canonical issue search objects. `mentionedIssueIds` is an array of permitted
  UUIDs. Empty lists are `[]`. `lastUpdateRunKind` is `full`, `incremental` or null.
- `refreshPolicy` uses `mode,intervalMinutes,debounceSeconds,maxUpdatesPerHour,triggers,activeHours,dailyTokenCap`.
  Mode is `manual`, `interval` or `reactive`. `triggers` contains the booleans
  `statusTransitions,membershipChanges,humanComments,assigneeChanges,anyUpdate`. The optional `activeHours`
  object is `{"start":"HH:MM","end":"HH:MM","timezone":"name"}` or null. Other unset policy options are null.
- `fingerprint` is null or an object keyed by readable issue UUIDs. Each entry has
  `status,updatedAt,latestHumanCommentAt,identifier,title,assigneeAgentId,assigneeUserId`. Absent keys use null.
  `summaryBody` is null for a missing or redacted body. `watchedIssueCount` is null if saved queries can't
  be hydrated, with `summaryBody:null` in that case. Use the shared projection's fixed safe `failureReason`.
  `href` is `/<issuePrefix>/status/<id>` for an existing prefix, else null. Omit internal `nextEvalReason`.

On the list, authenticate then parse company UUID, `actor.require_company(cid)?`, and `Store::get_company`.
Missing or inaccessible company returns 404 `resource not found`. Use W4-16's
`pub(crate) async fn assert_status_cards_enabled(state: &AppState) -> Result<(), ApiError>` for 404
`Status cards are not enabled`, and delegate to the list projector. Accept `archived=true` and
`archived=false`, default false. Invalid or repeated values give 400 `archived must be true or false`.
Ignore unknown query fields, as upstream. Hold `Query` extraction errors until the gate has passed.
On detail, use the flag helper before parsing the card UUID. Unknown, malformed or other-company id gives
404 `Status card not found`. The detail helper supplies the row/company fence. No body or query is needed
for that route. Use `ApiError`. The unexpected store error text is 500 `internal server error`.

| Caller | List | Detail |
|---|---|---|
| Nobody signed in | 401 `authentication required` | Same |
| Agent of this company | 200 with scoped card projections | 200 with the same scope |
| Agent of another company | 404 `resource not found` | 404 `Status card not found` |
| Viewer | 200 for the company with readable projection | Same scope |
| Member | Same | Same |
| Administrator | Same through the existing administrator scope | Same |
| Local board | Same through the existing local scope | Same |

Register `pub mod routes_status_card_reads;` beside `routes_status_cards`, merge
`routes_status_card_reads::routes()` after that module's router, and add `"get"` to the existing API
description method lists for `/api/companies/{cid}/status-cards` and `/api/status-cards/{id}`.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the copy file's in-memory setup and W4-16's card fixtures, including a card persisted with a revision
which used a private task, a mention, a fingerprint and a public card with today's usage.

| Test | Input | Expected |
|---|---|---|
| `status_card_reads_active_and_archived_separately` | Active and archived cards, each view twice | Correct array and deterministic order, no state change or activity |
| `status_card_reads_match_detail_and_list` | A saved card with one finished update today and one yesterday | Same object, today's token/cents only, correct href and nulls |
| `status_card_reads_apply_same_projection_for_both_people` | Two board people with different visibility to mentioned private task | Only authorized reader sees protected contents. For the other, summary null and no private identifiers in either answer |
| `status_card_reads_hold_the_company_boundary` | Foreign agent, board with no membership, foreign item id, missing id | 404 as table, no card data |
| `status_card_reads_handle_bad_query_and_disabled_flag` | Invalid/archive duplicate, malformed id, disabled flag, anonymous caller | 400, id 404, flag 404, 401. Exact error strings |
| `status_card_reads_are_available_to_viewers` | Viewer and same-company scoped agent | Read only the allowed projection. No update or compilation enqueued |

Check with `cargo test -j 8 -p paperclip-server --lib routes_status_card_reads`, then format and clippy from the guide.

## Differences from the original

- The view follows the port's 404 and fixed null keys, and adds id as a stable tie-break. Use the shared
  provenance-aware projection for all derived content, including legacy rows and failed query hydration.

Source anchors for the coordinator are `server/src/routes/status-cards.ts:20–46,159–168,195–202`,
`server/src/services/status-cards.ts:206–263`, `packages/shared/src/validators/status-card.ts:21–108,146–151`,
and `server/src/__tests__/status-cards.test.ts:341–460`.
