# P07b: move items and folders

For the builder: read `docs/guides/small-model-lanes.md` first. Size: 2 routes, no migration, 0 new files.

**Depends on P07a.** P07a creates the `folders` table, adds `folder_id` to `routines` and `company_skills`, and creates
`crates/paperclip-server/src/routes_folders.rs` (wired into `crates/paperclip-server/src/lib.rs`).

**Goal.** Reorder or reparent a folder (checking cycles, max depth 4, slug collisions, and bundled/system locks), and move
routines or company skills into a folder or back to Unfiled (`folderId: null`).

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` (route validation, `bad_response`, activity
logging, test setup) and `set_workspace_preference` / `SkillWorkReserveError` in `crates/paperclip-db/src/lib.rs`
(transaction pattern and typed store rejections).

**Files**

| File | Change |
|---|---|
| `crates/paperclip-db/src/lib.rs` | `FolderViewRow`, `MovedFolderItemRow`, `FolderMoveError` next to `WorkspacePreferenceRow`; `move_folder_item` and `move_folder` at the end of the `impl Store` block that holds `set_workspace_preference` |
| `crates/paperclip-server/src/routes_folders.rs` | register the 2 move routes before `/{folderId}` or alongside P07a routes, add their handlers, validation, activity, and tests |
| `crates/paperclip-server/src/lib.rs` | 2 entries in `ROUTE_CATALOG` next to P07a's folder entries |

No migration: P07a adds the `folders` table and `folder_id` columns. Do not edit `MIGRATIONS` or `phase13_store.rs`.

## Step 1: store functions

Use the private helpers near the top of `crates/paperclip-db/src/lib.rs`: `begin_write`, `fmt_time`, `now`, `text`,
`opt_text`, `int`, `parse_uuid`. Do not assume or call private helpers from P07a. Add next to `WorkspacePreferenceRow`:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderViewRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub kind: String,
    pub parent_id: Option<Uuid>,
    pub name: String,
    pub slug: String,
    pub system_key: Option<String>,
    pub path: String,
    pub depth: i64,
    pub color: Option<String>,
    pub position: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedFolderItemRow {
    pub kind: String,
    pub item_id: Uuid,
    pub folder_id: Option<Uuid>,
}

#[derive(Debug, thiserror::Error)]
pub enum FolderMoveError {
    #[error("{0}")]
    NotFound(&'static str),
    #[error("{0}")]
    Forbidden(&'static str),
    #[error("{0}")]
    Conflict(&'static str),
    #[error("{0}")]
    Unprocessable(&'static str),
    #[error(transparent)]
    Store(#[from] StoreError),
}
```

Implement `From<sqlx::Error> for FolderMoveError` via `Self::Store(StoreError::Database(e))`.

| Function on `Store` | Signature |
|---|---|
| `move_folder_item` | `pub async fn move_folder_item(&self, company_id: Uuid, kind: &str, item_id: Uuid, folder_id: Option<Uuid>) -> Result<MovedFolderItemRow, FolderMoveError>` |
| `move_folder` | `pub async fn move_folder(&self, company_id: Uuid, folder_id: Uuid, parent_id: Option<Option<Uuid>>, position: i64) -> Result<FolderViewRow, FolderMoveError>` |

Both functions open one transaction with `let mut tx = self.begin_write().await.map_err(FolderMoveError::Store)?;` and,
when `!self.sqlite`, take the company lock: `SELECT pg_advisory_xact_lock(hashtext(?)::bigint)` bound to
`format!("folders:{company_id}")` (matching `import_legacy_company_skill`).

**Shared tree helpers** (private inside `lib.rs`, operating on loaded rows for `(company_id, kind)`):
- Query `SELECT id, company_id, kind, parent_id, name, slug, system_key, color, position, created_at, updated_at FROM folders WHERE company_id = ? AND kind = ? ORDER BY position ASC, name ASC, id ASC`.
- `build_folder_views`: resolve each row recursively with a `visiting: HashSet<Uuid>`. If a node is already in `visiting`,
  return `FolderMoveError::Unprocessable("Folder hierarchy contains a cycle")`. If `parent_id` is `Some(pid)` and absent
  from the `(company_id, kind)` map, return `FolderMoveError::Unprocessable("Folder hierarchy contains an invalid parent")`.
  Compute `depth = parent.map_or(1, |p| p.depth + 1)` and `path = parent.map_or_else(|| slug, |p| format!("{}/{slug}", p.path))`.
