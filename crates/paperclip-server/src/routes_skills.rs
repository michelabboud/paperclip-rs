//! Phase 10 S7 company-skills widening subset (contract S7.2):
//! stars and comments at full parity, bounded version snapshots
//! (list/get/create-snapshot), fork-precheck read, and DB-only
//! fork. Teams preview/install-bounded lives in `routes_catalog`.
//!
//! Gates: reads/stars/comments use `require_company` (contract
//! pins, mirroring upstream `assertCompanyAccess`); version-create
//! and fork are board-only pins (upstream `skills.create` policy
//! has no Rust substrate — contract D4 ratification).
//!
//! Wiring: INT registers this module + `app()` merge +
//! `ROUTE_CATALOG` rows (contract 2.2/2.4). Store ops are the
//! pinned L-DB signatures (contract S7.1); rows come from the
//! widened `company_skill_from` projection (migration 0028).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/skills/{skillId}/star",
            post(star_skill).delete(unstar_skill),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}/comments",
            get(list_skill_comments).post(create_skill_comment),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}/comments/{commentId}",
            patch(update_skill_comment).delete(delete_skill_comment),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}/versions",
            get(list_skill_versions).post(create_skill_version),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}/versions/{versionId}",
            get(get_skill_version),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}/fork-precheck",
            get(get_fork_precheck),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}/fork",
            post(fork_skill),
        )
        // Phase 11 S6.1 files READ (writes stay ABSENT per PIN:
        // explicit 404 handlers, not axum's default 405; S6.2 D7).
        .route(
            "/api/companies/{cid}/skills/{skillId}/files",
            get(get_skill_file)
                .patch(skill_file_write_absent)
                .delete(skill_file_write_absent),
        )
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

fn created(value: Value) -> JsonResult {
    Ok((StatusCode::CREATED, Json(value)))
}

fn into_response(result: JsonResult) -> Response {
    match result {
        Ok(response) => response.into_response(),
        Err(error) => error.into_response(),
    }
}

/// Company segment: malformed answers 400 (catalog/mcp5 precedent).
fn company_id_or_400(raw: &str) -> Result<Uuid, Response> {
    Uuid::parse_str(raw).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "company id must be a UUID" })),
        )
            .into_response()
    })
}

/// Path UUIDs inside a company: malformed answers 404.
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

/// Resolve a skill reference (UUID id, else key/slug) inside its
/// company; absent or cross-company answers 404. Returns the row
/// and its UUID.
async fn resolve_skill(
    state: &AppState,
    company_id: Uuid,
    reference: &str,
) -> Result<(Value, Uuid), ApiError> {
    let row = if let Ok(skill_uuid) = Uuid::parse_str(reference) {
        state
            .store
            .get_company_skill(company_id, skill_uuid)
            .await
            .map_err(ApiError::from)?
    } else {
        state
            .store
            .get_company_skill_by_ref(company_id, reference)
            .await
            .map_err(ApiError::from)?
            .ok_or_else(|| ApiError::not_found("Skill not found"))?
    };
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("skill row without id"))?;
    Ok((row, id))
}

/// Board + company gate for the two board-only pins: cross-company
/// 404 first, same-company agent 403 (contract S7.2 D4).
fn require_company_board(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    actor.require_board()
}

/// Star/comment actor identity (contract S7.2): Board -> user id
/// TEXT (the nil-UUID local board stores the nil string, a single
/// shared local identity — recorded divergence); Agent -> agent id.
fn actor_identity(actor: &Actor) -> Result<(&'static str, String), ApiError> {
    match actor {
        Actor::Board { user_id, .. } => Ok(("user", user_id.to_string())),
        Actor::Agent { agent_id, .. } => Ok(("agent", agent_id.to_string())),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn slugify(input: &str) -> String {
    let mut slug = String::with_capacity(input.len());
    let mut last_was_dash = true;
    for ch in input.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_was_dash = false;
        } else if !last_was_dash {
            slug.push('-');
            last_was_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

// -- stars (full parity, contract S7.2(i)) ------------------------------------

async fn star_skill(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(star_skill_inner(&state, &actor, company_id, &skill_id, true).await)
}

async fn unstar_skill(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(star_skill_inner(&state, &actor, company_id, &skill_id, false).await)
}

async fn star_skill_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    reference: &str,
    present: bool,
) -> JsonResult {
    actor.require_company(company_id)?;
    let (_row, skill_uuid) = resolve_skill(state, company_id, reference).await?;
    let (kind, actor_id) = actor_identity(actor)?;
    let result = state
        .store
        .set_skill_star(company_id, skill_uuid, kind, &actor_id, present)
        .await
        .map_err(ApiError::from)?;
    ok(result)
}

// -- comments (full parity, contract S7.2(ii)) --------------------------------

/// Strict comment body: unknown keys 422 (house posture); `body`
/// must be a string of length >= 1 (upstream min(1)).
fn comment_body(body: &Value, allowed: &[&str]) -> Result<(String, Option<Uuid>), ApiError> {
    let Some(object) = body.as_object() else {
        return Err(ApiError::validation("comment body must be an object"));
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::validation(format!(
                "unknown comment field \"{key}\""
            )));
        }
    }
    let text = object
        .get("body")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ApiError::validation("body must be a non-empty string"))?
        .to_owned();
    let parent = match object.get("parentCommentId") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => Some(
            Uuid::parse_str(raw)
                .map_err(|_| ApiError::validation("parentCommentId must be a UUID"))?,
        ),
        Some(_) => {
            return Err(ApiError::validation(
                "parentCommentId must be a UUID or null",
            ));
        }
    };
    Ok((text, parent))
}

