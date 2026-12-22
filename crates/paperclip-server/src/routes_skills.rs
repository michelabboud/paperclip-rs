//! Phase 10 S7 company-skills widening subset (contract S7.2):
//! stars and comments at full parity, bounded version snapshots
//! (list/get/create-snapshot), fork-precheck read, and DB-only
//! fork. Teams preview/install-bounded lives in `routes_catalog`.
//! Phase 12 S6a adds the skills write subset: managed create,
//! description/categories/sharingScope PATCH, and
//! inventory-aware files publish/delete (board-only; skill
//! DELETE ships board-only behind the Phase 15 W1 guarded
//! prechecks; rename ships board-only (Phase 20 B2); import
//! ships local arm + Phase 39 managed-GitHub arm (legacy
//! remote forms stay loud-deferred, E39-15).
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

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use serde_json::{Value, json};
use uuid::Uuid;

use paperclip_db::{
    MAX_GITHUB_SKILL_REF_CHARS, NewSkillSourceForPublish, PublishSourceTarget,
    is_valid_github_skill_tracking_ref, parse_github_skill_repository_url,
};

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::services::authorization::assert_skill_import_authorized;
use crate::services::skill_github_auth::{
    RECONNECT_MESSAGE, SkillScanFallback, is_denied, prefer_credential_candidate, scan_caller,
    scan_with_fallback,
};
use crate::services::skill_publish::{
    PublishServiceInput, new_skill_key, normalize_agent_url_key, publish_actor,
    publish_skill_source_scan, scan_api_error,
};
use crate::services::skill_scan::{
    GitHubRead, PackageMode, ScanError, ScanInput, ScanOptions, ScannedSkillSource,
    decode_uri_component, encode_uri_component, scan_github_skills_with_package_fallback,
};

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
        // Phase 12 S6a writes (board-only pin): managed create,
        // subset PATCH, inventory-aware files publish/delete.
        // Skill DELETE (Phase 15 W1, board-only guarded delete).
        .route("/api/companies/{cid}/skills", post(create_skill_managed))
        // Phase 24 S1 import (board-only pin; local arm only,
        // remote arms loud-deferred pending the SSRF decision).
        .route("/api/companies/{cid}/skills/import", post(import_skills))
        .route(
            "/api/companies/{cid}/skills/{skillId}",
            patch(update_skill_subset).delete(delete_skill),
        )
        // Phase 11 S6.1 files READ + Phase 12 S6a files writes.
        .route(
            "/api/companies/{cid}/skills/{skillId}/files",
            get(get_skill_file)
                .patch(patch_skill_file)
                .delete(delete_skill_file),
        )
        // W3-31 S3 tracked-source update surface.
        .route(
            "/api/companies/{cid}/skills/{skillId}/update-status",
            get(skill_update_status),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}/update-diff",
            get(skill_update_diff),
        )
        .route(
            "/api/companies/{cid}/skills/{skillId}/install-update",
            post(skill_install_update),
        )
        // Phase 20 B2 rename (board-only pin).
        .route(
            "/api/companies/{cid}/skills/{skillId}/rename",
            post(rename_skill),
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
///
/// Visibility choke point (Phase 35 E35-5.2): the row must
/// also be visible to `actor` (`assert_skill_visible`);
/// invisible answers the same 404 `Skill not found` as
/// absent. Every caller holds an actor that already passed
/// its `require_company`/board gate. Internal inventory
/// reads (`list_company_skills` at the fork-precheck/
/// inventory internals) are NOT routed through here and
/// stay unfiltered by design (E35-5 pin: they operate on
/// already-resolved rows).
async fn resolve_skill(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    reference: &str,
) -> Result<(Value, Uuid), ApiError> {
    let row = if let Ok(skill_uuid) = Uuid::parse_str(reference) {
        // Absent UUID masks identically to invisible
        // (Phase 35 MEDIUM): the store body would otherwise
        // distinguish absent from restricted.
        state
            .store
            .get_company_skill(company_id, skill_uuid)
            .await
            .map_err(|err| match err {
                paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Skill not found"),
                other => ApiError::from(other),
            })?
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
    crate::services::skill_access::assert_skill_visible(
        &state.store,
        Some(actor),
        company_id,
        &row,
    )
    .await?;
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
    let (_row, skill_uuid) = resolve_skill(state, actor, company_id, reference).await?;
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
            let (_row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
            let (_row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
            let (_row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
            let (_row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
            let (_row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
            let (_row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
            let (_row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
// Writes (Phase 12 S6a) live below the fork section.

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

/// Skill DELETE (Phase 15 W1, contract section 5.1 pin 2):
/// board-gated guarded delete. Order: `company_id_or_400` →
/// `require_company_board` → `resolve_skill` (absent 404) →
/// protected precheck 422 → usage precheck 422 → the store's
/// `delete_company_skill_guarded`, whose in-tx rechecks are
/// authoritative (a handler precheck verdict never fakes
/// success). Guard errors match explicitly BEFORE
/// `ApiError::from` (a `Conflict` mapping would wrongly
/// answer 409); message wording is upstream's
/// (`company-skills.ts:7500` / `:7505`). On success the
/// `company.skill_deleted` `{slug, name}` activity logs
/// warn-only after commit and the pre-delete row answers 200.
/// The `skills.remove` policy evaluate is NOT wired (recorded
/// divergence, section 6 W15-3).
async fn delete_skill(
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
            require_company_board(&actor, company_id)?;
            // Absent/cross-company answers the contract-pinned
            // 404 wording (upstream route: "Skill not found").
            let (row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id)
                .await
                .map_err(|err| match err {
                    ApiError::NotFound(_) => ApiError::not_found("Skill not found"),
                    other => other,
                })?;
            let name = row
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            // Protected precheck (fast path for upstream order/
            // wording; the in-tx recheck stays authoritative).
            let pins = state
                .store
                .heartbeat_skill_protected_pins(company_id)
                .await
                .map_err(ApiError::from)?;
            let protected = match pins {
                None => true,
                Some(pins) if pins.is_empty() => false,
                Some(pins) => {
                    let versions = state
                        .store
                        .list_skill_versions(company_id, skill_uuid)
                        .await
                        .map_err(ApiError::from)?;
                    versions.iter().any(|version| {
                        version
                            .get("id")
                            .and_then(Value::as_str)
                            .is_some_and(|id| pins.iter().any(|pin| pin == id))
                    })
                }
            };
            if protected {
                return Err(ApiError::validation(format!(
                    "Cannot delete skill \"{name}\" while an active or recovering run may still need it."
                )));
            }
            // Usage precheck over the company agents (sorted
            // names, upstream wording).
            let agents = state
                .store
                .list_agents(company_id)
                .await
                .map_err(ApiError::from)?;
            let mut in_use: Vec<String> = agents
                .iter()
                .filter(|agent| desired_entry_for_skill(&agent.adapter_config, &row).is_some())
                .map(|agent| agent.name.clone())
                .collect();
            in_use.sort();
            if !in_use.is_empty() {
                return Err(ApiError::validation(format!(
                    "Cannot delete skill \"{name}\" while it is still used by {}. Detach it from those agents first.",
                    in_use.join(", ")
                )));
            }
            // Guarded delete: explicit guard matching before
            // any `ApiError::from` conversion.
            let deleted = match state
                .store
                .delete_company_skill_guarded(company_id, skill_uuid)
                .await
            {
                Ok(deleted) => deleted,
                Err(paperclip_db::StoreError::SkillProtected) => {
                    return Err(ApiError::validation(format!(
                        "Cannot delete skill \"{name}\" while an active or recovering run may still need it."
                    )));
                }
                Err(paperclip_db::StoreError::SkillInUse(names)) => {
                    return Err(ApiError::validation(format!(
                        "Cannot delete skill \"{name}\" while it is still used by {}. Detach it from those agents first.",
                        names.join(", ")
                    )));
                }
                Err(paperclip_db::StoreError::NotFound(_)) => {
                    return Err(ApiError::not_found("Skill not found"));
                }
                Err(err) => return Err(ApiError::from(err)),
            };
            let slug = deleted
                .get("slug")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let deleted_name = deleted
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            log_skill_activity_async(
                &state,
                &actor,
                company_id,
                "company.skill_deleted",
                skill_uuid,
                &json!({ "slug": slug, "name": deleted_name }),
            )
            .await;
            ok(deleted)
        }
        .await,
    )
}

/// Skills rename (Phase 20 B2, board-only pin): mirrors the
/// DELETE handler order (company -> board gate -> resolve ->
/// body validation -> store op -> warn-only activity -> 200).
/// The `skills.edit` policy evaluate is NOT wired (recorded
/// divergence, contract pin 5 — same family as DELETE's
/// `skills.remove` note). Slug derivation/normalization runs
/// handler-side (pin 2 owns wire validation; the store
/// re-normalizes defensively); an un-derivable slug answers
/// the upstream managed-branch 422 string before any write,
/// so the store `InvalidData` path (500-mapped) is unreachable
/// from this route. Store `Conflict` (slug/key collision,
/// OCC) passes through as 409 message-only (no structured
/// detail carrier — recorded divergence).
async fn rename_skill(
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
            // Absent/cross-company answers the contract-pinned
            // 404 wording (upstream route: "Skill not found").
            let (_row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id)
                .await
                .map_err(|err| match err {
                    ApiError::NotFound(_) => ApiError::not_found("Skill not found"),
                    other => other,
                })?;
            let object = write_body_object(&body, &["name", "slug", "expectedVersionId"])?;
            let name = match object.get("name") {
                Some(Value::String(raw)) if raw.contains(['\r', '\n']) => {
                    return Err(ApiError::validation("Name must be a single line"));
                }
                Some(Value::String(raw)) if !raw.trim().is_empty() => raw.trim().to_owned(),
                _ => {
                    return Err(ApiError::validation(
                        "field name must be a non-empty string",
                    ));
                }
            };
            let slug_arg = match object.get("slug") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) => Some(raw.clone()),
                Some(_) => {
                    return Err(ApiError::validation("field slug must be a string"));
                }
            };
            let new_slug = slug_arg
                .as_deref()
                .map(slugify)
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    let derived = slugify(&name);
                    if derived.is_empty() {
                        None
                    } else {
                        Some(derived)
                    }
                });
            let Some(new_slug) = new_slug else {
                return Err(ApiError::validation(
                    "Skill name must contain at least one letter or number.",
                ));
            };
            let expected = opt_expected_version(object)?;
            let result = match state
                .store
                .rename_company_skill(company_id, skill_uuid, &name, Some(&new_slug), expected)
                .await
            {
                Ok(result) => result,
                Err(paperclip_db::StoreError::NotFound(_)) => {
                    return Err(ApiError::not_found("Skill not found"));
                }
                Err(err) => return Err(ApiError::from(err)),
            };
            let skill = result.get("skill").cloned().unwrap_or(Value::Null);
            let changed = result.get("previousName") != skill.get("name")
                || result.get("previousSlug") != skill.get("slug")
                || result.get("previousKey") != skill.get("key");
            if changed {
                let reassigned_agent_ids: Vec<Value> = result
                    .get("reassignments")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.get("agentId").cloned())
                            .collect()
                    })
                    .unwrap_or_default();
                log_skill_activity_async(
                    &state,
                    &actor,
                    company_id,
                    "company.skill_renamed",
                    skill_uuid,
                    &json!({
                        "previousName": result.get("previousName").cloned().unwrap_or(Value::Null),
                        "previousSlug": result.get("previousSlug").cloned().unwrap_or(Value::Null),
                        "previousKey": result.get("previousKey").cloned().unwrap_or(Value::Null),
                        "name": skill.get("name").cloned().unwrap_or(Value::Null),
                        "slug": skill.get("slug").cloned().unwrap_or(Value::Null),
                        "key": skill.get("key").cloned().unwrap_or(Value::Null),
                        "reassignedAgentIds": reassigned_agent_ids,
                    }),
                )
                .await;
            }
            ok(result)
        }
        .await,
    )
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
            let (row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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

// -- writes subset (Phase 12 contract S6a) -----------------------------------
//
// Board-only pin (`require_company_board`); the D7 policy gate
// is NOT wired (D12-3). Managed-DB only: no folder/fork/
// idempotency/icon fields — those (and `public_link`) answer
// 422 loud instead of being silently dropped. Files writes
// publish a new inventory-aware version; ingest validation
// (path, caps, collisions, canonical base64, executable
// gating) runs handler-side over EVERY candidate entry
// before the store publish op.

const SKILL_FILE_MAX_BYTES: usize = 100 * 1024 * 1024;
const SKILL_FILE_MAX_COUNT: usize = 10_000;

fn write_body_object<'a>(
    body: &'a Value,
    allowed: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, ApiError> {
    let Some(object) = body.as_object() else {
        return Err(ApiError::validation("request body must be an object"));
    };
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::validation(format!("unknown field: {key}")));
        }
    }
    Ok(object)
}

fn parse_categories_field(value: &Value) -> Result<Vec<String>, ApiError> {
    let Some(items) = value.as_array() else {
        return Err(ApiError::validation("field categories must be an array"));
    };
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(ApiError::validation(
                "field categories must contain only strings",
            ));
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(ApiError::validation(
                "field categories must contain only non-empty strings",
            ));
        }
        if seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_owned());
        }
    }
    Ok(out)
}

/// Phase 28 E28-6 public_link guard (upstream
/// `company-skills.ts:4624` update / `:4202` fork): a skill
/// carrying `accessSourceId` (JS truthiness: non-null,
/// non-empty string) can never be published through a public
/// link. Checked BEFORE the standing 422s so restricted rows
/// answer the verbatim 403; unrestricted `public_link` falls
/// through to those 422s. The upstream `:4679`
/// `createLocalSkill` fork-source branch has NO Rust
/// correspondence (create has no `forkedFromSkillId`
/// allowlist and lands NULL) — nothing ships for it (E28-6c).
const PUBLIC_LINK_PROJECT_SKILL_FORBIDDEN: &str =
    "Project skills cannot be published through a public link.";

fn check_public_link_project_guard(row: &Value, raw_scope: Option<&Value>) -> Result<(), ApiError> {
    let restricted = row
        .get("accessSourceId")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty());
    if restricted && matches!(raw_scope, Some(Value::String(scope)) if scope == "public_link") {
        return Err(ApiError::forbidden(PUBLIC_LINK_PROJECT_SKILL_FORBIDDEN));
    }
    Ok(())
}

/// `private`/`company` only in the bounded slice: `public_link`
/// needs a public-share substrate and answers 422 loud.
fn parse_sharing_scope_field(value: &Value) -> Result<String, ApiError> {
    match value {
        Value::String(text) if text == "private" || text == "company" => Ok(text.clone()),
        Value::String(text) if text == "public_link" => Err(ApiError::validation(
            "sharingScope public_link is not supported in the bounded skills slice",
        )),
        _ => Err(ApiError::validation(
            "field sharingScope must be private or company",
        )),
    }
}

/// Optional nullable text field capped at `max` chars; blank
/// normalizes to null (upstream `normalizeStoreText`).
fn opt_capped_text(
    object: &serde_json::Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            if raw.chars().count() > max {
                return Err(ApiError::validation(format!(
                    "field {key} must be at most {max} characters"
                )));
            }
            let trimmed = raw.trim();
            Ok(if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            })
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a string"
        ))),
    }
}

async fn log_skill_activity_async(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    skill_id: Uuid,
    details: &Value,
) {
    let Ok((kind, actor_id)) = actor_identity(actor) else {
        return;
    };
    let agent_id = if kind == "agent" {
        Uuid::parse_str(&actor_id).ok()
    } else {
        None
    };
    let run_id = match actor {
        Actor::Agent { run_id, .. } => *run_id,
        _ => None,
    };
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            kind,
            &actor_id,
            action,
            "company_skill",
            &skill_id.to_string(),
            agent_id,
            run_id,
            details,
        )
        .await
    {
        tracing::warn!(%err, "skill activity log failed");
    }
}

