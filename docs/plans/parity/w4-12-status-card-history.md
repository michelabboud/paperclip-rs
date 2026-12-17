# W4-12 Status-card update and revision history

Builder: small (`muse-ember-1.1`). Dev mode: production. First: W4-16. Size: 2 routes, 0 tables, 1 new file.
Start the next ready plan after checks and acceptance. Read `docs/guides/small-model-lanes.md` first.

**Goal.** A reader of a status card can inspect its authorized update ledger and saved summary revisions.

**Threat sketch.** A card's history could carry material from tasks outside the reader's scope, including prose in
old revisions. Use W4-16's saved-update and revision provenance filter for every row. Reuse the existing
company fence, and project only approved diagnostic labels.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for gate and request fixtures.

| File | Change |
|---|---|
| `crates/paperclip-server/src/routes_status_card_history.rs` | New GETs and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and two GET descriptions |

## Step 1. Shared history projections

W4-16 owns the tables, writer, source provenance and two scoped read helpers. Use these crate-visible signatures
in `crates/paperclip-server/src/routes_status_cards.rs`:

```rust
pub(crate) async fn list_status_card_updates_for_actor(
    state: &AppState, actor: &Actor, card_id: Uuid,
) -> Result<Vec<Value>, ApiError>;
pub(crate) async fn list_status_card_revisions_for_actor(
    state: &AppState, actor: &Actor, card_id: Uuid,
) -> Result<Vec<Value>, ApiError>;
```

The helpers resolve the card and company, run the shared access gate, and return scoped rows using the
prerequisite's store. The update read is by company and card id (join through `status_cards` when necessary).
Use `started_at DESC, id DESC`. Revision uses the card's same-company document, selects explicit columns
`id,revision_number,title,body,change_summary,created_at` from `document_revisions`, and sorts by
`revision_number DESC`. A card with no document has an empty revision list. No migration or additional Store
method in this brief.

For updates the helper removes change entries tied to unreadable tasks. It sets generation/run references
to null when their task is unreadable, and suppresses text derived from hidden tasks. The error field uses only the
writer's safe diagnostic labels. A revision enters the list only when its own recorded inputs can be read.
For missing historical provenance use the strong helper's conservative projection, which withholds the revision
until its visibility is established. Keep all of this inside the shared helpers. The route files never read raw
update rows or raw document revisions on their own.

## Step 2. Routes

| Route | Answer |
|---|---|
| `GET /api/status-cards/{id}/updates` | 200 array of update rows, newest first, or `[]`. |
| `GET /api/status-cards/{id}/summary-revisions` | 200 array of authorized summary revisions, newest revision first, or `[]`. |

Update fields are `{"id","cardId","kind","trigger","generationIssueId","runId","changes","inputTokens","outputTokens","costCents","model","queryVersion","changeSummary","startedAt","finishedAt","status","error"}`.
`kind` is `compile`, `full` or `incremental`. Trigger is `manual`, `interval`, `reactive` or `restore`;
status is `running`, `ok` or `failed`. Cost is numeric cents. The nullable reference, model, version,
summary, finish time and error fields are null when missing. Counts and version use integers. The
`changes` array contains objects `{"issueId":"uuid","identifier":"text","from":null,"to":null,"changeKind":"text"}`
with prior/current values as strings when present. Revision fields are exactly
`{"id":"uuid","revisionNumber":1,"title":null,"body":"markdown","changeSummary":null,"createdAt":"timestamp"}`,
with actual title and change summary or null.

After authentication call W4-16's `assert_status_cards_enabled(&state)`, then parse id. Disabled flag
gives 404 `Status cards are not enabled`. Malformed, unknown and inaccessible card give
404 `Status card not found`. All unexpected store failures map to 500 `internal server error`. Keep errors
as `ApiError` and success as `Json<Value>`. URL query keys are ignored, and neither endpoint consumes a body.

| Caller | Both GET routes with flag enabled |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | Scoped history only under W4-16's task and card checks |
| Agent of another company | 404 `Status card not found` |
| Viewer | Company history, restricted to readable records |
| Member | Same |
| Administrator | Same through the existing administrator visibility scope |
| Local board | Same through the existing local board visibility scope |

Add `pub mod routes_status_card_history;` beside `routes_status_cards`, merge
`routes_status_card_history::routes()` after W4-16 in `app` and add the two addresses with
`&["get"]` beside the primary status-card API descriptions in `crates/paperclip-server/src/lib.rs`.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 3. Tests

Use the in-memory router and W4-16's fixtures. Use two distinct same-company board readers, of which
only one can reach the private source. Create old and new revisions with different input task visibility.

| Test | Input | Expected |
|---|---|---|
| `card_history_updates_return_stable_order_and_shape` | Two updates including tied timestamps or a missing error/model | Newest start and id first, exact fields, null optionals |
| `card_history_revisions_order_actual_versions` | Two readable revisions | Both in descending revision number, body intact, no internal document fields |
| `card_history_checks_each_revisions_sources` | Older private revision and later public revision, two readers | Older body only for its authorized reader even when the current card is public |
| `card_history_scopes_update_details` | Update with private and public task entries, diagnostic or run reference | No private id or label for unauthorized person. Fixed safe error and nullable generation fields |
| `card_history_gates_company_and_auth` | Foreign company agent, viewer with company access, anonymous, malformed card id, flag off | 404, scoped 200, 401, 404, flag 404 with exact text |
| `card_history_empty_reads_have_no_side_effects` | No document or updates, call both twice | `[]` each time and unchanged stores |

Check with `cargo test -j 8 -p paperclip-server --lib routes_status_card_history`, then format and clippy from the guide.

## Differences from the original

- Historical rows use the shared source-visibility projection. A permitted current card alone is insufficient
  to grant old summary text. Cross-company requests use the port's 404 and tied update timestamps sort by id.

Source anchors for the coordinator are `server/src/routes/status-cards.ts:236–247`,
`server/src/services/status-cards.ts:381–398`, `packages/db/src/schema/status_cards.ts`,
`packages/shared/src/validators/status-card.ts:109–144`, and `server/src/__tests__/status-cards.test.ts:238–303,406–460`.
