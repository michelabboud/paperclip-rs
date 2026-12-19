//! Skill test inputs + test run templates (W3-33): the six
//! mutation routes over migration 0080.
//!
//! Interim dead-end (loud): list/read GETs are W3-35 (after
//! W3-34 runs); this slice ships writes only. Company skill
//! policy enforcement is real via
//! `assert_skill_import_authorized("skills.edit", …)` behind a
//! house board-only fence — agent actors are denied here where
//! TS admits them under policy (recorded divergence, W3-33 plan
//! decision 1). The virtual built-in template is synthesized
//! in-module, never stored; W3-35 prepends it on reads.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{patch, post};
use paperclip_db::{
    NewSkillTestRunTemplate, SkillTestInputRow, SkillTestRunTemplatePatch, SkillTestRunTemplateRow,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::authorization::assert_skill_import_authorized;
use crate::services::skill_access::assert_skill_visible;

pub const BUILT_IN_TEMPLATE_ID: &str = "built-in:default-test-template";

const BUILT_IN_BODY: &str = "You are running a Skills Studio test for {{skillName}} ({{skillKey}}), skill version v{{skillVersion}}.\n\nInvoke and use the selected skill under test: {{skillInvocation}}. Use the pinned skill revision supplied by Paperclip as the source of truth, regardless of any other runtime skills.\n\nThis is a test run. Do not make durable changes outside this test task. Do not mutate unrelated issues, publish, send external messages, or affect real work.\n\nIf the skill would create documents, images, videos, files, or other assets, create test versions in an obviously test-scoped location when applicable, then post the results back to this task as issue documents, attachments, or work products.\n\nWrite the final result to issue document {{outputDocumentKey}}, then mark this test task done.";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/skills/{skill_id}/test-inputs",
            post(create_input),
        )
        .route(
            "/api/companies/{cid}/skills/{skill_id}/test-inputs/{input_id}",
            patch(patch_input).delete(delete_input),
        )
        .route(
            "/api/companies/{cid}/skill-test-run-templates",
            post(create_template),
        )
        .route(
            "/api/companies/{cid}/skill-test-run-templates/{template_id}",
            patch(patch_template).delete(delete_template),
        )
}

/// The synthesized built-in template row (W3-35 prepends it).
pub fn built_in_template(company_id: Uuid) -> Value {
    json!({
        "id": BUILT_IN_TEMPLATE_ID,
        "companyId": company_id,
        "name": "Default test template",
        "description": "Paperclip's read-only default harness instructions for Skills Studio runs.",
        "body": BUILT_IN_BODY,
        "createdByAgentId": Value::Null,
        "createdByUserId": Value::Null,
        "updatedByAgentId": Value::Null,
        "updatedByUserId": Value::Null,
        "deletedAt": Value::Null,
        "createdAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z",
        "builtIn": true,
    })
}

fn validation_response(details: Vec<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "Validation error", "details": details })),
    )
        .into_response()
}

fn company_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

pub(crate) fn board_actor_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

pub(crate) fn input_json(row: &SkillTestInputRow) -> Value {
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "skillId": row.skill_id,
        "name": row.name,
        "content": row.content,
        "createdBy": row.created_by,
        "deletedAt": row.deleted_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

pub(crate) fn template_json(row: &SkillTestRunTemplateRow) -> Value {
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "name": row.name,
        "description": row.description,
        "body": row.body,
        "createdByAgentId": row.created_by_agent_id,
        "createdByUserId": row.created_by_user_id,
        "updatedByAgentId": row.updated_by_agent_id,
        "updatedByUserId": row.updated_by_user_id,
        "deletedAt": row.deleted_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
        "builtIn": false,
    })
}

