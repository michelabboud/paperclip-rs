# P07a: folders CRUD and attachment to routines and skills

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 5 routes (+ routine/skill `folderId` wiring), 1 table + 2 columns, 2 new files.

**Goal.** Teams can create, list, rename, and delete folders for routines and skills, ensure a personal `my` skill folder, and attach a routine or skill to a folder.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (route structure, error/activity helpers, test setup) and `get_workspace_preference` / `set_workspace_preference` in `crates/paperclip-db/src/lib.rs` (store transaction and row mapping).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_folders.sql` | new. The coordinator tells you the number `NNNN` |
| `crates/paperclip-db/src/lib.rs` | migration entry; `FolderRow`, `FolderListItemRow`, `FolderListResultRow`, `FolderError` next to `WorkspacePreferenceRow`; folder store functions at the end of the `impl Store` block holding `set_workspace_preference`; `create_routine_in_folder`, `set_routine_folder`, `get_routine`, `company_skill_from` (+ its `SELECT` queries), `list_company_skills`, `get_company_skill`, `get_company_skill_by_ref`, `create_company_skill_managed` |
| `crates/paperclip-server/src/routes_folders.rs` | new, with its tests in the same file |
| `crates/paperclip-server/src/routes_routines.rs` | `folderId` in `CreateRoutineBody` and `PatchRoutineBody`, plus `assert_routine_folder` |
| `crates/paperclip-server/src/routes_skills.rs` | `folderId` in `create_skill_managed`, `validate_skill_folder`, and update `skill_write_subset_matrix` |
| `crates/paperclip-server/src/lib.rs` | `pub mod routes_folders;`, `.merge(routes_folders::routes())`, and 3 entries in `ROUTE_CATALOG` |
| `crates/paperclip-db/tests/phase13_store.rs` | one line for your migration at the end of `fresh_migrate_applies_...` and `versions.len()` one higher |

## Step 1: migration

```sql
-- Routine and skill folders, plus nullable folder attachment on routines and skills.
CREATE TABLE IF NOT EXISTS folders (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN ('routine', 'skill')),
  parent_id TEXT REFERENCES folders (id) ON DELETE RESTRICT,
  name TEXT NOT NULL,
  slug TEXT NOT NULL,
  system_key TEXT,
  color TEXT,
  position INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS folders_company_kind_position_idx
  ON folders (company_id, kind, position, name);
CREATE INDEX IF NOT EXISTS folders_company_kind_parent_position_idx
  ON folders (company_id, kind, parent_id, position, name);
CREATE UNIQUE INDEX IF NOT EXISTS folders_company_kind_root_slug_uq
  ON folders (company_id, kind, slug) WHERE parent_id IS NULL;
CREATE UNIQUE INDEX IF NOT EXISTS folders_company_kind_parent_slug_uq
  ON folders (company_id, kind, parent_id, slug) WHERE parent_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS folders_company_kind_system_key_uq
  ON folders (company_id, kind, system_key) WHERE system_key IS NOT NULL;

ALTER TABLE routines ADD COLUMN folder_id TEXT REFERENCES folders (id) ON DELETE SET NULL;
ALTER TABLE company_skills ADD COLUMN folder_id TEXT REFERENCES folders (id) ON DELETE SET NULL;
CREATE INDEX IF NOT EXISTS routines_company_folder_idx ON routines (company_id, folder_id);
CREATE INDEX IF NOT EXISTS company_skills_company_folder_idx ON company_skills (company_id, folder_id);
```

Check: `cargo test -j 8 -p paperclip-db` passes.

## Step 2: store functions

Add next to `WorkspacePreferenceRow` in `crates/paperclip-db/src/lib.rs`:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRow {
    pub id: Uuid, pub company_id: Uuid, pub kind: String, pub parent_id: Option<Uuid>,
    pub name: String, pub slug: String, pub system_key: Option<String>,
    pub color: Option<String>, pub position: i64, pub path: String, pub depth: i64,
    pub created_at: String, pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderListItemRow { pub folder: FolderRow, pub item_count: i64 }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderListResultRow {
    pub kind: String, pub folders: Vec<FolderListItemRow>,
    pub all_count: i64, pub unfiled_count: i64,
}

#[derive(Debug)]
pub enum FolderError {
    Store(StoreError), NotFound(String), Forbidden(String),
    Validation(String), Conflict(String),
}
impl From<StoreError> for FolderError { fn from(e: StoreError) -> Self { Self::Store(e) } }
```