- `is_bundled_folder(rows, id)`: walk `parent_id` up from `id` (with a `visited` set); return `true` if any visited row has
  `system_key.as_deref() == Some("bundled")`.
- `descendant_ids(rows, folder_id)`: BFS from `folder_id` over child edges (`parent_id -> [id]`), returning `HashSet<Uuid>`
  containing `folder_id` and all descendants; if any visited node repeats, return
  `FolderMoveError::Unprocessable("Folder hierarchy contains a cycle")`.

**`move_folder_item` rules** (in order, inside `tx`):
1. If `folder_id` is `Some(fid)`:
   - `SELECT kind FROM folders WHERE company_id = ? AND id = ?`. None -> `NotFound("Folder not found")`.
   - `target_kind != kind` -> `Unprocessable("Folder kind must match item kind")`.
   - Load rows for `(company_id, &target_kind)`; if `is_bundled_folder(&rows, fid)` -> `Forbidden("Bundled folders are read-only")`.
2. Let `stamp = fmt_time(now())`.
3. If `kind == "routine"`:
   - `UPDATE routines SET folder_id = ?, updated_at = ? WHERE company_id = ? AND id = ?`.
   - If `rows_affected() == 0` -> `NotFound("Routine not found")`.
4. If `kind == "skill"`:
   - `SELECT folder_id FROM company_skills WHERE company_id = ? AND id = ?`. None -> `NotFound("Skill not found")`.
   - If `current_folder_id` is `Some(cur)` and `is_bundled_folder(&rows, cur)` (load `(company_id, "skill")` rows if not
     loaded yet) -> `Forbidden("Bundled skills cannot be moved")`.
   - `UPDATE company_skills SET folder_id = ?, updated_at = ? WHERE company_id = ? AND id = ?`.
5. Commit `tx` and return `MovedFolderItemRow { kind: kind.to_owned(), item_id, folder_id }`.

**`move_folder` rules** (in order, inside `tx`):
1. `SELECT kind FROM folders WHERE company_id = ? AND id = ?`. None -> `NotFound("Folder not found")`.
2. Load all rows for `(company_id, &kind)`, build `views = build_folder_views(&rows)?`, look up `existing = &views[&folder_id]`.
3. If `existing.system_key.is_some()` or `is_bundled_folder(&rows, folder_id)` ->
   `Forbidden("System-managed folders cannot be changed")`.
4. `target_parent_id = match parent_id { None => existing.parent_id, Some(p) => p }` (`None` = omitted in JSON, keeps
   current parent; `Some(None)` = explicit `null`, moves to root).
5. If `target_parent_id == Some(folder_id)` -> `Unprocessable("A folder cannot be its own parent")`.
6. `descendants = descendant_ids(&rows, folder_id)?`. If `target_parent_id` is `Some(pid)` and `descendants.contains(&pid)`
   -> `Unprocessable("A folder cannot be moved into its own subtree")`.
7. If `target_parent_id` is `Some(pid)`:
   - Look up `parent = views.get(&pid)`; None -> `NotFound("Parent folder not found")`.
   - If `is_bundled_folder(&rows, pid)` -> `Forbidden("Bundled folders are read-only")`.
   - If `existing.kind == "skill"` and `parent.parent_id.is_none()` and (`matches!(parent.system_key.as_deref(), Some("my" | "projects"))` || `matches!(parent.slug.as_str(), "my" | "projects")`)
     -> `Forbidden("Reserved skill folders are system-managed")`.
8. Depth cap `4`: `relative_depth = descendants.iter().filter_map(|id| views.get(id)).map(|v| v.depth - existing.depth + 1).max().unwrap_or(1)`.
   Let `parent_depth = target_parent_id.and_then(|pid| views.get(&pid)).map_or(0, |p| p.depth)`.
   If `parent_depth + relative_depth > 4` -> `Unprocessable("Folder depth cannot exceed 4")`.