/// TS placeholder validation (exact 422 strings; malformed
/// checked before unknown).
fn validate_placeholders(body: &str) -> Result<(), ApiError> {
    const ALLOWED: [&str; 7] = [
        "skillName",
        "skillKey",
        "skillInvocation",
        "skillVersion",
        "runId",
        "issueId",
        "outputDocumentKey",
    ];
    let mut unknown: BTreeSet<String> = BTreeSet::new();
    let mut rest = body;
    loop {
        let Some(open) = rest.find("{{") else {
            if rest.contains("}}") {
                return Err(ApiError::validation(
                    "Malformed template placeholder. Use explicit placeholders like {{skillName}}.",
                ));
            }
            break;
        };
        if rest[..open].contains("}}") {
            return Err(ApiError::validation(
                "Malformed template placeholder. Use explicit placeholders like {{skillName}}.",
            ));
        }
        let after_open = &rest[open + 2..];
        let name_start = after_open
            .char_indices()
            .find(|(_, ch)| !ch.is_whitespace())
            .map(|(index, _)| index)
            .unwrap_or(after_open.len());
        let name_rest = &after_open[name_start..];
        let name_len = name_rest
            .chars()
            .take_while(|ch| ch.is_ascii_alphanumeric())
            .map(char::len_utf8)
            .sum::<usize>();
        let name = &name_rest[..name_len];
        let valid_name = name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
            && !name.is_empty();
        let tail = &name_rest[name_len..];
        let tail_trimmed = tail.trim_start();
        if !valid_name || !tail_trimmed.starts_with("}}") {
            return Err(ApiError::validation(
                "Malformed template placeholder. Use explicit placeholders like {{skillName}}.",
            ));
        }
        if !ALLOWED.contains(&name) {
            unknown.insert(name.to_owned());
        }
        rest = &tail_trimmed[2..];
    }
    if unknown.is_empty() {
        return Ok(());
    }
    let joined = unknown.into_iter().collect::<Vec<_>>().join(", ");
    let count = joined.matches(',').count() + 1;
    if count == 1 {
        Err(ApiError::validation(format!(
            "Unknown template placeholder: {joined}"
        )))
    } else {
        Err(ApiError::validation(format!(
            "Unknown template placeholders: {joined}"
        )))
    }
}

/// `:skillId` param gate (inputs only): 401 → company fence →
/// UUID/slug/key resolve + visibility → canonical skill.
pub(crate) async fn skill_param_gate(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    reference: &str,
) -> Result<(Value, Uuid), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("Authentication required"));
    }
    actor.require_company(cid)?;
    let row = if let Ok(skill_uuid) = Uuid::parse_str(reference) {
        match state.store.get_company_skill(cid, skill_uuid).await {
            Ok(row) => row,
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::not_found("Skill not found"));
            }
            Err(other) => return Err(other.into()),
        }
    } else {
        match state.store.get_company_skill_by_ref(cid, reference).await? {
            Some(row) => row,
            None => return Err(ApiError::not_found("Skill not found")),
        }
    };
    assert_skill_visible(&state.store, Some(actor), cid, &row).await?;
    let id = row
        .get("id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("skill row without id"))?;
    Ok((row, id))
}

pub(crate) fn skill_policy_resource(row: &Value, skill_id: Uuid) -> Value {
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| row.get(*key))
            .filter(|value| !value.is_null())
            .cloned()
    };
    let mut resource = json!({
        "skillId": skill_id,
        "skillKey": pick(&["skillKey", "key"]),
    });
    if let Some(source_type) = pick(&["sourceType", "source_type"]) {
        resource["sourceType"] = source_type;
    }
    if let Some(source_locator) = pick(&["sourceLocator", "source_locator"]) {
        resource["sourceLocator"] = source_locator;
    }
    resource
}

async fn mutation_policy_gate(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    resource: Value,
) -> Result<(), ApiError> {
    actor.require_board()?;
    assert_skill_import_authorized(&state.store, actor, cid, "skills.edit", &resource).await
}

