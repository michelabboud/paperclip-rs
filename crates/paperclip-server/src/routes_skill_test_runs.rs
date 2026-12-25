//! Skill test runs (W3-34): create/cancel/delete over migration
//! 0081. Substrate-only slice — the completion bridge (checkout
//! ->running, issue-done->succeeded, heartbeat-finalize, native
//! committer, pinned delivery, `skill_test` JWT scope) is NOT
//! wired; woken runs execute via the existing dispatcher but stay
//! `queued` until cancelled. Store ops for the bridge exist and
//! are tested. List/read GETs are W3-35.
//!
//! Recorded divergences: `tasks:assign` is a permission-level
//! gate (no per-issue resource decide); agent actors remain
//! behind the board fence (W3-33 precedent); cancel snapshots
//! no output document (bridge);
//! wake payload merges TS payload+contextSnapshot+reason into
//! the single Rust wakeup payload; `instructionsRef` reads only
//! `adapterConfig.instructionsFilePath` (no agent-level fields).

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, post};
use paperclip_db::outside_agents::is_started_by_others;
use paperclip_db::{NewSkillTestRun, SkillTestRunRow, StoreError};
use paperclip_domain::{Agent, AgentStatus, IssueStatus, now};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_access::permission_held;
use crate::routes_skill_test_fixtures::{
    BUILT_IN_TEMPLATE_ID, board_actor_id, built_in_template, skill_param_gate,
    skill_policy_resource,
};
use crate::routes_skill_test_reads::visible_runs;
use crate::services::authorization::{
    DecideAction, DecideActor, DecideResource, assert_skill_import_authorized, decide,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/skills/{skill_id}/test-runs",
            post(create_run),
        )
        .route(
            "/api/companies/{cid}/skills/{skill_id}/test-runs/{run_id}/cancel",
            post(cancel_run),
        )
        .route(
            "/api/companies/{cid}/skills/{skill_id}/test-runs/{run_id}",
            delete(delete_run),
        )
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

fn run_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "Test run not found" })),
    )
        .into_response()
}

/// TS `normalizeTestRunStatus`: unknown values read as `queued`.
fn normalize_status(raw: &str) -> &'static str {
    match raw {
        "running" => "running",
        "succeeded" => "succeeded",
        "failed" => "failed",
        "cancelled" => "cancelled",
        _ => "queued",
    }
}

fn is_terminal(normalized: &str) -> bool {
    matches!(normalized, "succeeded" | "failed" | "cancelled")
}

async fn run_json(state: &AppState, row: &SkillTestRunRow) -> Value {
    let cost = state
        .store
        .issue_cost_summary(row.company_id, row.issue_id)
        .await;
    let to_cents = |amount: i64| {
        if amount % paperclip_domain::SUB_CENTS_PER_CENT == 0 {
            json!(amount / paperclip_domain::SUB_CENTS_PER_CENT)
        } else {
            json!(amount as f64 / paperclip_domain::SUB_CENTS_PER_CENT as f64)
        }
    };
    let (cost_cents, input_tokens, cached, output_tokens) = match &cost {
        Ok(value) => (
            value
                .get("amountSubCents")
                .and_then(Value::as_i64)
                .map(to_cents)
                .unwrap_or_else(|| value.get("amountSubCents").cloned().unwrap_or(json!(0))),
            value.get("inputTokens").cloned().unwrap_or(json!(0)),
            value.get("cachedInputTokens").cloned().unwrap_or(json!(0)),
            value.get("outputTokens").cloned().unwrap_or(json!(0)),
        ),
        Err(_) => (json!(0), json!(0), json!(0), json!(0)),
    };
    let snapshot = serde_json::from_str::<Value>(&row.agent_config_snapshot)
        .ok()
        .filter(|value| value.is_object())
        .map_or_else(
            || json!({}),
            |value| crate::services::agent_config::masked(&value),
        );
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "skillId": row.skill_id,
        "inputId": row.input_id,
        "inputSnapshot": row.input_snapshot,
        "skillVersionId": row.skill_version_id,
        "agentId": row.agent_id,
        "agentConfigSnapshot": snapshot,
        "issueId": row.issue_id,
        "templateId": row.template_id,
        "templateName": row.template_name,
        "templateBody": row.template_body,
        "renderedTemplateBody": row.rendered_template_body,
        "harnessIssueDescription": row.harness_issue_description,
        "status": normalize_status(&row.status),
        "outputDocumentKey": row.output_document_key,
        "outputSnapshot": row.output_snapshot,
        "error": row.error,
        "deletedAt": row.deleted_at,
        "supersededAt": row.superseded_at,
        "harnessIssueExpiresAt": row.harness_issue_expires_at,
        "harnessIssueDeletedAt": row.harness_issue_deleted_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
        "cost": {
            "costCents": cost_cents,
            "inputTokens": input_tokens,
            "cachedInputTokens": cached,
            "outputTokens": output_tokens,
        },
        "taskExpired": row.harness_issue_deleted_at.is_some(),
    })
}