async fn create_skill_managed(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    into_response(
        async {
            require_company_board(&actor, company_id)?;
            let object = write_body_object(
                &body,
                &[
                    "name",
                    "slug",
                    "description",
                    "markdown",
                    "categories",
                    "sharingScope",
                    "folderId",
                ],
            )?;
            let name = match object.get("name") {
                Some(Value::String(raw)) if !raw.trim().is_empty() => raw.trim().to_owned(),
                _ => {
                    return Err(ApiError::validation(
                        "field name must be a non-empty string",
                    ));
                }
            };
            let slug_raw = opt_capped_text(object, "slug", 200)?;
            let slug = slugify(slug_raw.as_deref().unwrap_or(&name));
            let slug = if slug.is_empty() {
                "skill".to_owned()
            } else {
                slug
            };
            let description = opt_capped_text(object, "description", 2000)?;
            let markdown = match object.get("markdown") {
                None | Some(Value::Null) => None,
                Some(Value::String(raw)) if !raw.trim().is_empty() => Some(raw.clone()),
                Some(Value::String(_)) => None,
                Some(_) => {
                    return Err(ApiError::validation("field markdown must be a string"));
                }
            };
            let markdown = markdown.unwrap_or_else(|| {
                let description_line = description
                    .clone()
                    .unwrap_or_else(|| "Describe what this skill does.".to_owned());
                format!("---\nname: {name}\n---\n\n# {name}\n\n{description_line}\n")
            });
            let categories = match object.get("categories") {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => parse_categories_field(value)?,
            };
            // E28-6c (recorded loud, nothing ships): upstream
            // `createLocalSkill`'s fork-source public_link guard
            // (`:4679`) has no correspondence here — this create
            // has no `forkedFromSkillId` allowlist (422 above via
            // the strict body) and every row lands with NULL
            // `access_source_id`.
            let sharing_scope = match object.get("sharingScope") {
                None | Some(Value::Null) => "company".to_owned(),
                Some(value) => parse_sharing_scope_field(value)?,
            };
            // P07a: optional folder attachment. The folder must
            // exist in this company as a skill folder and must
            // not be (or descend from) the bundled system folder.
            let folder_id: Option<Uuid> = match object.get("folderId") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => {
                    let folder_uuid = Uuid::parse_str(text)
                        .map_err(|_| ApiError::validation("field folderId must be a UUID"))?;
                    match state.store.get_folder(company_id, folder_uuid).await? {
                        Some(folder) if folder.kind == "skill" => {
                            if folder.system_key.as_deref() == Some("bundled")
                                || folder.path.starts_with("bundled/")
                            {
                                return Err(ApiError::forbidden("Bundled folders are read-only"));
                            }
                            Some(folder_uuid)
                        }
                        _ => return Err(ApiError::not_found("Skill folder not found")),
                    }
                }
                Some(_) => {
                    return Err(ApiError::validation(
                        "field folderId must be a UUID or null",
                    ));
                }
            };
            let key = format!("company/{company_id}/{slug}");
            let input = json!({
                "key": key,
                "slug": slug,
                "name": name,
                "description": description,
                "markdown": markdown,
                "categories": categories,
                "sharingScope": sharing_scope,
                "folderId": folder_id.map(|id| id.to_string()),
            });
            let row = state
                .store
                .create_company_skill_managed(company_id, &input)
                .await
                .map_err(ApiError::from)?;
            let skill_uuid = row
                .get("id")
                .and_then(Value::as_str)
                .and_then(|text| Uuid::parse_str(text).ok())
                .ok_or_else(|| ApiError::internal("skill row without id"))?;
            log_skill_activity_async(
                &state,
                &actor,
                company_id,
                "company.skill_created",
                skill_uuid,
                &json!({
                    "slug": row.get("slug").cloned().unwrap_or(Value::Null),
                    "name": row.get("name").cloned().unwrap_or(Value::Null),
                    "description": row.get("description").cloned().unwrap_or(Value::Null),
                    "versionId": row.get("currentVersionId").cloned().unwrap_or(Value::Null),
                }),
            )
            .await;
            created(row)
        }
        .await,
    )
}

async fn update_skill_subset(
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
            let (row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
            let object = write_body_object(&body, &["description", "categories", "sharingScope"])?;
            let mut patch = serde_json::Map::new();
            if object.contains_key("description") {
                let description = opt_capped_text(object, "description", 2000)?;
                patch.insert("description".to_owned(), json!(description));
            }
            if object.contains_key("categories") {
                let value = object.get("categories").expect("checked contains");
                if value.is_null() {
                    return Err(ApiError::validation("field categories must be an array"));
                }
                let categories = parse_categories_field(value)?;
                patch.insert("categories".to_owned(), json!(categories));
            }
            if object.contains_key("sharingScope") {
                let value = object.get("sharingScope").expect("checked contains");
                // E28-6a: restricted + public_link answers the
                // verbatim 403 before the standing 422 below.
                check_public_link_project_guard(&row, Some(value))?;
                let scope = parse_sharing_scope_field(value)?;
                patch.insert("sharingScope".to_owned(), json!(scope));
            }
            let row = state
                .store
                .update_company_skill_subset(company_id, skill_uuid, &Value::Object(patch))
                .await
                .map_err(ApiError::from)?;
            log_skill_activity_async(
                &state,
                &actor,
                company_id,
                "company.skill_updated",
                skill_uuid,
                &json!({
                    "slug": row.get("slug").cloned().unwrap_or(Value::Null),
                    "categories": row.get("categories").cloned().unwrap_or(Value::Null),
                    "sharingScope": row.get("sharingScope").cloned().unwrap_or(Value::Null),
                }),
            )
            .await;
            ok(row)
        }
        .await,
    )
}

/// Current inventory for writes: the current version's
/// `fileInventory`, or the single-file markdown fallback for
/// pre-version rows (same partition as the GET read).
async fn current_skill_inventory(
    state: &AppState,
    company_id: Uuid,
    row: &Value,
    skill_uuid: Uuid,
) -> Result<(Option<Uuid>, Vec<Value>), ApiError> {
    match row.get("currentVersionId").and_then(Value::as_str) {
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
            Ok((Some(version_uuid), inventory))
        }
        _ => {
            let markdown = row
                .get("markdown")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Ok((
                None,
                vec![json!({
                    "path": "SKILL.md",
                    "kind": "skill",
                    "content": markdown,
                })],
            ))
        }
    }
}

/// Port of the visible upstream `classifyInventoryKind` arms
/// (`company-skills.ts:759`): skill/scripts/references/assets/
/// markdown, else asset for common binary extensions or other.
fn classify_inventory_kind(file_path: &str) -> &'static str {
    let normalized = file_path.to_lowercase();
    let file_name = normalized.rsplit('/').next().unwrap_or(&normalized);
    if file_name == "skill.md" {
        return "skill";
    }
    if ["ttf", "otf", "woff", "woff2", "eot"]
        .iter()
        .any(|ext| file_name.ends_with(&format!(".{ext}")))
    {
        return "asset";
    }
    if normalized.starts_with("scripts/")
        || ["sh", "js", "mjs", "cjs", "ts", "py", "rb", "bash"]
            .iter()
            .any(|ext| file_name.ends_with(&format!(".{ext}")))
    {
        return "script";
    }
    if normalized.starts_with("references/") {
        return "reference";
    }
    if normalized.starts_with("assets/")
        || ["png", "jpg", "jpeg", "gif", "svg"]
            .iter()
            .any(|ext| file_name.ends_with(&format!(".{ext}")))
    {
        return "asset";
    }
    if file_name.ends_with(".md") {
        return "markdown";
    }
    "other"
}

fn entry_byte_len(entry: &Value) -> usize {
    let content = entry.get("content").and_then(Value::as_str).unwrap_or("");
    if entry.get("encoding").and_then(Value::as_str) == Some("base64") {
        use base64::Engine;
        match base64::engine::general_purpose::STANDARD.decode(content) {
            Ok(bytes) => bytes.len(),
            Err(_) => content.len(),
        }
    } else {
        content.len()
    }
}

/// Ingest validation over EVERY candidate entry: snapshot
/// path, per-file byte cap, count cap, normalized (exact, post
/// snapshot-validation) collision reject.
fn validate_candidate_inventory(entries: &[Value]) -> Result<(), ApiError> {
    if entries.len() > SKILL_FILE_MAX_COUNT {
        return Err(ApiError::validation(format!(
            "skill file inventory exceeds {SKILL_FILE_MAX_COUNT} files"
        )));
    }
    let mut seen = std::collections::HashSet::new();
    for entry in entries {
        let path = entry
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::validation("Invalid skill file path"))?;
        assert_skill_snapshot_path(path)?;
        if entry_byte_len(entry) > SKILL_FILE_MAX_BYTES {
            return Err(ApiError::validation(format!(
                "skill file \"{path}\" exceeds the 100 MiB cap"
            )));
        }
        if !seen.insert(path.to_owned()) {
            return Err(ApiError::validation(format!(
                "duplicate skill file path \"{path}\""
            )));
        }
    }
    Ok(())
}

fn opt_expected_version(object: &serde_json::Map<String, Value>) -> Result<Option<Uuid>, ApiError> {
    match object.get("expectedVersionId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => Uuid::parse_str(raw.trim())
            .map(Some)
            .map_err(|_| ApiError::validation("field expectedVersionId must be a UUID")),
        Some(_) => Err(ApiError::validation(
            "field expectedVersionId must be a UUID",
        )),
    }
}

async fn patch_skill_file(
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
            let (row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
            let object = write_body_object(
                &body,
                &[
                    "path",
                    "content",
                    "encoding",
                    "executable",
                    "expectedVersionId",
                    "idempotencyKey",
                ],
            )?;
            if object.get("idempotencyKey").is_some_and(|v| !v.is_null()) {
                return Err(ApiError::validation(
                    "idempotencyKey is not supported in the bounded skills slice",
                ));
            }
            let path = match object.get("path") {
                Some(Value::String(raw)) if !raw.is_empty() => raw.clone(),
                _ => {
                    return Err(ApiError::validation(
                        "field path must be a non-empty string",
                    ));
                }
            };
            assert_skill_snapshot_path(&path)?;
            let content = match object.get("content") {
                Some(Value::String(raw)) => raw.clone(),
                _ => {
                    return Err(ApiError::validation("field content must be a string"));
                }
            };
            let encoding = match object.get("encoding") {
                None | Some(Value::Null) => "utf8",
                Some(Value::String(text)) if text == "utf8" => "utf8",
                Some(Value::String(text)) if text == "base64" => "base64",
                Some(_) => {
                    return Err(ApiError::validation(
                        "field encoding must be utf8 or base64",
                    ));
                }
            };
            let executable_field = match object.get("executable") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(flag)) => Some(*flag),
                Some(_) => {
                    return Err(ApiError::validation("field executable must be a boolean"));
                }
            };
            if executable_field == Some(true) {
                return Err(ApiError::validation(
                    "executable files are not supported in the bounded skills slice",
                ));
            }
            let expected_version_id = opt_expected_version(object)?;
            if path == "SKILL.md" && encoding == "base64" {
                return Err(ApiError::validation("SKILL.md must be UTF-8 text."));
            }
            if encoding == "base64" {
                use base64::Engine;
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(&content)
                    .map_err(|_| {
                        ApiError::validation("Binary files must use canonical base64 encoding.")
                    })?;
                if base64::engine::general_purpose::STANDARD.encode(&decoded) != content {
                    return Err(ApiError::validation(
                        "Binary files must use canonical base64 encoding.",
                    ));
                }
            }
            let (_version_id, inventory) =
                current_skill_inventory(&state, company_id, &row, skill_uuid).await?;
            let previous = inventory
                .iter()
                .find(|item| item.get("path").and_then(Value::as_str) == Some(path.as_str()));
            let executable = match executable_field {
                Some(flag) => flag,
                None => previous
                    .and_then(|item| item.get("executable"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            let mut updated = json!({
                "path": path,
                "kind": classify_inventory_kind(&path),
                "content": content,
            });
            if encoding == "base64" {
                updated["encoding"] = json!("base64");
            }
            if executable {
                updated["executable"] = json!(true);
            }
            let mut candidate: Vec<Value> = inventory
                .iter()
                .filter(|item| item.get("path").and_then(Value::as_str) != Some(path.as_str()))
                .cloned()
                .collect();
            candidate.push(updated.clone());
            validate_candidate_inventory(&candidate)?;
            let (kind, actor_id) = actor_identity(&actor)?;
            // Store publish op: entry upsert + new revision +
            // current flip; SKILL.md markdown sync derives
            // from the entry content store-side.
            let version = state
                .store
                .publish_skill_file_version(
                    company_id,
                    skill_uuid,
                    &path,
                    Some(&updated),
                    expected_version_id,
                    None,
                    kind,
                    &actor_id,
                )
                .await
                .map_err(ApiError::from)?;
            let new_version_id = version.get("id").and_then(Value::as_str).map(str::to_owned);
            log_skill_activity_async(
                &state,
                &actor,
                company_id,
                "company.skill_file_updated",
                skill_uuid,
                &json!({
                    "path": path,
                    "markdown": path == "SKILL.md",
                    "versionId": new_version_id.clone().map(Value::String).unwrap_or(Value::Null),
                }),
            )
            .await;
            let is_base64 = encoding == "base64";
            let mut detail = serde_json::Map::new();
            detail.insert("skillId".into(), json!(skill_uuid.to_string()));
            detail.insert(
                "versionId".into(),
                new_version_id.map(Value::String).unwrap_or(Value::Null),
            );
            detail.insert("path".into(), json!(path));
            detail.insert(
                "kind".into(),
                updated
                    .get("kind")
                    .cloned()
                    .unwrap_or_else(|| json!("skill")),
            );
            detail.insert("content".into(), json!(content));
            if is_base64 {
                detail.insert("encoding".into(), json!("base64"));
            }
            if executable {
                detail.insert("executable".into(), json!(true));
            }
            detail.insert(
                "language".into(),
                if is_base64 {
                    Value::Null
                } else {
                    infer_language_from_path(&path)
                        .map(|lang| json!(lang))
                        .unwrap_or(Value::Null)
                },
            );
            detail.insert(
                "markdown".into(),
                json!(!is_base64 && is_markdown_path(&path)),
            );
            detail.insert("editable".into(), json!(!is_base64));
            ok(Value::Object(detail))
        }
        .await,
    )
}

async fn delete_skill_file(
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
            let (row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
            let object = write_body_object(&body, &["path", "target", "expectedVersionId"])?;
            let path = match object.get("path") {
                Some(Value::String(raw)) if !raw.is_empty() => raw.clone(),
                _ => {
                    return Err(ApiError::validation(
                        "field path must be a non-empty string",
                    ));
                }
            };
            assert_skill_snapshot_path(&path)?;
            let target = match object.get("target") {
                Some(Value::String(text)) if text == "file" || text == "folder" => text.clone(),
                _ => {
                    return Err(ApiError::validation("field target must be file or folder"));
                }
            };
            let expected_version_id = opt_expected_version(object)?;
            let (_version_id, inventory) =
                current_skill_inventory(&state, company_id, &row, skill_uuid).await?;
            let matches = |item: &Value| {
                let item_path = item.get("path").and_then(Value::as_str).unwrap_or_default();
                if target == "folder" {
                    item_path.starts_with(&format!("{path}/"))
                } else {
                    item_path == path
                }
            };
            let deleted_paths: Vec<String> = inventory
                .iter()
                .filter(|item| matches(item))
                .filter_map(|item| item.get("path").and_then(Value::as_str).map(str::to_owned))
                .collect();
            if deleted_paths.is_empty() {
                return Err(ApiError::not_found(if target == "folder" {
                    "Skill folder not found"
                } else {
                    "Skill file not found"
                }));
            }
            if deleted_paths.iter().any(|p| p == "SKILL.md") {
                return Err(ApiError::validation("SKILL.md cannot be deleted."));
            }
            let candidate: Vec<Value> = inventory
                .iter()
                .filter(|item| !matches(item))
                .cloned()
                .collect();
            validate_candidate_inventory(&candidate)?;
            let (kind, actor_id) = actor_identity(&actor)?;
            let label = format!(
                "Deleted {path}{}",
                if target == "folder" { "/" } else { "" }
            );
            // Store delete is single-path per publish; a folder
            // delete publishes once per matched file (OCC bound
            // to the first publish only).
            let mut new_version_id: Option<String> = None;
            for (index, deleted_path) in deleted_paths.iter().enumerate() {
                let version = state
                    .store
                    .publish_skill_file_version(
                        company_id,
                        skill_uuid,
                        deleted_path,
                        None,
                        if index == 0 {
                            expected_version_id
                        } else {
                            None
                        },
                        Some(&label),
                        kind,
                        &actor_id,
                    )
                    .await
                    .map_err(ApiError::from)?;
                new_version_id = version.get("id").and_then(Value::as_str).map(str::to_owned);
            }
            log_skill_activity_async(
                &state,
                &actor,
                company_id,
                "company.skill_file_deleted",
                skill_uuid,
                &json!({
                    "path": path,
                    "target": target,
                    "deletedPaths": deleted_paths,
                    "versionId": new_version_id.clone().map(Value::String).unwrap_or(Value::Null),
                }),
            )
            .await;
            ok(json!({
                "skillId": skill_uuid.to_string(),
                "path": path,
                "target": target,
                "deletedPaths": deleted_paths,
                "versionId": new_version_id.map(Value::String).unwrap_or(Value::Null),
            }))
        }
        .await,
    )
}