async fn log_fixture_activity(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    action: &str,
    entity_type: &str,
    entity_id: Uuid,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            cid,
            "user",
            &board_actor_id(actor),
            action,
            entity_type,
            &entity_id.to_string(),
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

// -- validators ------------------------------------------------------------------

fn trimmed_name(
    object: &serde_json::Map<String, Value>,
    key: &str,
    max: Option<usize>,
    required: bool,
    details: &mut Vec<String>,
) -> Option<String> {
    match object.get(key) {
        None | Some(Value::Null) => {
            if required {
                details.push(format!("{key} is required"));
            }
            None
        }
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || max.is_some_and(|cap| trimmed.chars().count() > cap) {
                details.push(format!("{key} is invalid"));
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => {
            details.push(format!("{key} must be a string"));
            None
        }
    }
}

fn ranged_text(
    object: &serde_json::Map<String, Value>,
    key: &str,
    min: usize,
    max: Option<usize>,
    required: bool,
    details: &mut Vec<String>,
) -> Option<String> {
    match object.get(key) {
        None | Some(Value::Null) => {
            if required {
                details.push(format!("{key} is required"));
            }
            None
        }
        Some(Value::String(text)) => {
            let len = text.chars().count();
            if len < min || max.is_some_and(|cap| len > cap) {
                details.push(format!("{key} length is out of range"));
                None
            } else {
                Some(text.clone())
            }
        }
        Some(_) => {
            details.push(format!("{key} must be a string"));
            None
        }
    }
}

fn changed_keys(object: &serde_json::Map<String, Value>, known: &[&str]) -> Value {
    let mut keys: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|key| known.contains(key))
        .collect();
    keys.sort_unstable();
    json!(keys)
}

// -- input handlers --------------------------------------------------------------

async fn create_input(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_ref)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    let (skill_row, skill_id) = skill_param_gate(&state, &actor, cid, &skill_ref).await?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    let mut details = Vec::new();
    let name = trimmed_name(object, "name", None, true, &mut details);
    let content = ranged_text(object, "content", 1, None, true, &mut details);
    if !details.is_empty() {
        return Ok(validation_response(details));
    }
    let (name, content) = (name.expect("checked"), content.expect("checked"));
    mutation_policy_gate(
        &state,
        &actor,
        cid,
        skill_policy_resource(&skill_row, skill_id),
    )
    .await?;
    let created_by = board_actor_id(&actor);
    let row = state
        .store
        .create_skill_test_input(cid, skill_id, &name, &content, Some(&created_by))
        .await?;
    log_fixture_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_input_created",
        "company_skill_test_input",
        row.id,
        json!({ "skillId": skill_id, "name": row.name }),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(input_json(&row))).into_response())
}

async fn patch_input(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_ref, input_raw)): Path<(String, String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    let (skill_row, skill_id) = skill_param_gate(&state, &actor, cid, &skill_ref).await?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    let mut details = Vec::new();
    let has_name = object.contains_key("name");
    let has_content = object.contains_key("content");
    if !has_name && !has_content {
        return Ok(validation_response(vec![
            "At least one field is required".to_owned(),
        ]));
    }
    let name = if has_name {
        trimmed_name(object, "name", None, true, &mut details)
    } else {
        None
    };
    let content = if has_content {
        ranged_text(object, "content", 1, None, true, &mut details)
    } else {
        None
    };
    if !details.is_empty() {
        return Ok(validation_response(details));
    }
    mutation_policy_gate(
        &state,
        &actor,
        cid,
        skill_policy_resource(&skill_row, skill_id),
    )
    .await?;
    let Some(input_id) = Uuid::parse_str(&input_raw).ok() else {
        return Err(ApiError::not_found("Test input not found"));
    };
    let row = state
        .store
        .update_skill_test_input(cid, skill_id, input_id, name.as_deref(), content.as_deref())
        .await?
        .ok_or_else(|| ApiError::not_found("Test input not found"))?;
    log_fixture_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_input_updated",
        "company_skill_test_input",
        row.id,
        json!({
            "skillId": skill_id,
            "changedKeys": changed_keys(object, &["name", "content"]),
        }),
    )
    .await?;
    Ok(Json(input_json(&row)).into_response())
}

async fn delete_input(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_ref, input_raw)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    let (skill_row, skill_id) = skill_param_gate(&state, &actor, cid, &skill_ref).await?;
    mutation_policy_gate(
        &state,
        &actor,
        cid,
        skill_policy_resource(&skill_row, skill_id),
    )
    .await?;
    let Some(input_id) = Uuid::parse_str(&input_raw).ok() else {
        return Err(ApiError::not_found("Test input not found"));
    };
    let row = state
        .store
        .soft_delete_skill_test_input(cid, skill_id, input_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Test input not found"))?;
    log_fixture_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_input_deleted",
        "company_skill_test_input",
        row.id,
        json!({ "skillId": skill_id, "name": row.name }),
    )
    .await?;
    Ok(Json(input_json(&row)).into_response())
}