/// TS placeholder validation + render (one pass; malformed wins
/// over unknown, exact 422 strings).
fn render_template(body: &str, values: &[(&str, String)]) -> Result<String, ApiError> {
    const ALLOWED: [&str; 7] = [
        "skillName",
        "skillKey",
        "skillInvocation",
        "skillVersion",
        "runId",
        "issueId",
        "outputDocumentKey",
    ];
    let malformed = || {
        ApiError::validation(
            "Malformed template placeholder. Use explicit placeholders like {{skillName}}.",
        )
    };
    let mut unknown: BTreeSet<String> = BTreeSet::new();
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    loop {
        let Some(open) = rest.find("{{") else {
            if rest.contains("}}") {
                return Err(malformed());
            }
            out.push_str(rest);
            break;
        };
        if rest[..open].contains("}}") {
            return Err(malformed());
        }
        out.push_str(&rest[..open]);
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
            return Err(malformed());
        }
        if !ALLOWED.contains(&name) {
            unknown.insert(name.to_owned());
        }
        let replacement = values
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
            .unwrap_or("");
        out.push_str(replacement);
        rest = &tail_trimmed[2..];
    }
    if unknown.is_empty() {
        return Ok(out);
    }
    let joined = unknown.into_iter().collect::<Vec<_>>().join(", ");
    let plural = if joined.contains(", ") { "s" } else { "" };
    Err(ApiError::validation(format!(
        "Unknown template placeholder{plural}: {joined}"
    )))
}

fn harness_description(input_snapshot: &str, rendered: Option<&str>) -> String {
    let trimmed_input = input_snapshot.trim();
    let trimmed_template = rendered.map(str::trim).unwrap_or("");
    if trimmed_template.is_empty() {
        trimmed_input.to_owned()
    } else {
        format!("{trimmed_input}\n\n---\n\n{trimmed_template}")
    }
}

/// TS `snapshotAgentConfig` field-for-field.
fn snapshot_agent_config(agent: &Agent) -> Value {
    let pick =
        |config: &Value, key: &str| config.get(key).filter(|value| !value.is_null()).cloned();
    let model = pick(&agent.adapter_config, "model")
        .or_else(|| pick(&agent.runtime_config, "model"))
        .unwrap_or(Value::Null);
    json!({
        "agentId": agent.id,
        "name": agent.name,
        "role": serde_json::to_value(agent.role).unwrap_or(Value::Null),
        "adapterType": serde_json::to_value(&agent.adapter_type).unwrap_or(Value::Null),
        "model": model,
        "adapterConfig": crate::services::agent_config::masked(&agent.adapter_config),
        "runtimeConfig": crate::services::agent_config::masked(&agent.runtime_config),
        "assignedSkills": pick(&agent.adapter_config, "paperclipSkillSync").unwrap_or(Value::Null),
        "instructionsRef": pick(&agent.adapter_config, "instructionsFilePath").unwrap_or(Value::Null),
    })
}

async fn log_run_activity(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    action: &str,
    run: &SkillTestRunRow,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            cid,
            "user",
            &board_actor_id(actor),
            action,
            "company_skill_test_run",
            &run.id.to_string(),
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

// -- create validation -----------------------------------------------------------

#[derive(Debug, Clone)]
enum TemplateSel {
    Absent,
    Null,
    Id(String),
}

#[derive(Debug, Clone)]
enum SnapshotSel {
    AllNull,
    Full {
        id: String,
        name: String,
        body: String,
    },
}

#[derive(Debug, Clone)]
struct CreateBody {
    input_id: Option<Uuid>,
    content: Option<String>,
    agent_id: Uuid,
    template_id: TemplateSel,
    template_snapshot: Option<SnapshotSel>,
    skill_version_id: Option<Uuid>,
}

fn guid_field(
    object: &serde_json::Map<String, Value>,
    key: &str,
    details: &mut Vec<String>,
) -> Option<Option<Uuid>> {
    match object.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) => match Uuid::parse_str(text) {
            Ok(id) => Some(Some(id)),
            Err(_) => {
                details.push(format!("{key} must be a valid guid"));
                None
            }
        },
        Some(_) => {
            details.push(format!("{key} must be a string"));
            None
        }
    }
}