// -- fork precheck + DB-only fork (contract S7.2(iv)(v)) -----------------------

/// Upstream `summarizeOriginalSkill` shape
/// (`company-skills.ts:2872`): source fields copy the row
/// (post-0048 rows carry real values; legacy NULL rows project
/// null). `sourceRef` stays null — no column exists (E24-7).
fn summarize_original(row: &Value) -> Value {
    json!({
        "id": row.get("id").cloned().unwrap_or(Value::Null),
        "name": row.get("name").cloned().unwrap_or(Value::Null),
        "slug": row.get("slug").cloned().unwrap_or(Value::Null),
        "sourceType": row.get("sourceType").cloned().unwrap_or(Value::Null),
        "sourceLocator": row.get("sourceLocator").cloned().unwrap_or(Value::Null),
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
    let source_key = source
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source_slug = source
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let source_id = source.get("id").and_then(Value::as_str).unwrap_or_default();
    // Single matcher lives in the db crate (Phase 15 W1 pin 3):
    // the guarded delete matches in-tx there, this wrapper
    // delegates with the source identity extracted from the row.
    paperclip_db::desired_entry_for_skill_config(agent_config, source_key, source_slug, source_id)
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
            let (row, skill_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
                    "sourceType": fork.get("sourceType").cloned().unwrap_or(Value::Null),
                    "sourceLocator": fork.get("sourceLocator").cloned().unwrap_or(Value::Null),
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
            let (source, source_uuid) = resolve_skill(&state, &actor, company_id, &skill_id).await?;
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
            // E28-6b: restricted source + public_link answers
            // the verbatim 403 before the generic non-company
            // 422 below.
            check_public_link_project_guard(&source, object.get("sharingScope"))?;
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

// -- import (Phase 24 S1, contract §12-S; local arm only) ------

/// Pinned loud-deferral string for every REMOTE arm (owner SSRF
/// decision pending; §12-S — never fetch).
const REMOTE_IMPORT_DEFERRED: &str =
    "Remote skill import is deferred pending the owner SSRF decision";

// Allow percent-encoded GitHub URLs for repository paths up to the scan path
// limit while bounding the work to split and decode an import URL.
const MAX_MANAGED_GITHUB_URL_BYTES: usize = 64 * 1024;

/// Reserved namespace prefix (upstream `assertImportedSkillKeyAllowed`,
/// `company-skills.ts:329`): only bundled sources may import under it.
const RESERVED_IMPORTED_KEY_PREFIX: &str = "paperclipai/paperclip/";

enum ImportArm {
    Local {
        resolved: String,
        requested_slug: Option<String>,
    },
    /// Managed GitHub arm (E39-15): direct `https://github.com/`
    /// URLs (normalized) and bare 2-seg `org/repo` key-forms
    /// proceed to the scan+publish glue. `resolved` always
    /// starts `https://github.com/`.
    ManagedGitHub {
        resolved: String,
        requested_slug: Option<String>,
    },
    /// Legacy remote forms (skills.sh, 3-seg key-forms,
    /// non-github https hosts, single-file `.md` URLs): the
    /// loud `REMOTE_IMPORT_DEFERRED` 422 stands (E39-15).
    DeferredRemote,
}

fn is_key_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Lowercased scheme of a `scheme://` prefix
/// (`/^[a-z][a-z0-9+.-]*:\/\//i` parity), else `None`.
fn scheme_prefix(source: &str) -> Option<String> {
    let (scheme, _rest) = source.split_once("://")?;
    let mut chars = scheme.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return None,
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-')) {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

fn is_skills_sh_url(source: &str) -> bool {
    // ^https?://(?:www\.)?skills\.sh/<seg>/<seg>[/<seg>]$
    let lower = source.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    else {
        return false;
    };
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let Some(path) = rest.strip_prefix("skills.sh/") else {
        return false;
    };
    let segments: Vec<&str> = path.split('/').collect();
    (segments.len() == 2 || segments.len() == 3) && segments.iter().all(|s| is_key_segment(s))
}

/// Quote-aware tokenization (upstream `extractCommandTokens`
/// parity for realistic inputs): runs split on whitespace,
/// quoted spans keep their inner text.
fn extract_command_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;
    for ch in raw.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
                in_token = true;
            }
            None if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            None => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

/// `npx skills add <src> [--skill <slug>|--skill=<slug>]`
/// unwrap (upstream `parseSkillImportSourceInput` parity).
fn unwrap_npx_skills_add(trimmed: &str) -> Option<(String, Option<String>)> {
    let mut words = trimmed.split_whitespace();
    let lower_word = |word: Option<&str>| word.map(str::to_ascii_lowercase);
    if lower_word(words.next()).as_deref() != Some("npx")
        || lower_word(words.next()).as_deref() != Some("skills")
        || lower_word(words.next()).as_deref() != Some("add")
    {
        return None;
    }
    let tokens = extract_command_tokens(trimmed);
    let add_index = tokens.iter().position(|token| token == "add")?;
    if add_index == 0 || !tokens[add_index - 1].eq_ignore_ascii_case("skills") {
        return None;
    }
    let source = tokens.get(add_index + 1).cloned().unwrap_or_default();
    let mut requested: Option<String> = None;
    let mut index = add_index + 2;
    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--skill" {
            requested = tokens.get(index + 1).cloned();
            index += 2;
            continue;
        }
        if let Some(value) = token.strip_prefix("--skill=") {
            requested = Some(value.to_owned());
        }
        index += 1;
    }
    Some((source, requested))
}

/// Arm detection (§12-S order, E39-15 fork): trim/empty ⇒
/// 422; npx unwrap; skills.sh ⇒ deferred; non-https
/// `scheme://` ⇒ 422 HTTPS; `https://` ⇒ credentials/query/
/// fragment 422, then managed-GitHub (normalized: bare
/// host, owner/repo lowercased, suffix
/// case kept) vs deferred (other hosts, `.md` single-file,
/// <2 segments); bare 2-seg key-form ⇒ managed; 3-seg
/// key-form ⇒ deferred; else LOCAL unchanged.
fn classify_import_source(raw: &str) -> Result<ImportArm, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::validation("Skill source is required."));
    }
    let (source, requested_skill) = match unwrap_npx_skills_add(trimmed) {
        Some((src, slug)) => (src, slug),
        None => (trimmed.to_owned(), None),
    };
    let normalized = source.trim().to_owned();
    if normalized.is_empty() {
        return Err(ApiError::validation("Skill source is required."));
    }
    if is_skills_sh_url(&normalized) {
        return Ok(ImportArm::DeferredRemote);
    }
    if let Some(scheme) = scheme_prefix(&normalized) {
        if scheme != "https" {
            return Err(ApiError::validation("Remote skill sources must use HTTPS"));
        }
        // `scheme://` is present by construction.
        let rest = normalized
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or("");
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) => (authority, path),
            None => (rest, ""),
        };
        if authority.contains('@') || rest.contains('?') || rest.contains('#') {
            return Err(ApiError::validation(
                "Remote skill source URLs cannot include credentials, query parameters, or fragments.",
            ));
        }
        let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
        let is_github_host =
            host.eq_ignore_ascii_case("github.com") || host.eq_ignore_ascii_case("www.github.com");
        if !is_github_host {
            return Ok(ImportArm::DeferredRemote);
        }
        if !(port.is_empty() || port == "443") || normalized.len() > MAX_MANAGED_GITHUB_URL_BYTES {
            return Err(ApiError::validation("Invalid remote skill source URL."));
        }
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let is_single_file_md = segments.last().is_some_and(|s| s.ends_with(".md"));
        if segments.len() >= 2 && !is_single_file_md {
            let owner = segments[0].to_ascii_lowercase();
            let repo = segments[1].to_ascii_lowercase();
            let mut resolved = format!("https://github.com/{owner}/{repo}");
            for segment in &segments[2..] {
                resolved.push('/');
                resolved.push_str(segment);
            }
            return Ok(ImportArm::ManagedGitHub {
                resolved,
                requested_slug: requested_skill.as_deref().and_then(normalize_agent_url_key),
            });
        }
        return Ok(ImportArm::DeferredRemote);
    }
    let segments: Vec<&str> = normalized.split('/').collect();
    if segments.len() == 2 && segments.iter().all(|s| is_key_segment(s)) {
        // Bare `org/repo`: the ONLY managed key-form
        // (E39-15); resolvedSource keeps the typed case.
        return Ok(ImportArm::ManagedGitHub {
            resolved: format!("https://github.com/{normalized}"),
            requested_slug: requested_skill.as_deref().and_then(normalize_agent_url_key),
        });
    }
    if segments.len() == 3 && segments.iter().all(|s| is_key_segment(s)) {
        // 3-seg key-forms are skills.sh-shaped: deferred.
        return Ok(ImportArm::DeferredRemote);
    }
    Ok(ImportArm::Local {
        resolved: normalized,
        requested_slug: requested_skill
            .as_deref()
            .and_then(paperclip_db::normalize_skill_slug_segment),
    })
}

/// Scalar frontmatter surface (§12-S): top-level scalars, one
/// nested level under `metadata:`, and `metadata.paperclip.*`.
struct SkillFrontmatter {
    top: HashMap<String, String>,
    metadata: HashMap<String, String>,
    paperclip: HashMap<String, String>,
}

fn fm_scalar(map: &HashMap<String, String>, key: &str) -> Option<String> {
    map.get(key).and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_owned())
        }
    })
}

fn fm_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        let first = trimmed.chars().next().unwrap_or_default();
        let last = trimmed.chars().last().unwrap_or_default();
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return trimmed[1..trimmed.len() - 1].to_owned();
        }
    }
    match trimmed.find(" #") {
        Some(index) => trimmed[..index].trim_end().to_owned(),
        None => trimmed.to_owned(),
    }
}

/// NEW never-error scalar parser (do NOT reuse
/// `parse_agent_frontmatter`, which loud-errors): no/unclosed
/// fence ⇒ empty frontmatter (upstream `parseFrontmatterMarkdown`
/// parity). Lines that are not `key: value` are ignored.
fn parse_skill_frontmatter(markdown: &str) -> SkillFrontmatter {
    let mut out = SkillFrontmatter {
        top: HashMap::new(),
        metadata: HashMap::new(),
        paperclip: HashMap::new(),
    };
    let normalized = markdown.replace("\r\n", "\n");
    let Some(rest) = normalized.strip_prefix("---\n") else {
        return out;
    };
    let Some(end) = rest.find("\n---\n") else {
        return out;
    };
    let block = &rest[..end];
    let mut in_metadata = false;
    let mut metadata_indent = 0usize;
    let mut in_paperclip = false;
    let mut paperclip_indent = 0usize;
    for raw_line in block.lines() {
        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key_raw, value_raw)) = line.split_once(':') else {
            continue;
        };
        let key = key_raw.trim();
        if key.is_empty() {
            continue;
        }
        let value = fm_yaml_scalar(value_raw);
        if indent == 0 || (in_paperclip && indent <= paperclip_indent) {
            in_paperclip = false;
        }
        if value.trim().is_empty() {
            // Section opener (or empty scalar): only `metadata:`
            // at top level and `paperclip:` under it open a
            // tracked section.
            if indent == 0 {
                in_metadata = key == "metadata";
                metadata_indent = indent;
                in_paperclip = false;
            } else if in_metadata && key == "paperclip" && indent > metadata_indent {
                in_paperclip = true;
                paperclip_indent = indent;
            }
            continue;
        }
        if indent == 0 {
            out.top.insert(key.to_owned(), value);
            in_metadata = false;
            in_paperclip = false;
        } else if in_paperclip && indent > paperclip_indent {
            out.paperclip.insert(key.to_owned(), value);
        } else if in_metadata && indent > metadata_indent {
            if let Some(dotted) = key.strip_prefix("paperclip.") {
                out.paperclip.insert(dotted.to_owned(), value);
            } else {
                out.metadata.insert(key.to_owned(), value);
            }
        }
    }
    out
}

fn sha256_hex_first10(value: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(value.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..10].to_owned()
}

/// Upstream `buildSkillRuntimeName` (`company-skills.ts:653-656`
/// over `hashSkillValue` `:601-603`): `paperclipai/paperclip/`
/// keys keep the bare slug; every other key gets
/// `{slug}--{sha256(key)[0:10]}`. Derivation only — no
/// `__runtime__` materialization needed (contract E27-4).
fn build_skill_runtime_name(key: &str, slug: &str) -> String {
    if key.starts_with("paperclipai/paperclip/") {
        slug.to_owned()
    } else {
        format!("{slug}--{}", sha256_hex_first10(key))
    }
}

struct LocalSkillCandidate {
    slug: String,
    name: String,
    description: Option<String>,
    key: String,
    locator: String,
    metadata_json: String,
    markdown: String,
    /// Phase 28 E28-7: frontmatter `metadata.accessSourceId`
    /// (missing/blank ⇒ `None`; no existence validation).
    access_source_id: Option<String>,
}

fn build_local_candidate(
    markdown: &str,
    fallback_slug: &str,
    locator: &std::path::Path,
) -> LocalSkillCandidate {
    let frontmatter = parse_skill_frontmatter(markdown);
    let slug = fm_scalar(&frontmatter.top, "slug")
        .and_then(|value| paperclip_db::normalize_skill_slug_segment(&value))
        .or_else(|| {
            fm_scalar(&frontmatter.top, "name")
                .and_then(|value| paperclip_db::normalize_skill_slug_segment(&value))
        })
        .or_else(|| paperclip_db::normalize_skill_slug_segment(fallback_slug))
        .unwrap_or_else(|| "skill".to_owned());
    let name = fm_scalar(&frontmatter.top, "name").unwrap_or_else(|| slug.clone());
    let description = fm_scalar(&frontmatter.top, "description");
    // Explicit-key precedence (§12-S), each candidate via
    // `normalize_skill_key`; first that normalizes wins.
    let key_candidates = [
        fm_scalar(&frontmatter.top, "key"),
        fm_scalar(&frontmatter.top, "skillKey"),
        fm_scalar(&frontmatter.metadata, "skillKey"),
        fm_scalar(&frontmatter.metadata, "canonicalKey"),
        fm_scalar(&frontmatter.metadata, "paperclipSkillKey"),
        fm_scalar(&frontmatter.paperclip, "skillKey"),
        fm_scalar(&frontmatter.paperclip, "key"),
    ];
    let locator_text = locator.to_string_lossy().into_owned();
    let key = key_candidates
        .into_iter()
        .flatten()
        .find_map(|value| paperclip_db::normalize_skill_key(&value))
        .unwrap_or_else(|| format!("local/{}/{}", sha256_hex_first10(&locator_text), slug));
    // Stored metadata (§12-S): skillKey first, then the
    // frontmatter metadata scalars, sourceKind last.
    let mut metadata = serde_json::Map::new();
    metadata.insert("skillKey".to_owned(), Value::String(key.clone()));
    let mut meta_keys: Vec<&String> = frontmatter.metadata.keys().collect();
    meta_keys.sort();
    for meta_key in meta_keys {
        if let Some(value) = frontmatter.metadata.get(meta_key) {
            metadata.insert(meta_key.clone(), Value::String(value.clone()));
        }
    }
    metadata.insert(
        "sourceKind".to_owned(),
        Value::String("local_path".to_owned()),
    );
    LocalSkillCandidate {
        slug,
        name,
        description,
        key,
        locator: locator_text,
        metadata_json: Value::Object(metadata).to_string(),
        markdown: markdown.to_owned(),
        access_source_id: fm_scalar(&frontmatter.metadata, "accessSourceId"),
    }
}