// -- template handlers -------------------------------------------------------------

async fn create_template(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    let mut details = Vec::new();
    let name = trimmed_name(object, "name", Some(120), true, &mut details);
    let description = match object.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > 500 {
                details.push("description length is out of range".to_owned());
                None
            } else if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => {
            details.push("description must be a string".to_owned());
            None
        }
    };
    let template_body = ranged_text(object, "body", 1, Some(20000), true, &mut details);
    if !details.is_empty() {
        return Ok(validation_response(details));
    }
    let (name, template_body) = (name.expect("checked"), template_body.expect("checked"));
    actor.require_board()?;
    actor.require_company(cid)?;
    mutation_policy_gate(&state, &actor, cid, json!({})).await?;
    validate_placeholders(&template_body)?;
    let user = board_actor_id(&actor);
    let row = state
        .store
        .create_skill_test_run_template(
            cid,
            &NewSkillTestRunTemplate {
                name,
                description,
                body: template_body,
                created_by_agent_id: None,
                created_by_user_id: Some(user.clone()),
                updated_by_agent_id: None,
                updated_by_user_id: Some(user),
            },
        )
        .await?;
    log_fixture_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_run_template_created",
        "company_skill_test_run_template",
        row.id,
        json!({ "name": row.name }),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(template_json(&row))).into_response())
}

async fn patch_template(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, template_raw)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    const KNOWN: [&str; 3] = ["name", "description", "body"];
    if !KNOWN.iter().any(|key| object.contains_key(*key)) {
        return Ok(validation_response(vec![
            "At least one field is required".to_owned(),
        ]));
    }
    let mut details = Vec::new();
    let name = if object.contains_key("name") {
        trimmed_name(object, "name", Some(120), true, &mut details)
    } else {
        None
    };
    let description = match object.get("description") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > 500 {
                details.push("description length is out of range".to_owned());
                None
            } else if trimmed.is_empty() {
                Some(None)
            } else {
                Some(Some(trimmed.to_owned()))
            }
        }
        Some(_) => {
            details.push("description must be a string".to_owned());
            None
        }
    };
    let template_body = if object.contains_key("body") {
        ranged_text(object, "body", 1, Some(20000), true, &mut details)
    } else {
        None
    };
    if !details.is_empty() {
        return Ok(validation_response(details));
    }
    actor.require_board()?;
    actor.require_company(cid)?;
    mutation_policy_gate(&state, &actor, cid, json!({})).await?;
    if template_raw == BUILT_IN_TEMPLATE_ID {
        return Err(ApiError::validation(
            "Built-in test run templates are read-only.",
        ));
    }
    if let Some(body_text) = &template_body {
        validate_placeholders(body_text)?;
    }
    let Some(template_id) = Uuid::parse_str(&template_raw).ok() else {
        return Err(ApiError::not_found("Test run template not found"));
    };
    let user = board_actor_id(&actor);
    let patch = SkillTestRunTemplatePatch {
        name,
        description,
        body: template_body,
        updated_by_agent_id: Some(None),
        updated_by_user_id: Some(Some(user)),
    };
    let row = state
        .store
        .update_skill_test_run_template(cid, template_id, &patch)
        .await?
        .ok_or_else(|| ApiError::not_found("Test run template not found"))?;
    log_fixture_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_run_template_updated",
        "company_skill_test_run_template",
        row.id,
        json!({ "changedKeys": changed_keys(object, &KNOWN) }),
    )
    .await?;
    Ok(Json(template_json(&row)).into_response())
}