fn validate_create(body: &Value) -> Result<CreateBody, Vec<String>> {
    let mut details: Vec<String> = Vec::new();
    let Some(object) = body.as_object() else {
        return Err(vec!["request body must be an object".to_owned()]);
    };
    let agent_id = match object.get("agentId") {
        None | Some(Value::Null) => {
            details.push("agentId is required".to_owned());
            None
        }
        Some(Value::String(text)) => match Uuid::parse_str(text) {
            Ok(id) => Some(id),
            Err(_) => {
                details.push("agentId must be a valid guid".to_owned());
                None
            }
        },
        Some(_) => {
            details.push("agentId must be a string".to_owned());
            None
        }
    };
    let input_id = guid_field(object, "inputId", &mut details).flatten();
    let content = match object.get("content") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            if text.is_empty() {
                details.push("content is invalid".to_owned());
                None
            } else {
                Some(text.clone())
            }
        }
        Some(_) => {
            details.push("content must be a string".to_owned());
            None
        }
    };
    let template_id = match object.get("templateId") {
        None => TemplateSel::Absent,
        Some(Value::Null) => TemplateSel::Null,
        Some(Value::String(text)) => {
            if text.is_empty() {
                details.push("templateId is invalid".to_owned());
                TemplateSel::Absent
            } else {
                TemplateSel::Id(text.clone())
            }
        }
        Some(_) => {
            details.push("templateId must be a string".to_owned());
            TemplateSel::Absent
        }
    };
    let template_snapshot = match object.get("templateSnapshot") {
        None | Some(Value::Null) => None,
        Some(Value::Object(snap)) => {
            let mut field = |key: &str, max: Option<usize>| -> Option<Option<String>> {
                match snap.get(key) {
                    None => {
                        details.push(format!("templateSnapshot.{key} is required"));
                        None
                    }
                    Some(Value::Null) => Some(None),
                    Some(Value::String(text)) => {
                        if text.is_empty() || max.is_some_and(|cap| text.chars().count() > cap) {
                            details.push(format!("templateSnapshot.{key} is invalid"));
                            None
                        } else {
                            Some(Some(text.clone()))
                        }
                    }
                    Some(_) => {
                        details.push(format!("templateSnapshot.{key} must be a string"));
                        None
                    }
                }
            };
            let id = field("templateId", None);
            let name = field("templateName", None);
            let body = field("templateBody", Some(20_000));
            match (id, name, body) {
                (Some(None), Some(None), Some(None)) => Some(SnapshotSel::AllNull),
                (Some(Some(id)), Some(Some(name)), Some(Some(body))) => {
                    Some(SnapshotSel::Full { id, name, body })
                }
                (Some(_), Some(_), Some(_)) => {
                    details.push(
                        "Template snapshot must be all null or include id, name, and body"
                            .to_owned(),
                    );
                    None
                }
                _ => None,
            }
        }
        Some(_) => {
            details.push("templateSnapshot must be an object".to_owned());
            None
        }
    };
    let skill_version_id = guid_field(object, "skillVersionId", &mut details).flatten();
    let has_input = input_id.is_some();
    let has_content = content
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty());
    if !has_input && !has_content {
        details.push("inputId or content is required".to_owned());
    }
    match agent_id {
        Some(agent_id) if details.is_empty() => Ok(CreateBody {
            input_id,
            content,
            agent_id,
            template_id,
            template_snapshot,
            skill_version_id,
        }),
        _ => Err(details),
    }
}

// -- gates -----------------------------------------------------------------------

/// Board fence + `skills.test` company policy (TS
/// `assertCanMutateCompanySkills` behind the W3-33 board fence).
async fn run_policy_gate(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    skill_row: &Value,
    skill_id: Uuid,
) -> Result<(), ApiError> {
    actor.require_board()?;
    assert_skill_import_authorized(
        &state.store,
        actor,
        cid,
        "skills.test",
        &skill_policy_resource(skill_row, skill_id),
    )
    .await
}

/// TS `tasks:assign` orchestration gate. Permission-level in
/// Rust (recorded divergence); denial body keeps the TS message.
async fn tasks_assign_gate(state: &AppState, actor: &Actor, cid: Uuid) -> Result<(), ApiError> {
    if permission_held(state, actor, cid, "tasks:assign").await? {
        Ok(())
    } else {
        Err(ApiError::forbidden("Missing permission: tasks:assign"))
    }
}

fn row_text(row: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| row.get(*key))
        .filter(|value| !value.is_null())
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn row_uuid(row: &Value, keys: &[&str]) -> Option<Uuid> {
    row_text(row, keys).and_then(|text| Uuid::parse_str(&text).ok())
}

/// Conditional `project:read` loop (create only): when the
/// skill carries an access source, the first bound project the
/// TARGET agent may read wins; none → TS 403 verbatim.
async fn conditional_project(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    skill_row: &Value,
    agent_id: Uuid,
) -> Result<Option<Uuid>, ApiError> {
    let Some(source_id) = row_uuid(skill_row, &["accessSourceId", "access_source_id"]) else {
        return Ok(None);
    };
    let bindings = state
        .store
        .list_skill_project_binding_project_ids(cid, source_id)
        .await?;
    let on_behalf = match actor {
        Actor::Board {
            user_id, source, ..
        } if *source != BoardSource::LocalImplicit && !user_id.is_nil() => {
            Some(user_id.to_string())
        }
        _ => None,
    };
    let decide_actor = DecideActor::Agent {
        agent_id: agent_id.to_string(),
        company_id: cid,
        on_behalf_of_user_id: on_behalf.clone(),
    };
    for pid in bindings {
        let inputs = state
            .store
            .load_authorization_inputs(
                cid,
                "agent",
                &agent_id.to_string(),
                on_behalf.as_deref(),
                Some(pid),
            )
            .await?;
        let decision = decide(
            &decide_actor,
            DecideAction::ProjectRead,
            &DecideResource::Project {
                company_id: cid,
                project_id: Some(pid),
            },
            &inputs,
        );
        if decision.allowed {
            return Ok(Some(pid));
        }
    }
    Err(ApiError::forbidden(
        "Choose an agent with access to this skill's project.",
    ))
}