/// Mutate gate (upstream `assertCanMutateComment`): any board user,
/// or the author agent. Upstream answers 422 (unprocessable); the
/// Rust house mapping keeps the message and uses validation.
fn assert_can_mutate_comment(actor: &Actor, comment: &Value) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { agent_id, .. } => {
            let author = comment.get("authorAgentId").and_then(Value::as_str);
            if author == Some(agent_id.to_string().as_str()) {
                Ok(())
            } else {
                Err(ApiError::validation(
                    "Only the comment author or a board user can modify this skill comment.",
                ))
            }
        }
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

async fn find_live_comment(
    state: &AppState,
    company_id: Uuid,
    skill_uuid: Uuid,
    comment_id: Uuid,
) -> Result<Value, ApiError> {
    let comments = state
        .store
        .list_skill_comments(company_id, skill_uuid)
        .await
        .map_err(ApiError::from)?;
    comments
        .into_iter()
        .find(|comment| {
            comment.get("id").and_then(Value::as_str) == Some(comment_id.to_string().as_str())
        })
        .ok_or_else(|| ApiError::not_found("Skill comment not found"))
}

async fn list_skill_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            actor.require_company(company_id)?;
            let (_row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let comments = state
                .store
                .list_skill_comments(company_id, skill_uuid)
                .await
                .map_err(ApiError::from)?;
            ok(Value::Array(comments))
        }
        .await,
    )
}

async fn create_skill_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            actor.require_company(company_id)?;
            let (_row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let (kind, actor_id) = actor_identity(&actor)?;
            let (text, parent) = comment_body(&body, &["body", "parentCommentId"])?;
            let comment = state
                .store
                .create_skill_comment(company_id, skill_uuid, kind, &actor_id, &text, parent)
                .await
                .map_err(ApiError::from)?;
            created(comment)
        }
        .await,
    )
}

async fn update_skill_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id, comment_id)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            actor.require_company(company_id)?;
            let (_row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let comment_uuid = path_uuid(&comment_id)?;
            let existing = find_live_comment(&state, company_id, skill_uuid, comment_uuid).await?;
            assert_can_mutate_comment(&actor, &existing)?;
            let (text, _parent) = comment_body(&body, &["body"])?;
            let updated = state
                .store
                .update_skill_comment(company_id, skill_uuid, comment_uuid, &text)
                .await
                .map_err(ApiError::from)?;
            ok(updated)
        }
        .await,
    )
}

async fn delete_skill_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id, comment_id)): Path<(String, String, String)>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            actor.require_company(company_id)?;
            let (_row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let comment_uuid = path_uuid(&comment_id)?;
            let existing = find_live_comment(&state, company_id, skill_uuid, comment_uuid).await?;
            assert_can_mutate_comment(&actor, &existing)?;
            let deleted = state
                .store
                .delete_skill_comment(company_id, skill_uuid, comment_uuid)
                .await
                .map_err(ApiError::from)?;
            ok(deleted)
        }
        .await,
    )
}

// -- versions (bounded snapshot core, contract S7.2(iii)) ---------------------

async fn list_skill_versions(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            actor.require_company(company_id)?;
            let (_row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let versions = state
                .store
                .list_skill_versions(company_id, skill_uuid)
                .await
                .map_err(ApiError::from)?;
            ok(Value::Array(versions))
        }
        .await,
    )
}

async fn get_skill_version(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id, version_id)): Path<(String, String, String)>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            actor.require_company(company_id)?;
            let (_row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let version_uuid = Uuid::parse_str(&version_id)
                .map_err(|_| ApiError::not_found("Skill version not found"))?;
            let version = state
                .store
                .get_skill_version(company_id, skill_uuid, version_uuid)
                .await
                .map_err(ApiError::from)?;
            ok(version)
        }
        .await,
    )
}