fn absolute_lexical(source: &str) -> std::path::PathBuf {
    use std::path::Component;

    let path = std::path::Path::new(source);
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    // Lexical normalization (upstream `path.resolve` parity):
    // collapse `.`/`..`/duplicate separators without touching the
    // filesystem — symlinks stay unresolved, as in Node.
    let mut out = std::path::PathBuf::new();
    for component in joined.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

fn walk_skill_files(
    dir: &std::path::Path,
    out: &mut Vec<std::path::PathBuf>,
) -> Result<(), ApiError> {
    let read = std::fs::read_dir(dir)
        .map_err(|_| ApiError::internal("failed to read skill source directory"))?;
    let mut entries: Vec<std::fs::DirEntry> = Vec::new();
    for entry in read {
        let entry =
            entry.map_err(|_| ApiError::internal("failed to read skill source directory"))?;
        entries.push(entry);
    }
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" || name == "node_modules" {
            continue;
        }
        let file_type = entry
            .file_type()
            .map_err(|_| ApiError::internal("failed to read skill source directory"))?;
        if file_type.is_dir() {
            walk_skill_files(&entry.path(), out)?;
        } else if file_type.is_file() {
            out.push(entry.path());
        }
    }
    Ok(())
}

/// Local arm (§12-S; upstream `readLocalSkillImports` parity,
/// std::fs only). The Phase-25 boundary gate
/// (`assert_local_import_source_allowed`) runs BEFORE this
/// reader in the handler; the lexical missing-path error
/// below stays untouched under the gate (contract E25-1).
fn read_local_candidates(resolved: &str) -> Result<Vec<LocalSkillCandidate>, ApiError> {
    let abs = absolute_lexical(resolved);
    let meta = std::fs::metadata(&abs).map_err(|_| {
        ApiError::validation(format!("Skill source path does not exist: {resolved}"))
    })?;
    if meta.is_file() {
        let markdown = std::fs::read_to_string(&abs)
            .map_err(|_| ApiError::internal("failed to read skill source file"))?;
        let source_dir = abs
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::path::PathBuf::from("/"));
        let fallback = source_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Ok(vec![build_local_candidate(
            &markdown,
            &fallback,
            &source_dir,
        )]);
    }
    if !meta.is_dir() {
        return Err(ApiError::internal(
            "skill source path is not a file or directory",
        ));
    }
    let mut files = Vec::new();
    walk_skill_files(&abs, &mut files)?;
    let skill_files: Vec<std::path::PathBuf> = files
        .into_iter()
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("SKILL.md"))
        })
        .collect();
    if skill_files.is_empty() {
        return Err(ApiError::validation(
            "No SKILL.md files were found in the provided path.",
        ));
    }
    let mut out = Vec::new();
    for skill_file in skill_files {
        let markdown = std::fs::read_to_string(&skill_file)
            .map_err(|_| ApiError::internal("failed to read skill source file"))?;
        let skill_dir = skill_file
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| abs.clone());
        let fallback = skill_dir
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.push(build_local_candidate(&markdown, &fallback, &skill_dir));
    }
    Ok(out)
}

/// Bespoke gate error bodies (contract E25-7; upstream
/// hoisting in `error-handler.ts`): `{error, code, details}`
/// plus `remediation` on the boundary denial. `ApiError`
/// stays `{error}`-only elsewhere — no change there.
fn gate_error_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

fn source_unavailable_response() -> Response {
    gate_error_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({
            "error": "Local skill source is not available",
            "code": "skill_source_validation_failed",
            "details": { "code": "skill_source_validation_failed" },
        }),
    )
}

fn package_cache_response() -> Response {
    gate_error_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({
            "error": "Skill package caches cannot be imported as local sources. Fork the installed skill to retain its access restrictions.",
            "code": "skill_package_cache_import_denied",
            "details": { "code": "skill_package_cache_import_denied" },
        }),
    )
}

fn provenance_response() -> Response {
    gate_error_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({
            "error": "Project-derived skill files cannot be imported as a company-wide local source. Fork the installed skill to retain project access.",
            "code": "skill_project_provenance_required",
            "details": { "code": "skill_project_provenance_required" },
        }),
    )
}

fn workspace_boundary_response() -> Response {
    gate_error_response(
        StatusCode::FORBIDDEN,
        json!({
            "error": "Local skill source is outside approved company workspace roots",
            "code": "skill_workspace_boundary_denied",
            "remediation": "Import from a configured Paperclip workspace or the company managed-skill directory.",
            "details": {
                "code": "skill_workspace_boundary_denied",
                "remediation": "Import from a configured Paperclip workspace or the company managed-skill directory.",
            },
        }),
    )
}

/// Upstream `sanitizeFriendlyPathSegment` (`home-paths.ts:58-65`
/// over `[^a-zA-Z0-9._-]+` `:3`): trim, empty ⇒ fallback; each
/// run of disallowed chars ⇒ `-`; strip edge dashes; empty ⇒
/// fallback.
fn sanitize_friendly_path_segment(value: Option<&str>, fallback: &str) -> String {
    let trimmed = value.map(str::trim).unwrap_or_default();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut in_run = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    let stripped = out.trim_matches('-');
    if stripped.is_empty() {
        fallback.to_owned()
    } else {
        stripped.to_owned()
    }
}

/// `<paperclip_home>/instances/<instance_id>` (upstream
/// `resolvePaperclipInstanceRoot`, `shared/home-paths.ts:30-35`;
/// Rust home default is the server's own, `config.rs` doc).
fn instance_root(config: &crate::config::Config) -> std::path::PathBuf {
    config
        .paperclip_home
        .join("instances")
        .join(&config.instance_id)
}

/// Company managed skills root (upstream
/// `resolveManagedSkillsRoot`, `company-skills.ts:2478-2480`).
fn managed_skills_root(config: &crate::config::Config, company_id: Uuid) -> std::path::PathBuf {
    instance_root(config)
        .join("skills")
        .join(company_id.to_string())
}

/// Upstream `deriveRepoNameFromRepoUrl` (`projects.ts:278-289`):
/// non-blank trimmed URL ⇒ last non-empty pathname segment sans
/// trailing `.git` (case-insensitive); parse failure ⇒ `None`.
/// Hand-rolled WHATWG pathname extraction (no url crate).
fn derive_repo_name_from_repo_url(repo_url: Option<&str>) -> Option<String> {
    let raw = repo_url?.trim();
    if raw.is_empty() {
        return None;
    }
    let valid_scheme = |scheme: &str| {
        scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    };
    let path_part: &str = match raw.split_once("://") {
        Some((scheme, rest)) if valid_scheme(scheme) => {
            let start = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            if start == rest.len() || rest.as_bytes()[start] != b'/' {
                return None;
            }
            &rest[start..]
        }
        _ => {
            let (scheme, rest) = raw.split_once(':')?;
            if !valid_scheme(scheme) {
                return None;
            }
            rest
        }
    };
    let end = path_part.find(['?', '#']).unwrap_or(path_part.len());
    let cleaned = path_part[..end].trim_end_matches('/');
    let last = cleaned.split('/').rfind(|s| !s.is_empty())?;
    let name = if last.len() >= 4 && last[last.len() - 4..].eq_ignore_ascii_case(".git") {
        &last[..last.len() - 4]
    } else {
        last
    };
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// Server-derived managed project checkout dir (upstream
/// `resolveManagedProjectWorkspaceDir`, `home-paths.ts:77-94`):
/// `<instanceRoot>/projects/<san company>/<san project>/<san repo>`.
fn managed_project_folder(
    config: &crate::config::Config,
    company_id: Uuid,
    project_id: Uuid,
    repo_name: Option<&str>,
) -> std::path::PathBuf {
    instance_root(config)
        .join("projects")
        .join(sanitize_friendly_path_segment(
            Some(&company_id.to_string()),
            "company",
        ))
        .join(sanitize_friendly_path_segment(
            Some(&project_id.to_string()),
            "project",
        ))
        .join(sanitize_friendly_path_segment(repo_name, "_default"))
}

/// Upstream `normalizeSourceLocatorDirectory`
/// (`company-skills.ts:2426-2430`): `path.resolve` parity via
/// `absolute_lexical`, then basename `skill.md`
/// (case-insensitive) ⇒ dirname. The caller applies the
/// `source_type ∈ {local_path, catalog}` predicate (`:3074`).
fn normalize_source_locator_directory(source_locator: Option<&str>) -> Option<std::path::PathBuf> {
    let locator = source_locator.filter(|s| !s.is_empty())?;
    let resolved = absolute_lexical(locator);
    let is_skill_md = resolved
        .file_name()
        .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("skill.md"));
    if is_skill_md {
        resolved.parent().map(std::path::Path::to_path_buf)
    } else {
        Some(resolved)
    }
}

/// Phase-25 G1 boundary gate (contract §4.1 + §12 E25-6/E25-7;
/// upstream `assertLocalImportSourceAllowed`
/// `company-skills.ts:3039-3067`): realpath availability →
/// `__packages__` cache exclusion → approved roots (managed
/// skills root + every non-blank workspace cwd + every
/// project's derived managed folder), each root realpathed
/// with failures dropped, equal-or-under allowed; then the
/// Phase-27 provenance half (`:3068-3086`, contract §12
/// E27-2/E27-4/E27-7): restricted rows (`access_source_id`
/// set, migration 0050) whose protected roots
/// (`__versions__/<id>`, runtime-materialized,
/// source-locator directory) overlap the source in either
/// direction deny — invisible under the board bound
/// (Phase 35 E35-7: `visible_source_ids` for the importing
/// actor) ⇒ 404 `Skill not found` (upstream `assertSkill`
/// throws first), visible ⇒ 422 provenance verbatim.
/// E25-2 discharged for gate+substrate; manual-create and
/// `importFromUrl` producers stay BLOCKED loud (E35-12/
/// E35-13, scan/publish substrate absent).
async fn assert_local_import_source_allowed(
    store: &paperclip_db::Store,
    config: &crate::config::Config,
    actor: &Actor,
    company_id: Uuid,
    resolved: &str,
) -> Result<(), Response> {
    let source_real = std::fs::canonicalize(absolute_lexical(resolved))
        .map_err(|_| source_unavailable_response())?;
    let managed_root = managed_skills_root(config, company_id);
    // Cache exclusion, ported verbatim from
    // `skill-local-import-boundary.ts:11-22`: no-op when the
    // managed root fails realpath; deny when either direction
    // contains vs `<managed>/__packages__` (lexical + canonical
    // roots) — ancestor imports denied too.
    if let Ok(managed_canon) = std::fs::canonicalize(&managed_root) {
        let reserved = managed_canon.join("__packages__");
        let canonical_root = std::fs::canonicalize(&reserved).unwrap_or_else(|_| reserved.clone());
        let denied = [reserved, canonical_root]
            .iter()
            .any(|root| source_real.starts_with(root) || root.starts_with(&source_real));
        if denied {
            return Err(package_cache_response());
        }
    }
    let workspace_rows = store
        .list_project_workspace_roots(company_id)
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    let projects = store
        .list_projects(company_id)
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    let mut configured: Vec<std::path::PathBuf> = vec![managed_root.clone()];
    for row in &workspace_rows {
        if let Some(cwd) = row.cwd.as_deref().filter(|c| !c.trim().is_empty()) {
            configured.push(std::path::PathBuf::from(cwd));
        }
    }
    for project in &projects {
        // Rows arrive ordered primary-first per project
        // (E25-6 SQL), so the first row is the primary
        // workspace (`pickPrimaryWorkspace`, `projects.ts:320-328`).
        let primary = workspace_rows.iter().find(|r| r.project_id == project.id);
        let repo_name = primary.and_then(|r| derive_repo_name_from_repo_url(r.repo_url.as_deref()));
        configured.push(managed_project_folder(
            config,
            company_id,
            project.id,
            repo_name.as_deref(),
        ));
    }
    let allowed = configured.iter().any(|root| {
        std::fs::canonicalize(absolute_lexical(&root.to_string_lossy()))
            .is_ok_and(|canon| source_real.starts_with(&canon))
    });
    if !allowed {
        return Err(workspace_boundary_response());
    }
    // Provenance half (contract §12 E27-7; upstream
    // `:3068-3086`): scan restricted rows in id order —
    // first overlap wins. Board visibility bound (Phase 35
    // E35-7, superseding the Phase-27 company-scope-only
    // bound): visible iff the skill's `access_source_id`
    // is in `visible_source_ids` for the importing board
    // actor — company-scope stamps always; projects-scope
    // stamps exactly when the actor can `project:read` ≥1
    // bound project; orphaned/cross-company/unparseable
    // ids invisible (fail closed). Upstream asserts skill
    // visibility BEFORE the 422 throw, so invisible ⇒ 404
    // `Skill not found`, visible ⇒ 422 verbatim; this fn
    // returns `Result<(), Response>`, never remapped.
    let restricted = store
        .list_restricted_company_skills(company_id)
        .await
        .map_err(|e| ApiError::from(e).into_response())?;
    if restricted.is_empty() {
        return Ok(());
    }
    let visible_ids =
        crate::services::skill_access::visible_source_ids(store, Some(actor), company_id)
            .await
            .map_err(|e| ApiError::from(e).into_response())?;
    // `Some(actor)` never yields the unrestricted sentinel.
    let visible_ids = visible_ids.unwrap_or_default();
    for skill in &restricted {
        let mut protected_roots = vec![
            managed_root.join("__versions__").join(skill.id.to_string()),
            managed_root
                .join("__runtime__")
                .join(build_skill_runtime_name(&skill.key, &skill.slug)),
        ];
        if matches!(skill.source_type.as_deref(), Some("local_path" | "catalog"))
            && let Some(root) = normalize_source_locator_directory(skill.source_locator.as_deref())
        {
            protected_roots.push(root);
        }
        let overlaps = protected_roots.iter().any(|root| {
            std::fs::canonicalize(absolute_lexical(&root.to_string_lossy())).is_ok_and(|canon| {
                source_real == canon
                    || source_real.starts_with(&canon)
                    || canon.starts_with(&source_real)
            })
        });
        if !overlaps {
            continue;
        }
        let visible =
            Uuid::parse_str(&skill.access_source_id).is_ok_and(|id| visible_ids.contains(&id));
        if !visible {
            return Err(ApiError::not_found("Skill not found").into_response());
        }
        return Err(provenance_response());
    }
    Ok(())
}

/// Selection defaults (E39-18): prefix containment over
/// the scan candidates, then the npx slug filter —
/// normalized candidate name OR the RAW parent path
/// segment (second-to-last) equals the slug.
fn managed_selection(
    scan: &ScannedSkillSource,
    prefix: &str,
    slug: &Option<String>,
) -> Vec<String> {
    scan.candidates
        .iter()
        .filter(|candidate| {
            let prefix_ok = prefix.is_empty()
                || candidate.path == prefix
                || candidate.path.starts_with(&format!("{prefix}/"));
            let slug_ok = match slug {
                None => true,
                Some(wanted) => {
                    let segments: Vec<&str> = candidate.path.split('/').collect();
                    let parent = if segments.len() >= 2 {
                        Some(segments[segments.len() - 2])
                    } else {
                        None
                    };
                    normalize_agent_url_key(&candidate.name).as_deref() == Some(wanted.as_str())
                        || parent == Some(wanted.as_str())
                }
            };
            prefix_ok && slug_ok
        })
        .map(|candidate| candidate.path.clone())
        .collect()
}

