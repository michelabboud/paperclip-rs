//! Routine and skill folder routes (P07a, migration 0063):
//! `GET`/`POST /api/companies/{cid}/folders`,
//! `POST .../folders/ensure-my`, and
//! `PATCH`/`DELETE .../folders/{folderId}` over the store ops
//! mirroring upstream `folderService` (services/folders.ts).
//!
//! Rights run before query/body checks, in plan order: cid parse
//! (404) -> company gate -> company exists (404) -> body (400) ->
//! store. Reads use the visibility-only gate so viewers may list;
//! writes use `require_company`, whose viewer arm answers the
//! pinned "Viewer access is read-only" 403. Malformed
//! `{cid}`/`{folderId}` UUIDs answer 404 (no existence oracle),
//! matching P01-P04. Item attach/detach moves (`/items/move`,
//! `/{folderId}/move`) are P07b, not this slice.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use paperclip_db::{FolderError, FolderListItemRow, FolderMoveError, FolderRow, FolderViewRow};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::services::skill_access::hidden_project_folders;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/folders",
            get(list_folders).post(create_folder),
        )
        .route(
            "/api/companies/{cid}/folders/ensure-my",
            post(ensure_my_folder),
        )
        .route("/api/companies/{cid}/folders/items/move", post(move_item))
        .route(
            "/api/companies/{cid}/folders/{folderId}/move",
            post(move_folder),
        )
        .route(
            "/api/companies/{cid}/folders/{folderId}",
            patch(patch_folder).delete(delete_folder),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(value),
    )
        .into_response())
}

/// Path UUIDs: anything unparseable is 404 (no oracle about the
/// shape), as in `routes_core`.
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn folder_path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("Folder not found"))
}

/// Write gate (plan order): cid 404 -> `require_company`
/// (401/404/hidden, viewer 403) -> company exists 404.
async fn write_gate(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company_id = path_uuid(cid)?;
    actor.require_company(company_id)?;
    state.store.get_company(company_id).await?;
    Ok(company_id)
}

/// Read gate: same visibility rules without the write restriction,
/// so viewers may list folders.
async fn read_gate(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company_id = path_uuid(cid)?;
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    if !actor.can_access_company(company_id) {
        return Err(ApiError::resource_not_found());
    }
    state.store.get_company(company_id).await?;
    Ok(company_id)
}

/// A folder named after a project the caller may not read answers as a
/// missing one.
pub(crate) async fn require_shown_folder(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    folder_id: Option<Uuid>,
    missing: &'static str,
) -> Result<(), ApiError> {
    if let Some(id) = folder_id
        && hidden_project_folders(&state.store, actor, company_id)
            .await?
            .contains(&id)
    {
        return Err(ApiError::not_found(missing));
    }
    Ok(())
}

fn folder_api_error(err: FolderError) -> ApiError {
    match err {
        FolderError::NotFound(message) => ApiError::not_found(message),
        FolderError::Forbidden(message) => ApiError::forbidden(message),
        FolderError::Validation(message) => ApiError::validation(message),
        FolderError::Conflict(message) => ApiError::conflict(message),
        FolderError::Store(store_err) => ApiError::from(store_err),
    }
}

fn folder_json(folder: &FolderRow) -> Value {
    json!({
        "id": folder.id.to_string(),
        "companyId": folder.company_id.to_string(),
        "kind": folder.kind,
        "parentId": folder.parent_id.map(|id| id.to_string()),
        "name": folder.name,
        "slug": folder.slug,
        "systemKey": folder.system_key,
        "path": folder.path,
        "depth": folder.depth,
        "color": folder.color,
        "position": folder.position,
        "createdAt": folder.created_at,
        "updatedAt": folder.updated_at,
    })
}

fn folder_list_item_json(item: &FolderListItemRow) -> Value {
    let mut value = folder_json(&item.folder);
    if let Some(object) = value.as_object_mut() {
        object.insert("itemCount".to_owned(), json!(item.item_count));
    }
    value
}

/// Best-effort activity after commit (upstream publish semantics):
/// a failed write logs loudly and the folder is still returned.
async fn log_folder_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    folder: &FolderRow,
    details: Value,
) {
    let (actor_type, actor_id, agent_id, run_id) = match actor {
        Actor::Board { .. } => ("user", board_user_id(actor), None, None),
        Actor::Agent {
            agent_id, run_id, ..
        } => ("agent", agent_id.to_string(), Some(*agent_id), *run_id),
        Actor::None => return,
    };
    let folder_id = folder.id;
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            "folder",
            &folder_id.to_string(),
            agent_id,
            run_id,
            &details,
        )
        .await
    {
        tracing::warn!(%err, action, folder_id = %folder_id, company_id = %company_id,
            "folder activity log failed");
    }
}

// -- validation --------------------------------------------------------------
//
// Upstream zod shapes (validators/folder.ts): unknown keys are
// stripped (ignored here), strings are trimmed before length
// checks, and every failure answers 400 with the pinned message.

const SLUG_MESSAGE: &str =
    "Folder slug must contain only lowercase letters, numbers, and single hyphens";

/// `^[a-z0-9]+(?:-[a-z0-9]+)*$` without a regex dependency.
fn valid_folder_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.split('-').all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
}

fn trimmed_text(
    value: Option<&Value>,
    max_chars: usize,
    message: &str,
) -> Result<Option<String>, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > max_chars {
                return Err(ApiError::bad_request(message.to_owned()));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(ApiError::bad_request(message.to_owned())),
    }
}

fn optional_slug(value: Option<&Value>) -> Result<Option<String>, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > 120 || !valid_folder_slug(trimmed) {
                return Err(ApiError::bad_request(SLUG_MESSAGE));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(ApiError::bad_request(SLUG_MESSAGE)),
    }
}

fn optional_position(value: Option<&Value>) -> Result<Option<i64>, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(position) if position >= 0 => Ok(Some(position)),
            _ => Err(ApiError::bad_request(
                "position must be a non-negative integer",
            )),
        },
        Some(_) => Err(ApiError::bad_request(
            "position must be a non-negative integer",
        )),
    }
}

struct CreateFolderInput {
    kind: String,
    parent_id: Option<Uuid>,
    name: String,
    slug: Option<String>,
    color: Option<String>,
    position: Option<i64>,
}

fn parse_create_body(body: &Value) -> Result<CreateFolderInput, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(ApiError::bad_request("request body must be a JSON object"));
    };
    let kind = match object.get("kind") {
        Some(Value::String(text)) if text == "routine" || text == "skill" => text.clone(),
        _ => return Err(ApiError::bad_request("kind must be routine or skill")),
    };
    let parent_id = match object.get("parentId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(
            Uuid::parse_str(text).map_err(|_| ApiError::bad_request("parentId must be a UUID"))?,
        ),
        Some(_) => return Err(ApiError::bad_request("parentId must be a UUID")),
    };
    let name = trimmed_text(object.get("name"), 120, "name must be 1 to 120 characters")?
        .ok_or_else(|| ApiError::bad_request("name must be 1 to 120 characters"))?;
    Ok(CreateFolderInput {
        kind,
        parent_id,
        name,
        slug: optional_slug(object.get("slug"))?,
        color: trimmed_text(object.get("color"), 80, "color must be 1 to 80 characters")?,
        position: optional_position(object.get("position"))?,
    })
}

struct UpdateFolderInput {
    name: Option<String>,
    slug: Option<String>,
    /// Outer `None` = field absent; `Some(None)` clears the color.
    color: Option<Option<String>>,
    position: Option<i64>,
}

fn parse_update_body(body: &Value) -> Result<UpdateFolderInput, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(ApiError::bad_request("request body must be a JSON object"));
    };
    // `name`/`slug`/`position` are non-null when present (upstream
    // update schema has no nullable for them); `color` may be null.
    let name = match object.get("name") {
        None => None,
        Some(_) => Some(
            trimmed_text(object.get("name"), 120, "name must be 1 to 120 characters")?
                .ok_or_else(|| ApiError::bad_request("name must be 1 to 120 characters"))?,
        ),
    };
    let slug = match object.get("slug") {
        None => None,
        Some(_) => Some(optional_slug(object.get("slug"))?.ok_or_else(|| {
            ApiError::bad_request(
                "Folder slug must contain only lowercase letters, numbers, and single hyphens",
            )
        })?),
    };
    let color = match object.get("color") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(_) => Some(trimmed_text(
            object.get("color"),
            80,
            "color must be 1 to 80 characters",
        )?),
    };
    let position = match object.get("position") {
        None => None,
        Some(_) => Some(
            optional_position(object.get("position"))?
                .ok_or_else(|| ApiError::bad_request("position must be a non-negative integer"))?,
        ),
    };
    if name.is_none() && slug.is_none() && color.is_none() && position.is_none() {
        return Err(ApiError::bad_request(
            "At least one folder field is required",
        ));
    }
    Ok(UpdateFolderInput {
        name,
        slug,
        color,
        position,
    })
}

/// ensure-my body: empty defaults to `{}`, non-empty must be a
/// JSON object carrying at most a valid `slug`.
fn parse_ensure_my_body(body: &Bytes) -> Result<Option<String>, ApiError> {
    if body.is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| ApiError::bad_request("request body must be a JSON object"))?;
    let Some(object) = value.as_object() else {
        return Err(ApiError::bad_request("request body must be a JSON object"));
    };
    optional_slug(object.get("slug"))
}

// -- handlers ----------------------------------------------------------------

#[derive(Deserialize)]
struct FolderListQuery {
    kind: Option<String>,
}