Write `pub fn normalize_folder_slug(value: &str) -> String`: lowercase ASCII letters and digits, replace runs of other chars with `-`, trim `-`; return `"folder"` if empty. Write `build_folder_views` over rows for `(company_id, kind)`: root gets `path = slug` and `depth = 1`; child gets `path = "{parent.path}/{slug}"` and `depth = parent.depth + 1`. Missing parent or cycle in stored rows returns `StoreError::InvalidData`.

| Function on `Store` | Does |
|---|---|
| `list_folders(&self, company_id: Uuid, kind: &str) -> StoreResult<FolderListResultRow>` | reads `folders` `ORDER BY position ASC, name ASC, id ASC`; counts `routines` or `company_skills` `GROUP BY folder_id`; `all_count` = sum, `unfiled_count` = `NULL` group count |
| `get_folder(&self, company_id: Uuid, folder_id: Uuid) -> StoreResult<Option<FolderRow>>` | loads row `(company_id, id)`; if present, loads all `(company_id, row.kind)` rows to compute `path` and `depth` |
| `create_folder(&self, company_id: Uuid, kind: &str, parent_id: Option<Uuid>, name: &str, slug: Option<&str>, color: Option<&str>, position: Option<i64>) -> Result<FolderRow, FolderError>` | in `begin_write` (+ `pg_advisory_xact_lock` on `folders:{company_id}` if `!self.sqlite`): checks parent, depth `<= 4`, reserved roots, sibling slug; `position` defaults to sibling `MAX(position) + 1` (or `0`); inserts with `new_id()`, `fmt_time(now())` |
| `ensure_my_skill_folder(&self, company_id: Uuid, user_id: &str, user_name: Option<&str>, requested_slug: Option<&str>) -> Result<FolderRow, FolderError>` | in `begin_write` (+ pg lock): ensures root `system_key = 'my'` (`name = 'My Skills'`, `slug = 'my'`, moving any squatted root slug `'my'` to `my-<8hex>` first), then returns or inserts child `system_key = 'my:{user_id}'` with `name = user_name` trimmed or `"My Skills"`, `slug = unique_sibling_slug` |
| `update_folder(&self, company_id: Uuid, folder_id: Uuid, name: Option<&str>, slug: Option<&str>, color: Option<Option<&str>>, position: Option<i64>) -> Result<Option<FolderRow>, FolderError>` | in `begin_write` (+ pg lock): returns `Ok(None)` if absent; rejects system/bundled; derives `slug` from new `name` if `name` changed and `slug` omitted; checks reserved root and sibling slug; updates and returns view |
| `delete_folder(&self, company_id: Uuid, folder_id: Uuid) -> Result<Option<FolderRow>, FolderError>` | in `begin_write` (+ pg lock): returns `Ok(None)` if absent; rejects system/bundled; if any child row has `parent_id = folder_id`, returns `Conflict("Move or delete nested folders first")`; deletes row (`ON DELETE SET NULL` unfiles items) |

Folder rules enforced in the store:
- **Parent checks** (`create_folder`): missing parent or wrong `kind` -> `NotFound("Parent folder not found")`. Parent is or descends from `system_key = 'bundled'` -> `Forbidden("Bundled folders are read-only")`. Parent is `kind = 'skill'` root with `system_key` or `slug` in `["my", "projects"]` -> `Forbidden("Reserved skill folders are system-managed")`. `parent.depth + 1 > 4` -> `Validation("Folder depth cannot exceed 4")`.
- **Reserved roots** (`create_folder`, `update_folder`): `kind == "skill"`, `parent_id.is_none()`, and `slug` in `["bundled", "my", "projects"]` -> `Forbidden("Reserved skill folders are system-managed")`.
- **Mutability** (`update_folder`, `delete_folder`): `system_key.is_some()` or any ancestor has `system_key == "bundled"` -> `Forbidden("System-managed folders cannot be changed")`.
- **Slug conflict**: duplicate `(company_id, kind, parent_id, slug)` (also via `constraint_conflict` on unique violation) -> `Conflict("Folder slug already exists under this parent")`.