/// Phase 41 E41-13 scan driver for the managed arm:
/// resolved candidates present → the E41-8 fallback loop
/// over a fresh copy of the SAME lazy descriptors;
/// absent (fake-assigned slot) → today's slot scan
/// exactly. GAP-FIX F5: `chosen_first` (the credential
/// `(connection_id, grant_id)` pair that actually succeeded
/// in the probe or the previous scan; Phase 43 E43-10 pair-exact)
/// rotates to the front while keeping `Anonymous` last so a
/// rescan does not re-pay denied + force-refresh attempts on
/// earlier credential candidates (upstream `candidates()`
/// chosen-first sort). Returns the scan plus the CHOSEN
/// reader ids (E41-14 set-on-success-only).
#[allow(clippy::too_many_arguments)]
async fn managed_scan(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    resolved: &Option<crate::routes_skill_sources::ResolvedCandidates>,
    input: ScanInput,
    options: &ScanOptions,
    chosen_first: Option<(&str, Option<&str>)>,
) -> Result<(ScannedSkillSource, Option<String>, Option<String>), ApiError> {
    match resolved {
        Some((provider, stored)) => {
            let caller = scan_caller(actor, company_id);
            let ctx = SkillScanFallback {
                store: &state.store,
                provider,
                shared: &state.skill_scan_shared,
                base_url: &state.config.github_api_base_url,
                caller: &caller,
                actor,
            };
            let mut candidates = stored.clone();
            if let Some((connection, grant)) = chosen_first {
                prefer_credential_candidate(&mut candidates, Some(connection), grant);
            }
            let audit = std::sync::Arc::clone(&state.skill_scan.audit);
            scan_with_fallback(
                &ctx,
                candidates,
                |reader: std::sync::Arc<dyn GitHubRead>| {
                    let scan_input = ScanInput {
                        package_mode: input.package_mode,
                        repository_url: input.repository_url.clone(),
                        tracking_ref: input.tracking_ref.clone(),
                        commit_sha: input.commit_sha.clone(),
                        only_skill_path: input.only_skill_path.clone(),
                    };
                    let audit = std::sync::Arc::clone(&audit);
                    let options = options.clone();
                    async move {
                        scan_github_skills_with_package_fallback(
                            &scan_input,
                            &*reader,
                            &*audit,
                            &options,
                        )
                        .await
                    }
                },
            )
            .await
            .map_err(scan_api_error)
        }
        None => {
            let scan = scan_github_skills_with_package_fallback(
                &input,
                &*state.skill_scan.github,
                &*state.skill_scan.audit,
                options,
            )
            .await
            .map_err(scan_api_error)?;
            let connection_id = scan.connection_id.clone();
            let grant_id = state.skill_scan.github.grant_id().map(str::to_owned);
            Ok((scan, connection_id, grant_id))
        }
    }
}

/// Managed GitHub import arm (E39-16..E39-20; upstream
/// `importFromUrl`, `skill-sources.ts:463-505`): route
/// authorize → URL parse + longest-ref probe → service
/// authorize → fallback scan → visible dedup → selection
/// (+ pinned rescan) → union → per-skill authorize →
/// one-tx publish → 201 `{imported, warnings}` rebuilt
/// post-publish. Phase 41 (E41-13): the production path
/// resolves lazy candidate descriptors ONCE before the
/// probe loop, probes through the candidate fallthrough
/// loop (GAP-FIX F1), and scans via the E41-8 loop.
/// The successful scan supplies the credential stamp (E41-14).
async fn import_managed_github(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    resolved: &str,
    requested_slug: Option<String>,
) -> JsonResult {
    let (publish_actor_value, audit_actor_type, audit_actor_id) = publish_actor(actor, company_id)?;
    // (a) Route-stage authorize (E39-19): resource from the
    // normalized resolved source WITH its suffix.
    assert_skill_import_authorized(
        &state.store,
        actor,
        company_id,
        "skills.import",
        &json!({"sourceType": "git", "sourceLocator": resolved}),
    )
    .await?;
    // E39-16 parse: segments percent-decoded (malformed
    // `%` ⇒ 422; the upstream crash shapes are not
    // replicated).
    let path = resolved
        .strip_prefix("https://github.com/")
        .ok_or_else(|| ApiError::validation("Invalid remote skill source URL."))?;
    let mut parts: Vec<String> = Vec::new();
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        parts.push(
            decode_uri_component(segment)
                .ok_or_else(|| ApiError::validation("Invalid remote skill source URL."))?,
        );
    }
    if parts.len() < 2 {
        return Err(ApiError::validation("Invalid remote skill source URL."));
    }
    // Check the charset before building a URL from decoded segments. Use the
    // scan parser to strip .git once and validate the resulting path segments.
    if !is_key_segment(&parts[0]) || !is_key_segment(&parts[1]) {
        return Err(ApiError::validation("Invalid remote skill source URL."));
    }
    let repository_input =
        format!("https://github.com/{}/{}", parts[0], parts[1]).to_ascii_lowercase();
    let repository = parse_github_skill_repository_url(&repository_input)
        .ok_or_else(|| ApiError::validation("Invalid remote skill source URL."))?;
    let repository_url = repository.repository_url;
    let options = ScanOptions::default();
    // Phase 41 E41-13: resolve ONCE before the ref-probe
    // loop (the managed request carries no pinned
    // connection — body is `source` only — so board
    // enumeration + anonymous-last, E41-6). Fake-assigned
    // slots resolve nothing and keep the slot path.
    let resolved_candidates: Option<crate::routes_skill_sources::ResolvedCandidates> =
        if crate::routes_skill_sources::skill_scan_resolved(state) {
            Some(
                crate::routes_skill_sources::resolve_candidates(state, actor, company_id, None)
                    .await?,
            )
        } else {
            None
        };
    // GAP-FIX F1 probe fallthrough (upstream `read()` via
    // `authorized()`, `skill-source-github-access.ts:56-91`):
    // probes ride the SAME candidate loop as the scan — for
    // each ref length (longest first) candidates are tried
    // in order; a resolution failure or denied outcome
    // advances to the next candidate, a 404 left as the
    // loop's last error advances to the next ref length,
    // and any other error aborts. Each probe attempt reserves
    // quota before resolving credentials and rechecks live
    // fences. The successful candidate rotates first for the scan.
    let mut probe_chosen: Option<(String, Option<String>)> = None;
    let mut tracking_ref: Option<String> = None;
    let mut prefix = String::new();
    if parts.len() > 2 {
        if parts[2] != "tree" && parts[2] != "blob" {
            return Err(ApiError::validation(
                "Use a GitHub repository, folder, or SKILL.md URL.",
            ));
        }
        let suffix = &parts[3..];
        let mut resolved_ref: Option<(String, String)> = None;
        // Every further segment only lengthens the candidate. Bound the
        // number and size of probes before joining or encoding any ref.
        let mut chars = 0;
        let ref_candidates = suffix
            .iter()
            .take_while(|segment| {
                chars += segment.chars().count() + 1;
                chars - 1 <= MAX_GITHUB_SKILL_REF_CHARS
            })
            .count();
        match &resolved_candidates {
            Some((provider, descriptors)) => {
                if descriptors.is_empty() {
                    return Err(scan_api_error(ScanError::Unprocessable(
                        RECONNECT_MESSAGE.to_string(),
                    )));
                }
                let caller = scan_caller(actor, company_id);
                let ctx = SkillScanFallback {
                    store: &state.store,
                    provider,
                    shared: &state.skill_scan_shared,
                    base_url: &state.config.github_api_base_url,
                    caller: &caller,
                    actor,
                };
                let mut skipped = vec![false; descriptors.len()];
                'refs: for count in (1..=ref_candidates).rev() {
                    let candidate = suffix[..count].join("/");
                    if !is_valid_github_skill_tracking_ref(&candidate) {
                        continue;
                    }
                    let probe_path = format!(
                        "/repos/{}/commits/{}",
                        repository.full_name,
                        encode_uri_component(&candidate)
                    );
                    let mut last_error: Option<ScanError> = None;
                    for (descriptor, skip) in descriptors.iter().zip(&mut skipped) {
                        if *skip {
                            continue;
                        }
                        // GAP-FIX probe force-retry (upstream
                        // `authorized()` per-candidate retry):
                        // a denied outcome on a board
                        // connection candidate re-resolves
                        // fresh once and re-probes, mirroring
                        // `scan_with_fallback`.
                        let mut refreshed = false;
                        'attempt: loop {
                            let (attempt, resolved) = ctx
                                .resolve_attempt(descriptor)
                                .await
                                .map_err(scan_api_error)?;
                            let resolved = match resolved {
                                Ok(Some(reader)) => reader,
                                Ok(None) => {
                                    *skip = true;
                                    break 'attempt;
                                }
                                Err(err) => {
                                    *skip = true;
                                    last_error = Some(err);
                                    break 'attempt;
                                }
                            };
                            match attempt
                                .run(resolved.reader.api_path(&probe_path, &options.cancel))
                                .await
                            {
                                Ok(_) => {
                                    resolved_ref =
                                        Some((candidate.clone(), suffix[count..].join("/")));
                                    probe_chosen = resolved
                                        .connection_id
                                        .map(|connection| (connection, resolved.grant_id));
                                    break 'refs;
                                }
                                Err(err) if err.status() == Some(404) => {
                                    last_error = Some(err);
                                    break 'attempt;
                                }
                                Err(err) if is_denied(&err) => {
                                    let retry = !refreshed
                                        && crate::services::skill_github_auth::is_refreshable(&err)
                                        && resolved.connection_id.is_some();
                                    last_error = Some(err);
                                    if retry {
                                        refreshed = true;
                                        continue 'attempt;
                                    }
                                    break 'attempt;
                                }
                                Err(err) => return Err(scan_api_error(err)),
                            }
                        }
                    }
                    match last_error {
                        None => continue,
                        Some(err) if err.status() == Some(404) => continue,
                        Some(err) => return Err(scan_api_error(err)),
                    }
                }
            }
            None => {
                let probe_reader: std::sync::Arc<dyn GitHubRead> =
                    std::sync::Arc::clone(&state.skill_scan.github);
                for count in (1..=ref_candidates).rev() {
                    let candidate = suffix[..count].join("/");
                    if !is_valid_github_skill_tracking_ref(&candidate) {
                        continue;
                    }
                    let probe_path = format!(
                        "/repos/{}/commits/{}",
                        repository.full_name,
                        encode_uri_component(&candidate)
                    );
                    match probe_reader.api_path(&probe_path, &options.cancel).await {
                        Ok(_) => {
                            resolved_ref = Some((candidate, suffix[count..].join("/")));
                            break;
                        }
                        Err(err) if err.status() == Some(404) => continue,
                        Err(err) => return Err(scan_api_error(err)),
                    }
                }
            }
        }
        let Some((candidate, found_prefix)) = resolved_ref else {
            return Err(ApiError::validation(
                "GitHub branch or commit was not found.",
            ));
        };
        tracking_ref = Some(candidate);
        prefix = found_prefix;
    }
    // (b) Service-stage authorize (E39-19) before the scan.
    assert_skill_import_authorized(
        &state.store,
        actor,
        company_id,
        "skills.import",
        &json!({"sourceType": "git", "sourceLocator": repository_url}),
    )
    .await?;
    let (mut scan, mut chosen_connection_id, mut chosen_grant_id) = managed_scan(
        state,
        actor,
        company_id,
        &resolved_candidates,
        ScanInput {
            package_mode: None,
            repository_url: repository_input.clone(),
            tracking_ref,
            commit_sha: None,
            only_skill_path: None,
        },
        &options,
        probe_chosen
            .as_ref()
            .map(|(connection, grant)| (connection.as_str(), grant.as_deref())),
    )
    .await?;
    // E39-17 dedup pre-read over the VISIBLE sources only.
    let visible =
        crate::services::skill_access::visible_source_ids(&state.store, Some(actor), company_id)
            .await
            .map_err(ApiError::from)?;
    let all_sources = state
        .store
        .list_nonremoved_company_skill_sources(company_id)
        .await
        .map_err(ApiError::from)?;
    let visible_sources: Vec<_> = all_sources
        .iter()
        .filter(|row| visible.as_ref().is_none_or(|ids| ids.contains(&row.id)))
        .collect();
    let lower_url = repository_url.to_lowercase();
    let existing = visible_sources
        .iter()
        .find(|row| {
            row.repository_url
                .as_deref()
                .is_some_and(|url| url.to_lowercase() == lower_url)
                && (row.tracking_ref.as_deref() == Some(scan.tracking_ref.as_str())
                    || (scan.tracking_ref == scan.default_branch
                        && row.tracking_ref.as_deref() == Some("HEAD")))
        })
        .copied();
    // E39-18 rescan rule: repository-mode or projects-scope
    // matches rescan pinned; selection recomputes from the
    // SECOND scan's candidates.
    if existing
        .is_some_and(|row| row.package_mode == "repository" || row.access_scope == "projects")
    {
        // Rescan over the SAME resolved candidates with the
        // first scan's chosen reader rotated first (F5); the
        // stamp follows the rescan's chosen reader.
        let (rescanned, conn, grant) = managed_scan(
            state,
            actor,
            company_id,
            &resolved_candidates,
            ScanInput {
                package_mode: Some(PackageMode::Repository),
                repository_url: repository_input,
                tracking_ref: Some(scan.tracking_ref.clone()),
                commit_sha: Some(scan.commit_sha.clone()),
                only_skill_path: None,
            },
            &options,
            chosen_connection_id
                .as_deref()
                .map(|connection| (connection, chosen_grant_id.as_deref())),
        )
        .await?;
        scan = rescanned;
        chosen_connection_id = conn;
        chosen_grant_id = grant;
    }
    let new_selected = managed_selection(&scan, &prefix, &requested_slug);
    if new_selected.is_empty() {
        return Err(ApiError::validation(
            "No matching SKILL.md files were found in this repository.",
        ));
    }
    // E39-19 target + union. Existing: prev `selected` paths
    // (entries path order) then the new selection,
    // dedup-preserve-first; excluded folders from the
    // stored row (tolerant parse). Lease token is never
    // fabricated — `None` CASes against a stored NULL.
    let source_locator = existing
        .and_then(|row| row.repository_url.as_deref())
        .unwrap_or(&scan.repository_url);
    let skill_visibility = visible.map_or(
        crate::services::skill_access::SkillVisibility::Unrestricted,
        crate::services::skill_access::SkillVisibility::VisibleIds,
    );
    let mut installed_by_path = HashMap::new();
    let (target, source_id, revision, selected_paths, excluded_folders) = match existing {
        Some(row) => {
            // Like upstream importFromUrl, a re-import saves a selection.
            assert_skill_import_authorized(
                &state.store,
                actor,
                company_id,
                "skills.edit",
                &json!({"sourceType": "git", "sourceLocator": source_locator}),
            )
            .await?;
            let prev_entries = state
                .store
                .list_skill_source_entries(company_id, row.id)
                .await
                .map_err(ApiError::from)?;
            let mut union: Vec<String> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for entry in &prev_entries {
                if entry.get("selection").and_then(Value::as_str) == Some("selected")
                    && let Some(path) = entry.get("path").and_then(Value::as_str)
                    && seen.insert(path.to_string())
                {
                    union.push(path.to_string());
                }
            }
            for path in &new_selected {
                if seen.insert(path.clone()) {
                    union.push(path.clone());
                }
            }
            let valid_candidates: HashSet<&str> = scan
                .skills
                .iter()
                .filter(|candidate| candidate.error.is_none())
                .map(|candidate| candidate.path.as_str())
                .collect();
            for entry in &prev_entries {
                let (Some(path), Some(skill_id)) = (
                    entry.get("path").and_then(Value::as_str),
                    entry
                        .get("skillId")
                        .and_then(Value::as_str)
                        .and_then(|id| Uuid::parse_str(id).ok()),
                ) else {
                    continue;
                };
                let was_selected =
                    entry.get("selection").and_then(Value::as_str) == Some("selected");
                let is_selected = seen.contains(path);
                let will_write = is_selected && valid_candidates.contains(path);
                if was_selected == is_selected && !will_write {
                    continue;
                }
                let skill = match state.store.get_company_skill(company_id, skill_id).await {
                    Ok(skill) => skill,
                    Err(paperclip_db::StoreError::NotFound(_)) => continue,
                    Err(err) => return Err(ApiError::from(err)),
                };
                if !crate::services::skill_access::skill_visible(&skill_visibility, &skill) {
                    return Err(ApiError::not_found("Skill not found"));
                }
                let resource = json!({
                    "sourceType": "git",
                    "sourceLocator": source_locator,
                    "skillId": skill_id,
                    "skillKey": skill["key"],
                });
                if was_selected != is_selected {
                    assert_skill_import_authorized(
                        &state.store,
                        actor,
                        company_id,
                        "skills.edit",
                        &resource,
                    )
                    .await?;
                }
                installed_by_path.insert(path.to_owned(), resource);
            }
            let excluded = serde_json::from_str::<Value>(&row.excluded_folders)
                .ok()
                .filter(|value| value.is_array())
                .and_then(|value| value.as_array().cloned())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.as_str().map(str::to_owned))
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default();
            (
                PublishSourceTarget::Existing {
                    source_id: row.id,
                    expected_revision: row.revision,
                    expected_lease_token: None,
                },
                row.id,
                row.revision,
                union,
                excluded,
            )
        }
        None => {
            let source_id = Uuid::new_v4();
            let package_mode = match scan.package_mode {
                Some(PackageMode::Repository) => "repository",
                _ => "skills",
            };
            (
                PublishSourceTarget::Insert(NewSkillSourceForPublish {
                    id: source_id,
                    repository_id: Some(scan.repository_id.clone()),
                    repository_url: scan.repository_url.clone(),
                    full_name: scan.full_name.clone(),
                    package_mode: package_mode.to_string(),
                    tracking_ref: scan.tracking_ref.clone(),
                    connection_id: chosen_connection_id,
                    access_scope: "company".to_string(),
                    import_new_skills: true,
                    refresh_user_id: Some(audit_actor_id.clone()),
                    refresh_agent_id: None,
                    refresh_local_trusted: matches!(
                        actor,
                        Actor::Board {
                            source: BoardSource::LocalImplicit,
                            ..
                        }
                    ),
                    refresh_grant_id: chosen_grant_id.clone(),
                }),
                source_id,
                0,
                new_selected.clone(),
                Vec::new(),
            )
        }
    };
    // Authorize every candidate that publication can install or update,
    // including previously selected paths outside the newly requested subset.
    let selected_set: HashSet<&str> = selected_paths.iter().map(String::as_str).collect();
    for skill in scan
        .skills
        .iter()
        .filter(|skill| selected_set.contains(skill.path.as_str()) && skill.error.is_none())
    {
        if let Some(resource) = installed_by_path.get(&skill.path) {
            assert_skill_import_authorized(
                &state.store,
                actor,
                company_id,
                "skills.update",
                resource,
            )
            .await?;
        } else {
            let skill_key = new_skill_key(
                &scan.repository_id,
                source_id,
                revision,
                &skill.path,
                &skill.name,
            );
            assert_skill_import_authorized(
                &state.store,
                actor,
                company_id,
                "skills.import",
                &json!({
                    "sourceType": "git",
                    "sourceLocator": source_locator,
                    "skillKey": skill_key,
                }),
            )
            .await?;
        }
    }
    let outcome = publish_skill_source_scan(
        &state.store,
        PublishServiceInput {
            company_id,
            target,
            scan,
            selected_paths,
            excluded_folders,
            selection_reviewed: true,
            actor: publish_actor_value,
            audit_actor_type,
            audit_actor_id,
            chosen_grant_id,
        },
    )
    .await
    .map_err(ApiError::from)?;
    // E39-20 response rebuilt post-publish: entries in path
    // order filtered to the NEW selection with a live,
    // error-free skill link (unchanged re-imports included).
    let entries = state
        .store
        .list_skill_source_entries(company_id, source_id)
        .await
        .map_err(ApiError::from)?;
    let rebuilt_set: HashSet<&str> = new_selected.iter().map(String::as_str).collect();
    let mut imported = Vec::new();
    for entry in &entries {
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        if !rebuilt_set.contains(path) {
            continue;
        }
        if entry.get("error").is_some_and(|value| !value.is_null()) {
            continue;
        }
        let Some(skill_id_text) = entry.get("skillId").and_then(Value::as_str) else {
            continue;
        };
        let Ok(skill_uuid) = Uuid::parse_str(skill_id_text) else {
            continue;
        };
        match state.store.get_company_skill(company_id, skill_uuid).await {
            Ok(row) => imported.push(row),
            Err(paperclip_db::StoreError::NotFound(_)) => continue,
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    created(json!({ "imported": imported, "warnings": outcome.warnings }))
}

async fn import_skills(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let company_id = match company_id_or_400(&cid) {
        Ok(company_id) => company_id,
        Err(response) => return response,
    };
    // Board gate, body validation, arm fork (sync prelude;
    // legacy remote forms keep their loud 422, E39-15).
    let arm = match (|| -> Result<ImportArm, ApiError> {
        require_company_board(&actor, company_id)?;
        let object = write_body_object(&body, &["source"])?;
        let source = match object.get("source") {
            Some(Value::String(raw)) if !raw.is_empty() => raw.clone(),
            _ => {
                return Err(ApiError::validation(
                    "field source must be a non-empty string",
                ));
            }
        };
        classify_import_source(&source)
    })() {
        Ok(arm) => arm,
        Err(error) => return error.into_response(),
    };
    let (resolved, requested_slug) = match arm {
        ImportArm::DeferredRemote => {
            return ApiError::validation(REMOTE_IMPORT_DEFERRED).into_response();
        }
        ImportArm::ManagedGitHub {
            resolved,
            requested_slug,
        } => {
            return into_response(
                import_managed_github(&state, &actor, company_id, &resolved, requested_slug).await,
            );
        }
        ImportArm::Local {
            resolved,
            requested_slug,
        } => (resolved, requested_slug),
    };
    // Phase-25 G1 boundary gate: bespoke error bodies, before
    // any candidate read (contract E25-1/E25-7).
    if let Err(response) = assert_local_import_source_allowed(
        &state.store,
        &state.config,
        &actor,
        company_id,
        &resolved,
    )
    .await
    {
        return response;
    }
    into_response(
        async move {
            let candidates = read_local_candidates(&resolved)?;
            let filtered: Vec<LocalSkillCandidate> = candidates
                .into_iter()
                .filter(|candidate| {
                    requested_slug.is_none()
                        || requested_slug.as_deref() == Some(candidate.slug.as_str())
                })
                .collect();
            if filtered.is_empty() {
                return Err(ApiError::validation(match &requested_slug {
                    Some(slug) => {
                        format!("Skill {slug} was not found in the provided source.")
                    }
                    None => "No skills were found in the provided source.".to_owned(),
                }));
            }
            let mut imported = Vec::new();
            for candidate in &filtered {
                // Upstream `assertImportedSkillKeyAllowed`
                // (`company-skills.ts:329`), fired per skill inside
                // `upsertImportedSkills` before that skill persists.
                // The local arm always stamps sourceKind
                // `"local_path"`, so the bundled exemption can
                // never fire here.
                if candidate.key.starts_with(RESERVED_IMPORTED_KEY_PREFIX) {
                    return Err(ApiError::validation(format!(
                        "Reserved Paperclip skill key \"{}\" cannot be imported from unbundled sources.",
                        candidate.key
                    )));
                }
                let row = state
                    .store
                    .import_legacy_company_skill(
                        company_id,
                        &candidate.key,
                        &candidate.slug,
                        &candidate.name,
                        candidate.description.as_deref(),
                        "local_path",
                        Some(&candidate.locator),
                        Some(&candidate.metadata_json),
                        &candidate.markdown,
                        candidate.access_source_id.as_deref(),
                    )
                    .await
                    .map_err(ApiError::from)?;
                imported.push(row);
            }
            created(json!({ "imported": imported, "warnings": [] }))
        }
        .await,
    )
}

// ── W3-31 S3: update-status / update-diff / install-update ──

use crate::routes_skill_sources::{
    SourceEdgeError, assert_can_mutate_company_skills, refresh_source_core, run_source_scan,
    source_readers,
};
use crate::services::skill_update_diff::{
    PackageSnapshot, diff_skill_package_files, package_snapshot,
};
use paperclip_db::CompanySkillSourceDetailRow;

const SKILLS_CATALOG_MANIFEST: &str = include_str!("../assets/skills-catalog.json");

fn skill_field<'a>(skill: &'a Value, key: &str) -> Option<&'a str> {
    skill.get(key).and_then(Value::as_str)
}