/// (template_id, template_name, template_body, rendered_body)
type TemplateParts = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

async fn resolve_template(
    state: &AppState,
    cid: Uuid,
    input: &CreateBody,
    values: &[(&str, String)],
) -> Result<TemplateParts, ApiError> {
    match &input.template_snapshot {
        Some(SnapshotSel::AllNull) => return Ok((None, None, None, None)),
        Some(SnapshotSel::Full { id, name, body }) => {
            let rendered = render_template(body, values)?.trim().to_owned();
            return Ok((
                Some(id.clone()),
                Some(name.clone()),
                Some(body.clone()),
                Some(rendered),
            ));
        }
        None => {}
    }
    let builtin = |values: &[(&str, String)]| -> Result<TemplateParts, ApiError> {
        let body = built_in_template(cid)["body"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let rendered = render_template(&body, values)?.trim().to_owned();
        Ok((
            Some(BUILT_IN_TEMPLATE_ID.to_owned()),
            Some("Default test template".to_owned()),
            Some(body),
            Some(rendered),
        ))
    };
    match &input.template_id {
        TemplateSel::Absent => builtin(values),
        TemplateSel::Null => Ok((None, None, None, None)),
        TemplateSel::Id(id) if id == BUILT_IN_TEMPLATE_ID => builtin(values),
        TemplateSel::Id(id) => {
            let tid = Uuid::parse_str(id)
                .map_err(|_| ApiError::not_found("Test run template not found"))?;
            let tpl = state
                .store
                .find_skill_test_run_template(cid, tid)
                .await?
                .ok_or_else(|| ApiError::not_found("Test run template not found"))?;
            let rendered = render_template(&tpl.body, values)?.trim().to_owned();
            Ok((
                Some(tpl.id.to_string()),
                Some(tpl.name),
                Some(tpl.body),
                Some(rendered),
            ))
        }
    }
}

async fn create_run(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_ref)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    let (skill_row, skill_id) = skill_param_gate(&state, &actor, cid, &skill_ref).await?;
    let input = match validate_create(&body) {
        Ok(parsed) => parsed,
        Err(details) => return Ok(validation_response(details)),
    };
    run_policy_gate(&state, &actor, cid, &skill_row, skill_id).await?;
    tasks_assign_gate(&state, &actor, cid).await?;
    let skill_project_id =
        conditional_project(&state, &actor, cid, &skill_row, input.agent_id).await?;
    let agent = match state.store.get_agent(input.agent_id).await {
        Ok(found) if found.company_id == cid => found,
        Ok(_) | Err(StoreError::NotFound(_)) => {
            return Err(ApiError::not_found("Agent not found"));
        }
        Err(other) => return Err(other.into()),
    };
    if agent.status == AgentStatus::Paused {
        return Err(ApiError::validation(
            "Paused agents cannot run skill tests.",
        ));
    }
    if !is_started_by_others(&agent.runtime_config) {
        return Err(ApiError::validation(
            "Agents that others may not start cannot run skill tests.",
        ));
    }
    let (resolved_input_id, raw_snapshot) = match input.input_id {
        Some(iid) => {
            let list = state.store.list_skill_test_inputs(cid, skill_id).await?;
            match list.iter().find(|row| row.id == iid) {
                Some(row) => (Some(iid), row.content.clone()),
                None => return Err(ApiError::not_found("Test input not found")),
            }
        }
        None => (None, input.content.clone().unwrap_or_default()),
    };
    let input_snapshot = raw_snapshot.trim().to_owned();
    if input_snapshot.is_empty() {
        return Err(ApiError::validation("Test input content cannot be empty."));
    }
    let author_id = board_actor_id(&actor);
    let version_value = match input.skill_version_id {
        Some(vid) => match state.store.get_skill_version(cid, skill_id, vid).await {
            Ok(version) => version,
            Err(StoreError::NotFound(_)) => {
                return Err(ApiError::not_found("Skill version not found"));
            }
            Err(other) => return Err(other.into()),
        },
        None => {
            let current = row_uuid(&skill_row, &["currentVersionId", "current_version_id"]);
            let existing = match current {
                Some(cur) => match state.store.get_skill_version(cid, skill_id, cur).await {
                    Ok(version) => Some(version),
                    Err(StoreError::NotFound(_)) => None,
                    Err(other) => return Err(other.into()),
                },
                None => None,
            };
            match existing {
                Some(version) => version,
                None => {
                    state
                        .store
                        .create_skill_version_snapshot(
                            cid,
                            skill_id,
                            Some("Auto version for test run"),
                            "user",
                            &author_id,
                        )
                        .await?
                }
            }
        }
    };
    let version_id = row_uuid(&version_value, &["id"])
        .ok_or_else(|| ApiError::internal("skill version without id"))?;
    let revision = version_value
        .get("revisionNumber")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .to_string();
    let run_id = Uuid::now_v7();
    let issue_id = Uuid::now_v7();
    let skill_name = row_text(&skill_row, &["name"]).unwrap_or_default();
    let skill_key = row_text(&skill_row, &["key", "skillKey"]).unwrap_or_default();
    let values: [(&str, String); 7] = [
        ("skillName", skill_name.clone()),
        ("skillKey", skill_key.clone()),
        ("skillInvocation", skill_key.clone()),
        ("skillVersion", revision),
        ("runId", run_id.to_string()),
        ("issueId", issue_id.to_string()),
        ("outputDocumentKey", "output".to_owned()),
    ];
    let (template_id, template_name, template_body, rendered) =
        resolve_template(&state, cid, &input, &values).await?;
    let description = harness_description(&input_snapshot, rendered.as_deref());
    let issue_title = format!("Skill test: {skill_name}");
    let new = NewSkillTestRun {
        id: run_id,
        issue_id,
        input_id: resolved_input_id,
        input_snapshot,
        skill_version_id: version_id,
        agent_id: input.agent_id,
        agent_config_snapshot: snapshot_agent_config(&agent).to_string(),
        template_id,
        template_name,
        template_body,
        rendered_template_body: rendered,
        harness_issue_description: description,
        issue_title: issue_title.clone(),
        project_id: skill_project_id,
        visibility: if skill_project_id.is_some() {
            Some("private".to_owned())
        } else {
            None
        },
        created_by_user_id: Some(author_id.clone()),
        retention_days: 7,
    };
    let row = state
        .store
        .create_skill_test_run(cid, skill_id, &new)
        .await?;
    let identifier = state
        .store
        .get_issue(issue_id)
        .await
        .ok()
        .and_then(|issue| issue.identifier);
    state
        .store
        .log_activity(
            cid,
            "user",
            &author_id,
            "issue.created",
            "issue",
            &issue_id.to_string(),
            None,
            None,
            &json!({
                "title": issue_title,
                "identifier": identifier,
                "harnessKind": "skill_test",
                "source": "company_skill_test_run",
                "skillId": skill_id,
            }),
        )
        .await?;
    let payload = json!({
        "issueId": issue_id,
        "skillId": skill_id,
        "source": "company.skill_test_run",
        "reason": "skill_test_run_created",
    });
    state
        .store
        .enqueue_wakeup(
            cid,
            input.agent_id,
            Some(issue_id),
            "assignment",
            Some("system"),
            &payload,
            None,
            Some("user"),
            Some(&author_id),
        )
        .await?;
    log_run_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_run_created",
        &row,
        json!({
            "skillId": skill_id,
            "inputId": row.input_id,
            "skillVersionId": row.skill_version_id,
            "agentId": row.agent_id,
            "issueId": row.issue_id,
        }),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(run_json(&state, &row).await)).into_response())
}