async fn create_skill_version(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            require_company_board(&actor, company_id)?;
            let (_row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let Some(object) = body.as_object() else {
                return Err(ApiError::validation(
                    "version create body must be an object",
                ));
            };
            for key in object.keys() {
                match key.as_str() {
                    "label" => {}
                    "sourceVersionId" => {
                        return Err(ApiError::validation(
                            "sourceVersionId restore is deferred in the bounded skills slice",
                        ));
                    }
                    "expectedVersionId" => {
                        return Err(ApiError::validation(
                            "expectedVersionId optimistic concurrency is deferred in the bounded skills slice",
                        ));
                    }
                    other => {
                        return Err(ApiError::validation(format!(
                            "unknown version field \"{other}\""
                        )));
                    }
                }
            }
            let label = match object.get("label") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_owned())
                    }
                }
                Some(_) => {
                    return Err(ApiError::validation("label must be a string or null"));
                }
            };
            let (kind, actor_id) = actor_identity(&actor)?;
            let version = state
                .store
                .create_skill_version_snapshot(
                    company_id,
                    skill_uuid,
                    label.as_deref(),
                    kind,
                    &actor_id,
                )
                .await
                .map_err(ApiError::from)?;
            created(version)
        }
        .await,
    )
}

// -- files READ (Phase 11 contract S6.1) --------------------------------------
//
// DB-inventory read side only: the current version's
// `file_inventory_json`, falling back to the single-file
// `[{SKILL.md, markdown}]` inventory for pre-version rows.
// `?versionId=` pins an older version's inventory (404 if absent).
// PATCH/DELETE files stay ABSENT this phase (deferred loud, S6.1).

/// Port of upstream `assertSkillSnapshotPath` (`skill-snapshot.ts:
/// 23-28`): reject empty, leading `/`, backslash, NUL, drive
/// prefix, and empty/`.`/`..` segments.
fn assert_skill_snapshot_path(value: &str) -> Result<(), ApiError> {
    let drive_prefix = value.len() >= 2
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.as_bytes()[1] == b':';
    let bad_segment = value
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..");
    if value.is_empty()
        || value.starts_with('/')
        || value.contains('\\')
        || value.contains('\0')
        || drive_prefix
        || bad_segment
    {
        return Err(ApiError::validation("Invalid skill file path"));
    }
    Ok(())
}

/// Port of upstream `inferLanguageFromPath`
/// (`company-skills.ts:2739-2753`).
fn infer_language_from_path(file_path: &str) -> Option<&'static str> {
    let file_name = file_path
        .rsplit('/')
        .next()
        .unwrap_or(file_path)
        .to_lowercase();
    if file_name == "skill.md" || file_name.ends_with(".md") {
        Some("markdown")
    } else if file_name.ends_with(".ts") {
        Some("typescript")
    } else if file_name.ends_with(".tsx") {
        Some("tsx")
    } else if file_name.ends_with(".js") {
        Some("javascript")
    } else if file_name.ends_with(".jsx") {
        Some("jsx")
    } else if file_name.ends_with(".json") {
        Some("json")
    } else if file_name.ends_with(".yml") || file_name.ends_with(".yaml") {
        Some("yaml")
    } else if file_name.ends_with(".sh") {
        Some("bash")
    } else if file_name.ends_with(".py") {
        Some("python")
    } else if file_name.ends_with(".html") {
        Some("html")
    } else if file_name.ends_with(".css") {
        Some("css")
    } else {
        None
    }
}

fn is_markdown_path(file_path: &str) -> bool {
    let file_name = file_path
        .rsplit('/')
        .next()
        .unwrap_or(file_path)
        .to_lowercase();
    file_name == "skill.md" || file_name.ends_with(".md")
}

/// Files writes are DEFERRED LOUD (S6.1): answered 404 explicitly
/// so the surface reads absent, never a bare method rejection.
async fn skill_file_write_absent() -> Response {
    ApiError::not_found("Skill file writes are not available in the bounded skills slice")
        .into_response()
}