**Routine & skill store updates** in `crates/paperclip-db/src/lib.rs`:
- Add `create_routine_in_folder(&self, company_id: Uuid, title: &str, project_id: Option<Uuid>, goal_id: Option<Uuid>, assignee_agent_id: Option<Uuid>, priority: IssuePriority, folder_id: Option<Uuid>) -> StoreResult<Value>` inserting `folder_id`; delegate `create_routine(...)` to it with `None`.
- Add `set_routine_folder(&self, id: Uuid, folder_id: Option<Uuid>) -> StoreResult<Value>` updating `folder_id` and `updated_at`, returning `self.get_routine(id).await`.
- Update `get_routine`: add `folder_id` to its `SELECT` and `"folderId": opt_text(&row, "folder_id")?` to its JSON.
- Update `company_skill_from` and every `SELECT ... FROM company_skills` that calls it (`list_company_skills`, `import_legacy_company_skill`, `get_company_skill`, `get_company_skill_by_ref`, `delete_company_skill_guarded`, `fork_skill_db_only`, `rename_company_skill`) to include `folder_id`, projecting `"folderId": opt_text(row, "folder_id")?` and `"folderPath": Value::Null`. Add an `enrich_skill_folder_paths` helper called at the end of `list_company_skills`, `get_company_skill`, and `get_company_skill_by_ref` to fill `"folderPath"` from skill folders when `folderId` is non-null.
- Update `create_company_skill_managed` to accept optional `"folderId"` (string or null) in `input` and bind `folder_id` in its `INSERT`.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 3: folder routes