async fn delete_template(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, template_raw)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    actor.require_board()?;
    actor.require_company(cid)?;
    mutation_policy_gate(&state, &actor, cid, json!({})).await?;
    if template_raw == BUILT_IN_TEMPLATE_ID {
        return Err(ApiError::validation(
            "Built-in test run templates are read-only.",
        ));
    }
    let Some(template_id) = Uuid::parse_str(&template_raw).ok() else {
        return Err(ApiError::not_found("Test run template not found"));
    };
    let row = state
        .store
        .soft_delete_skill_test_run_template(cid, template_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Test run template not found"))?;
    log_fixture_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_run_template_deleted",
        "company_skill_test_run_template",
        row.id,
        json!({ "name": row.name }),
    )
    .await?;
    Ok(Json(template_json(&row)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::Store;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    const AT: &str = "2026-06-01T12:00:00.000Z";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-skill-fixtures-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = Store::connect_memory().await.expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new().merge(routes()).with_state(state.clone());
        (router, state)
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn request(method: Method, uri: &str, body: Option<Value>, board: bool) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost");
        let payload = match &body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                value.to_string()
            }
            None => String::new(),
        };
        let mut req = builder.body(Body::from(payload)).expect("request");
        if board {
            req.extensions_mut().insert(ConnectInfo(peer(1)));
        }
        req
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn seed_skill(state: &AppState, cid: Uuid, key: &str, slug: &str) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO company_skills (id, company_id, key, slug, name, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'Skill', ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(key)
        .bind(slug)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed skill");
        id
    }

    async fn activity_count(state: &AppState, action: &str, entity: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM activity_log WHERE action = ? AND entity_id = ?",
        )
        .bind(action)
        .bind(entity.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("count activity")
    }

    #[tokio::test]
    async fn input_crud_mirror_and_activity() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "FA").await;
        let skill = seed_skill(&state, cid, "demo", "demo-skill").await;
        let base = format!("/api/companies/{cid}/skills/{skill}/test-inputs");
        let (status, created) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({ "name": "  padded  ", "content": "hello" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["name"], json!("padded"), "name trimmed");
        assert_eq!(created["content"], json!("hello"));
        assert_eq!(created["createdBy"], json!("local-board"));
        let input_id = created["id"].as_str().expect("id").to_owned();
        let input_uuid = Uuid::parse_str(&input_id).expect("uuid");
        assert_eq!(
            activity_count(&state, "company.skill_test_input_created", input_uuid).await,
            1
        );
        let item_uri = format!("{base}/{input_id}");
        let (status, patched) = send(
            router.clone(),
            request(
                Method::PATCH,
                &item_uri,
                Some(json!({ "content": "v2" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["content"], json!("v2"));
        assert_eq!(patched["name"], json!("padded"));
        let (status, deleted) = send(
            router.clone(),
            request(Method::DELETE, &item_uri, None, true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert!(deleted["deletedAt"].is_string(), "{deleted}");
        let (status, body) = send(router, request(Method::DELETE, &item_uri, None, true)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Test input not found"));
    }

    #[tokio::test]
    async fn template_crud_mirror_and_activity() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "FB").await;
        let base = format!("/api/companies/{cid}/skill-test-run-templates");
        let (status, created) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({
                    "name": "Tpl",
                    "description": "  ",
                    "body": "run {{skillName}} for {{skillKey}}"
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(
            created["description"],
            Value::Null,
            "blank description → null"
        );
        assert_eq!(created["builtIn"], json!(false));
        assert_eq!(created["createdByUserId"], json!("local-board"));
        let template_id = created["id"].as_str().expect("id").to_owned();
        let uri = format!("{base}/{template_id}");
        let (status, patched) = send(
            router.clone(),
            request(
                Method::PATCH,
                &uri,
                Some(json!({ "description": "now set" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["description"], json!("now set"));
        let (status, deleted) = send(router, request(Method::DELETE, &uri, None, true)).await;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert!(deleted["deletedAt"].is_string());
    }

    #[tokio::test]
    async fn validation_caps_refine_and_whitespace() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "FC").await;
        let skill = seed_skill(&state, cid, "demo", "demo").await;
        let inputs = format!("/api/companies/{cid}/skills/{skill}/test-inputs");
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &inputs,
                Some(json!({ "name": "n", "content": " " })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &inputs,
                Some(json!({ "name": "n", "content": "" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], json!("Validation error"));

        let templates = format!("/api/companies/{cid}/skill-test-run-templates");
        for bad in [
            json!({ "name": "x".repeat(121), "body": "b" }),
            json!({ "name": "ok", "body": "x".repeat(20001) }),
            json!({ "name": "ok", "body": "b", "description": "x".repeat(501) }),
        ] {
            let (status, body) = send(
                router.clone(),
                request(Method::POST, &templates, Some(bad.clone()), true),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {body}");
        }
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &templates,
                Some(json!({ "name": "x".repeat(120), "body": "b" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let template_id = body["id"].as_str().expect("id").to_owned();
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &format!("{templates}/{template_id}"),
                Some(json!({})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["details"][0], json!("At least one field is required"));
    }

    #[test]
    fn placeholder_validation_exact_strings() {
        assert!(validate_placeholders("plain text").is_ok());
        assert!(validate_placeholders("{{ skillName }} and {{runId}}").is_ok());
        let malformed = validate_placeholders("{{skillName}").expect_err("malformed");
        assert_eq!(
            malformed.to_string(),
            "validation failed: Malformed template placeholder. Use explicit placeholders like {{skillName}}."
        );
        let unknown_one = validate_placeholders("{{bogus}}").expect_err("unknown");
        assert!(
            unknown_one
                .to_string()
                .ends_with("Unknown template placeholder: bogus"),
            "{unknown_one}"
        );
        let unknown_two = validate_placeholders("{{zeta}} {{alpha}}").expect_err("unknown two");
        assert!(
            unknown_two
                .to_string()
                .ends_with("Unknown template placeholders: alpha, zeta"),
            "{unknown_two}"
        );
        let both = validate_placeholders("{{bogus}} {{").expect_err("both");
        assert!(both.to_string().contains("Malformed"), "{both}");
    }

    #[tokio::test]
    async fn placeholders_and_builtin_guards_route_level() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "FD").await;
        let templates = format!("/api/companies/{cid}/skill-test-run-templates");
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &templates,
                Some(json!({ "name": "T", "body": "{{bogus}}" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Unknown template placeholder: bogus"));
        let builtin_uri = format!("{templates}/{BUILT_IN_TEMPLATE_ID}");
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &builtin_uri,
                Some(json!({ "name": "X" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Built-in test run templates are read-only.")
        );
        let (status, body) = send(router, request(Method::DELETE, &builtin_uri, None, true)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Built-in test run templates are read-only.")
        );
    }

    async fn finish(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(ApiError::into_response);
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn member_with_role(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
        let user = state
            .store
            .create_user(
                tag,
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::new_v4()),
                None,
            )
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        user.id
    }

    #[tokio::test]
    async fn gate_ordering_anon_and_actor_matrix() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "FE").await;
        let skill = seed_skill(&state, cid, "demo", "demo-slug").await;
        let bad_body = json!({ "name": 3 });

        let result = create_input(
            State(state.clone()),
            Actor::None,
            Path((cid.to_string(), skill.to_string())),
            Json(bad_body.clone()),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let result = create_template(
            State(state.clone()),
            Actor::None,
            Path(cid.to_string()),
            Json(bad_body),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let result = create_input(
            State(state.clone()),
            session_board(
                member_with_role(&state, cid, "owner", "Owner").await,
                vec![cid],
            ),
            Path((cid.to_string(), "demo-slug".to_owned())),
            Json(json!({ "name": "n", "content": "c" })),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(
            body["skillId"],
            json!(skill.to_string()),
            "canonical UUID rewrite"
        );

        let viewer = member_with_role(&state, cid, "viewer", "Viewer").await;
        let mut viewer_actor = session_board(viewer, vec![cid]);
        if let Actor::Board {
            read_only_companies,
            read_only,
            ..
        } = &mut viewer_actor
        {
            read_only_companies.push(cid);
            *read_only = true;
        }
        let result = create_input(
            State(state.clone()),
            viewer_actor,
            Path((cid.to_string(), skill.to_string())),
            Json(json!({ "name": "n", "content": "c" })),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let agent_actor = Actor::Agent {
            agent_id: Uuid::new_v4(),
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let result = create_template(
            State(state.clone()),
            agent_actor,
            Path(cid.to_string()),
            Json(json!({ "name": "T", "body": "b" })),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let owner = member_with_role(&state, cid, "owner", "Owner2").await;
        for reference in [Uuid::new_v4().to_string(), "no-such-skill".to_owned()] {
            let result = create_input(
                State(state.clone()),
                session_board(owner, vec![cid]),
                Path((cid.to_string(), reference.clone())),
                Json(json!({ "name": "n", "content": "c" })),
            )
            .await;
            let (status, body) = finish(result).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{reference} -> {body}");
            assert_eq!(body["error"], json!("Skill not found"));
        }
    }
}