async fn get_skill_file(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            actor.require_company(company_id)?;
            let (row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            // Missing `path` defaults to SKILL.md (upstream route);
            // a present-but-empty path fails the ported validation.
            let requested = match query.get("path") {
                None => "SKILL.md".to_owned(),
                Some(text) => text.clone(),
            };
            assert_skill_snapshot_path(&requested)?;
            let (version_id, inventory): (Option<String>, Vec<Value>) = match query.get("versionId")
            {
                Some(raw) => {
                    let version_uuid = Uuid::parse_str(raw)
                        .map_err(|_| ApiError::not_found("Skill version not found"))?;
                    let version = state
                        .store
                        .get_skill_version(company_id, skill_uuid, version_uuid)
                        .await
                        .map_err(ApiError::from)?;
                    let inventory = version
                        .get("fileInventory")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    (Some(raw.clone()), inventory)
                }
                None => match row.get("currentVersionId").and_then(Value::as_str) {
                    Some(current) if !current.trim().is_empty() => {
                        let version_uuid = Uuid::parse_str(current)
                            .map_err(|_| ApiError::not_found("Skill version not found"))?;
                        let version = state
                            .store
                            .get_skill_version(company_id, skill_uuid, version_uuid)
                            .await
                            .map_err(ApiError::from)?;
                        let inventory = version
                            .get("fileInventory")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        (Some(current.to_owned()), inventory)
                    }
                    _ => {
                        let markdown = row
                            .get("markdown")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        (
                            None,
                            vec![json!({
                                "path": "SKILL.md",
                                "kind": "skill",
                                "content": markdown,
                            })],
                        )
                    }
                },
            };
            let entry = inventory
                .iter()
                .find(|item| item.get("path").and_then(Value::as_str) == Some(requested.as_str()))
                .ok_or_else(|| ApiError::not_found("Skill file not found"))?;
            let encoding = entry.get("encoding").and_then(Value::as_str);
            let is_base64 = encoding == Some("base64");
            let mut detail = serde_json::Map::new();
            detail.insert("skillId".into(), json!(skill_uuid.to_string()));
            detail.insert(
                "versionId".into(),
                version_id.map(Value::String).unwrap_or(Value::Null),
            );
            detail.insert("path".into(), json!(requested));
            detail.insert(
                "kind".into(),
                entry.get("kind").cloned().unwrap_or_else(|| json!("skill")),
            );
            detail.insert(
                "content".into(),
                json!(
                    entry
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                ),
            );
            if is_base64 {
                detail.insert("encoding".into(), json!("base64"));
            }
            if entry.get("executable").and_then(Value::as_bool) == Some(true) {
                detail.insert("executable".into(), json!(true));
            }
            detail.insert(
                "language".into(),
                if is_base64 {
                    Value::Null
                } else {
                    infer_language_from_path(&requested)
                        .map(|lang| json!(lang))
                        .unwrap_or(Value::Null)
                },
            );
            detail.insert(
                "markdown".into(),
                json!(!is_base64 && is_markdown_path(&requested)),
            );
            detail.insert("editable".into(), json!(!is_base64));
            ok(Value::Object(detail))
        }
        .await,
    )
}

// -- fork precheck + DB-only fork (contract S7.2(iv)(v)) -----------------------

/// Upstream `summarizeOriginalSkill` shape; Rust rows carry no
/// source columns, so source fields are pinned null (recorded).
fn summarize_original(row: &Value) -> Value {
    json!({
        "id": row.get("id").cloned().unwrap_or(Value::Null),
        "name": row.get("name").cloned().unwrap_or(Value::Null),
        "slug": row.get("slug").cloned().unwrap_or(Value::Null),
        "sourceType": null,
        "sourceLocator": null,
        "sourceRef": null,
    })
}

/// Desired-skill entries from one agent's adapterConfig, pinned
/// shape (`server-utils.ts` `readPaperclipSkillSyncPreference`):
/// `paperclipSkillSync.desiredSkills[]` of string | {key, versionId?}.
/// Entry keys resolve against the source skill by exact key, else
/// unique slug / last-segment / id match (upstream
/// `resolveSkillReference` bounded to the one source row).
fn desired_entry_for_skill(agent_config: &Value, source: &Value) -> Option<Option<String>> {
    let desired = agent_config
        .get("paperclipSkillSync")?
        .get("desiredSkills")?
        .as_array()?;
    let source_key = source
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source_slug = source
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source_id = source.get("id").and_then(Value::as_str).unwrap_or_default();
    let last_segment = source_key.rsplit('/').next().unwrap_or(source_key);
    for entry in desired {
        let (raw_key, version_id) = match entry {
            Value::String(text) => (text.trim().to_owned(), None),
            Value::Object(map) => {
                let key = map
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let version = map
                    .get("versionId")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned);
                (key, version)
            }
            _ => continue,
        };
        if raw_key.is_empty() {
            continue;
        }
        let normalized = raw_key.trim_start_matches('/').to_lowercase();
        let matches = normalized == source_key.to_lowercase()
            || normalized == source_slug.to_lowercase()
            || normalized == last_segment.to_lowercase()
            || normalized == source_id.to_lowercase();
        if matches {
            return Some(version_id);
        }
    }
    None
}