async fn list_folders(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<FolderListQuery>,
) -> HandlerResult {
    let company_id = read_gate(&state, &actor, &cid).await?;
    let kind = match query.kind.as_deref() {
        Some(kind @ ("routine" | "skill")) => kind,
        _ => {
            return Err(ApiError::bad_request(
                "Folder kind query parameter is required",
            ));
        }
    };
    let mut listed = state
        .store
        .list_folders(company_id, kind)
        .await
        .map_err(ApiError::from)?;
    let hidden = hidden_project_folders(&state.store, &actor, company_id).await?;
    listed
        .folders
        .retain(|item| !hidden.contains(&item.folder.id));
    json_response(
        StatusCode::OK,
        json!({
            "kind": listed.kind,
            "folders": listed.folders.iter().map(folder_list_item_json).collect::<Vec<_>>(),
            "allCount": listed.all_count,
            "unfiledCount": listed.unfiled_count,
        }),
    )
}

async fn create_folder(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = write_gate(&state, &actor, &cid).await?;
    let input = parse_create_body(&body)?;
    require_shown_folder(
        &state,
        &actor,
        company_id,
        input.parent_id,
        "Parent folder not found",
    )
    .await?;
    let folder = state
        .store
        .create_folder(
            company_id,
            &input.kind,
            input.parent_id,
            &input.name,
            input.slug.as_deref(),
            input.color.as_deref(),
            input.position,
        )
        .await
        .map_err(folder_api_error)?;
    log_folder_activity(
        &state,
        &actor,
        company_id,
        "folder.created",
        &folder,
        json!({
            "kind": folder.kind,
            "name": folder.name,
            "path": folder.path,
            "parentId": folder.parent_id.map(|id| id.to_string()),
            "position": folder.position,
        }),
    )
    .await;
    json_response(StatusCode::CREATED, folder_json(&folder))
}

async fn ensure_my_folder(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Bytes,
) -> HandlerResult {
    let company_id = write_gate(&state, &actor, &cid).await?;
    if matches!(actor, Actor::Agent { .. }) {
        return Err(ApiError::forbidden(
            "A signed-in board user is required to create a personal skill folder",
        ));
    }
    let requested_slug = parse_ensure_my_body(&body)?;
    let Actor::Board { user_id, .. } = &actor else {
        return Err(ApiError::unauthorized("authentication required"));
    };
    let user_id_text = board_user_id(&actor);
    let user_name: Option<String> = if user_id.is_nil() {
        Some("Local Board".to_owned())
    } else {
        state
            .store
            .get_user(*user_id)
            .await
            .ok()
            .map(|user| user.name)
    };
    let folder = state
        .store
        .ensure_my_skill_folder(
            company_id,
            &user_id_text,
            user_name.as_deref(),
            requested_slug.as_deref(),
        )
        .await
        .map_err(folder_api_error)?;
    log_folder_activity(
        &state,
        &actor,
        company_id,
        "folder.personal_ensured",
        &folder,
        json!({
            "path": folder.path,
            "systemKey": folder.system_key,
        }),
    )
    .await;
    json_response(StatusCode::OK, folder_json(&folder))
}

async fn patch_folder(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, folder_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = write_gate(&state, &actor, &cid).await?;
    let folder_id = folder_path_uuid(&folder_id)?;
    let input = parse_update_body(&body)?;
    require_shown_folder(
        &state,
        &actor,
        company_id,
        Some(folder_id),
        "Folder not found",
    )
    .await?;
    let folder = state
        .store
        .update_folder(
            company_id,
            folder_id,
            input.name.as_deref(),
            input.slug.as_deref(),
            input.color.as_ref().map(|color| color.as_deref()),
            input.position,
        )
        .await
        .map_err(folder_api_error)?;
    let Some(folder) = folder else {
        return Err(ApiError::not_found("Folder not found"));
    };
    log_folder_activity(
        &state,
        &actor,
        company_id,
        "folder.updated",
        &folder,
        json!({
            "kind": folder.kind,
            "name": folder.name,
            "path": folder.path,
            "position": folder.position,
        }),
    )
    .await;
    json_response(StatusCode::OK, folder_json(&folder))
}

async fn delete_folder(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, folder_id)): Path<(String, String)>,
) -> HandlerResult {
    let company_id = write_gate(&state, &actor, &cid).await?;
    let folder_id = folder_path_uuid(&folder_id)?;
    require_shown_folder(
        &state,
        &actor,
        company_id,
        Some(folder_id),
        "Folder not found",
    )
    .await?;
    let folder = state
        .store
        .delete_folder(company_id, folder_id)
        .await
        .map_err(folder_api_error)?;
    let Some(folder) = folder else {
        return Err(ApiError::not_found("Folder not found"));
    };
    log_folder_activity(
        &state,
        &actor,
        company_id,
        "folder.deleted",
        &folder,
        json!({
            "kind": folder.kind,
            "name": folder.name,
        }),
    )
    .await;
    json_response(StatusCode::OK, json!({ "deleted": folder_json(&folder) }))
}

// -- moves (P07b) --------------------------------------------------------------

/// Move gate (plan order): cid 404 "company not found" ->
/// `require_company` -> company exists 404.
async fn move_gate(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company_id = Uuid::parse_str(cid).map_err(|_| ApiError::not_found("company not found"))?;
    actor.require_company(company_id)?;
    state.store.get_company(company_id).await?;
    Ok(company_id)
}

fn folder_move_api_error(err: FolderMoveError) -> ApiError {
    match err {
        FolderMoveError::NotFound(message) => ApiError::not_found(message),
        FolderMoveError::Forbidden(message) => ApiError::forbidden(message),
        FolderMoveError::Conflict(message) => ApiError::conflict(message),
        FolderMoveError::Unprocessable(message) => ApiError::validation(message),
        FolderMoveError::Store(store_err) => ApiError::from(store_err),
    }
}

fn folder_view_json(folder: &FolderViewRow) -> Value {
    json!({
        "id": folder.id.to_string(),
        "companyId": folder.company_id.to_string(),
        "kind": folder.kind,
        "parentId": folder.parent_id.map(|id| id.to_string()),
        "name": folder.name,
        "slug": folder.slug,
        "systemKey": folder.system_key,
        "path": folder.path,
        "depth": folder.depth,
        "color": folder.color,
        "position": folder.position,
        "createdAt": folder.created_at,
        "updatedAt": folder.updated_at,
    })
}

/// Best-effort move activity after commit (warn-only, as the
/// P07a folder activity).
async fn log_move_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    details: &Value,
) {
    let (actor_type, actor_id, agent_id, run_id) = match actor {
        Actor::Board { .. } => ("user", board_user_id(actor), None, None),
        Actor::Agent {
            agent_id, run_id, ..
        } => ("agent", agent_id.to_string(), Some(*agent_id), *run_id),
        Actor::None => return,
    };
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            entity_type,
            entity_id,
            agent_id,
            run_id,
            details,
        )
        .await
    {
        tracing::warn!(%err, action, entity_type, entity_id, company_id = %company_id,
            "folder move activity log failed");
    }
}

struct MoveItemInput {
    kind: String,
    item_id: Uuid,
    folder_id: Option<Uuid>,
}

fn parse_move_item_body(body: &Value) -> Result<MoveItemInput, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(ApiError::bad_request("request body must be a JSON object"));
    };
    let kind = match object.get("kind") {
        Some(Value::String(text)) if text == "routine" || text == "skill" => text.clone(),
        _ => return Err(ApiError::bad_request("kind must be routine or skill")),
    };
    let item_id = match object.get("itemId") {
        Some(Value::String(text)) => {
            Uuid::parse_str(text).map_err(|_| ApiError::bad_request("itemId must be a UUID"))?
        }
        _ => return Err(ApiError::bad_request("itemId must be a UUID")),
    };
    let folder_id = match object.get("folderId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(
            Uuid::parse_str(text).map_err(|_| ApiError::bad_request("folderId must be a UUID"))?,
        ),
        Some(_) => return Err(ApiError::bad_request("folderId must be a UUID")),
    };
    Ok(MoveItemInput {
        kind,
        item_id,
        folder_id,
    })
}

struct MoveFolderInput {
    /// Outer `None` keeps the current parent; `Some(None)` roots.
    parent_id: Option<Option<Uuid>>,
    position: i64,
}

fn parse_move_folder_body(body: &Value) -> Result<MoveFolderInput, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(ApiError::bad_request("request body must be a JSON object"));
    };
    let parent_id = match object.get("parentId") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => {
            Some(Some(Uuid::parse_str(text).map_err(|_| {
                ApiError::bad_request("parentId must be a UUID or null")
            })?))
        }
        Some(_) => return Err(ApiError::bad_request("parentId must be a UUID or null")),
    };
    let position = match object.get("position") {
        Some(Value::Number(number)) => match number.as_i64() {
            Some(position) if (0..=i64::from(i32::MAX)).contains(&position) => position,
            _ => {
                return Err(ApiError::bad_request(
                    "position must be a non-negative integer",
                ));
            }
        },
        _ => {
            return Err(ApiError::bad_request(
                "position must be a non-negative integer",
            ));
        }
    };
    Ok(MoveFolderInput {
        parent_id,
        position,
    })
}

