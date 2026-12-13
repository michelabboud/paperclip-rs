# P01: sidebar order, dismissed and snoozed inbox items

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 7 routes, 3 tables, 2 new files.

**Goal.** A person can order companies and projects in their sidebar, and hide an inbox item for good or until a time.
All of it is personal: nobody sees or changes another person's settings.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (handlers, errors, test setup) and
`get_workspace_preference` / `set_workspace_preference` in `crates/paperclip-db/src/lib.rs` (store functions).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_personal_views.sql` | new. The coordinator tells you the number NNNN |
| `crates/paperclip-db/src/lib.rs` | one migration entry; the functions of step 2 at the end of the `impl Store` block that holds `set_workspace_preference` |
| `crates/paperclip-server/src/routes_personal_views.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/lib.rs` | module line, merge line, 4 entries in the API description list |
| `crates/paperclip-db/tests/phase13_store.rs` | one line for your migration at the end of the ordered list, and the length one higher. Groundwork (wave 0) has removed this from all other tests |

## Step 1: migration

```sql
-- Personal sidebar order and hidden inbox items.
CREATE TABLE IF NOT EXISTS user_sidebar_preferences (
  id TEXT NOT NULL PRIMARY KEY,
  user_id TEXT NOT NULL UNIQUE,
  company_order TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS company_user_sidebar_preferences (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  project_order TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id)
);
CREATE INDEX IF NOT EXISTS company_user_sidebar_preferences_user_idx
  ON company_user_sidebar_preferences (user_id);
CREATE TABLE IF NOT EXISTS inbox_dismissals (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  item_key TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'dismiss' CHECK (kind IN ('dismiss', 'snooze')),
  dismissed_at TEXT NOT NULL,
  snoozed_until TEXT,
  fingerprint TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, item_key)
);
CREATE INDEX IF NOT EXISTS inbox_dismissals_company_item_idx
  ON inbox_dismissals (company_id, item_key);
```

Check: `cargo test -j 8 -p paperclip-db` passes.

## Step 2: store functions

`user_id` is text, from `board_user_id` (step 3). Add next to `WorkspacePreferenceRow`:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarOrderRow { pub ordered_ids: Vec<String>, pub updated_at: String }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxDismissalRow {
    pub id: String, pub company_id: String, pub user_id: String, pub item_key: String, pub kind: String,
    pub dismissed_at: String, pub snoozed_until: Option<String>, pub fingerprint: Option<String>,
    pub created_at: String, pub updated_at: String,
}
```

| Function on `Store` | Does |
|---|---|
| `get_company_order(&self, user_id: &str) -> StoreResult<Option<SidebarOrderRow>>` | reads `user_sidebar_preferences` |
| `set_company_order(&self, user_id: &str, ids: &[String]) -> StoreResult<SidebarOrderRow>` | `INSERT … ON CONFLICT (user_id) DO UPDATE SET company_order, updated_at` |
| `get_project_order(&self, company_id: Uuid, user_id: &str) -> StoreResult<Option<SidebarOrderRow>>` | reads `company_user_sidebar_preferences` |
| `set_project_order(&self, company_id: Uuid, user_id: &str, ids: &[String]) -> StoreResult<SidebarOrderRow>` | same, `ON CONFLICT (company_id, user_id)` |
| `list_inbox_dismissals(&self, company_id: Uuid, user_id: &str) -> StoreResult<Vec<InboxDismissalRow>>` | `ORDER BY updated_at DESC, id DESC` |
| `set_inbox_dismissal(&self, company_id: Uuid, user_id: &str, item_key: &str, snoozed_until: Option<OffsetDateTime>, fingerprint: Option<&str>) -> StoreResult<InboxDismissalRow>` | kind is `snooze` when `snoozed_until` is given, else `dismiss`. `ON CONFLICT (company_id, user_id, item_key)` replaces kind, dismissed_at, snoozed_until, fingerprint and updated_at, also when the new value is empty; id and created_at stay |
| `remove_inbox_dismissal(&self, company_id: Uuid, user_id: &str, item_key: &str) -> StoreResult<Option<InboxDismissalRow>>` | deletes and returns the row; `None` if there was none |

Each write uses one `begin_write` transaction and reads the row back before it commits. Orders are stored as JSON text
with `serde_json::to_string`; map its error to `StoreError::InvalidJson(column.to_owned(), e.to_string())`. Stored text that is not a JSON
list of strings reads as an empty list.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 3: routes

User id: use `crate::routes_issues::board_user_id(&actor)` after `actor.require_board()?`. It returns `local-board` for
the local board.

| Route | Answer |
|---|---|
| `GET /api/sidebar-preferences/me` | 200 order |
| `PUT /api/sidebar-preferences/me` | 200 order |
| `GET /api/companies/{cid}/sidebar-preferences/me` | 200 order |
| `PUT /api/companies/{cid}/sidebar-preferences/me` | 200 order, activity |
| `GET /api/companies/{cid}/inbox-dismissals` | 200 list of items |
| `POST /api/companies/{cid}/inbox-dismissals` | 201 item, activity |
| `DELETE /api/companies/{cid}/inbox-dismissals/{itemKey}` | 204 with no body, also when nothing was hidden; activity only when a row was removed |