9. If `existing.kind == "skill"` and `target_parent_id.is_none()` and `matches!(existing.slug.as_str(), "bundled" | "my" | "projects")`
   -> `Forbidden("Reserved skill folders are system-managed")`.
10. Slug collision: if any row in `rows` has `r.id != folder_id && r.parent_id == target_parent_id && r.slug == existing.slug`
    -> `Conflict("Folder slug already exists under this parent")`.
11. `UPDATE folders SET parent_id = ?, position = ?, updated_at = ? WHERE company_id = ? AND id = ?` with `fmt_time(now())`.
    Map `d.is_unique_violation()` to `Conflict("Folder slug already exists under this parent")` and
    `d.is_foreign_key_violation()` to `Conflict("Parent folder changed during move")`.
12. Reload `(company_id, &kind)` rows inside `tx`, rebuild views, commit `tx`, and return `views[&folder_id].clone()`.

Check: `cargo check -j 8 -p paperclip-db`.

## Step 2: routes

In `crates/paperclip-server/src/routes_folders.rs`, register the static `/items/move` route before `/{folderId}/move`:

| Route | Answer |
|---|---|
| `POST /api/companies/{cid}/folders/items/move` | 200 `{"kind", "itemId", "folderId"}`, activity |
| `POST /api/companies/{cid}/folders/{folderId}/move` | 200 folder object, activity |

Folder JSON object (13 keys, explicit `null` for `None`):
`{"id", "companyId", "kind", "parentId", "name", "slug", "systemKey", "path", "depth", "color", "position", "createdAt", "updatedAt"}`.

**Rights**, in this order, before the body is checked:

| Caller | Answer |
|---|---|
| nobody signed in | 401 `authentication required`, from `require_company` |
| `{cid}` not a UUID | 404 `company not found` |
| agent of another company | 404 `resource not found`, from `require_company` |
| non-member, scoped-elsewhere board key, or unknown company | 404, from `require_company` / `get_company` |
| viewer of the company | 403 `Viewer access is read-only`, from `require_company` |
| agent of this company | allowed |
| member, administrator, local board | allowed |

Run: parse `{cid}` (`ApiError::not_found("company not found")`), `actor.require_company(company_id)?`, then
`state.store.get_company(company_id).await?`.

**Body checks.** Any failure is 400 `{"error": "…"}` via `ApiError::bad_request`. Unknown keys are ignored. The body must
be a JSON object (`request body must be a JSON object`).

- `POST …/folders/items/move`:
  - `kind`: required `"routine"` or `"skill"`. Text: `kind must be routine or skill`.
  - `itemId`: required UUID string (`Uuid::parse_str`). Text: `itemId must be a UUID`.
  - `folderId`: omitted or `null` -> `None`; string parsed with `Uuid::parse_str` -> `Some(uuid)`; else `folderId must be a UUID`.
- `POST …/folders/{folderId}/move`:
  - `parentId`: omitted -> `None` (keep existing parent); `null` -> `Some(None)` (move to root); string parsed with
    `Uuid::parse_str` -> `Some(Some(uuid))`; else `parentId must be a UUID or null`.
  - `position`: required integer in `0..=i32::MAX as i64` (`as_i64()`). Text: `position must be a non-negative integer`.
  - Path `{folderId}`: parse after body checks (`Uuid::parse_str(&folder_id).map_err(|_| ApiError::not_found("Folder not found"))?`).

**Skill visibility.** In `items/move` when `kind == "skill"`, before calling `move_folder_item`, look up
`state.store.get_company_skill(company_id, item_id).await`: on `Ok(skill)`, call
`crate::services::skill_access::assert_skill_visible(&state.store, Some(&actor), company_id, &skill).await?` (404
`Skill not found` if hidden); on `Err(StoreError::NotFound(_))`, proceed so `move_folder_item` still checks `folderId`
first before returning `404 Skill not found`; propagate other store errors via `ApiError::from`.

Map `FolderMoveError` to `ApiError` (`NotFound` -> `not_found`, `Forbidden` -> `forbidden`, `Conflict` -> `conflict`,
`Unprocessable` -> `validation`, `Store` -> `ApiError::from`).