async fn get_fork_precheck(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            actor.require_company(company_id)?;
            let (row, skill_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let agents = state
                .store
                .list_agents(company_id)
                .await
                .map_err(ApiError::from)?;
            let mut used_by_agents: Vec<Value> = Vec::new();
            for agent in &agents {
                if let Some(version_id) =
                    desired_entry_for_skill(&agent.adapter_config, &row)
                {
                    let url_key = {
                        let slug = slugify(&agent.name);
                        if slug.is_empty() {
                            agent.id.to_string()
                        } else {
                            slug
                        }
                    };
                    used_by_agents.push(json!({
                        "id": agent.id.to_string(),
                        "name": agent.name,
                        "urlKey": url_key,
                        "adapterType": serde_json::to_value(&agent.adapter_type)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_owned))
                            .unwrap_or_default(),
                        "desired": true,
                        "actualState": null,
                        "versionId": version_id,
                    }));
                }
            }
            // Existing forks: rows forked from this source, newest
            // first (upstream updatedAt DESC, name ASC).
            let all_skills = state
                .store
                .list_company_skills(company_id, None)
                .await
                .map_err(ApiError::from)?;
            let mut fork_rows: Vec<&Value> = all_skills
                .iter()
                .filter(|skill| {
                    skill.get("forkedFromSkillId").and_then(Value::as_str)
                        == Some(skill_uuid.to_string().as_str())
                })
                .collect();
            fork_rows.sort_by(|left, right| {
                let updated = right
                    .get("updatedAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .cmp(left.get("updatedAt").and_then(Value::as_str).unwrap_or_default());
                updated.then_with(|| {
                    left.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .cmp(right.get("name").and_then(Value::as_str).unwrap_or_default())
                })
            });
            let mut existing_forks: Vec<Value> = Vec::new();
            for fork in fork_rows {
                let fork_uuid = fork
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|text| Uuid::parse_str(text).ok());
                let version_count = match fork_uuid {
                    Some(uuid) => state
                        .store
                        .list_skill_versions(company_id, uuid)
                        .await
                        .map_err(ApiError::from)?
                        .len(),
                    None => 0,
                };
                existing_forks.push(json!({
                    "id": fork.get("id").cloned().unwrap_or(Value::Null),
                    "name": fork.get("name").cloned().unwrap_or(Value::Null),
                    "slug": fork.get("slug").cloned().unwrap_or(Value::Null),
                    "sourceType": null,
                    "sourceLocator": null,
                    "sourceRef": null,
                    "key": fork.get("key").cloned().unwrap_or(Value::Null),
                    "forkedFromSkillId": fork.get("forkedFromSkillId").cloned().unwrap_or(Value::Null),
                    "forkedFromCompanyId": fork.get("forkedFromCompanyId").cloned().unwrap_or(Value::Null),
                    "currentVersionId": fork.get("currentVersionId").cloned().unwrap_or(Value::Null),
                    "createdByCurrentActor": false,
                    "diverged": version_count > 1,
                    "createdAt": fork.get("createdAt").cloned().unwrap_or(Value::Null),
                    "updatedAt": fork.get("updatedAt").cloned().unwrap_or(Value::Null),
                }));
            }
            ok(json!({
                "skillId": skill_uuid.to_string(),
                "original": summarize_original(&row),
                "agentUsageCount": used_by_agents.len(),
                "usedByAgents": used_by_agents,
                "existingForks": existing_forks,
            }))
        }
        .await,
    )
}