/// Cancelling or deleting a test run changes the task it runs on. The
/// run itself is read with the skill, so this says why it refuses.
async fn require_readable_harness_task(
    state: &AppState,
    actor: &Actor,
    run: &paperclip_db::SkillTestRunRow,
) -> Result<(), ApiError> {
    match state.store.get_issue(run.issue_id).await {
        Ok(issue)
            if !crate::services::authorization::issue_readable(&state.store, actor, &issue)
                .await? =>
        {
            Err(ApiError::forbidden(
                "This test run works on a task you cannot open.",
            ))
        }
        Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

async fn cancel_run(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_ref, run_raw)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    let (skill_row, skill_id) = skill_param_gate(&state, &actor, cid, &skill_ref).await?;
    run_policy_gate(&state, &actor, cid, &skill_row, skill_id).await?;
    let run_id = Uuid::parse_str(&run_raw).ok();
    // TS loads the assignment scope (DB read) before the
    // `tasks:assign` decision, so under-privileged callers get
    // 403-before-404 even for nonexistent runs. Rust's gate is
    // permission-level; the load still happens (and doubles as
    // the cancel projection read).
    let scoped = match run_id {
        Some(id) => {
            state
                .store
                .find_skill_test_run_for_cancel(cid, skill_id, id)
                .await?
        }
        None => None,
    };
    tasks_assign_gate(&state, &actor, cid).await?;
    let Some((run, _)) = visible_runs(&state, &actor, cid, scoped.into_iter().collect::<Vec<_>>())
        .await?
        .pop()
    else {
        return Ok(run_not_found());
    };
    require_readable_harness_task(&state, &actor, &run).await?;
    if is_terminal(normalize_status(&run.status)) {
        log_run_activity(
            &state,
            &actor,
            cid,
            "company.skill_test_run_cancelled",
            &run,
            json!({ "skillId": skill_id, "issueId": run.issue_id }),
        )
        .await?;
        return Ok((StatusCode::OK, Json(run_json(&state, &run).await)).into_response());
    }
    if let Ok(issue) = state.store.get_issue(run.issue_id).await
        && issue.company_id == cid
    {
        if let Some(execution_run) = issue.execution_run_id {
            state.store.cancel_run(execution_run).await?;
        }
        if issue.status != IssueStatus::Done && issue.status != IssueStatus::Cancelled {
            state
                .store
                .set_issue_status(run.issue_id, IssueStatus::Cancelled, Some(now()))
                .await?;
        }
    }
    let updated = state
        .store
        .complete_skill_test_run_for_issue(
            cid,
            run.issue_id,
            "cancelled",
            Some("Cancelled by operator"),
            None,
        )
        .await?
        .unwrap_or(run);
    log_run_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_run_cancelled",
        &updated,
        json!({ "skillId": skill_id, "issueId": updated.issue_id }),
    )
    .await?;
    Ok((StatusCode::OK, Json(run_json(&state, &updated).await)).into_response())
}