fn skill_metadata(skill: &Value) -> Value {
    match skill.get("metadata") {
        Some(Value::Object(_)) => skill["metadata"].clone(),
        _ => json!({}),
    }
}

fn skill_current_ref(skill: &Value) -> Option<String> {
    skill_metadata(skill)
        .get("sourceRef")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn load_skill_optional(
    state: &AppState,
    company_id: Uuid,
    skill_id_raw: &str,
) -> Result<Option<Value>, SourceEdgeError> {
    let Ok(skill_uuid) = Uuid::parse_str(skill_id_raw) else {
        return Ok(None);
    };
    match state.store.get_company_skill(company_id, skill_uuid).await {
        Ok(skill) => Ok(Some(skill)),
        Err(paperclip_db::StoreError::NotFound(_)) => Ok(None),
        Err(err) => Err(SourceEdgeError::Api(ApiError::from(err))),
    }
}

async fn managed_for_skill(
    state: &AppState,
    company_id: Uuid,
    skill_id_raw: &str,
) -> Result<Option<(CompanySkillSourceDetailRow, Value)>, SourceEdgeError> {
    let Ok(skill_uuid) = Uuid::parse_str(skill_id_raw) else {
        return Ok(None);
    };
    let Some(entry) = state
        .store
        .get_skill_source_entry_for_skill(company_id, skill_uuid)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?
    else {
        return Ok(None);
    };
    let Some(source_id_text) = entry.get("sourceId").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Ok(source_uuid) = Uuid::parse_str(source_id_text) else {
        return Ok(None);
    };
    let Some(row) = state
        .store
        .get_company_skill_source_any_scope(company_id, source_uuid)
        .await
        .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?
    else {
        return Ok(None);
    };
    Ok(Some((row, entry)))
}

async fn read_latest_commit_sha(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    full_name: &str,
    tracking_ref: &str,
    pinned: Option<Uuid>,
) -> Result<String, SourceEdgeError> {
    let readers = source_readers(state, actor, company_id, pinned).await?;
    let cancel = tokio_util::sync::CancellationToken::new();
    let path = format!(
        "/repos/{}/commits/{}",
        full_name,
        encode_uri_component(tracking_ref)
    );
    let mut last_error: Option<ScanError> = None;
    for reader in &readers {
        match reader.api_path(&path, &cancel).await {
            Ok(value) => {
                if let Some(sha) = value.get("sha").and_then(Value::as_str) {
                    return Ok(sha.to_owned());
                }
                last_error = Some(ScanError::Unprocessable(
                    "GitHub did not return an immutable commit.".to_owned(),
                ));
            }
            Err(err) => last_error = Some(err),
        }
    }
    Err(SourceEdgeError::Api(scan_api_error(last_error.unwrap_or(
        ScanError::Unprocessable("GitHub did not return an immutable commit.".to_owned()),
    ))))
}

fn status_meta_fields(skill: &Value) -> Value {
    // Audit-substrate deferred (W3-31 S3 note): the TS
    // audit=None fallbacks over stored metadata.
    let metadata = skill_metadata(skill);
    let text = |key: &str| metadata.get(key).and_then(Value::as_str).map(str::to_owned);
    let audit_codes = metadata
        .get("auditCodes")
        .and_then(Value::as_array)
        .map(|items| {
            json!(
                items
                    .iter()
                    .map(|item| item.as_str().unwrap_or_default().to_owned())
                    .collect::<Vec<String>>()
            )
        })
        .unwrap_or_else(|| json!([]));
    json!({
        "installedHash": text("installedHash"),
        "originHash": text("originHash"),
        "userModifiedAt": text("userModifiedAt"),
        "updateHoldReason": text("updateHoldReason"),
        "auditVerdict": text("auditVerdict"),
        "auditCodes": audit_codes,
    })
}

fn with_status_meta(mut body: Value, skill: &Value) -> Value {
    if let (Some(target), Some(meta)) =
        (body.as_object_mut(), status_meta_fields(skill).as_object())
    {
        for (key, value) in meta {
            target.insert(key.clone(), value.clone());
        }
    }
    body
}

fn catalog_content_hash(catalog_id: &str) -> Option<String> {
    use std::sync::OnceLock;
    static MANIFEST: OnceLock<Value> = OnceLock::new();
    let manifest = MANIFEST
        .get_or_init(|| serde_json::from_str(SKILLS_CATALOG_MANIFEST).unwrap_or(Value::Null));
    manifest
        .get("skills")
        .and_then(Value::as_array)?
        .iter()
        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(catalog_id))
        .and_then(|entry| entry.get("contentHash"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn legacy_update_status(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    skill: &Value,
) -> Result<Value, SourceEdgeError> {
    let source_type = skill_field(skill, "sourceType").unwrap_or("");
    let current_ref = skill_current_ref(skill);
    let meta_text = {
        let metadata = skill_metadata(skill);
        move |key: &str| metadata.get(key).and_then(Value::as_str).map(str::to_owned)
    };
    if source_type == "catalog" {
        let origin_or_current = current_ref.clone().or_else(|| meta_text("originHash"));
        let Some(catalog_id) = meta_text("catalogId") else {
            return Ok(with_status_meta(
                json!({
                    "supported": false,
                    "reason": "This catalog skill does not have enough metadata to track updates.",
                    "trackingRef": null,
                    "currentRef": origin_or_current,
                    "latestRef": null,
                    "hasUpdate": false,
                }),
                skill,
            ));
        };
        let Some(content_hash) = catalog_content_hash(&catalog_id) else {
            return Ok(with_status_meta(
                json!({
                    "supported": false,
                    "reason": "Catalog entry is no longer available in the shipped manifest.",
                    "trackingRef": catalog_id,
                    "currentRef": origin_or_current,
                    "latestRef": null,
                    "hasUpdate": false,
                }),
                skill,
            ));
        };
        let has_update = origin_or_current.as_deref() != Some(content_hash.as_str());
        return Ok(with_status_meta(
            json!({
                "supported": true,
                "reason": null,
                "trackingRef": catalog_id,
                "currentRef": origin_or_current,
                "latestRef": content_hash,
                "hasUpdate": has_update,
            }),
            skill,
        ));
    }
    if source_type != "github" && source_type != "skills_sh" {
        return Ok(with_status_meta(
            json!({
                "supported": false,
                "reason": "Only GitHub-managed skills support update checks.",
                "trackingRef": null,
                "currentRef": current_ref,
                "latestRef": null,
                "hasUpdate": false,
            }),
            skill,
        ));
    }
    let owner = meta_text("owner");
    let repo = meta_text("repo");
    let tracking_ref = meta_text("trackingRef").or_else(|| meta_text("ref"));
    let (Some(owner), Some(repo), Some(tracking_ref)) = (owner, repo, tracking_ref) else {
        return Ok(with_status_meta(
            json!({
                "supported": false,
                "reason": "This GitHub skill does not have enough metadata to track updates.",
                "trackingRef": meta_text("trackingRef")
                    .or_else(|| meta_text("ref"))
                    .map_or(Value::Null, |value| json!(value)),
                "currentRef": current_ref,
                "latestRef": null,
                "hasUpdate": false,
            }),
            skill,
        ));
    };
    let latest_ref = read_latest_commit_sha(
        state,
        actor,
        company_id,
        &format!("{owner}/{repo}"),
        &tracking_ref,
        None,
    )
    .await?;
    let has_update = current_ref.as_deref() != Some(latest_ref.as_str());
    Ok(with_status_meta(
        json!({
            "supported": true,
            "reason": null,
            "trackingRef": tracking_ref,
            "currentRef": current_ref,
            "latestRef": latest_ref,
            "hasUpdate": has_update,
        }),
        skill,
    ))
}

async fn skill_update_status(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_raw, skill_raw)): Path<(String, String)>,
) -> Result<Response, SourceEdgeError> {
    let company_id = Uuid::parse_str(&company_raw)
        .map_err(|_| SourceEdgeError::Api(ApiError::not_found("company not found")))?;
    actor.require_company(company_id)?;
    let skill = load_skill_optional(&state, company_id, &skill_raw).await?;
    if let Some((row, entry)) = managed_for_skill(&state, company_id, &skill_raw).await? {
        let current_ref = skill.as_ref().and_then(skill_current_ref);
        let selected = entry.get("selection").and_then(Value::as_str) == Some("selected");
        if !row.enabled || !selected {
            return Ok(Json(json!({
                "supported": false,
                "reason": "Source is disconnected. Reconnect it in Skills → Sources.",
                "trackingRef": row.tracking_ref,
                "currentRef": current_ref,
                "latestRef": null,
                "hasUpdate": false,
            }))
            .into_response());
        }
        let tracking_ref = row
            .tracking_ref
            .clone()
            .unwrap_or_else(|| "HEAD".to_owned());
        let pinned = row
            .connection_id
            .as_deref()
            .and_then(|text| Uuid::parse_str(text).ok());
        let latest_ref = read_latest_commit_sha(
            &state,
            &actor,
            company_id,
            row.full_name.as_deref().unwrap_or_default(),
            &tracking_ref,
            pinned,
        )
        .await?;
        let has_update = row.last_scan_commit.as_deref() != Some(latest_ref.as_str());
        return Ok(Json(json!({
            "supported": true,
            "reason": null,
            "trackingRef": row.tracking_ref,
            "currentRef": current_ref,
            "latestRef": latest_ref,
            "hasUpdate": has_update,
        }))
        .into_response());
    }
    let Some(skill) = skill else {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Skill not found"})),
        )
            .into_response());
    };
    let body = legacy_update_status(&state, &actor, company_id, &skill).await?;
    Ok(Json(body).into_response())
}