async fn fork_skill(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, skill_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            require_company_board(&actor, company_id)?;
            let (source, source_uuid) = resolve_skill(&state, company_id, &skill_id).await?;
            let Some(object) = body.as_object() else {
                return Err(ApiError::validation("fork body must be an object"));
            };
            for key in object.keys() {
                if !["name", "slug", "sharingScope", "reassignAgentIds"]
                    .contains(&key.as_str())
                {
                    return Err(ApiError::validation(format!(
                        "unknown fork field \"{key}\""
                    )));
                }
            }
            if let Some(agents) = object.get("reassignAgentIds") {
                let count = agents.as_array().map(Vec::len).unwrap_or(usize::MAX);
                if count > 0 {
                    return Err(ApiError::validation(
                        "reassignAgentIds is deferred in the bounded skills slice; fork without reassignments",
                    ));
                }
            }
            if let Some(scope) = object.get("sharingScope").and_then(Value::as_str)
                && scope != "company"
            {
                return Err(ApiError::validation(
                    "sharingScope other than \"company\" is deferred in the bounded skills slice",
                ));
            }
            let source_name = source
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let source_slug = source
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let fork_name = match object.get("name") {
                None | Some(Value::Null) => format!("{source_name} Fork"),
                Some(Value::String(text)) if !text.trim().is_empty() => {
                    text.trim().to_owned()
                }
                Some(_) => {
                    return Err(ApiError::validation("name must be a non-empty string or null"));
                }
            };
            let mut requested_slug = match object.get("slug") {
                None | Some(Value::Null) => slugify(&format!("{source_slug}-fork")),
                Some(Value::String(text)) => slugify(text),
                Some(_) => {
                    return Err(ApiError::validation("slug must be a string or null"));
                }
            };
            if requested_slug.is_empty() {
                requested_slug = slugify(&format!("{source_slug}-fork"));
            }
            // Unique-slug pin (contract S7.2(v)): lowercase-dash plus
            // numeric suffix on collision. The store op itself
            // conflicts on a taken key, so uniquification is here.
            {
                let existing = state
                    .store
                    .list_company_skills(company_id, None)
                    .await
                    .map_err(ApiError::from)?;
                let taken: std::collections::HashSet<String> = existing
                    .iter()
                    .filter_map(|skill| skill.get("slug").and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect();
                if taken.contains(&requested_slug) {
                    let base = requested_slug.clone();
                    let mut suffix = 2u64;
                    loop {
                        let candidate = format!("{base}-{suffix}");
                        if !taken.contains(&candidate) {
                            requested_slug = candidate;
                            break;
                        }
                        suffix += 1;
                    }
                }
            }
            let forked = state
                .store
                .fork_skill_db_only(company_id, source_uuid, &fork_name, &requested_slug)
                .await
                .map_err(ApiError::from)?;
            created(json!({
                "skill": forked,
                "original": summarize_original(&source),
                "reassignments": [],
            }))
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_domain::{AdapterType, AgentRole};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::hash_agent_key;
    use crate::config::Config;

    async fn setup() -> (axum::Router, paperclip_db::Store) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        (routes().with_state(state), store)
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    fn request(method: Method, uri: &str, bearer: Option<&str>, body: Value) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json");
        if let Some(token) = bearer {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let mut req = builder.body(Body::from(body.to_string())).expect("request");
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn board_request(method: Method, uri: &str, body: Value) -> Request<Body> {
        request(method, uri, None, body)
    }

    async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    async fn seed_agent(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        raw_key: &str,
        adapter_config: Value,
    ) -> Uuid {
        let agent = store
            .create_agent(
                company_id,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &adapter_config,
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(
                agent.id,
                company_id,
                "test",
                &hash_agent_key(raw_key),
                "user-1",
            )
            .await
            .expect("agent key");
        agent.id
    }

    async fn seed_company_skill(store: &paperclip_db::Store, company_id: Uuid) -> Uuid {
        store
            .insert_company_skill(company_id, "demo-skill", "Demo Skill", "# Demo\nBody.")
            .await
            .expect("skill")
    }

    #[tokio::test]
    async fn star_idempotent_recount_and_actor_matrix() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let skill_id = seed_company_skill(&store, company.id).await;
        let agent_id = seed_agent(&store, company.id, "Worker One", "agent-key", json!({})).await;
        let uri = format!("/api/companies/{}/skills/{skill_id}/star", company.id);

        // Board star twice: idempotent, count stays 1.
        for _ in 0..2 {
            let (status, body) = send(
                router.clone(),
                board_request(Method::POST, &uri, json!(null)),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["skillId"], json!(skill_id.to_string()));
            assert_eq!(body["starred"], json!(true));
            assert_eq!(body["starCount"], json!(1), "{body}");
        }
        // Agent star: separate actor row, count 2.
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri, Some("agent-key"), json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["starCount"], json!(2), "{body}");
        let _ = agent_id;
        // Agent unstar, then board unstar: counts walk back down.
        let (status, body) = send(
            router.clone(),
            request(Method::DELETE, &uri, Some("agent-key"), json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["starred"], json!(false));
        assert_eq!(body["starCount"], json!(1), "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(Method::DELETE, &uri, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["starCount"], json!(0), "{body}");
        // Skill row projection carries the recount.
        let row = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill row");
        assert_eq!(row["starCount"], json!(0), "{row}");
    }

    #[tokio::test]
    async fn comment_parent_mutate_and_soft_delete() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let skill_id = seed_company_skill(&store, company.id).await;
        seed_agent(&store, company.id, "Author Agent", "author-key", json!({})).await;
        seed_agent(&store, company.id, "Other Agent", "other-key", json!({})).await;
        let comments_uri = format!("/api/companies/{}/skills/{skill_id}/comments", company.id);

        // Author agent creates a root comment.
        let (status, root) = send(
            router.clone(),
            request(
                Method::POST,
                &comments_uri,
                Some("author-key"),
                json!({ "body": "root note" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{root}");
        let root_id = root["id"].as_str().expect("comment id").to_owned();
        assert_eq!(root["body"], json!("root note"));
        assert!(
            root["authorAgentId"]
                .as_str()
                .is_some_and(|t| !t.is_empty())
        );

        // Board replies as a child.
        let (status, child) = send(
            router.clone(),
            board_request(
                Method::POST,
                &comments_uri,
                json!({ "body": "child note", "parentCommentId": root_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{child}");
        assert_eq!(child["parentCommentId"], json!(root_id));

        // Unknown parent -> 404.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &comments_uri,
                json!({ "body": "orphan", "parentCommentId": Uuid::new_v4().to_string() }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Empty body -> 422.
        let (status, _) = send(
            router.clone(),
            board_request(Method::POST, &comments_uri, json!({ "body": "" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // List shows both, oldest first.
        let (status, list) = send(
            router.clone(),
            board_request(Method::GET, &comments_uri, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list.as_array().expect("array").len(), 2);

        let item_uri = format!("{comments_uri}/{root_id}");
        // Other agent cannot mutate the author's comment (422 pin).
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &item_uri,
                Some("other-key"),
                json!({ "body": "hijacked" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("Only the comment author or a board user"),
            "{body}"
        );
        // Author can; board can.
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &item_uri,
                Some("author-key"),
                json!({ "body": "edited by author" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["body"], json!("edited by author"));
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &item_uri,
                json!({ "body": "edited by board" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Soft delete by board: row returns with deletedAt, list hides it.
        let (status, body) = send(
            router.clone(),
            board_request(Method::DELETE, &item_uri, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["deletedAt"].is_string(), "{body}");
        let (status, list) = send(
            router.clone(),
            board_request(Method::GET, &comments_uri, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        assert_eq!(list.as_array().expect("array").len(), 1, "{list}");
        // Deleted parent can no longer be replied to.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &comments_uri,
                json!({ "body": "too late", "parentCommentId": root_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn version_snapshot_revision_and_current_pointer() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let skill_id = seed_company_skill(&store, company.id).await;
        seed_agent(&store, company.id, "Worker", "agent-key", json!({})).await;
        let base = format!("/api/companies/{}/skills/{skill_id}", company.id);

        let (status, v1) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{base}/versions"),
                json!({ "label": "first" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{v1}");
        assert_eq!(v1["revisionNumber"], json!(1));
        assert_eq!(v1["label"], json!("first"));
        let inventory = v1["fileInventory"].as_array().expect("inventory");
        assert_eq!(inventory[0]["path"], json!("SKILL.md"));
        assert_eq!(inventory[0]["content"], json!("# Demo\nBody."));

        let (status, v2) = send(
            router.clone(),
            board_request(Method::POST, &format!("{base}/versions"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{v2}");
        assert_eq!(v2["revisionNumber"], json!(2));
        assert_eq!(v2["label"], Value::Null);

        // Current pointer moved to v2; list is newest-first.
        let row = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill row");
        assert_eq!(row["currentVersionId"], v2["id"], "{row}");
        let (status, list) = send(
            router.clone(),
            board_request(Method::GET, &format!("{base}/versions"), json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{list}");
        let list = list.as_array().expect("array");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["revisionNumber"], json!(2));

        // Get-one round-trips; unknown version 404s.
        let v1_id = v1["id"].as_str().expect("v1 id");
        let (status, got) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{base}/versions/{v1_id}"),
                json!(null),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{got}");
        assert_eq!(got["revisionNumber"], json!(1));
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{base}/versions/{}", Uuid::new_v4()),
                json!(null),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Agent create is board-only (403); deferred fields are loud 422.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("{base}/versions"),
                Some("agent-key"),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{base}/versions"),
                json!({ "sourceVersionId": v1_id }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    #[tokio::test]
    async fn fork_precheck_usage_and_db_only_fork() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let skill_id = seed_company_skill(&store, company.id).await;
        seed_agent(
            &store,
            company.id,
            "Skill User",
            "user-key",
            json!({
                "paperclipSkillSync": {
                    "desiredSkills": [
                        { "key": "demo-skill", "versionId": "v-123" },
                        "unrelated-skill"
                    ]
                }
            }),
        )
        .await;
        seed_agent(&store, company.id, "Plain Worker", "plain-key", json!({})).await;
        let base = format!("/api/companies/{}/skills/{skill_id}", company.id);

        let (status, pre) = send(
            router.clone(),
            board_request(Method::GET, &format!("{base}/fork-precheck"), json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{pre}");
        assert_eq!(pre["skillId"], json!(skill_id.to_string()));
        assert_eq!(pre["original"]["slug"], json!("demo-skill"));
        assert_eq!(pre["agentUsageCount"], json!(1), "{pre}");
        assert_eq!(pre["usedByAgents"][0]["name"], json!("Skill User"));
        assert_eq!(pre["usedByAgents"][0]["versionId"], json!("v-123"));
        assert_eq!(pre["usedByAgents"][0]["desired"], json!(true));
        assert_eq!(pre["existingForks"], json!([]));

        // Reassignments are deferred loud.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{base}/fork"),
                json!({ "reassignAgentIds": [Uuid::new_v4().to_string()] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // DB-only fork: lineage, counters, initial version.
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &format!("{base}/fork"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let fork = &body["skill"];
        assert_eq!(fork["name"], json!("Demo Skill Fork"), "{body}");
        assert_eq!(fork["slug"], json!("demo-skill-fork"), "{body}");
        assert_eq!(
            fork["key"],
            json!(format!("company/{}/demo-skill-fork", company.id))
        );
        assert_eq!(fork["forkedFromSkillId"], json!(skill_id.to_string()));
        assert_eq!(fork["forkedFromCompanyId"], json!(company.id.to_string()));
        assert_eq!(fork["markdown"], json!("# Demo\nBody."));
        assert_eq!(body["reassignments"], json!([]));
        assert_eq!(body["original"]["id"], json!(skill_id.to_string()));

        let source_row = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("source row");
        assert_eq!(source_row["forkCount"], json!(1), "{source_row}");

        // A second fork unique-slugs instead of colliding.
        let (status, body2) = send(
            router.clone(),
            board_request(Method::POST, &format!("{base}/fork"), json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body2}");
        assert_ne!(body2["skill"]["slug"], body["skill"]["slug"], "{body2}");

        // Precheck now lists both forks.
        let (status, pre) = send(
            router.clone(),
            board_request(Method::GET, &format!("{base}/fork-precheck"), json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{pre}");
        assert_eq!(
            pre["existingForks"].as_array().expect("forks").len(),
            2,
            "{pre}"
        );

        // Agent fork is board-only.
        let (status, _) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("{base}/fork"),
                Some("user-key"),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    /// Phase 11 S6.1: files READ over the version inventory with
    /// pre-version fallback, path validation, version pin, and
    /// cross-company 404. Writes stay absent (404).
    #[tokio::test]
    async fn skill_files_read_matrix() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let other = store.create_company("Other", "OTH").await.expect("other");
        let skill_id = seed_company_skill(&store, company.id).await;
        let base = format!("/api/companies/{}/skills/{skill_id}/files", company.id);

        // Pre-version fallback: SKILL.md from the row markdown.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &base, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["skillId"], json!(skill_id.to_string()));
        assert_eq!(body["versionId"], Value::Null, "{body}");
        assert_eq!(body["path"], json!("SKILL.md"));
        assert_eq!(body["kind"], json!("skill"));
        assert_eq!(body["content"], json!("# Demo\nBody."));
        assert_eq!(body["language"], json!("markdown"));
        assert_eq!(body["markdown"], json!(true));
        assert_eq!(body["editable"], json!(true));

        // Missing file in fallback inventory -> 404.
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, &format!("{base}?path=notes.md"), json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Path validation port -> 422 (traversal/absolute/drive/empty segments).
        for bad in [
            "../secret.md",
            "/etc/passwd",
            "a//b.md",
            "a/./b.md",
            "a\\b.md",
            "C:\\x.md",
            "",
        ] {
            let encoded = bad.replace('\\', "%5C");
            let (status, body) = send(
                router.clone(),
                board_request(Method::GET, &format!("{base}?path={encoded}"), json!(null)),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "path={bad:?}: {body}"
            );
        }

        // Snapshot a version; current pointer now selects its inventory.
        let (status, version) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{}/skills/{skill_id}/versions", company.id),
                json!({ "label": "v1" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{version}");
        let version_id = version["id"].as_str().expect("version id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &base, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["versionId"], json!(version_id));
        assert_eq!(body["content"], json!("# Demo\nBody."));

        // versionId pin: present selects, unknown/malformed -> 404.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{base}?versionId={version_id}"),
                json!(null),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["versionId"], json!(version_id));
        for unknown in [Uuid::new_v4().to_string(), "not-a-uuid".to_owned()] {
            let (status, _) = send(
                router.clone(),
                board_request(
                    Method::GET,
                    &format!("{base}?versionId={unknown}"),
                    json!(null),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "versionId={unknown}");
        }

        // Cross-company -> 404.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/skills/{skill_id}/files", other.id),
                json!(null),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Writes stay absent (deferred loud): PATCH/DELETE files -> 404.
        for method in [Method::PATCH, Method::DELETE] {
            let (status, _) = send(
                router.clone(),
                board_request(method, &base, json!({ "path": "SKILL.md", "content": "x" })),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
    }
}