Create `crates/paperclip-server/src/routes_folders.rs`:

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/folders` | 200 `{"kind", "folders": [...], "allCount", "unfiledCount"}` |
| `POST /api/companies/{cid}/folders` | 201 folder JSON, activity |
| `POST /api/companies/{cid}/folders/ensure-my` | 200 folder JSON, activity (register before `/{folderId}`) |
| `PATCH /api/companies/{cid}/folders/{folderId}` | 200 folder JSON, activity |
| `DELETE /api/companies/{cid}/folders/{folderId}` | 200 `{"deleted": <folder JSON>}`, activity |

Folder JSON keys: `id`, `companyId`, `kind`, `parentId`, `name`, `slug`, `systemKey`, `path`, `depth`, `color`, `position`, `createdAt`, `updatedAt`. List items add `itemCount`. Missing optional fields are explicit `null`.

**Rights**, before query or body checks (`path_uuid(&cid)?` -> 404, `actor.require_company(cid)?`, `state.store.get_company(cid).await?` -> 404):

| Caller | `GET /folders` | `POST /folders`, `PATCH`, `DELETE` | `POST /folders/ensure-my` |
|---|---|---|---|
| nobody signed in | 401 | 401 | 401 |
| agent of this company | allowed | allowed | 403 `A signed-in board user is required to create a personal skill folder` |
| agent of another company | 404 | 404 | 404 |
| viewer | allowed | 403 `Viewer access is read-only` | 403 `Viewer access is read-only` |
| member | allowed | allowed | allowed |
| administrator | allowed | allowed | allowed |
| local board | allowed | allowed | allowed |

On `ensure-my` for `Actor::Board { user_id, .. }`: use `crate::routes_issues::board_user_id(&actor)` (`"local-board"` when `user_id.is_nil()`, else `user_id.to_string()`), and `user_name` = `Some("Local Board")` when `user_id.is_nil()`, else `state.store.get_user(*user_id).await.ok().map(|u| u.name)`.

**Query & body checks.** Return `ApiError::bad_request` (400) for invalid input; unknown keys in JSON objects are ignored:
- `GET ?kind=...`: must be `"routine"` or `"skill"`. Else 400 `Folder kind query parameter is required`.
- `POST /folders`: JSON object. `kind` required (`"routine"` or `"skill"`, else 400 `kind must be routine or skill`); `parentId` optional nullable UUID (400 `parentId must be a UUID`); `name` required string, trimmed `1..=120` chars (400 `name must be 1 to 120 characters`); `slug` optional nullable string, trimmed `1..=120` chars matching `^[a-z0-9]+(?:-[a-z0-9]+)*$` (400 `Folder slug must contain only lowercase letters, numbers, and single hyphens`); `color` optional nullable string, trimmed `1..=80` chars (400 `color must be 1 to 80 characters`); `position` optional nullable integer `>= 0` (400 `position must be a non-negative integer`).
- `POST /folders/ensure-my`: extract `Bytes`; empty body defaults to `{}`. If non-empty, must be a JSON object (400 `request body must be a JSON object`); `slug` optional nullable valid folder slug.
- `PATCH /folders/{folderId}`: `path_uuid(&folder_id)` -> 404 `Folder not found`. JSON object with at least one of `name`, `slug`, `color`, `position` (400 `At least one folder field is required`). `name`, `slug`, `position` are non-null when present; `color` may be `null` to clear it. Absent `folderId` -> 404 `Folder not found`.
- `DELETE /folders/{folderId}`: `path_uuid(&folder_id)` -> 404 `Folder not found`. Absent `folderId` -> 404 `Folder not found`.

Map `FolderError` to `ApiError` (`NotFound` -> 404, `Forbidden` -> 403, `Validation` -> 422, `Conflict` -> 409, `Store(e)` -> `ApiError::from(e)`).

**Activity**, best-effort after commit (`tracing::warn!` on failure; `Actor::Board` uses `"user"`, `board_user_id(&actor)`, `None`, `None`; `Actor::Agent` uses `"agent"`, `agent_id`, `Some(agent_id)`, `run_id`), `entity_type = "folder"`, `entity_id = folder.id`:

| Route | Action | Details |
|---|---|---|
| `POST /folders` | `folder.created` | `kind`, `name`, `path`, `parentId`, `position` |
| `POST /folders/ensure-my` | `folder.personal_ensured` | `path`, `systemKey` |
| `PATCH` | `folder.updated` | `kind`, `name`, `path`, `position` |
| `DELETE` | `folder.deleted` | `kind`, `name` |

Register in `crates/paperclip-server/src/lib.rs`: `pub mod routes_folders;` next to `routes_workspace_preferences`, `.merge(routes_folders::routes())` right after `routes_workspace_preferences::routes()`, and 3 entries in `ROUTE_CATALOG` for `/api/companies/{cid}/folders` (`&["get", "post"]`), `/api/companies/{cid}/folders/ensure-my` (`&["post"]`), and `/api/companies/{cid}/folders/{folderId}` (`&["patch", "delete"]`).

Check: `cargo check -j 8 -p paperclip-server`.

## Step 4: attach `folderId` to routines and skills

- In `crates/paperclip-server/src/routes_routines.rs`:
  - Add `assert_routine_folder(state, company_id, folder_id)`: if `Some(fid)`, fetch `state.store.get_folder(company_id, fid).await?`; `None` -> 404 `Folder not found`; `kind != "routine"` -> 422 `Folder kind must match routine`.
  - Add `#[serde(default)] folder_id: Option<String>` to `CreateRoutineBody`; parse with `parse_optional_uuid(..., "folderId")?`, validate via `assert_routine_folder`, pass to `create_routine_in_folder`.
  - Add `#[serde(default, deserialize_with = "deserialize_double_option")] folder_id: Option<Option<String>>` to `PatchRoutineBody` so omitted stays `None` (no change), `null` becomes `Some(None)` (clears), and a string becomes `Some(Some(s))`. Validate `status` and `folderId` before writing; call `set_routine_folder` and/or `set_routine_status`.