fn unsupported_diff(
    reason: &str,
    current_ref: Option<String>,
    latest_ref: Option<String>,
    has_update: bool,
) -> Value {
    json!({
        "supported": false,
        "reason": reason,
        "currentRef": current_ref,
        "latestRef": latest_ref,
        "hasUpdate": has_update,
        "files": [],
        "truncated": false,
    })
}

async fn skill_update_diff(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_raw, skill_raw)): Path<(String, String)>,
) -> Result<Response, SourceEdgeError> {
    let company_id = Uuid::parse_str(&company_raw)
        .map_err(|_| SourceEdgeError::Api(ApiError::not_found("company not found")))?;
    actor.require_company(company_id)?;
    let skill = load_skill_optional(&state, company_id, &skill_raw).await?;
    let Some(skill) = skill else {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Skill not found"})),
        )
            .into_response());
    };
    let current_ref = skill_current_ref(&skill);
    let managed = managed_for_skill(&state, company_id, &skill_raw).await?;
    let Some((row, entry)) = managed else {
        return Ok(Json(unsupported_diff(
            "Only skills installed from a tracked GitHub source have an update diff.",
            current_ref,
            None,
            false,
        ))
        .into_response());
    };
    let selected = entry.get("selection").and_then(Value::as_str) == Some("selected");
    if !row.enabled || !selected {
        return Ok(Json(unsupported_diff(
            "Source is disconnected. Reconnect it in Skills → Sources.",
            current_ref,
            None,
            false,
        ))
        .into_response());
    }
    let is_sha = current_ref
        .as_deref()
        .is_some_and(|value| value.len() == 40 && value.chars().all(|c| c.is_ascii_hexdigit()));
    if !is_sha {
        return Ok(Json(unsupported_diff(
            "The installed source revision is unknown.",
            current_ref,
            None,
            false,
        ))
        .into_response());
    }
    let current_ref = current_ref.expect("sha checked");
    let tracking_ref = row
        .tracking_ref
        .clone()
        .unwrap_or_else(|| "HEAD".to_owned());
    let pinned = row
        .connection_id
        .as_deref()
        .and_then(|text| Uuid::parse_str(text).ok());
    let latest_ref = read_latest_commit_sha(
        &state,
        &actor,
        company_id,
        row.full_name.as_deref().unwrap_or_default(),
        &tracking_ref,
        pinned,
    )
    .await?;
    if latest_ref.eq_ignore_ascii_case(&current_ref) {
        return Ok(Json(json!({
            "supported": true,
            "reason": null,
            "currentRef": current_ref,
            "latestRef": latest_ref,
            "hasUpdate": false,
            "files": [],
            "truncated": false,
        }))
        .into_response());
    }
    let entry_path = entry
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let package_mode = match row.package_mode.as_str() {
        "repository" => Some(PackageMode::Repository),
        "skills" => Some(PackageMode::Skills),
        _ => None,
    };
    let snapshot_at = |commit: String| {
        let state = state.clone();
        let actor = actor.clone();
        let row = row.clone();
        let entry_path = entry_path.clone();
        async move {
            let input = ScanInput {
                package_mode,
                repository_url: row.repository_url.clone().unwrap_or_default(),
                tracking_ref: row.tracking_ref.clone(),
                commit_sha: Some(commit.clone()),
                only_skill_path: Some(entry_path.clone()),
            };
            let options = ScanOptions {
                retain_files: true,
                ..ScanOptions::default()
            };
            let (scan, _, _) = run_source_scan(&state, &actor, company_id, input, pinned, options)
                .await
                .map_err(SourceEdgeError::Api)?;
            if !scan.commit_sha.eq_ignore_ascii_case(&commit) {
                return Err(SourceEdgeError::Api(ApiError::validation(
                    "The source snapshot did not match the requested revision.",
                )));
            }
            Ok::<_, SourceEdgeError>(package_snapshot(&scan, package_mode, &entry_path))
        }
    };
    let installed = snapshot_at(current_ref.clone()).await?;
    let PackageSnapshot::Files(installed_files, installed_omitted) = installed else {
        let PackageSnapshot::Partial(reason) = installed else {
            unreachable!()
        };
        return Ok(Json(unsupported_diff(
            &reason,
            Some(current_ref),
            Some(latest_ref),
            true,
        ))
        .into_response());
    };
    let latest = snapshot_at(latest_ref.clone()).await?;
    let PackageSnapshot::Files(latest_files, latest_omitted) = latest else {
        let PackageSnapshot::Partial(reason) = latest else {
            unreachable!()
        };
        return Ok(Json(unsupported_diff(
            &reason,
            Some(current_ref),
            Some(latest_ref),
            true,
        ))
        .into_response());
    };
    let diff = diff_skill_package_files(
        &installed_files,
        &latest_files,
        &installed_omitted,
        &latest_omitted,
    );
    Ok(Json(json!({
        "supported": true,
        "reason": null,
        "currentRef": current_ref,
        "latestRef": latest_ref,
        "hasUpdate": true,
        "files": diff.files,
        "truncated": diff.truncated,
    }))
    .into_response())
}