async fn delete_run(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, skill_ref, run_raw)): Path<(String, String, String)>,
) -> Result<Response, ApiError> {
    let cid = company_uuid(&cid_raw)?;
    let (skill_row, skill_id) = skill_param_gate(&state, &actor, cid, &skill_ref).await?;
    run_policy_gate(&state, &actor, cid, &skill_row, skill_id).await?;
    let run_id = Uuid::parse_str(&run_raw).ok();
    let scoped = match run_id {
        Some(id) => {
            state
                .store
                .find_skill_test_run_for_delete(cid, skill_id, id)
                .await?
        }
        None => None,
    };
    tasks_assign_gate(&state, &actor, cid).await?;
    let Some((run, _)) = visible_runs(&state, &actor, cid, scoped.into_iter().collect::<Vec<_>>())
        .await?
        .pop()
    else {
        return Ok(run_not_found());
    };
    require_readable_harness_task(&state, &actor, &run).await?;
    if !is_terminal(normalize_status(&run.status)) {
        return Err(ApiError::validation("Cancel the run before deleting it."));
    }
    let was_pruned = run.harness_issue_deleted_at.is_some();
    let deleted = state
        .store
        .soft_delete_skill_test_run(cid, skill_id, run.id)
        .await?
        .unwrap_or(run);
    if !was_pruned {
        // Best-effort hide (TS swallows errors).
        let _ = state
            .store
            .hide_skill_test_harness_issue(cid, deleted.issue_id)
            .await;
    }
    log_run_activity(
        &state,
        &actor,
        cid,
        "company.skill_test_run_deleted",
        &deleted,
        json!({ "skillId": skill_id, "issueId": deleted.issue_id }),
    )
    .await?;
    Ok((StatusCode::OK, Json(run_json(&state, &deleted).await)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::Store;
    use paperclip_domain::{AdapterType, AgentRole};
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
            "paperclip-skill-runs-test-{}-{}",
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

    fn request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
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
        req.extensions_mut().insert(ConnectInfo(peer(1)));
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

    async fn seed_skill(state: &AppState, cid: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO company_skills (id, company_id, key, slug, name, created_at, updated_at) \
             VALUES (?, ?, 'demo', 'demo-skill', 'Demo Skill', ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed skill");
        id
    }

    async fn seed_agent(state: &AppState, cid: Uuid, paused: bool) -> Uuid {
        let agent = state
            .store
            .create_agent(
                cid,
                "Agent A",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        if paused {
            sqlx::query("UPDATE agents SET status = 'paused' WHERE id = ?")
                .bind(agent.id.to_string())
                .execute(state.store.pool())
                .await
                .expect("pause agent");
        }
        agent.id
    }

    fn base(cid: Uuid, skill: Uuid) -> String {
        format!("/api/companies/{cid}/skills/{skill}/test-runs")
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

    async fn issue_text(state: &AppState, issue: Uuid, column: &str) -> Option<String> {
        let sql = format!("SELECT {column} AS v FROM issues WHERE id = ?");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(issue.to_string())
            .fetch_optional(state.store.pool())
            .await
            .expect("read issue")
            .flatten()
    }

    #[tokio::test]
    async fn create_happy_path_builtin_template() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "RA").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid, false).await;
        let (status, created) = send(
            router.clone(),
            request(
                Method::POST,
                &base(cid, skill),
                Some(json!({ "agentId": agent, "content": "  do it  " })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["status"], json!("queued"));
        assert_eq!(created["inputSnapshot"], json!("do it"), "trimmed");
        assert_eq!(created["inputId"], Value::Null, "ad-hoc run");
        assert_eq!(
            created["templateId"],
            json!("built-in:default-test-template")
        );
        assert_eq!(created["templateName"], json!("Default test template"));
        let rendered = created["renderedTemplateBody"]
            .as_str()
            .expect("rendered body");
        assert!(
            rendered.contains("Demo Skill"),
            "skillName rendered: {rendered}"
        );
        let description = created["harnessIssueDescription"]
            .as_str()
            .expect("description");
        assert!(
            description.starts_with("do it\n\n---\n\n"),
            "input + template composed: {description}"
        );
        assert_eq!(created["agentConfigSnapshot"]["agentId"], json!(agent));
        assert_eq!(created["cost"]["inputTokens"], json!(0));
        assert_eq!(created["taskExpired"], json!(false));
        assert!(Uuid::parse_str(created["skillVersionId"].as_str().expect("version")).is_ok());
        let run_id = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        let issue_id = Uuid::parse_str(created["issueId"].as_str().expect("issue")).expect("uuid");
        assert_eq!(
            issue_text(&state, issue_id, "harness_kind")
                .await
                .as_deref(),
            Some("skill_test")
        );
        assert_eq!(
            issue_text(&state, issue_id, "origin_fingerprint")
                .await
                .as_deref(),
            Some(format!("skill_test:{run_id}")).as_deref()
        );
        assert_eq!(
            issue_text(&state, issue_id, "status").await.as_deref(),
            Some("todo")
        );
        let wakes: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM heartbeat_runs WHERE issue_id = ?")
                .bind(issue_id.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("count wakeups");
        assert_eq!(wakes, 1, "wake enqueued after commit");
        assert_eq!(
            activity_count(&state, "company.skill_test_run_created", run_id).await,
            1
        );
        assert_eq!(activity_count(&state, "issue.created", issue_id).await, 1);
    }

    #[tokio::test]
    async fn create_validation_before_authz_and_skill_404_first() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "VB").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid, false).await;
        // Missing agentId + missing input/content -> 400 details.
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &base(cid, skill), Some(json!({}))),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], json!("Validation error"));
        let details = body["details"].to_string();
        assert!(details.contains("agentId is required"), "{details}");
        assert!(
            details.contains("inputId or content is required"),
            "{details}"
        );
        // Mixed snapshot -> refine message verbatim.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base(cid, skill),
                Some(json!({
                    "agentId": agent,
                    "content": "x",
                    "templateSnapshot": { "templateId": null, "templateName": "N", "templateBody": null },
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["details"]
                .to_string()
                .contains("Template snapshot must be all null or include id, name, and body"),
            "{body}"
        );
        // Unknown skill wins over validation (param gate first).
        let missing = Uuid::now_v7();
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base(cid, missing),
                Some(json!({ "bogus": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Skill not found"));
    }

    #[tokio::test]
    async fn create_service_errors_exact_strings() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "SE").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid, false).await;
        let paused = seed_agent(&state, cid, true).await;
        let post = |body: Value| {
            let router = router.clone();
            let uri = base(cid, skill);
            async move { send(router, request(Method::POST, &uri, Some(body))).await }
        };
        // Paused agent -> 422.
        let (status, body) = post(json!({ "agentId": paused, "content": "x" })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Paused agents cannot run skill tests.")
        );
        // Unknown agent -> 404.
        let (status, body) = post(json!({ "agentId": Uuid::now_v7(), "content": "x" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Agent not found"));
        // Unknown input -> 404.
        let (status, body) = post(json!({ "agentId": agent, "inputId": Uuid::now_v7() })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Test input not found"));
        // Whitespace-only stored input -> 422 empty after trim.
        let blank = state
            .store
            .create_skill_test_input(cid, skill, "blank", "   ", None)
            .await
            .expect("seed blank input");
        let (status, body) = post(json!({ "agentId": agent, "inputId": blank.id })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Test input content cannot be empty."));
        // Unknown template id -> 404.
        let (status, body) = post(json!({
            "agentId": agent, "content": "x", "templateId": Uuid::now_v7(),
        }))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Test run template not found"));
        // Unknown placeholder -> 422 (singular form).
        let (status, body) = post(json!({
            "agentId": agent, "content": "x",
            "templateSnapshot": { "templateId": "t1", "templateName": "T", "templateBody": "hi {{bogus}}" },
        }))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Unknown template placeholder: bogus"));
        // Malformed placeholder -> 422.
        let (status, body) = post(json!({
            "agentId": agent, "content": "x",
            "templateSnapshot": { "templateId": "t1", "templateName": "T", "templateBody": "hi {{" },
        }))
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Malformed template placeholder. Use explicit placeholders like {{skillName}}.")
        );
        // Unknown version pin -> 404.
        let (status, body) = post(json!({
            "agentId": agent, "content": "x", "skillVersionId": Uuid::now_v7(),
        }))
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Skill version not found"));
    }

    #[tokio::test]
    async fn template_selection_matrix() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "TM").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid, false).await;
        let uri = base(cid, skill);
        // Explicit null templateId -> no template at all.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &uri,
                Some(json!({ "agentId": agent, "content": "plain", "templateId": null })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["templateId"], Value::Null);
        assert_eq!(body["renderedTemplateBody"], Value::Null);
        assert_eq!(body["harnessIssueDescription"], json!("plain"));
        // Explicit snapshot wins verbatim; placeholders rendered.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &uri,
                Some(json!({
                    "agentId": agent, "content": "snap",
                    "templateSnapshot": {
                        "templateId": "tpl-9", "templateName": "Mine",
                        "templateBody": "Run {{skillKey}} v{{skillVersion}}",
                    },
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["templateId"], json!("tpl-9"));
        assert_eq!(body["templateName"], json!("Mine"));
        let rendered = body["renderedTemplateBody"].as_str().expect("rendered");
        assert_eq!(rendered, "Run demo v1", "placeholders rendered: {rendered}");
        // All-null snapshot -> no template (re-run of a no-template run).
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &uri,
                Some(json!({
                    "agentId": agent, "content": "again",
                    "templateSnapshot": { "templateId": null, "templateName": null, "templateBody": null },
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["templateId"], Value::Null);
        assert_eq!(body["harnessIssueDescription"], json!("again"));
    }

    #[tokio::test]
    async fn supersede_cancel_delete_flow() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "FL").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid, false).await;
        let uri = base(cid, skill);
        let create = |content: &str| {
            let router = router.clone();
            let uri = uri.clone();
            let content = content.to_owned();
            async move {
                send(
                    router,
                    request(
                        Method::POST,
                        &uri,
                        Some(json!({ "agentId": agent, "content": content })),
                    ),
                )
                .await
            }
        };
        let (status, r1) = create("first").await;
        assert_eq!(status, StatusCode::CREATED, "{r1}");
        let r1_id = r1["id"].as_str().expect("r1 id").to_owned();
        let r1_issue = Uuid::parse_str(r1["issueId"].as_str().expect("issue")).expect("uuid");
        let (status, r2) = create("second").await;
        assert_eq!(status, StatusCode::CREATED, "{r2}");
        let r2_id = r2["id"].as_str().expect("r2 id").to_owned();
        let r2_issue = Uuid::parse_str(r2["issueId"].as_str().expect("issue")).expect("uuid");
        // r1 was superseded by r2 (ad-hoc bucket).
        let r1_after = state
            .store
            .get_skill_test_run(cid, Uuid::parse_str(&r1_id).expect("uuid"))
            .await
            .expect("r1 reread")
            .expect("r1 row");
        assert!(r1_after.superseded_at.is_some());
        assert_eq!(r1_after.status, "cancelled");
        // Superseded run cancel -> bare 404.
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &format!("{uri}/{r1_id}/cancel"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Test run not found"));
        // Delete of a live queued run -> 422.
        let (status, body) = send(
            router.clone(),
            request(Method::DELETE, &format!("{uri}/{r2_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Cancel the run before deleting it."));
        // Cancel -> 200 cancelled; harness issue cancelled with it.
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &format!("{uri}/{r2_id}/cancel"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("cancelled"));
        assert_eq!(body["error"], json!("Cancelled by operator"));
        assert_eq!(
            issue_text(&state, r2_issue, "status").await.as_deref(),
            Some("cancelled")
        );
        // Terminal cancel is idempotent 200, unchanged.
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &format!("{uri}/{r2_id}/cancel"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("cancelled"));
        // Delete now succeeds; harness issue hidden; second delete 404s.
        let (status, body) = send(
            router.clone(),
            request(Method::DELETE, &format!("{uri}/{r2_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["deletedAt"].is_string(), "soft-deleted: {body}");
        assert_eq!(body["taskExpired"], json!(true));
        assert!(issue_text(&state, r2_issue, "hidden_at").await.is_some());
        let (status, body) = send(
            router.clone(),
            request(Method::DELETE, &format!("{uri}/{r2_id}"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Test run not found"));
        let _ = r1_issue;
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

    async fn viewer_actor(state: &AppState, cid: Uuid) -> Actor {
        let user = state
            .store
            .create_user("viewer", &format!("viewer-{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some("viewer"))
            .await
            .expect("membership");
        session_board(user.id, vec![cid])
    }

    #[tokio::test]
    async fn tasks_assign_gate_denies_viewer_on_all_three() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "TG").await;
        let skill = seed_skill(&state, cid).await;
        let agent = seed_agent(&state, cid, false).await;
        let viewer = viewer_actor(&state, cid).await;
        // Create: policy gate first — viewer must reach tasks:assign.
        let err = create_run(
            State(state.clone()),
            viewer.clone(),
            Path((cid.to_string(), skill.to_string())),
            Json(json!({ "agentId": agent, "content": "x" })),
        )
        .await
        .expect_err("viewer create denied");
        assert!(
            matches!(&err, ApiError::Forbidden(msg) if msg == "Missing permission: tasks:assign"),
            "expected tasks:assign denial, got {err:?}"
        );
        // Cancel of a NONEXISTENT run: 403 before 404.
        let err = cancel_run(
            State(state.clone()),
            viewer.clone(),
            Path((
                cid.to_string(),
                skill.to_string(),
                Uuid::now_v7().to_string(),
            )),
        )
        .await
        .expect_err("viewer cancel denied");
        assert!(
            matches!(&err, ApiError::Forbidden(msg) if msg == "Missing permission: tasks:assign"),
            "expected tasks:assign denial, got {err:?}"
        );
        // Delete likewise.
        let err = delete_run(
            State(state.clone()),
            viewer,
            Path((
                cid.to_string(),
                skill.to_string(),
                Uuid::now_v7().to_string(),
            )),
        )
        .await
        .expect_err("viewer delete denied");
        assert!(
            matches!(&err, ApiError::Forbidden(msg) if msg == "Missing permission: tasks:assign"),
            "expected tasks:assign denial, got {err:?}"
        );
    }
}