- In `crates/paperclip-server/src/routes_skills.rs`:
  - Add `"folderId"` to `write_body_object` in `create_skill_managed`. `None | Some(Value::Null)` -> `None`; `Some(Value::String(s))` -> parse UUID (422 `"field folderId must be a UUID"`), then check `state.store.get_folder(company_id, fid).await?`: absent or `kind != "skill"` -> 404 `Skill folder not found`, `system_key == Some("bundled")` or `path.starts_with("bundled/")` -> 403 `Bundled folders are read-only`; any other JSON type -> 422 `"field folderId must be a UUID or null"`. Pass `"folderId"` in `input` to `create_company_skill_managed`.
  - In `skill_write_subset_matrix`, remove `json!({ "name": "X", "folderId": Uuid::new_v4() })` from the 422 unknown-field loop (unknown `folderId` now answers 404).

Check: `cargo check -j 8 -p paperclip-server`.

## Step 5: tests

In `crates/paperclip-server/src/routes_folders.rs` (including `routes_core`, `routes_routines`, `routes_skills`, `routes_mcp5`, `routes_catalog` in the test router so routine/skill attachment is tested end-to-end; use direct handler calls with `Actor` for member/viewer/admin/second-person cases as in `routes_workspace_preferences.rs`):

| Test | Expect |
|---|---|
| `list_folders_starts_empty_with_item_counts` | empty `folders`, `allCount` and `unfiledCount` match seeded unfiled routines/skills |
| `create_update_and_list_folders_with_paths_and_counts` | create root + child (`path`, `depth`), rename updates `slug` and child `path`, clear `color` with `null`, sorted by `position, name, id`, `itemCount` accurate |
| `bad_folder_inputs_are_refused` | missing/bad `?kind` (400), empty `name` / bad `slug` / negative `position` / empty `color` / bad `parentId` / empty PATCH (400), depth 5 (422), duplicate sibling slug (409), missing `parentId` (404) |
| `reserved_and_bundled_folders_are_protected` | skill root `bundled`/`my`/`projects` create or PATCH slug -> 403; child under `my` or seeded `bundled` -> 403; PATCH/DELETE `my` or `my:<user>` -> 403; routine root named `my` allowed |
| `ensure_my_is_idempotent_and_handles_squatted_roots` | repeated `POST /ensure-my` returns 200 with same `id`, `systemKey`, `path: "my/..."`, `depth: 2`; second user gets own folder; squatted `my` root is renamed to `my-<8hex>` |
| `delete_folder_unfiles_items_and_blocks_non_empty_parent` | deleting parent with child -> 409; deleting leaf returns 200 `{"deleted": ...}` and sets `folderId` to `null` on attached routine and skill without deleting them |
| `routines_and_skills_accept_and_return_folder_id` | create/get/patch routine with `folderId` and clear to `null`, wrong kind -> 422, missing -> 404; create/get/list skill with `folderId` returns `folderId` and `folderPath`, bundled -> 403, missing -> 404 |
| `folder_rights_and_cross_company_isolation` | all 7 callers across all 5 routes (401/403/404/200/201), unknown company -> 404, another company's `folderId` on PATCH/DELETE -> 404 |

Check: `cargo test -j 8 -p paperclip-server --lib routes_folders`, `cargo test -j 8 -p paperclip-server --lib routes_skills`, `cargo test -j 8 -p paperclip-server --test routes_routines`, `cargo fmt --all`, and clippy from the guide.

## Differences from the original

- 404 instead of 403 for unreachable companies and malformed `{cid}`/`{folderId}` UUIDs, matching P01/P02 and `routes_routines.rs`.
- `normalize_folder_slug` uses ASCII alphanumeric normalization (no NFKD diacritic stripping) to avoid adding a dependency.
- `POST /folders/items/move`, `POST /folders/{folderId}/move`, and `?folderId=`/`includeSubtree` filtering on `GET /skills` are deferred to P07b.
- `ensure-my` reads `userName` from `"user"` via `get_user` for signed-in users and `"Local Board"` for the local board, falling back to `"My Skills"` when no user row exists.

For the coordinator's check: `server/src/routes/folders.ts`, `services/folders.ts`, `packages/shared/src/validators/folder.ts`, `server/src/routes/routines.ts`, `services/routines.ts`, `server/src/routes/company-skills.ts`, `services/company-skills.ts`, and `__tests__/folders-service.test.ts`.