async fn skill_install_update(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_raw, skill_raw)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<Response, SourceEdgeError> {
    let body_value = body.map(|Json(v)| v).unwrap_or(Value::Null);
    let _force = match body_value.get("force") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Err(SourceEdgeError::Api(ApiError::validation(
                "force must be a boolean",
            )));
        }
    };
    let expected_version: Option<Option<String>> = match body_value.get("expectedVersionId") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Some(Some(
            Uuid::parse_str(text)
                .map_err(|_| {
                    SourceEdgeError::Api(ApiError::validation("expectedVersionId must be a UUID"))
                })?
                .to_string(),
        )),
        Some(_) => {
            return Err(SourceEdgeError::Api(ApiError::validation(
                "expectedVersionId must be a UUID",
            )));
        }
    };
    let company_id = Uuid::parse_str(&company_raw)
        .map_err(|_| SourceEdgeError::Api(ApiError::not_found("company not found")))?;
    actor.require_company(company_id)?;
    let skill_before = load_skill_optional(&state, company_id, &skill_raw).await?;
    let mut resource = json!({});
    if let Some(skill) = &skill_before {
        if let Some(key) = skill_field(skill, "key") {
            resource["skillKey"] = json!(key);
        }
        resource["skillId"] = json!(skill_raw);
        if let Some(source_type) = skill_field(skill, "sourceType") {
            resource["sourceType"] = json!(source_type);
        }
        if let Some(locator) = skill_field(skill, "sourceLocator") {
            resource["sourceLocator"] = json!(locator);
        }
    }
    assert_can_mutate_company_skills(&state, &actor, company_id, "skills.update", &resource)
        .await
        .map_err(SourceEdgeError::Raw)?;
    let managed = managed_for_skill(&state, company_id, &skill_raw).await?;
    if let Some((row, entry)) = managed {
        let selected = entry.get("selection").and_then(Value::as_str) == Some("selected");
        if !selected {
            return Err(SourceEdgeError::Api(ApiError::conflict(
                "This skill is no longer selected. Manage its source to resume syncing.",
            )));
        }
        refresh_source_core(&state, &actor, company_id, &row, None).await?;
        let skill_uuid = Uuid::parse_str(&skill_raw)
            .map_err(|_| SourceEdgeError::Api(ApiError::not_found("Skill not found")))?;
        let entries = state
            .store
            .list_skill_source_entries(company_id, row.id)
            .await
            .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
        let fresh_entry = entries
            .iter()
            .find(|e| e.get("skillId").and_then(Value::as_str) == Some(skill_raw.as_str()));
        let entry_error = fresh_entry
            .and_then(|e| e.get("error"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let present = fresh_entry
            .and_then(|e| e.get("present"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if entry_error.is_some() || !present {
            return Err(SourceEdgeError::Api(ApiError::conflict(
                entry_error.unwrap_or_else(|| {
                    "This skill was removed from its source. Its installed copy was kept."
                        .to_owned()
                }),
            )));
        }
        let skill = state
            .store
            .get_company_skill(company_id, skill_uuid)
            .await
            .map_err(|e| SourceEdgeError::Api(ApiError::from(e)))?;
        return Ok(Json(skill).into_response());
    }
    let Some(skill) = skill_before else {
        return Ok((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Skill not found"})),
        )
            .into_response());
    };
    if let Some(expected) = &expected_version
        && expected.as_deref() != skill_field(&skill, "currentVersionId")
    {
        return Err(SourceEdgeError::Api(ApiError::conflict(
            "Skill version changed. Read the current version before retrying.",
        )));
    }
    let status = legacy_update_status(&state, &actor, company_id, &skill).await?;
    if status.get("supported").and_then(Value::as_bool) != Some(true) {
        let reason = status
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("This skill does not support updates.")
            .to_owned();
        return Err(SourceEdgeError::Api(ApiError::validation(reason)));
    }
    if skill_field(&skill, "sourceType") == Some("catalog")
        && skill_metadata(&skill)
            .get("catalogId")
            .and_then(Value::as_str)
            .is_none()
    {
        return Err(SourceEdgeError::Api(ApiError::validation(
            "Catalog skill metadata is incomplete.",
        )));
    }
    // Legacy re-import (catalog install / URL re-import)
    // rides the managed-content substrate deferred loud
    // to W3-31c; gates above match upstream verbatim.
    Err(SourceEdgeError::Api(ApiError::validation(
        "Skill update import is not available yet.",
    )))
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

    /// Phase 28 P2 (E28-5/E28-6): fork inherits
    /// `accessSourceId`; `public_link` on restricted rows
    /// answers the verbatim 403 on PATCH and fork, while
    /// unrestricted rows fall through to the standing 422s.
    #[tokio::test]
    async fn p28_public_link_guards_and_fork_inheritance() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "P28P").await.expect("company");
        let access_source_id = Uuid::now_v7();
        // Phase 35: the restricted fixture must be VISIBLE
        // to reach the public-link guards — seed its
        // company-scope source row (company stamps are
        // always visible, E35-4). An orphan stamp now
        // masks as 404 at `resolve_skill` (E35-5.2).
        sqlx::query(
            "INSERT INTO company_skill_sources (id, company_id, access_scope, created_at) \
             VALUES (?, ?, 'company', '2026-12-09T00:00:00.000Z')",
        )
        .bind(access_source_id.to_string())
        .bind(company.id.to_string())
        .execute(store.pool())
        .await
        .expect("seed company-scope source row");
        let restricted_id = seed_company_skill(&store, company.id).await;
        sqlx::query("UPDATE company_skills SET access_source_id = ? WHERE id = ?")
            .bind(access_source_id.to_string())
            .bind(restricted_id.to_string())
            .execute(store.pool())
            .await
            .expect("stamp access_source_id");
        let plain_id = store
            .insert_company_skill(company.id, "plain-skill", "Plain Skill", "# Plain")
            .await
            .expect("plain skill");
        let empty_id = store
            .insert_company_skill(company.id, "empty-skill", "Empty Skill", "# Empty")
            .await
            .expect("empty skill");
        sqlx::query("UPDATE company_skills SET access_source_id = '' WHERE id = ?")
            .bind(empty_id.to_string())
            .execute(store.pool())
            .await
            .expect("stamp empty access_source_id");

        // PATCH restricted + public_link -> 403 verbatim.
        let uri = format!("/api/companies/{}/skills/{restricted_id}", company.id);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                json!({ "sharingScope": "public_link" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!("Project skills cannot be published through a public link."),
            "{body}"
        );

        // PATCH unrestricted + public_link -> past the guard
        // into the standing 422 (E28-6).
        let uri = format!("/api/companies/{}/skills/{plain_id}", company.id);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                json!({ "sharingScope": "public_link" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Empty-string stamp (Phase 35 E35-4 pin): `''` is
        // NOT null upstream, so it reads as a
        // never-matching id — hidden at `resolve_skill`
        // (404 mask) before the JS-falsy guard fall-through
        // (E28-6) can answer.
        let uri = format!("/api/companies/{}/skills/{empty_id}", company.id);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                json!({ "sharingScope": "public_link" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Skill not found"), "{body}");

        // Fork restricted source with public_link target -> 403.
        let fork_uri = format!("/api/companies/{}/skills/{restricted_id}/fork", company.id);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &fork_uri,
                json!({ "sharingScope": "public_link" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!("Project skills cannot be published through a public link."),
            "{body}"
        );

        // Fork unrestricted source with public_link -> standing
        // generic non-company 422.
        let plain_fork_uri = format!("/api/companies/{}/skills/{plain_id}/fork", company.id);
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &plain_fork_uri,
                json!({ "sharingScope": "public_link" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Fork of the restricted skill (no scope target)
        // inherits accessSourceId in the response and on
        // store read-back (E28-5 verbatim copy).
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &fork_uri, json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(
            body["skill"]["accessSourceId"],
            json!(access_source_id.to_string()),
            "{body}"
        );
        let fork_id = body["skill"]["id"].as_str().expect("fork id").to_owned();
        let read_back = store
            .get_company_skill(company.id, Uuid::parse_str(&fork_id).expect("fork uuid"))
            .await
            .expect("fork read-back");
        assert_eq!(
            read_back["accessSourceId"],
            json!(access_source_id.to_string())
        );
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

        // Writes now publish (Phase 12 S6a flip): PATCH SKILL.md
        // with the current expectedVersionId -> 200 + new
        // version; DELETE SKILL.md -> 422.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &base,
                json!({
                    "path": "SKILL.md",
                    "content": "# Demo\nRevised.",
                    "expectedVersionId": version_id,
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["path"], json!("SKILL.md"));
        let revised_version = body["versionId"]
            .as_str()
            .expect("new version id")
            .to_owned();
        assert_ne!(revised_version, version_id);
        let skill_row = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill row");
        assert_eq!(skill_row["markdown"], json!("# Demo\nRevised."));
        assert_eq!(skill_row["currentVersionId"], json!(revised_version));
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &base,
                json!({ "path": "SKILL.md", "target": "file" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    /// Phase 12 S6a: managed create + subset PATCH + files
    /// publish/delete matrix (board-only, loud 422s, OCC,
    /// canonical base64, executable gating, folder delete).
    #[tokio::test]
    async fn skill_write_subset_matrix() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let skills_uri = format!("/api/companies/{}/skills", company.id);
        seed_agent(&store, company.id, "Worker One", "agent-key", json!({})).await;

        // Create happy path (explicit markdown).
        let (status, created) = send(
            router.clone(),
            board_request(
                Method::POST,
                &skills_uri,
                json!({
                    "name": "Demo Skill",
                    "slug": "demo-skill",
                    "description": "A demo.",
                    "markdown": "# Demo\nBody.",
                    "categories": ["Docs", "docs", " Ops "],
                    "sharingScope": "company",
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let skill_id = created["id"].as_str().expect("skill id").to_owned();
        assert_eq!(created["slug"], json!("demo-skill"));
        assert_eq!(created["description"], json!("A demo."));
        assert_eq!(created["categories"], json!(["Docs", "Ops"]), "{created}");
        assert_eq!(created["sharingScope"], json!("company"));
        assert!(created["currentVersionId"].is_string(), "{created}");

        // Duplicate slug -> conflict.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &skills_uri,
                json!({ "name": "Demo Skill", "slug": "demo-skill" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Loud fields -> 422 (fork/idempotency/icons,
        // public_link, unknown keys). `folderId` is allowed
        // since P07a and answers 404 for a missing folder.
        for payload in [
            json!({ "name": "X", "forkedFromSkillId": Uuid::new_v4() }),
            json!({ "name": "X", "idempotencyKey": "k1" }),
            json!({ "name": "X", "iconUrl": "https://example.com/i.png" }),
            json!({ "name": "X", "sharingScope": "public_link" }),
            json!({ "name": "X", "bogus": true }),
            json!({ "slug": "no-name" }),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::POST, &skills_uri, payload),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // Agent create -> 403 board-only.
        let (status, _) = send(
            router.clone(),
            request(
                Method::POST,
                &skills_uri,
                Some("agent-key"),
                json!({ "name": "Agent Skill" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let skill_uri = format!("{skills_uri}/{skill_id}");
        let files_uri = format!("{skill_uri}/files");

        // Subset PATCH happy path.
        let (status, patched) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &skill_uri,
                json!({ "description": "New desc.", "categories": ["Guides"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["description"], json!("New desc."));
        assert_eq!(patched["categories"], json!(["Guides"]));

        // Out-of-subset PATCH fields -> 422; public_link -> 422.
        for payload in [
            json!({ "iconUrl": "https://example.com/i.png" }),
            json!({ "color": "red" }),
            json!({ "sharingScope": "public_link" }),
            json!({ "name": "Renamed" }),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::PATCH, &skill_uri, payload),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // Files: add a markdown file (new version, current flips).
        let (status, detail) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &files_uri,
                json!({ "path": "references/guide.md", "content": "# Guide\nSteps." }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["path"], json!("references/guide.md"));
        assert_eq!(detail["kind"], json!("reference"), "{detail}");
        assert_eq!(detail["markdown"], json!(true));
        assert!(detail["versionId"].is_string(), "{detail}");
        let v1 = detail["versionId"].as_str().expect("v1").to_owned();
        // Snapshot-create now snapshots the FULL inventory (not
        // the single-file stub): the new file survives a
        // create-version round trip.
        let skill_uuid = Uuid::parse_str(&skill_id).expect("skill uuid");
        let (status, version) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{skill_uri}/versions"),
                json!({ "label": "after files" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{version}");
        let inventory = version["fileInventory"]
            .as_array()
            .expect("inventory array")
            .clone();
        let paths: Vec<&str> = inventory
            .iter()
            .filter_map(|e| e.get("path").and_then(Value::as_str))
            .collect();
        assert!(paths.contains(&"references/guide.md"), "{inventory:?}");
        assert!(paths.contains(&"SKILL.md"), "{inventory:?}");

        // OCC: stale expectedVersionId -> 409.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &files_uri,
                json!({
                    "path": "references/guide.md",
                    "content": "stale",
                    "expectedVersionId": v1,
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);

        // Executable=true -> 422 loud; SKILL.md base64 -> 422;
        // non-canonical base64 -> 422; bad path -> 422;
        // idempotencyKey -> 422.
        for payload in [
            json!({ "path": "scripts/run.sh", "content": "echo hi", "executable": true }),
            json!({ "path": "SKILL.md", "content": "aGk=", "encoding": "base64" }),
            json!({ "path": "assets/blob.bin", "content": "aGk", "encoding": "base64" }),
            json!({ "path": "../escape.md", "content": "x" }),
            json!({ "path": "notes.md", "content": "x", "idempotencyKey": "abc" }),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::PATCH, &files_uri, payload),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        // Canonical base64 binary round-trips as base64 entry.
        let (status, detail) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &files_uri,
                json!({ "path": "assets/blob.bin", "content": "aGk=", "encoding": "base64" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["encoding"], json!("base64"));
        assert_eq!(detail["language"], Value::Null);
        assert_eq!(detail["editable"], json!(false));

        // Agent files write -> 403.
        let (status, _) = send(
            router.clone(),
            request(
                Method::PATCH,
                &files_uri,
                Some("agent-key"),
                json!({ "path": "notes.md", "content": "x" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Folder delete removes the subtree; file delete after
        // that 404s; SKILL.md delete 422 (covered in read
        // matrix); unknown target 422.
        let (status, deleted) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &files_uri,
                json!({ "path": "references", "target": "folder" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert_eq!(deleted["deletedPaths"], json!(["references/guide.md"]));
        let _ = skill_uuid;
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &files_uri,
                json!({ "path": "references/guide.md", "target": "file" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &files_uri,
                json!({ "path": "assets/blob.bin", "target": "sideways" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, deleted) = send(
            router.clone(),
            board_request(
                Method::DELETE,
                &files_uri,
                json!({ "path": "assets/blob.bin", "target": "file" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert_eq!(deleted["deletedPaths"], json!(["assets/blob.bin"]));

        // Skill DELETE (Phase 15 W1): the fixture agent carries
        // `{}` config (no `desiredSkills`) and the skill has no
        // runs, so the guarded delete is a clean 200. Relocated
        // to the end of this matrix (contract section 8.1(b)):
        // an in-place delete would break the files assertions
        // above on the same skill.
        let (status, deleted_skill) = send(
            router.clone(),
            board_request(Method::DELETE, &skill_uri, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{deleted_skill}");
        assert_eq!(deleted_skill["id"], json!(skill_id));
    }

    // -- Phase 20 B2 rename route matrix (contract pin 6 R1-R7) --

    async fn seed_managed_skill_row(
        store: &paperclip_db::Store,
        company_id: Uuid,
        slug: &str,
        name: &str,
    ) -> (Uuid, Uuid) {
        let markdown = format!("---\nname: {name}\n---\nbody\n");
        let key = format!("company/{company_id}/{slug}");
        let row = store
            .create_company_skill_managed(
                company_id,
                &json!({ "key": key, "slug": slug, "name": name, "markdown": markdown }),
            )
            .await
            .expect("managed skill");
        let skill_id = Uuid::parse_str(row["id"].as_str().expect("skill id")).expect("uuid");
        let version_id =
            Uuid::parse_str(row["currentVersionId"].as_str().expect("version id")).expect("uuid");
        (skill_id, version_id)
    }

    async fn skill_renamed_details(store: &paperclip_db::Store, company_id: Uuid) -> Vec<Value> {
        use sqlx::Row as _;
        let rows = sqlx::query(
            "SELECT details FROM activity_log \
             WHERE company_id = ? AND action = 'company.skill_renamed'",
        )
        .bind(company_id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("activity rows");
        rows.iter()
            .map(|row| {
                serde_json::from_str(&row.try_get::<String, _>("details").expect("details"))
                    .expect("details json")
            })
            .collect()
    }

    #[tokio::test]
    async fn rename_route_happy_board_agent_anon_matrix() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let (skill_id, version_id) =
            seed_managed_skill_row(&store, company.id, "old-skill", "Old Name").await;
        let uri = format!("/api/companies/{}/skills/{skill_id}/rename", company.id);

        // R1 board happy rename: 200 exact result shape; the
        // store read reflects the new slug/key; a new revision
        // is appended (B20-A), so currentVersionId flips.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({ "name": "New Name", "slug": "new-skill" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["previousName"], json!("Old Name"));
        assert_eq!(body["previousSlug"], json!("old-skill"));
        assert_eq!(
            body["previousKey"],
            json!(format!("company/{}/old-skill", company.id))
        );
        assert_eq!(body["skill"]["name"], json!("New Name"));
        assert_eq!(body["skill"]["slug"], json!("new-skill"));
        assert_eq!(
            body["skill"]["key"],
            json!(format!("company/{}/new-skill", company.id))
        );
        assert_ne!(
            body["skill"]["currentVersionId"],
            json!(version_id.to_string())
        );
        assert_eq!(body["reassignments"], json!([]));
        let fetched = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("fetch");
        assert_eq!(fetched["slug"], json!("new-skill"));

        // R1 agent actor: board-only gate answers 403.
        seed_agent(&store, company.id, "Worker", "agent-key", json!({})).await;
        let (status, _body) = send(
            router.clone(),
            request(
                Method::POST,
                &uri,
                Some("agent-key"),
                json!({ "name": "Agent Rename", "slug": "agent-rename" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // R1 anonymous (no ConnectInfo -> Actor::None): 401.
        let anon = Request::builder()
            .method(Method::POST)
            .uri(&uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "name": "Anon Rename", "slug": "anon-rename" }).to_string(),
            ))
            .expect("request");
        let (status, _body) = send(router.clone(), anon).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn rename_route_validation_matrix() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let (skill_id, _version_id) =
            seed_managed_skill_row(&store, company.id, "valid-skill", "Valid Skill").await;
        let uri = format!("/api/companies/{}/skills/{skill_id}/rename", company.id);
        // R2: missing/blank/multiline/non-string name, non-string
        // slug, unknown key, garbage expectedVersionId -> 422.
        for body in [
            json!({}),
            json!({ "name": "   " }),
            json!({ "name": "two\nlines" }),
            json!({ "name": 3 }),
            json!({ "name": "Ok", "slug": 3 }),
            json!({ "name": "Ok", "bogus": 1 }),
            json!({ "name": "Ok", "expectedVersionId": "nope" }),
        ] {
            let (status, response) = send(
                router.clone(),
                board_request(Method::POST, &uri, body.clone()),
            )
            .await;
            assert_eq!(
                status,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{body} -> {response}"
            );
        }
        // R2 un-derivable slug: exact pin-2 string.
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &uri, json!({ "name": "!!!" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Skill name must contain at least one letter or number.")
        );
    }

    #[tokio::test]
    async fn rename_route_collision_409() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        seed_managed_skill_row(&store, company.id, "taken", "Taken").await;
        let (skill_id, _version_id) =
            seed_managed_skill_row(&store, company.id, "target-skill", "Target Skill").await;
        let uri = format!("/api/companies/{}/skills/{skill_id}/rename", company.id);
        // R3: slug collision -> 409 exact message, row unchanged.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({ "name": "New", "slug": "taken" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("A company skill with slug \"taken\" already exists.")
        );
        let row = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("fetch");
        assert_eq!(row["slug"], json!("target-skill"));
        assert_eq!(row["name"], json!("Target Skill"));
    }

    #[tokio::test]
    async fn rename_route_not_found_matrix() {
        let (router, store) = setup().await;
        let company_a = store
            .create_company("Acme", "ACM")
            .await
            .expect("company a");
        let company_b = store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let (skill_id, _version_id) =
            seed_managed_skill_row(&store, company_a.id, "a-skill", "A Skill").await;
        // R4 cross-company: skill of A addressed under B -> 404
        // "Skill not found" (404-first ordering, DELETE precedent).
        let uri = format!("/api/companies/{}/skills/{skill_id}/rename", company_b.id);
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &uri, json!({ "name": "X", "slug": "x" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, json!({ "error": "Skill not found" }), "{body}");
        // R4 absent skill -> same 404.
        let absent = Uuid::now_v7();
        let uri = format!("/api/companies/{}/skills/{absent}/rename", company_a.id);
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &uri, json!({ "name": "X", "slug": "x" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body, json!({ "error": "Skill not found" }), "{body}");
        // R4 malformed company id -> 400.
        let uri = format!("/api/companies/nope/skills/{skill_id}/rename");
        let (status, _body) = send(
            router.clone(),
            board_request(Method::POST, &uri, json!({ "name": "X", "slug": "x" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn rename_route_noop_no_activity() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let (skill_id, version_id) =
            seed_managed_skill_row(&store, company.id, "same-skill", "Same Name").await;
        let uri = format!("/api/companies/{}/skills/{skill_id}/rename", company.id);
        // R5: normalized no-op -> 200 previous==current, no
        // reassignments, no activity row, version unchanged.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({ "name": "Same Name", "slug": "same-skill" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["previousName"], body["skill"]["name"]);
        assert_eq!(body["previousSlug"], body["skill"]["slug"]);
        assert_eq!(body["previousKey"], body["skill"]["key"]);
        assert_eq!(body["reassignments"], json!([]));
        assert_eq!(
            body["skill"]["currentVersionId"],
            json!(version_id.to_string())
        );
        assert!(skill_renamed_details(&store, company.id).await.is_empty());
    }

    #[tokio::test]
    async fn rename_route_activity_and_reassignment() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let (skill_id, version_id) =
            seed_managed_skill_row(&store, company.id, "old-skill", "Old Name").await;
        let old_key = format!("company/{}/old-skill", company.id);
        let new_key = format!("company/{}/new-skill", company.id);
        let agent_id = seed_agent(
            &store,
            company.id,
            "Holder",
            "agent-key",
            json!({
                "paperclipSkillSync": { "desiredSkills": [
                    { "key": old_key, "versionId": version_id.to_string() },
                ] },
            }),
        )
        .await;
        let uri = format!("/api/companies/{}/skills/{skill_id}/rename", company.id);
        // R6: changed rename reassigns the matching agent and
        // logs one company.skill_renamed activity row.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri,
                json!({ "name": "New Name", "slug": "new-skill" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["reassignments"],
            json!([{ "agentId": agent_id.to_string(), "previousSkillKey": old_key, "nextSkillKey": new_key }])
        );
        let agents = store.list_agents(company.id).await.expect("agents");
        let holder = agents
            .iter()
            .find(|agent| agent.id == agent_id)
            .expect("holder");
        assert_eq!(
            holder.adapter_config["paperclipSkillSync"]["desiredSkills"][0]["key"],
            json!(new_key)
        );
        assert_eq!(
            holder.adapter_config["paperclipSkillSync"]["desiredSkills"][0]["versionId"],
            json!(version_id.to_string())
        );
        let details = skill_renamed_details(&store, company.id).await;
        assert_eq!(details.len(), 1);
        assert_eq!(
            details[0],
            json!({
                "previousName": "Old Name",
                "previousSlug": "old-skill",
                "previousKey": old_key,
                "name": "New Name",
                "slug": "new-skill",
                "key": new_key,
                "reassignedAgentIds": [agent_id.to_string()],
            })
        );
    }

    #[tokio::test]
    async fn rename_route_patch_regression() {
        let (router, store) = setup().await;
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let (skill_id, _version_id) =
            seed_managed_skill_row(&store, company.id, "patch-skill", "Patch Skill").await;
        // R7: subset PATCH still rejects `name` (allowlist
        // unchanged) — rename is POST-only.
        let uri = format!("/api/companies/{}/skills/{skill_id}", company.id);
        let (status, body) = send(
            router.clone(),
            board_request(Method::PATCH, &uri, json!({ "name": "Nope" })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
}