async fn move_item(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = move_gate(&state, &actor, &cid).await?;
    let input = parse_move_item_body(&body)?;
    // Skill visibility guard (P07b plan): an unreadable skill is
    // a 404 before the store checks the target folder; a missing
    // skill row proceeds so the store's folder-first order holds.
    if input.kind == "skill" {
        match state
            .store
            .get_company_skill(company_id, input.item_id)
            .await
        {
            Ok(skill) => {
                crate::services::skill_access::assert_skill_visible(
                    &state.store,
                    Some(&actor),
                    company_id,
                    &skill,
                )
                .await?;
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {}
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    require_shown_folder(
        &state,
        &actor,
        company_id,
        input.folder_id,
        "Folder not found",
    )
    .await?;
    let moved = state
        .store
        .move_folder_item(company_id, &input.kind, input.item_id, input.folder_id)
        .await
        .map_err(folder_move_api_error)?;
    let entity_type = if moved.kind == "routine" {
        "routine"
    } else {
        "company_skill"
    };
    log_move_activity(
        &state,
        &actor,
        company_id,
        "folder.item_moved",
        entity_type,
        &moved.item_id.to_string(),
        &json!({
            "kind": moved.kind,
            "folderId": moved.folder_id.map(|id| id.to_string()),
        }),
    )
    .await;
    json_response(
        StatusCode::OK,
        json!({
            "kind": moved.kind,
            "itemId": moved.item_id.to_string(),
            "folderId": moved.folder_id.map(|id| id.to_string()),
        }),
    )
}

async fn move_folder(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, folder_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = move_gate(&state, &actor, &cid).await?;
    let input = parse_move_folder_body(&body)?;
    let folder_id = folder_path_uuid(&folder_id)?;
    for (id, missing) in [
        (Some(folder_id), "Folder not found"),
        (input.parent_id.flatten(), "Parent folder not found"),
    ] {
        require_shown_folder(&state, &actor, company_id, id, missing).await?;
    }
    let updated = state
        .store
        .move_folder(company_id, folder_id, input.parent_id, input.position)
        .await
        .map_err(folder_move_api_error)?;
    log_move_activity(
        &state,
        &actor,
        company_id,
        "folder.moved",
        "folder",
        &updated.id.to_string(),
        &json!({
            "kind": updated.kind,
            "parentId": updated.parent_id.map(|id| id.to_string()),
            "path": updated.path,
            "position": updated.position,
        }),
    )
    .await;
    json_response(StatusCode::OK, folder_view_json(&updated))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_catalog;
    use crate::routes_core;
    use crate::routes_mcp5;
    use crate::routes_routines;
    use crate::routes_skills;
    use paperclip_domain::IssuePriority;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-folders-route-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes_routines::routes())
            .merge(routes_skills::routes())
            .merge(routes_mcp5::routes())
            .merge(routes_catalog::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    /// Local-trusted board: loopback ConnectInfo, no credential.
    fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    /// No ConnectInfo, no credential: the actor resolves to None.
    /// A body is still sent where the route expects JSON so the
    /// extractor passes and the handler's own gate answers.
    fn anonymous_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn create_company(router: &Router, prefix: &str) -> String {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        company["id"].as_str().expect("company id").to_owned()
    }

    async fn make_agent(router: &Router, cid: &str, name: &str) -> Uuid {
        let (status, agent) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": name })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("agent uuid")
    }

    async fn agent_key(router: &Router, agent_id: Uuid) -> String {
        let (status, key_body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/agents/{agent_id}/keys"),
                Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{key_body}");
        key_body["key"].as_str().expect("plaintext key").to_owned()
    }

    fn folders_uri(cid: &str) -> String {
        format!("/api/companies/{cid}/folders")
    }

    async fn http_list(router: &Router, cid: &str, kind: &str) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}?kind={kind}", folders_uri(cid)),
                None,
            ),
        )
        .await
    }

    async fn create_folder_http(router: &Router, cid: &str, body: Value) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(Method::POST, &folders_uri(cid), Some(body)),
        )
        .await
    }

    async fn seed_routine(state: &AppState, company_id: Uuid, title: &str) -> String {
        let routine = state
            .store
            .create_routine(company_id, title, None, None, None, IssuePriority::Medium)
            .await
            .expect("routine");
        routine["id"].as_str().expect("routine id").to_owned()
    }

    async fn seed_skill(state: &AppState, company_id: Uuid, name: &str) -> String {
        let key = format!("skill-{}", Uuid::new_v4().simple());
        let id = state
            .store
            .insert_company_skill(company_id, &key, name, "# Skill")
            .await
            .expect("skill");
        id.to_string()
    }

    /// Direct folder row (system folders the routes refuse to
    /// create: bundled seeds, squatted slugs).
    async fn seed_folder_row(
        state: &AppState,
        company_id: Uuid,
        kind: &str,
        parent_id: Option<Uuid>,
        name: &str,
        slug: &str,
        system_key: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO folders \
                 (id, company_id, kind, parent_id, name, slug, system_key, color, position, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL, 0, \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(kind)
        .bind(parent_id.map(|u| u.to_string()))
        .bind(name)
        .bind(slug)
        .bind(system_key)
        .execute(state.store.pool())
        .await
        .expect("seed folder");
        id
    }

    fn session_board(
        user_id: Uuid,
        memberships: Vec<Uuid>,
        read_only_companies: Vec<Uuid>,
    ) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies,
            read_only: false,
            restricted_key: false,
        }
    }

    async fn finish(result: HandlerResult) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(IntoResponse::into_response);
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call_list(
        state: &AppState,
        actor: Actor,
        cid: &str,
        kind: &str,
    ) -> (StatusCode, Value) {
        finish(
            list_folders(
                State(state.clone()),
                actor,
                Path(cid.to_owned()),
                Query(FolderListQuery {
                    kind: Some(kind.to_owned()),
                }),
            )
            .await,
        )
        .await
    }

    async fn call_create(
        state: &AppState,
        actor: Actor,
        cid: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        finish(
            create_folder(
                State(state.clone()),
                actor,
                Path(cid.to_owned()),
                Json(body),
            )
            .await,
        )
        .await
    }

    async fn call_ensure_my(
        state: &AppState,
        actor: Actor,
        cid: &str,
        body: Bytes,
    ) -> (StatusCode, Value) {
        finish(ensure_my_folder(State(state.clone()), actor, Path(cid.to_owned()), body).await)
            .await
    }

    async fn call_patch(
        state: &AppState,
        actor: Actor,
        cid: &str,
        folder_id: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        finish(
            patch_folder(
                State(state.clone()),
                actor,
                Path((cid.to_owned(), folder_id.to_owned())),
                Json(body),
            )
            .await,
        )
        .await
    }

    async fn call_delete(
        state: &AppState,
        actor: Actor,
        cid: &str,
        folder_id: &str,
    ) -> (StatusCode, Value) {
        finish(
            delete_folder(
                State(state.clone()),
                actor,
                Path((cid.to_owned(), folder_id.to_owned())),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn list_folders_starts_empty_with_item_counts() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "EMP").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        seed_routine(&state, company_id, "R1").await;
        seed_routine(&state, company_id, "R2").await;
        seed_skill(&state, company_id, "S1").await;

        let (status, body) = http_list(&router, &cid, "routine").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({"kind": "routine", "folders": [], "allCount": 2, "unfiledCount": 2})
        );

        let (status, body) = http_list(&router, &cid, "skill").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allCount"], 1);
        assert_eq!(body["unfiledCount"], 1);
        assert_eq!(body["folders"], json!([]));
    }

    #[tokio::test]
    async fn create_update_and_list_folders_with_paths_and_counts() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "CRT").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");

        let (status, root) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Ops", "slug": "ops", "color": "red", "position": 5}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{root}");
        let root_id = root["id"].as_str().expect("root id").to_owned();
        assert_eq!(root["kind"], "routine");
        assert_eq!(root["parentId"], Value::Null);
        assert_eq!(root["systemKey"], Value::Null);
        assert_eq!(root["path"], "ops");
        assert_eq!(root["depth"], 1);
        assert_eq!(root["color"], "red");
        assert_eq!(root["position"], 5);
        let mut keys: Vec<&str> = root
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "color",
                "companyId",
                "createdAt",
                "depth",
                "id",
                "kind",
                "name",
                "parentId",
                "path",
                "position",
                "slug",
                "systemKey",
                "updatedAt"
            ]
        );

        let (status, child) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Nightly", "parentId": root_id}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{child}");
        let child_id = child["id"].as_str().expect("child id").to_owned();
        assert_eq!(child["slug"], "nightly");
        assert_eq!(child["path"], "ops/nightly");
        assert_eq!(child["depth"], 2);
        assert_eq!(child["position"], 0);

        // Attach a routine to the child over HTTP.
        let routine_id = seed_routine(&state, company_id, "Nightly Job").await;
        let (status, patched) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("/api/routines/{routine_id}"),
                Some(json!({"folderId": child_id})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["folderId"], child_id);

        // Sorting: position ASC, then name, then id. Same-position
        // roots read name-ordered; the position-0 child joins them.
        let (status, _) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Alpha", "position": 5}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Zulu", "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        // Rename derives the slug and the child path follows.
        let (status, renamed) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("{}/{root_id}", folders_uri(&cid)),
                Some(json!({"name": "Operations"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(renamed["slug"], "operations");
        assert_eq!(renamed["path"], "operations");

        // Color set, then cleared with explicit null.
        let (status, colored) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("{}/{child_id}", folders_uri(&cid)),
                Some(json!({"color": "blue"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{colored}");
        assert_eq!(colored["color"], "blue");
        let (status, cleared) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("{}/{child_id}", folders_uri(&cid)),
                Some(json!({"color": Value::Null})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cleared}");
        assert_eq!(cleared["color"], Value::Null);

        let (status, listed) = http_list(&router, &cid, "routine").await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let folders = listed["folders"].as_array().expect("folders");
        let names: Vec<&str> = folders
            .iter()
            .map(|folder| folder["name"].as_str().expect("name"))
            .collect();
        assert_eq!(names, vec!["Nightly", "Zulu", "Alpha", "Operations"]);
        let child_item = folders
            .iter()
            .find(|folder| folder["id"] == child_id)
            .expect("child in list");
        assert_eq!(child_item["path"], "operations/nightly");
        assert_eq!(child_item["itemCount"], 1);
        assert!(
            child_item
                .as_object()
                .expect("object")
                .contains_key("itemCount")
        );
        let root_item = folders
            .iter()
            .find(|folder| folder["id"] == root_id)
            .expect("root in list");
        assert_eq!(root_item["itemCount"], 0);
        assert_eq!(listed["allCount"], 1);
        assert_eq!(listed["unfiledCount"], 0);
    }

    #[tokio::test]
    async fn bad_folder_inputs_are_refused() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "BAD").await;
        let base = folders_uri(&cid);

        // Query kind: missing or invalid both answer the pinned 400.
        for uri in [
            base.clone(),
            format!("{base}?kind=bogus"),
            format!("{base}?kind="),
        ] {
            let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} {body}");
            assert_eq!(body["error"], "Folder kind query parameter is required");
        }

        // kind.
        for payload in [
            json!({ "name": "X" }),
            json!({ "kind": "bogus", "name": "X" }),
            json!({ "kind": 7, "name": "X" }),
        ] {
            let (status, body) = create_folder_http(&router, &cid, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "kind must be routine or skill");
        }

        // name (trimmed 1..=120).
        for payload in [
            json!({ "kind": "routine" }),
            json!({ "kind": "routine", "name": "" }),
            json!({ "kind": "routine", "name": "   " }),
            json!({ "kind": "routine", "name": 5 }),
            json!({ "kind": "routine", "name": Value::Null }),
            json!({ "kind": "routine", "name": "a".repeat(121) }),
        ] {
            let (status, body) = create_folder_http(&router, &cid, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "name must be 1 to 120 characters");
        }

        // slug.
        for slug in ["Bad Slug!", "-lead", "trail-", "a--b", "UPPER", ""] {
            let (status, body) = create_folder_http(
                &router,
                &cid,
                json!({"kind": "routine", "name": "X", "slug": slug}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{slug} {body}");
            assert_eq!(
                body["error"],
                "Folder slug must contain only lowercase letters, numbers, and single hyphens"
            );
        }

        // color (trimmed 1..=80).
        for payload in [
            json!({"kind": "routine", "name": "X", "color": ""}),
            json!({"kind": "routine", "name": "X", "color": "  "}),
            json!({"kind": "routine", "name": "X", "color": "a".repeat(81)}),
        ] {
            let (status, body) = create_folder_http(&router, &cid, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "color must be 1 to 80 characters");
        }

        // position (non-negative integer).
        for payload in [
            json!({"kind": "routine", "name": "X", "position": -1}),
            json!({"kind": "routine", "name": "X", "position": 1.5}),
            json!({"kind": "routine", "name": "X", "position": "3"}),
        ] {
            let (status, body) = create_folder_http(&router, &cid, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "position must be a non-negative integer");
        }

        // parentId shape, then existence.
        let (status, body) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "X", "parentId": "not-a-uuid"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "parentId must be a UUID");
        let (status, body) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "X", "parentId": Uuid::new_v4()}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Parent folder not found");

        // Depth: four levels pass, the fifth answers 422.
        let mut parent: Option<String> = None;
        for depth in 1..=4 {
            let mut payload = json!({"kind": "routine", "name": format!("D{depth}")});
            if let Some(parent_id) = &parent {
                payload["parentId"] = json!(parent_id);
            }
            let (status, created) = create_folder_http(&router, &cid, payload).await;
            assert_eq!(status, StatusCode::CREATED, "depth {depth}: {created}");
            assert_eq!(created["depth"], depth);
            parent = Some(created["id"].as_str().expect("id").to_owned());
        }
        let (status, body) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "D5", "parentId": parent.expect("parent")}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "Folder depth cannot exceed 4");

        // Duplicate sibling slug answers 409.
        let (status, _) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Ops", "slug": "ops"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Ops Again", "slug": "ops"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Folder slug already exists under this parent"
        );

        // PATCH shape checks.
        let (status, dup) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Patchme", "slug": "patchme"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{dup}");
        let patch_id = dup["id"].as_str().expect("id").to_owned();
        let uri = format!("{base}/{patch_id}");
        for (payload, message) in [
            (json!({}), "At least one folder field is required"),
            (json!({"bogus": 1}), "At least one folder field is required"),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::PATCH, &uri, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], message);
        }
        for payload in [
            json!({"name": Value::Null}),
            json!({"slug": Value::Null}),
            json!({"position": Value::Null}),
            json!({"position": -2}),
            json!({"slug": "Bad Slug"}),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::PATCH, &uri, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }

        // Absent and malformed folder ids answer 404 Folder not found.
        let missing = Uuid::new_v4().to_string();
        for id in [missing.as_str(), "not-a-uuid"] {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::PATCH,
                    &format!("{base}/{id}"),
                    Some(json!({"name": "X"})),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id} {body}");
            assert_eq!(body["error"], "Folder not found");
            let (status, body) = send(
                router.clone(),
                board_request(Method::DELETE, &format!("{base}/{id}"), None),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id} {body}");
            assert_eq!(body["error"], "Folder not found");
        }
    }

    #[tokio::test]
    async fn reserved_and_bundled_folders_are_protected() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "RES").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");

        // Reserved skill roots cannot be created (slug or derived).
        for payload in [
            json!({"kind": "skill", "name": "Bundled", "slug": "bundled"}),
            json!({"kind": "skill", "name": "Mine", "slug": "my"}),
            json!({"kind": "skill", "name": "Proj", "slug": "projects"}),
            json!({"kind": "skill", "name": "My"}),
        ] {
            let (status, body) = create_folder_http(&router, &cid, payload).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "Reserved skill folders are system-managed");
        }

        // A routine root named "my" is allowed.
        let (status, routine_my) =
            create_folder_http(&router, &cid, json!({"kind": "routine", "name": "my"})).await;
        assert_eq!(status, StatusCode::CREATED, "{routine_my}");
        assert_eq!(routine_my["slug"], "my");

        // Seeded bundled tree: child creation, patch, delete, and
        // skill attachment all refuse.
        let bundled_id = seed_folder_row(
            &state,
            company_id,
            "skill",
            None,
            "Bundled",
            "bundled",
            Some("bundled"),
        )
        .await;
        let bundled_child_id = seed_folder_row(
            &state,
            company_id,
            "skill",
            Some(bundled_id),
            "Cats",
            "cats",
            None,
        )
        .await;
        let (status, body) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "X", "parentId": bundled_id}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Bundled folders are read-only");
        let (status, body) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "X", "parentId": bundled_child_id}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Bundled folders are read-only");
        for method in [Method::PATCH, Method::DELETE] {
            let (status, body) = send(
                router.clone(),
                board_request(
                    method.clone(),
                    &format!("{}/{bundled_id}", folders_uri(&cid)),
                    Some(json!({"name": "Renamed"})),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {body}");
            assert_eq!(body["error"], "System-managed folders cannot be changed");
        }
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/skills"),
                Some(json!({"name": "Bundled Skill", "folderId": bundled_child_id})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Bundled folders are read-only");

        // The personal tree (local board ensure-my): no user
        // children under `my`, and no edits anywhere in it.
        let (status, mine) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/ensure-my", folders_uri(&cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mine}");
        let my_child_id = mine["id"].as_str().expect("child id").to_owned();
        let my_root_id = mine["parentId"].as_str().expect("root id").to_owned();
        let (status, body) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "X", "parentId": my_root_id}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Reserved skill folders are system-managed");
        for target in [&my_root_id, &my_child_id] {
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::PATCH,
                    &format!("{}/{target}", folders_uri(&cid)),
                    Some(json!({"name": "Renamed"})),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{target} {body}");
            assert_eq!(body["error"], "System-managed folders cannot be changed");
            let (status, body) = send(
                router.clone(),
                board_request(
                    Method::DELETE,
                    &format!("{}/{target}", folders_uri(&cid)),
                    None,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{target} {body}");
            assert_eq!(body["error"], "System-managed folders cannot be changed");
        }

        // Renaming a plain skill root onto a reserved slug refuses.
        let (status, misc) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Misc", "slug": "misc"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{misc}");
        let misc_id = misc["id"].as_str().expect("id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("{}/{misc_id}", folders_uri(&cid)),
                Some(json!({"slug": "projects"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Reserved skill folders are system-managed");
    }

    #[tokio::test]
    async fn ensure_my_is_idempotent_and_handles_squatted_roots() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "ENS").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let ensure_uri = format!("{}/ensure-my", folders_uri(&cid));

        // Local board: first call creates, repeats return the same
        // folder (a later slug request does not rename it).
        let (status, first) = send(
            router.clone(),
            board_request(Method::POST, &ensure_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["systemKey"], "my:local-board");
        assert_eq!(first["name"], "Local Board");
        assert_eq!(first["path"], "my/local-board");
        assert_eq!(first["depth"], 2);
        let first_id = first["id"].as_str().expect("id").to_owned();

        let (status, again) = send(
            router.clone(),
            board_request(
                Method::POST,
                &ensure_uri,
                Some(json!({"slug": "renamed-anyway"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], first_id);
        assert_eq!(again["path"], "my/local-board");

        // A second signed-in user gets their own personal folder;
        // with no user row the name falls back to "My Skills" and
        // the slug derives from the user id.
        let second_user = Uuid::new_v4();
        let member = session_board(second_user, vec![company_id], vec![]);
        let (status, second) = call_ensure_my(&state, member, &cid, Bytes::new()).await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_ne!(second["id"], first_id);
        assert_eq!(second["systemKey"], format!("my:{second_user}"));
        assert_eq!(second["name"], "My Skills");
        assert_eq!(second["path"], format!("my/{second_user}"));
        assert_eq!(second["depth"], 2);

        // First-call requested slug wins on a fresh company.
        let cid2 = create_company(&router, "EN2").await;
        let (status, mine) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/ensure-my", folders_uri(&cid2)),
                Some(json!({"slug": "mine"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mine}");
        assert_eq!(mine["slug"], "mine");
        assert_eq!(mine["path"], "my/mine");

        // A squatted root slug is evicted to `my-<8hex>` and the
        // real system root takes over.
        let cid3 = create_company(&router, "EN3").await;
        let company3 = Uuid::parse_str(&cid3).expect("cid3");
        let squatter_id =
            seed_folder_row(&state, company3, "skill", None, "Squatter", "my", None).await;
        let (status, ensured) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/ensure-my", folders_uri(&cid3)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ensured}");
        assert_eq!(ensured["path"], "my/local-board");
        let (status, listed) = http_list(&router, &cid3, "skill").await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let folders = listed["folders"].as_array().expect("folders");
        let squatter = folders
            .iter()
            .find(|folder| folder["id"] == squatter_id.to_string())
            .expect("squatter still listed");
        let squatter_slug = squatter["slug"].as_str().expect("slug");
        assert!(squatter_slug.starts_with("my-"), "{squatter_slug}");
        assert_eq!(squatter_slug.len(), 11, "{squatter_slug}");
        assert!(
            squatter_slug[3..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{squatter_slug}"
        );
        let root = folders
            .iter()
            .find(|folder| folder["systemKey"] == "my")
            .expect("system root");
        assert_eq!(root["slug"], "my");
        assert_eq!(root["parentId"], Value::Null);
    }

    #[tokio::test]
    async fn delete_folder_unfiles_items_and_blocks_non_empty_parent() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "DEL").await;

        let (status, root) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Skills", "slug": "skills"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{root}");
        let root_id = root["id"].as_str().expect("root id").to_owned();
        let (status, child) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Cats", "parentId": root_id}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{child}");
        let child_id = child["id"].as_str().expect("child id").to_owned();

        // One skill filed under the child, one routine under a leaf.
        let (status, skill) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/skills"),
                Some(json!({"name": "Filed Skill", "folderId": child_id})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{skill}");
        let skill_id = skill["id"].as_str().expect("skill id").to_owned();
        let (status, leaf) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Leaf", "slug": "leaf"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{leaf}");
        let leaf_id = leaf["id"].as_str().expect("leaf id").to_owned();
        let (status, routine) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/routines"),
                Some(json!({"title": "Filed Routine", "folderId": leaf_id})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{routine}");
        let routine_id = routine["id"].as_str().expect("routine id").to_owned();

        // Non-empty parent refuses.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("{}/{root_id}", folders_uri(&cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "Move or delete nested folders first");

        // Leaves delete and unfile their items (items survive).
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("{}/{child_id}", folders_uri(&cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["deleted"]["id"], child_id);
        assert_eq!(body["deleted"]["slug"], "cats");

        let (status, skills) = send(
            router.clone(),
            board_request(Method::GET, &format!("/api/companies/{cid}/skills"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{skills}");
        let filed = skills
            .as_array()
            .expect("skill list")
            .iter()
            .find(|skill| skill["id"] == skill_id)
            .expect("skill still listed");
        assert_eq!(filed["folderId"], Value::Null);
        assert_eq!(filed["folderPath"], Value::Null);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("{}/{leaf_id}", folders_uri(&cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, routine_after) = send(
            router.clone(),
            board_request(Method::GET, &format!("/api/routines/{routine_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{routine_after}");
        assert_eq!(routine_after["folderId"], Value::Null);

        // Second delete answers 404.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &format!("{}/{child_id}", folders_uri(&cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Folder not found");
    }

    #[tokio::test]
    async fn routines_and_skills_accept_and_return_folder_id() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "ATT").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let routines_uri = format!("/api/companies/{cid}/routines");
        let skills_uri = format!("/api/companies/{cid}/skills");

        let (status, rroot) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Rroot", "slug": "rroot"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{rroot}");
        let routine_folder = rroot["id"].as_str().expect("routine folder").to_owned();
        let (status, sroot) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Skills", "slug": "skills"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{sroot}");
        let skill_root = sroot["id"].as_str().expect("skill root").to_owned();
        let (status, schild) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Cats", "parentId": skill_root}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{schild}");
        let skill_folder = schild["id"].as_str().expect("skill folder").to_owned();

        // Routines: create/get/patch carry folderId; null clears.
        let (status, routine) = send(
            router.clone(),
            board_request(
                Method::POST,
                &routines_uri,
                Some(json!({"title": "Job", "folderId": routine_folder})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{routine}");
        assert_eq!(routine["folderId"], routine_folder);
        let routine_id = routine["id"].as_str().expect("routine id").to_owned();
        let (status, fetched) = send(
            router.clone(),
            board_request(Method::GET, &format!("/api/routines/{routine_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{fetched}");
        assert_eq!(fetched["folderId"], routine_folder);
        let (status, listed) = send(
            router.clone(),
            board_request(Method::GET, &routines_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(
            listed.as_array().expect("list")[0]["folderId"],
            routine_folder
        );

        let (status, cleared) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("/api/routines/{routine_id}"),
                Some(json!({"folderId": Value::Null})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{cleared}");
        assert_eq!(cleared["folderId"], Value::Null);

        // Wrong-kind and missing folders refuse on create and patch.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &routines_uri,
                Some(json!({"title": "Job2", "folderId": skill_folder})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "Folder kind must match routine");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("/api/routines/{routine_id}"),
                Some(json!({"folderId": skill_folder})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "Folder kind must match routine");
        let missing = Uuid::new_v4().to_string();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &routines_uri,
                Some(json!({"title": "Job3", "folderId": missing})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Folder not found");
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &routines_uri,
                Some(json!({"title": "Job4", "folderId": "not-a-uuid"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Skills: create/list return folderId + enriched folderPath.
        let (status, skill) = send(
            router.clone(),
            board_request(
                Method::POST,
                &skills_uri,
                Some(json!({"name": "Filed", "folderId": skill_folder})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{skill}");
        assert_eq!(skill["folderId"], skill_folder);
        assert_eq!(skill["folderPath"], "skills/cats");
        let skill_id = skill["id"].as_str().expect("skill id").to_owned();
        let (status, listed) = send(
            router.clone(),
            board_request(Method::GET, &skills_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let found = listed
            .as_array()
            .expect("list")
            .iter()
            .find(|row| row["id"] == skill_id)
            .expect("skill in list");
        assert_eq!(found["folderId"], skill_folder);
        assert_eq!(found["folderPath"], "skills/cats");

        // Skill-side refusals: wrong kind and missing are 404,
        // malformed shapes are 422, bundled is 403.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &skills_uri,
                Some(json!({"name": "WrongKind", "folderId": routine_folder})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Skill folder not found");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &skills_uri,
                Some(json!({"name": "Missing", "folderId": missing})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Skill folder not found");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &skills_uri,
                Some(json!({"name": "BadShape", "folderId": 123})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "field folderId must be a UUID or null");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &skills_uri,
                Some(json!({"name": "BadUuid", "folderId": "not-a-uuid"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "field folderId must be a UUID");

        let bundled_id = seed_folder_row(
            &state,
            company_id,
            "skill",
            None,
            "Bundled",
            "bundled",
            Some("bundled"),
        )
        .await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &skills_uri,
                Some(json!({"name": "Bundled", "folderId": bundled_id})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Bundled folders are read-only");
    }

    #[tokio::test]
    async fn folder_rights_and_cross_company_isolation() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "RGT").await;
        let other_cid = create_company(&router, "OTR").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let other_company_id = Uuid::parse_str(&other_cid).expect("other cid");
        let base = folders_uri(&cid);

        let same_agent = make_agent(&router, &cid, "Insider").await;
        let same_key = agent_key(&router, same_agent).await;
        let other_agent = make_agent(&router, &other_cid, "Outsider").await;
        let other_key = agent_key(&router, other_agent).await;

        let viewer = session_board(Uuid::new_v4(), vec![company_id], vec![company_id]);
        let member = session_board(Uuid::new_v4(), vec![company_id], vec![]);
        let admin = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };

        // Fresh deletable folder per caller that may delete.
        async fn victim(router: &Router, cid: &str) -> String {
            let (status, created) = create_folder_http(
                router,
                cid,
                json!({"kind": "skill", "name": "Victim", "slug": format!("v-{}", Uuid::new_v4().simple())}),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{created}");
            created["id"].as_str().expect("id").to_owned()
        }

        // Nobody signed in: 401 everywhere.
        for (method, uri, body) in [
            (Method::GET, format!("{base}?kind=skill"), None),
            (
                Method::POST,
                base.clone(),
                Some(json!({"kind": "skill", "name": "X"})),
            ),
            (Method::POST, format!("{base}/ensure-my"), None),
            (
                Method::PATCH,
                format!("{base}/{}", Uuid::new_v4()),
                Some(json!({"name": "X"})),
            ),
            (Method::DELETE, format!("{base}/{}", Uuid::new_v4()), None),
        ] {
            let (status, _) = send(router.clone(), anonymous_request(method, &uri, body)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        }

        // Agent of this company: reads/writes allowed, ensure-my 403.
        let (status, _) = send(
            router.clone(),
            agent_request(Method::GET, &format!("{base}?kind=skill"), &same_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &base,
                &same_key,
                Some(json!({"kind": "skill", "name": "Agent Made"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) = send(
            router.clone(),
            agent_request(Method::POST, &format!("{base}/ensure-my"), &same_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "A signed-in board user is required to create a personal skill folder"
        );
        let agent_victim = victim(&router, &cid).await;
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::PATCH,
                &format!("{base}/{agent_victim}"),
                &same_key,
                Some(json!({"name": "Agent Renamed"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::DELETE,
                &format!("{base}/{agent_victim}"),
                &same_key,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Agent of another company: 404 everywhere.
        let other_victim = victim(&router, &cid).await;
        for (method, uri, body) in [
            (Method::GET, format!("{base}?kind=skill"), None),
            (
                Method::POST,
                base.clone(),
                Some(json!({"kind": "skill", "name": "X"})),
            ),
            (Method::POST, format!("{base}/ensure-my"), None),
            (
                Method::PATCH,
                format!("{base}/{other_victim}"),
                Some(json!({"name": "X"})),
            ),
            (Method::DELETE, format!("{base}/{other_victim}"), None),
        ] {
            let (status, _) = send(
                router.clone(),
                agent_request(method, &uri, &other_key, body),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
        }

        // Viewer: reads, writes answer the pinned 403.
        let (status, _) = call_list(&state, viewer.clone(), &cid, "skill").await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = call_create(
            &state,
            viewer.clone(),
            &cid,
            json!({"kind": "skill", "name": "X"}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
        let (status, body) = call_ensure_my(&state, viewer.clone(), &cid, Bytes::new()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
        let viewer_victim = victim(&router, &cid).await;
        let (status, _) = call_patch(
            &state,
            viewer.clone(),
            &cid,
            &viewer_victim,
            json!({"name": "X"}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = call_delete(&state, viewer, &cid, &viewer_victim).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Member and administrator: full access (direct calls).
        for (index, actor) in [member.clone(), admin.clone()].into_iter().enumerate() {
            let (status, _) = call_list(&state, actor.clone(), &cid, "skill").await;
            assert_eq!(status, StatusCode::OK);
            let (status, _) = call_create(
                &state,
                actor.clone(),
                &cid,
                json!({"kind": "skill", "name": format!("Direct Made {index}")}),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            let (status, _) = call_ensure_my(&state, actor.clone(), &cid, Bytes::new()).await;
            assert_eq!(status, StatusCode::OK);
            let direct_victim = victim(&router, &cid).await;
            let (status, _) = call_patch(
                &state,
                actor.clone(),
                &cid,
                &direct_victim,
                json!({"name": "Direct Renamed"}),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let (status, _) = call_delete(&state, actor, &cid, &direct_victim).await;
            assert_eq!(status, StatusCode::OK);
        }

        // Local board over HTTP: full access.
        let (status, _) = http_list(&router, &cid, "skill").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Local Made"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, _) = send(
            router.clone(),
            board_request(Method::POST, &format!("{base}/ensure-my"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let local_victim = victim(&router, &cid).await;
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("{base}/{local_victim}"),
                Some(json!({"name": "Local Renamed"})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            router.clone(),
            board_request(Method::DELETE, &format!("{base}/{local_victim}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Unknown and malformed companies answer 404.
        let (status, _) = http_list(&router, &Uuid::new_v4().to_string(), "skill").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                "/api/companies/not-a-uuid/folders?kind=skill",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let ghost_member = session_board(Uuid::new_v4(), vec![Uuid::new_v4()], vec![]);
        let ghost_cid = ghost_member_membership(&ghost_member);
        let (status, _) = call_list(&state, ghost_member, &ghost_cid, "skill").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Another company's folder id is invisible across the gate.
        let outsider = session_board(Uuid::new_v4(), vec![other_company_id], vec![]);
        let (status, body) = call_patch(
            &state,
            outsider.clone(),
            &other_cid,
            &other_victim,
            json!({"name": "X"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Folder not found");
        let (status, body) = call_delete(&state, outsider, &other_cid, &other_victim).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Folder not found");
    }

    fn ghost_member_membership(actor: &Actor) -> String {
        match actor {
            Actor::Board { memberships, .. } => memberships[0].to_string(),
            _ => Uuid::new_v4().to_string(),
        }
    }

    // -- P07b move helpers -----------------------------------------------------

    fn items_move_uri(cid: &str) -> String {
        format!("{}/items/move", folders_uri(cid))
    }

    fn folder_move_uri(cid: &str, fid: &str) -> String {
        format!("{}/{fid}/move", folders_uri(cid))
    }

    async fn move_item_http(router: &Router, cid: &str, body: Value) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(Method::POST, &items_move_uri(cid), Some(body)),
        )
        .await
    }

    async fn move_folder_http(
        router: &Router,
        cid: &str,
        fid: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(Method::POST, &folder_move_uri(cid, fid), Some(body)),
        )
        .await
    }

    async fn call_move_item(
        state: &AppState,
        actor: Actor,
        cid: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        finish(
            move_item(
                State(state.clone()),
                actor,
                Path(cid.to_owned()),
                Json(body),
            )
            .await,
        )
        .await
    }

    async fn call_move_folder(
        state: &AppState,
        actor: Actor,
        cid: &str,
        fid: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        finish(
            move_folder(
                State(state.clone()),
                actor,
                Path((cid.to_owned(), fid.to_owned())),
                Json(body),
            )
            .await,
        )
        .await
    }

    async fn activity_count(
        state: &AppState,
        action: &str,
        entity_type: &str,
        entity_id: &str,
        actor_id: Option<&str>,
    ) -> i64 {
        match actor_id {
            Some(actor_id) => {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM activity_log \
                 WHERE action = ? AND entity_type = ? AND entity_id = ? AND actor_id = ?",
                )
                .bind(action)
                .bind(entity_type)
                .bind(entity_id)
                .bind(actor_id)
                .fetch_one(state.store.pool())
                .await
            }
            None => {
                sqlx::query_scalar(
                    "SELECT COUNT(*) FROM activity_log \
                 WHERE action = ? AND entity_type = ? AND entity_id = ?",
                )
                .bind(action)
                .bind(entity_type)
                .bind(entity_id)
                .fetch_one(state.store.pool())
                .await
            }
        }
        .expect("activity count")
    }

    /// Skill stamped with a projects-scope source no project
    /// binding exposes: unreadable to company callers (P07b).
    async fn seed_hidden_skill(state: &AppState, company_id: Uuid, name: &str) -> String {
        let source_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO company_skill_sources (id, company_id, access_scope, created_at) \
             VALUES (?, ?, 'projects', '2026-01-01T00:00:00.000Z')",
        )
        .bind(source_id.to_string())
        .bind(company_id.to_string())
        .execute(state.store.pool())
        .await
        .expect("seed projects-scope source");
        let skill_id = seed_skill(state, company_id, name).await;
        sqlx::query("UPDATE company_skills SET access_source_id = ? WHERE id = ?")
            .bind(source_id.to_string())
            .bind(&skill_id)
            .execute(state.store.pool())
            .await
            .expect("stamp access_source_id");
        skill_id
    }

    async fn skill_folder_id(state: &AppState, skill_id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT folder_id FROM company_skills WHERE id = ?")
            .bind(skill_id)
            .fetch_one(state.store.pool())
            .await
            .expect("skill folder_id")
    }

    #[tokio::test]
    async fn items_move_routes_before_folder_move() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "IMV").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let routine_id = seed_routine(&state, company_id, "Routable").await;

        // The static `items` segment must win over `{folderId}`:
        // this answers item-move logic, never a folder 404.
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "routine", "itemId": routine_id, "folderId": Value::Null}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["kind"], "routine");
        assert_eq!(body["itemId"], routine_id);
        assert_eq!(body["folderId"], Value::Null);
        assert!(body.get("error").is_none(), "{body}");
    }

    #[tokio::test]
    async fn move_routine_and_skill_to_folder_and_unfiled() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MIF").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let routine_id = seed_routine(&state, company_id, "Mover").await;
        let skill_id = seed_skill(&state, company_id, "Mover Skill").await;

        let (status, rfolder) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Rfold", "slug": "rfold"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{rfolder}");
        let routine_folder = rfolder["id"].as_str().expect("folder id").to_owned();
        let (status, sfolder) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Sfold", "slug": "sfold"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{sfolder}");
        let skill_folder = sfolder["id"].as_str().expect("folder id").to_owned();

        // Routine into folder, twice (idempotent), then out.
        let payload = json!({"kind": "routine", "itemId": routine_id, "folderId": routine_folder});
        for _ in 0..2 {
            let (status, body) = move_item_http(&router, &cid, payload.clone()).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(
                body,
                json!({"kind": "routine", "itemId": routine_id, "folderId": routine_folder})
            );
        }
        let (status, routine) = send(
            router.clone(),
            board_request(Method::GET, &format!("/api/routines/{routine_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{routine}");
        assert_eq!(routine["folderId"], routine_folder);
        assert_eq!(
            activity_count(&state, "folder.item_moved", "routine", &routine_id, None).await,
            2
        );

        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "routine", "itemId": routine_id, "folderId": Value::Null}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["folderId"], Value::Null);
        // Omitted folderId also unfiles (repeat stays 200).
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "routine", "itemId": routine_id}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["folderId"], Value::Null);
        let (status, routine) = send(
            router.clone(),
            board_request(Method::GET, &format!("/api/routines/{routine_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{routine}");
        assert_eq!(routine["folderId"], Value::Null);

        // Skill into folder and back out; DB row tracks both.
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "skill", "itemId": skill_id, "folderId": skill_folder}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["folderId"], skill_folder);
        assert_eq!(
            skill_folder_id(&state, &skill_id).await.as_deref(),
            Some(skill_folder.as_str())
        );
        assert_eq!(
            activity_count(
                &state,
                "folder.item_moved",
                "company_skill",
                &skill_id,
                None
            )
            .await,
            1
        );
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "skill", "itemId": skill_id, "folderId": Value::Null}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(skill_folder_id(&state, &skill_id).await, None);
    }

    #[tokio::test]
    async fn move_item_rejects_wrong_kind_missing_and_bundled() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MRI").await;
        let other_cid = create_company(&router, "MR2").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let other_company_id = Uuid::parse_str(&other_cid).expect("other cid");
        let routine_id = seed_routine(&state, company_id, "Item").await;
        let skill_id = seed_skill(&state, company_id, "Item Skill").await;
        let other_routine_id = seed_routine(&state, other_company_id, "Foreign").await;

        let (status, rfolder) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Rfold", "slug": "rfold"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{rfolder}");
        let routine_folder = rfolder["id"].as_str().expect("folder id").to_owned();
        let (status, sfolder) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Sfold", "slug": "sfold"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{sfolder}");
        let skill_folder = sfolder["id"].as_str().expect("folder id").to_owned();
        let (status, ofolder) = create_folder_http(
            &router,
            &other_cid,
            json!({"kind": "routine", "name": "Ofold", "slug": "ofold"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{ofolder}");
        let other_folder = ofolder["id"].as_str().expect("folder id").to_owned();

        // Wrong-kind targets answer 422 both ways.
        for (kind, item_id, folder_id) in [
            ("routine", routine_id.as_str(), skill_folder.as_str()),
            ("skill", skill_id.as_str(), routine_folder.as_str()),
        ] {
            let (status, body) = move_item_http(
                &router,
                &cid,
                json!({"kind": kind, "itemId": item_id, "folderId": folder_id}),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["error"], "Folder kind must match item kind");
        }

        // Missing and other-company folders answer 404.
        let missing_folder = Uuid::new_v4().to_string();
        for folder_id in [missing_folder.as_str(), other_folder.as_str()] {
            let (status, body) = move_item_http(
                &router,
                &cid,
                json!({"kind": "routine", "itemId": routine_id, "folderId": folder_id}),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{folder_id} {body}");
            assert_eq!(body["error"], "Folder not found");
        }

        // Bundled target refuses; a skill filed inside bundled
        // cannot be moved out.
        let bundled_id = seed_folder_row(
            &state,
            company_id,
            "skill",
            None,
            "Bundled",
            "bundled",
            Some("bundled"),
        )
        .await;
        let bundled_child_id = seed_folder_row(
            &state,
            company_id,
            "skill",
            Some(bundled_id),
            "Cats",
            "cats",
            None,
        )
        .await;
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "skill", "itemId": skill_id, "folderId": bundled_id}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Bundled folders are read-only");

        let filed_id = seed_skill(&state, company_id, "Filed Bundled").await;
        sqlx::query("UPDATE company_skills SET folder_id = ? WHERE id = ?")
            .bind(bundled_child_id.to_string())
            .bind(&filed_id)
            .execute(state.store.pool())
            .await
            .expect("file skill under bundled child");
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "skill", "itemId": filed_id, "folderId": Value::Null}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Bundled skills cannot be moved");

        // Missing and other-company items answer 404 (folder
        // checks still run first for skills: valid folder here).
        let missing_item = Uuid::new_v4().to_string();
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "routine", "itemId": missing_item, "folderId": Value::Null}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Routine not found");
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "skill", "itemId": missing_item, "folderId": skill_folder}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Skill not found");
        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "routine", "itemId": other_routine_id, "folderId": Value::Null}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Routine not found");
    }

    #[tokio::test]
    async fn move_item_hides_unreadable_restricted_skill() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MRH").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let hidden_id = seed_hidden_skill(&state, company_id, "Hidden").await;
        let (status, sfolder) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Sfold", "slug": "sfold"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{sfolder}");
        let skill_folder = sfolder["id"].as_str().expect("folder id").to_owned();

        let (status, body) = move_item_http(
            &router,
            &cid,
            json!({"kind": "skill", "itemId": hidden_id, "folderId": skill_folder}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Skill not found");
        assert_eq!(skill_folder_id(&state, &hidden_id).await, None);
        assert_eq!(
            activity_count(
                &state,
                "folder.item_moved",
                "company_skill",
                &hidden_id,
                None
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn reorder_and_reparent_folder_updates_paths_and_depth() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "REP").await;

        let (status, ops) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Ops", "slug": "ops"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{ops}");
        let ops_id = ops["id"].as_str().expect("ops id").to_owned();
        let (status, nightly) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Nightly", "parentId": ops_id}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{nightly}");
        let nightly_id = nightly["id"].as_str().expect("nightly id").to_owned();
        let (status, deep) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Deep", "parentId": nightly_id}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{deep}");
        let deep_id = deep["id"].as_str().expect("deep id").to_owned();
        let (status, archive) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Archive", "slug": "archive"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{archive}");
        let archive_id = archive["id"].as_str().expect("archive id").to_owned();

        // Reorder without parentId keeps the parent.
        let (status, moved) =
            move_folder_http(&router, &cid, &ops_id, json!({"position": 10})).await;
        assert_eq!(status, StatusCode::OK, "{moved}");
        assert_eq!(moved["parentId"], Value::Null);
        assert_eq!(moved["position"], 10);
        assert_eq!(moved["path"], "ops");

        // Reparent: folder and descendant paths/depths follow.
        let payload = json!({"parentId": archive_id, "position": 3});
        let (status, moved) = move_folder_http(&router, &cid, &nightly_id, payload.clone()).await;
        assert_eq!(status, StatusCode::OK, "{moved}");
        assert_eq!(moved["parentId"], archive_id);
        assert_eq!(moved["path"], "archive/nightly");
        assert_eq!(moved["depth"], 2);
        let (status, listed) = http_list(&router, &cid, "routine").await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let deep_item = listed["folders"]
            .as_array()
            .expect("folders")
            .iter()
            .find(|folder| folder["id"] == deep_id)
            .expect("deep in list");
        assert_eq!(deep_item["path"], "archive/nightly/deep");
        assert_eq!(deep_item["depth"], 3);

        // Identical repeat answers 200 again.
        let (status, again) = move_folder_http(&router, &cid, &nightly_id, payload).await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["path"], "archive/nightly");

        // Explicit null parent restores the root.
        let (status, rooted) = move_folder_http(
            &router,
            &cid,
            &nightly_id,
            json!({"parentId": Value::Null, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{rooted}");
        assert_eq!(rooted["parentId"], Value::Null);
        assert_eq!(rooted["path"], "nightly");
        assert_eq!(rooted["depth"], 1);
        let (status, listed) = http_list(&router, &cid, "routine").await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        let deep_item = listed["folders"]
            .as_array()
            .expect("folders")
            .iter()
            .find(|folder| folder["id"] == deep_id)
            .expect("deep in list");
        assert_eq!(deep_item["path"], "nightly/deep");
        assert_eq!(deep_item["depth"], 2);

        assert_eq!(
            activity_count(&state, "folder.moved", "folder", &nightly_id, None).await,
            3
        );
    }

    #[tokio::test]
    async fn move_folder_rejects_cycles_depth_conflicts_and_system_folders() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MFR").await;
        let other_cid = create_company(&router, "MF2").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");

        // Routine chain A-B-C-D plus a spare root R.
        let mut chain: Vec<String> = Vec::new();
        let mut parent: Option<String> = None;
        for name in ["A", "B", "C", "D"] {
            let mut payload = json!({"kind": "routine", "name": name, "slug": name.to_lowercase()});
            if let Some(parent_id) = &parent {
                payload["parentId"] = json!(parent_id);
            }
            let (status, created) = create_folder_http(&router, &cid, payload).await;
            assert_eq!(status, StatusCode::CREATED, "{created}");
            let id = created["id"].as_str().expect("id").to_owned();
            parent = Some(id.clone());
            chain.push(id);
        }
        let (a_id, b_id, c_id) = (chain[0].clone(), chain[1].clone(), chain[2].clone());
        let (status, rroot) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "R", "slug": "r"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{rroot}");
        let r_id = rroot["id"].as_str().expect("r id").to_owned();

        // Self-parent and descendant-parent cycles.
        let (status, body) = move_folder_http(
            &router,
            &cid,
            &a_id,
            json!({"parentId": a_id, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "A folder cannot be its own parent");
        let (status, body) = move_folder_http(
            &router,
            &cid,
            &a_id,
            json!({"parentId": c_id, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "A folder cannot be moved into its own subtree"
        );

        // Depth: the whole chain under R would reach 5 (422);
        // subtree B under R lands exactly at 4 (200).
        let (status, body) = move_folder_http(
            &router,
            &cid,
            &a_id,
            json!({"parentId": r_id, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "Folder depth cannot exceed 4");
        let (status, moved) = move_folder_http(
            &router,
            &cid,
            &b_id,
            json!({"parentId": r_id, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{moved}");
        assert_eq!(moved["path"], "r/b");
        assert_eq!(moved["depth"], 2);

        // Slug clash under the new parent answers 409.
        let (status, one) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "One", "slug": "one"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{one}");
        let one_id = one["id"].as_str().expect("one id").to_owned();
        let (status, two) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "Two", "slug": "two"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{two}");
        let two_id = two["id"].as_str().expect("two id").to_owned();
        let (status, clash_child) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "OneAgain", "slug": "one", "parentId": two_id}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{clash_child}");
        let (status, body) = move_folder_http(
            &router,
            &cid,
            &one_id,
            json!({"parentId": two_id, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Folder slug already exists under this parent"
        );

        // Missing, cross-company, and wrong-kind parents are 404.
        let (status, plain) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Plain", "slug": "plain"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{plain}");
        let plain_id = plain["id"].as_str().expect("plain id").to_owned();
        let (status, ofolder) = create_folder_http(
            &router,
            &other_cid,
            json!({"kind": "skill", "name": "Foreign", "slug": "foreign"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{ofolder}");
        let other_folder_id = ofolder["id"].as_str().expect("other folder").to_owned();
        for parent_id in [
            Uuid::new_v4().to_string(),
            other_folder_id.clone(),
            two_id.clone(),
        ] {
            let (status, body) = move_folder_http(
                &router,
                &cid,
                &plain_id,
                json!({"parentId": parent_id, "position": 0}),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{parent_id} {body}");
            assert_eq!(body["error"], "Parent folder not found");
        }

        // System folders cannot move; nothing moves under
        // bundled or the reserved my/projects roots; a reserved
        // root slug cannot move to the root level.
        let bundled_id = seed_folder_row(
            &state,
            company_id,
            "skill",
            None,
            "Bundled",
            "bundled",
            Some("bundled"),
        )
        .await;
        let projects_id = seed_folder_row(
            &state,
            company_id,
            "skill",
            None,
            "Projects",
            "projects",
            Some("projects"),
        )
        .await;
        let (status, mine) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/ensure-my", folders_uri(&cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mine}");
        let my_child_id = mine["id"].as_str().expect("my child").to_owned();
        let my_root_id = mine["parentId"].as_str().expect("my root").to_owned();

        for target in [bundled_id.to_string(), my_root_id.clone()] {
            let (status, body) = move_folder_http(
                &router,
                &cid,
                &plain_id,
                json!({"parentId": target, "position": 0}),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{target} {body}");
        }
        let (status, body) = move_folder_http(
            &router,
            &cid,
            &plain_id,
            json!({"parentId": projects_id, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Reserved skill folders are system-managed");

        // Moving under a personal child (not the `my` root) is
        // allowed upstream: only the reserved roots refuse.
        let (status, filed) = move_folder_http(
            &router,
            &cid,
            &plain_id,
            json!({"parentId": my_child_id, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{filed}");
        assert_eq!(filed["parentId"], my_child_id);

        for target in [
            bundled_id.to_string(),
            my_root_id.clone(),
            my_child_id.clone(),
        ] {
            let (status, body) =
                move_folder_http(&router, &cid, &target, json!({"position": 9})).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{target} {body}");
            assert_eq!(body["error"], "System-managed folders cannot be changed");
        }

        let (status, parent_folder) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Holder", "slug": "holder"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{parent_folder}");
        let holder_id = parent_folder["id"].as_str().expect("holder id").to_owned();
        let (status, squatter) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "skill", "name": "Squatter", "slug": "my", "parentId": holder_id}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{squatter}");
        let squatter_id = squatter["id"].as_str().expect("squatter id").to_owned();
        let (status, body) = move_folder_http(
            &router,
            &cid,
            &squatter_id,
            json!({"parentId": Value::Null, "position": 0}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Reserved skill folders are system-managed");

        // Non-UUID, missing, and other-company folder ids are 404.
        let missing_folder = Uuid::new_v4().to_string();
        for target in [
            "not-a-uuid",
            missing_folder.as_str(),
            other_folder_id.as_str(),
        ] {
            let (status, body) =
                move_folder_http(&router, &cid, target, json!({"position": 0})).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{target} {body}");
            assert_eq!(body["error"], "Folder not found");
        }
    }

    #[tokio::test]
    async fn move_bad_bodies_are_refused() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MBB").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let routine_id = seed_routine(&state, company_id, "Body").await;
        let (status, folder) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "BodyFold", "slug": "bodyfold"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{folder}");
        let folder_id = folder["id"].as_str().expect("folder id").to_owned();

        // items/move bodies.
        for (payload, message) in [
            (json!([1, 2]), "request body must be a JSON object"),
            (json!("text"), "request body must be a JSON object"),
            (
                json!({"itemId": routine_id}),
                "kind must be routine or skill",
            ),
            (
                json!({"kind": "bogus", "itemId": routine_id}),
                "kind must be routine or skill",
            ),
            (
                json!({"kind": 5, "itemId": routine_id}),
                "kind must be routine or skill",
            ),
            (json!({"kind": "routine"}), "itemId must be a UUID"),
            (
                json!({"kind": "routine", "itemId": "not-a-uuid"}),
                "itemId must be a UUID",
            ),
            (
                json!({"kind": "routine", "itemId": 42}),
                "itemId must be a UUID",
            ),
            (
                json!({"kind": "routine", "itemId": routine_id, "folderId": "not-a-uuid"}),
                "folderId must be a UUID",
            ),
            (
                json!({"kind": "routine", "itemId": routine_id, "folderId": 42}),
                "folderId must be a UUID",
            ),
        ] {
            let (status, body) = move_item_http(&router, &cid, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], message);
        }

        // folder-move bodies.
        for (payload, message) in [
            (json!([1]), "request body must be a JSON object"),
            (
                json!({"parentId": 42, "position": 0}),
                "parentId must be a UUID or null",
            ),
            (
                json!({"parentId": "not-a-uuid", "position": 0}),
                "parentId must be a UUID or null",
            ),
            (json!({}), "position must be a non-negative integer"),
            (
                json!({"position": -1}),
                "position must be a non-negative integer",
            ),
            (
                json!({"position": 1.5}),
                "position must be a non-negative integer",
            ),
            (
                json!({"position": "3"}),
                "position must be a non-negative integer",
            ),
            (
                json!({"position": 2_147_483_648_i64}),
                "position must be a non-negative integer",
            ),
            (
                json!({"position": Value::Null}),
                "position must be a non-negative integer",
            ),
        ] {
            let (status, body) = move_folder_http(&router, &cid, &folder_id, payload).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], message);
        }
    }

    #[tokio::test]
    async fn move_rights_matrix_and_second_member() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MRM").await;
        let other_cid = create_company(&router, "MR8").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let routine_id = seed_routine(&state, company_id, "Rights Routine").await;
        let (status, folder) = create_folder_http(
            &router,
            &cid,
            json!({"kind": "routine", "name": "RightsFold", "slug": "rights-fold"}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{folder}");
        let folder_id = folder["id"].as_str().expect("folder id").to_owned();

        let item_payload = json!({"kind": "routine", "itemId": routine_id, "folderId": folder_id});
        let folder_payload = json!({"position": 1});

        // Nobody signed in: 401 on both routes.
        let (status, body) = send(
            router.clone(),
            anonymous_request(
                Method::POST,
                &items_move_uri(&cid),
                Some(item_payload.clone()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, body) = send(
            router.clone(),
            anonymous_request(
                Method::POST,
                &folder_move_uri(&cid, &folder_id),
                Some(folder_payload.clone()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        // Viewer: pinned 403 on both.
        let viewer = session_board(Uuid::new_v4(), vec![company_id], vec![company_id]);
        let (status, body) =
            call_move_item(&state, viewer.clone(), &cid, item_payload.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
        let (status, body) =
            call_move_folder(&state, viewer, &cid, &folder_id, folder_payload.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");

        // Non-member board actor: 404 on both.
        let outsider = session_board(Uuid::new_v4(), vec![], vec![]);
        let (status, _) =
            call_move_item(&state, outsider.clone(), &cid, item_payload.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) =
            call_move_folder(&state, outsider, &cid, &folder_id, folder_payload.clone()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Agent of another company: 404 on both.
        let other_agent = make_agent(&router, &other_cid, "Foreign Agent").await;
        let other_key = agent_key(&router, other_agent).await;
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &items_move_uri(&cid),
                &other_key,
                Some(item_payload.clone()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &folder_move_uri(&cid, &folder_id),
                &other_key,
                Some(folder_payload.clone()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Agent of this company: 200s with its actor id logged.
        let same_agent = make_agent(&router, &cid, "Local Agent").await;
        let same_key = agent_key(&router, same_agent).await;
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &items_move_uri(&cid),
                &same_key,
                Some(item_payload.clone()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            activity_count(
                &state,
                "folder.item_moved",
                "routine",
                &routine_id,
                Some(&same_agent.to_string()),
            )
            .await,
            1
        );
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &folder_move_uri(&cid, &folder_id),
                &same_key,
                Some(folder_payload.clone()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            activity_count(
                &state,
                "folder.moved",
                "folder",
                &folder_id,
                Some(&same_agent.to_string()),
            )
            .await,
            1
        );

        // Second company member: 200s with their user id logged.
        let second_user = Uuid::new_v4();
        let member = session_board(second_user, vec![company_id], vec![]);
        let (status, body) = call_move_item(&state, member.clone(), &cid, item_payload).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            activity_count(
                &state,
                "folder.item_moved",
                "routine",
                &routine_id,
                Some(&second_user.to_string()),
            )
            .await,
            1
        );
        let (status, body) =
            call_move_folder(&state, member, &cid, &folder_id, folder_payload).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            activity_count(
                &state,
                "folder.moved",
                "folder",
                &folder_id,
                Some(&second_user.to_string()),
            )
            .await,
            1
        );
    }
}