**Activity** (best-effort warn-only after commit, as `routes_workspace_preferences.rs` does). For `Actor::Board`,
`actor_type = "user"`, `actor_id = crate::routes_issues::board_user_id(&actor)`, `agent_id = None`, `run_id = None`. For
`Actor::Agent { agent_id, run_id, .. }`, `actor_type = "agent"`, `actor_id = agent_id.to_string()`, `agent_id = Some(*agent_id)`,
`run_id = *run_id`.

| Route | Action | `entityType` | `entityId` | `details` |
|---|---|---|---|---|
| `items/move` | `folder.item_moved` | `"routine"` or `"company_skill"` | `moved.item_id` | `kind`, `folderId` |
| `{folderId}/move` | `folder.moved` | `"folder"` | `updated.id` | `kind`, `parentId`, `path`, `position` |

Register in `crates/paperclip-server/src/lib.rs` `ROUTE_CATALOG` next to P07a's folder entries:
`("/api/companies/{cid}/folders/items/move", &["post"], "Move a routine or skill to a folder")` and
`("/api/companies/{cid}/folders/{folderId}/move", &["post"], "Reorder or reparent a folder")`.

Check: `cargo check -j 8 -p paperclip-server`.

## Step 3: tests

In `crates/paperclip-server/src/routes_folders.rs`, using helpers copied from `routes_workspace_preferences.rs` (plus
`session_board` for a second member and viewer with `read_only_companies`):

| Test | Expect |
|---|---|
| `items_move_routes_before_folder_move` | `POST …/folders/items/move` invokes item-move logic, never 404 `"Folder not found"` |
| `move_routine_and_skill_to_folder_and_unfiled` | moves routine & skill into matching folders and back via `folderId: null` and omitted `folderId`; DB `folder_id` updated, `folder.item_moved` logged with `routine`/`company_skill`; repeated move to same folder returns 200 |
| `move_item_rejects_wrong_kind_missing_and_bundled` | wrong kind -> 422 `Folder kind must match item kind`; missing/other-company folder -> 404 `Folder not found`; bundled target -> 403 `Bundled folders are read-only`; skill inside bundled folder -> 403 `Bundled skills cannot be moved`; missing/other-company item -> 404 |
| `move_item_hides_unreadable_restricted_skill` | skill with restricted `access_source_id` unreadable by caller -> 404 `Skill not found`, `folder_id` unchanged |
| `reorder_and_reparent_folder_updates_paths_and_depth` | `{"position": 10}` (no `parentId`) preserves parent; reparenting updates folder and descendant `path`/`depth`; moving to `parentId: null` restores root; repeated identical move returns 200; `folder.moved` activity logged |
| `move_folder_rejects_cycles_depth_conflicts_and_system_folders` | self-parent -> 422; descendant parent -> 422 `A folder cannot be moved into its own subtree`; depth > 4 -> 422 `Folder depth cannot exceed 4` (depth == 4 allowed); slug clash -> 409; system/bundled folder -> 403; moving under bundled/`my`/`projects` or reserved root slug to root -> 403; missing/cross-company/wrong-kind parent -> 404; non-UUID/missing/other-company folder -> 404 |
| `move_bad_bodies_are_refused` | non-object, bad `kind`/`itemId`/`folderId`/`parentId`, negative/float/missing `position` -> 400 |
| `move_rights_matrix_and_second_member` | signed-out -> 401; viewer -> 403; agent of another company & non-member -> 404; agent of this company & second company member -> 200 with their `actorId` in `activity_log` |

Check: `cargo test -j 8 -p paperclip-server --lib routes_folders`, then `cargo fmt --all` and clippy from the guide.

## Differences from the original

- 404 instead of 403 for a company the caller cannot reach, and for non-UUID path ids, as everywhere in this port.
- `items/move` checks `assert_skill_visible` for skills (matching `routes_skills.rs`); the original's `moveItem` omits that check.
- `position` is capped at `i32::MAX` so SQL `INTEGER` binds cleanly on both SQLite and PostgreSQL.

For the coordinator's check: `server/src/routes/folders.ts` (lines 104–147), `server/src/services/folders.ts` (lines
276–333, 366–399), `packages/shared/src/validators/folder.ts` (lines 54–67), and `__tests__/folders-routes.test.ts`.