Order: `{"orderedIds": ["…"], "updatedAt": "…"}`. Nothing saved yet: `{"orderedIds": [], "updatedAt": null}`, and
reading never creates a row.

Item: `{"id", "companyId", "userId", "itemKey", "kind", "dismissedAt", "snoozedUntil", "fingerprint", "createdAt",
"updatedAt"}`.

**Rights**, in this order, before the body is checked:

| Caller | Answer |
|---|---|
| nobody signed in | 401, from `require_board` |
| agent | 403 `board access required`, from `require_board` |
| `{cid}` not a UUID, unknown company, or no access to it | 404 |
| viewer of the company | allowed: these are their own settings |

For the company use the three checks of `set_preference` in the pattern file: parse, `can_access_company`,
`get_company`. Do not use `require_company`, which refuses viewers.

**Body checks.** Any failure is 400 `{"error": "…"}` through `ApiError::bad_request`. Unknown keys are ignored. The body
must be a JSON object.

- Order: `orderedIds` is required and is a list of UUID strings. Trim each, drop repeats and keep the first. More than
  1000 entries is refused. Text: `orderedIds must be a list of ids`.
- `itemKey`: required text, trimmed, at most 300 characters. It must start with `approval:`, `join:`, `run:` or
  `attention:` and have at least one more character. Text: `Unsupported inbox item key`. DELETE checks its address the
  same way.
- `kind`: `dismiss` (also when missing) or `snooze`. Text: `kind must be dismiss or snooze`.
- `snoozedUntil` with `dismiss`: `Dismissals must not include snoozedUntil`. Missing with `snooze`:
  `Snooze requires snoozedUntil`. Not an RFC 3339 time: `snoozedUntil must be an ISO timestamp`. Not later than now:
  `snoozedUntil must be in the future`. Parse with `time::OffsetDateTime::parse(text, &Rfc3339)`, as `routes_access.rs`
  does, and pass the parsed value to the store, which formats it with `fmt_time`. This project uses the `time` crate,
  not `chrono`.
- `fingerprint`: optional text, trimmed, 1 to 200 characters, and only with an `attention:` key. Text otherwise:
  `Only attention items carry a fingerprint`.
- `null` for an optional field means it is missing.

**Activity**, written after the change as `set_preference` does: actor type `user`, entity type `company`, entity id the
company id.

| Change | Action | Details |
|---|---|---|
| project order | `sidebar_preferences.project_order_updated` | `userId`, `orderedIds` |
| hidden | `inbox.dismissed` | `userId`, `itemKey`, `kind`, `dismissedAt`, `snoozedUntil`, `fingerprint` |
| snoozed | `inbox.snoozed` | same |
| restored | `inbox.restored` | same without `fingerprint` |

The company order writes no activity, because it belongs to no company.

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_personal_views;` next to the other `routes_…` modules,
`.merge(routes_personal_views::routes())` after `routes_workspace_preferences`, and four description entries after the
`workspace-preferences` ones, in the same form.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4: tests

In `routes_personal_views.rs`, with the helpers copied from the pattern file. For a second person
or a viewer, call the handler function directly with an `Actor`, as `put_status` does with `session_board`. A viewer is
the same actor with the company in both `memberships` and `read_only_companies`.

| Test | Expect |
|---|---|
| `orders_are_empty_before_the_first_save` | both GET routes: empty list, `updatedAt` null, no row in the table |
| `company_order_is_saved_trimmed_and_without_repeats` | PUT with a repeat and spaces, then GET gives the cleaned list |
| `project_order_is_separate_for_each_company` | two companies keep their own lists |
| `orders_are_private_to_each_person` | a second person still reads an empty list |
| `bad_orders_are_refused` | no field, not a list, not a UUID, 1001 entries: 400, and the saved list is unchanged |
| `dismissing_twice_keeps_one_item` | one row, same `id` and `createdAt`, newer `updatedAt` |
| `snooze_needs_a_future_time` | the four `snoozedUntil` texts |
| `dismissing_a_snoozed_item_clears_its_time_and_fingerprint` | both null afterwards |
| `fingerprint_only_on_attention_items` | 400 on `run:1`, stored on `attention:a:1` |
| `unsupported_item_keys_are_refused` | `x:1`, `run:` and an empty key: 400; DELETE too |
| `restoring_removes_the_item_and_can_be_repeated` | 204 twice, the list is empty, one `inbox.restored` activity |
| `another_persons_items_stay_hidden_and_untouched` | their list is empty; their DELETE answers 204 and my item stays |
| `viewers_may_change_their_own_settings` | 200 and 201 |
| `agents_and_signed_out_callers_are_refused` | 403 and 401 on all seven routes |
| `other_companies_are_not_found` | 404 on the five company routes, with nothing written |

Check: `cargo test -j 8 -p paperclip-server --lib routes_personal_views`, then `cargo fmt --all` and clippy from the
guide.

## Differences from the original

- 404 instead of 403 for a company the caller cannot reach, as everywhere in this port.
- Limits of 1000 ids and 300 characters, which the original does not have.
- Deleting a company removes hidden items; the original's table would block it.

For the coordinator's check: `server/src/routes/sidebar-preferences.ts`, `inbox-dismissals.ts` and the services of the
same names.
